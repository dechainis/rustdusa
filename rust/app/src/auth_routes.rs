//! Customer and admin user login, registration and token refresh, as Medusa 2.23
//! answers them (`@medusajs/medusa/dist/api/auth`, the auth module and its `emailpass` provider,
//! `@medusajs/auth-emailpass`):
//!
//! - `POST /auth/customer/emailpass` and `POST /auth/user/emailpass`: checks the password against
//!   the provider identity's scrypt hash and answers `{ token }` for that actor, or
//!   `401 Invalid email or password`;
//! - `POST /auth/customer/emailpass/register` and `POST /auth/user/emailpass/register`: creates
//!   the auth identity and its provider identity with a scrypt hash Medusa accepts, and answers
//!   the actorless `{ token }` for that actor;
//! - `POST /auth/token/refresh`: a new token for a valid bearer token of a registered actor, of
//!   any actor type (customer or user);
//! - `GET /auth/:actor_type/emailpass` (the OAuth start; emailpass has none) and the emailpass
//!   `/callback`: the provider's 401s; `GET /auth/:actor_type/providers`: the provider list;
//!   `POST /auth/:auth_provider/user`: the answers that end before a user is created.
//!
//! The routes are registered as Medusa declares them (`/auth/:actor_type/:auth_provider/...`),
//! and [`actor_and_provider`] reads both from the raw path: `emailpass` is answered for any actor
//! type (with Medusa's defaults only `user` has an `authMethodsPerActor` list, and it holds
//! `emailpass`); another provider gets Medusa's refusal when it does not depend on the provider
//! ([`other_provider`]: the default auth module registers none but `emailpass`).
//!
//! The token is what `generateJwtTokenForAuthIdentity` signs with `jsonwebtoken`: HS256 with
//! `JWT_SECRET`, the claims in Medusa's order, `iat` now and `exp` one day later (the default
//! `jwtExpiresIn`). The password hash is `scrypt-kdf`'s 96-byte format (`"scrypt"`, version,
//! `logN`, `r`, `p`, a 32-byte salt, a SHA-256 checksum, an HMAC-SHA256 keyed with the second
//! half of the derived key), base64, with the provider's default parameters (`logN` 15, `r` 8,
//! `p` 1).
//!
//! What stays Medusa's: a request with a cookie (express-session; on login, only a session cookie
//! signed with Medusa's secret) or an `Authorization` header on login and registration, a query string, a body other than an object of `email` and `password`
//! (one that lacks a usable password or email gets the provider's 401 here), an identity with an MFA factor enabled (Medusa starts a challenge), soft
//! deleted identities, a stored hash this port does not read, and refreshing a token of another
//! provider, with MFA, without an actor, or issued for an identity whose password was changed
//! (`password_updated_at`). Password reset is in `auth_reset.rs`, sessions in `auth_session.rs`;
//! `RUSTDUSA_AUTH=off` forwards all of them ([`auth_on`]). This assumes Medusa's default `http`
//! settings for auth (no `requireActorAssociation`, `authVerificationsPerActor`,
//! `authMethodsPerActor` for customers or a `user` list without `emailpass`, `jwtOptions` or
//! provider `hashConfig`), and no `JWT_PUBLIC_KEY`.

use crate::{Shared, auth, medusa_http, store::or_forward};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::Response,
};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// `jwtExpiresIn` by default: `"1d"`.
const EXPIRES_IN: i64 = 24 * 60 * 60;
pub(crate) const PROVIDER: &str = "emailpass";

/// `GET|POST /auth/:actor_type/:auth_provider`: the login (POST) and the OAuth start (GET),
/// answered for `emailpass` with any actor type, and for the other providers their refusal
/// ([`other_provider`]).
pub async fn actor_provider(State(state): State<Shared>, req: Request<Body>) -> Response {
    let Some((actor, provider)) = actor_and_provider(req.uri().path(), None) else {
        return state.upstream.forward(req).await;
    };
    match req.method().as_str() {
        "POST" if provider == PROVIDER => login_as(state, req, actor).await,
        "GET" if provider == PROVIDER => {
            with_body(state, req, "login start", |state, parts, body| async move {
                Ok(login_start(&state, &parts, &body))
            })
            .await
        }
        "GET" | "POST" => {
            with_body(state, req, "login", move |state, parts, body| async move {
                Ok(other_provider(
                    &state, &parts, &body, &actor, &provider, true,
                ))
            })
            .await
        }
        _ => state.upstream.forward(req).await,
    }
}

/// `POST /auth/:actor_type/:auth_provider/register` for `emailpass` (any actor type), and the
/// refusals of the other providers ([`other_provider`]).
pub async fn register_route(State(state): State<Shared>, req: Request<Body>) -> Response {
    match actor_and_provider(req.uri().path(), Some("register")) {
        Some((actor, provider)) if provider == PROVIDER => register_as(state, req, actor).await,
        Some((actor, provider)) => {
            with_body(
                state,
                req,
                "register",
                move |state, parts, body| async move {
                    Ok(other_provider(
                        &state, &parts, &body, &actor, &provider, true,
                    ))
                },
            )
            .await
        }
        None => state.upstream.forward(req).await,
    }
}

/// A path segment Express hands the route as it is written: no escapes, no separators.
fn plain(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The actor type and provider of `/auth/<actor>/<provider>[/<action>]`, read from the raw path
/// when both segments are plain (an encoded one is forwarded).
pub(crate) fn actor_and_provider(path: &str, action: Option<&str>) -> Option<(String, String)> {
    let mut segments = path.strip_prefix("/auth/")?.split('/');
    let (actor, provider) = (segments.next()?, segments.next()?);
    if segments.next() != action || segments.next().is_some() || !plain(actor) || !plain(provider) {
        return None;
    }
    Some((actor.to_owned(), provider.to_owned()))
}

/// What Medusa answers for a provider other than `emailpass`, the only one its default auth
/// module registers: for `user`, `validateScopeProviderAssociation` refuses it first
/// (`400 not_allowed`, its default list is `["emailpass"]`); for any other actor, on the login and
/// registration routes (`unregistered`), the module cannot resolve the provider and the route
/// answers `401` with the container's message. Under the usual request rules
/// ([`servable_any_query`]) and a body Medusa's parsers take.
pub(crate) fn other_provider(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    actor: &str,
    provider: &str,
    unregistered: bool,
) -> Option<Response> {
    if !servable_any_query(state, parts)
        || !crate::auth_answers::body_passes_parsers(&parts.headers, body)
    {
        return None;
    }
    if actor == "user" {
        return Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "not_allowed",
                "message": format!(
                    "The actor type user is not allowed to use the auth provider {provider}"
                ),
            }),
        ));
    }
    if !unregistered {
        return None;
    }
    unauthorized(&format!(
        "\nUnable to retrieve the auth provider with id: {provider}\nPlease make sure that the \
         provider is registered in the container and it is configured correctly in your project \
         configuration file."
    ))
}

/// `GET /auth/:actor_type/emailpass`: the route calls the provider's `authenticate` with the
/// request's body, which a GET without one does not have, so the provider's first check fails:
/// `401 Password should be a string` (the query is not read). A GET with a body is left to
/// Medusa.
fn login_start(state: &Shared, parts: &Parts, body: &[u8]) -> Option<Response> {
    if !servable_any_query(state, parts)
        || parts.headers.contains_key(header::AUTHORIZATION)
        || !body.is_empty()
    {
        return None;
    }
    unauthorized("Password should be a string")
}

/// `GET|POST /auth/:actor_type/:auth_provider/callback` for `emailpass`: the provider has no
/// callback (`AbstractAuthModuleProvider.validateCallback` throws, the module turns it into a
/// failure), so `validateAuthCallbackWorkflow` ends in
/// `401 Callback authentication not implemented for provider emailpass` whatever the request
/// carries. Answered for an empty body or a JSON object; the other providers are forwarded.
pub async fn callback(State(state): State<Shared>, req: Request<Body>) -> Response {
    let method_ok = matches!(req.method().as_str(), "GET" | "POST");
    let Some((actor, provider)) = actor_and_provider(req.uri().path(), Some("callback")) else {
        return state.upstream.forward(req).await;
    };
    if !method_ok {
        return state.upstream.forward(req).await;
    }
    if provider != PROVIDER {
        return with_body(
            state,
            req,
            "auth callback",
            move |state, parts, body| async move {
                // `validateAuthCallbackWorkflow`: the module cannot resolve the provider and
                // returns its message as the failure, the route's 401 (as on login).
                Ok(other_provider(
                    &state, &parts, &body, &actor, &provider, true,
                ))
            },
        )
        .await;
    }
    with_body(
        state,
        req,
        "auth callback",
        |state, parts, body| async move {
            if !servable_any_query(&state, &parts) || !empty_or_object(&parts, &body) {
                return Ok(None);
            }
            Ok(unauthorized(
                "Callback authentication not implemented for provider emailpass",
            ))
        },
    )
    .await
}

/// A body Express's JSON parser accepts and the route does not read: none, or a JSON object.
pub(crate) fn empty_or_object(parts: &Parts, body: &[u8]) -> bool {
    body.is_empty()
        || (is_json(&parts.headers)
            && serde_json::from_slice::<Value>(body).is_ok_and(|v| v.is_object()))
}

/// `GET /auth/:actor_type/providers` (`listAuthProviders` filtered by the actor's
/// `authMethodsPerActor` list): with Medusa's default auth module the only provider is
/// `emailpass`, and it is in every actor's list (`user`'s is `["emailpass"]`, the others have
/// none), so the answer is the same for every actor type. The route reads no credential nor the
/// query; a cookie is left to Medusa.
///
/// Assumed: the auth module's providers are Medusa's default (`emailpass` alone, no Medusa Cloud
/// provider). A store with another provider must switch auth off (`RUSTDUSA_AUTH=off`).
pub async fn providers(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let answer = servable_any_query(&state, &parts).then(|| {
        medusa_http::json(
            StatusCode::OK,
            &json!({ "providers": [{
                "id": PROVIDER,
                "identifier": PROVIDER,
                "display_name": "Email/Password Authentication",
                "flow": "credentials",
            }] }),
        )
    });
    or_forward(
        &state,
        Request::from_parts(parts, body),
        "auth providers",
        Ok(answer),
    )
    .await
}

/// `POST /auth/:auth_provider/user` (`validateScopeProviderAssociation("user")`, then
/// `authenticate("user", "bearer", { allowUnregistered })`, then the route): answered when it
/// ends before a user is created or linked:
///
/// - a provider other than `emailpass`: `400 not_allowed` (`user`'s default list is
///   `["emailpass"]`; checked before the credential);
/// - no `Authorization` header, or a valid token of another actor type or without an actor or
///   an auth identity: `401 Unauthorized`;
/// - a user token with an actor: `400 The user is already registered ...`;
/// - an actorless user token without `user_metadata.email` (every `emailpass` token: its
///   provider identity has no user metadata): `400 Email is required ...`.
///
/// Left to Medusa: a token with an email (the link or create workflows), a token this port does
/// not verify or with MFA, a body that is not empty or a JSON object.
pub async fn create_user(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "auth create user",
        |state, parts, body| async move { Ok(create_user_answer(&state, &parts, &body)) },
    )
    .await
}

fn create_user_answer(state: &Shared, parts: &Parts, body: &[u8]) -> Option<Response> {
    if !servable(state, parts) || !empty_or_object(parts, body) {
        return None;
    }
    let provider = parts
        .uri
        .path()
        .strip_prefix("/auth/")?
        .strip_suffix("/user")?;
    if provider.contains(['/', '%']) {
        return None;
    }
    if provider != PROVIDER {
        return Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "not_allowed",
                "message": format!(
                    "The actor type user is not allowed to use the auth provider {provider}"
                ),
            }),
        ));
    }
    let bare_unauthorized = || {
        Some(medusa_http::json(
            StatusCode::UNAUTHORIZED,
            &json!({ "message": "Unauthorized" }),
        ))
    };
    if !parts.headers.contains_key(header::AUTHORIZATION) {
        return bare_unauthorized();
    }
    let claims = bearer_claims(&parts.headers, state.jwt_secret.as_deref())?;
    if claims.get("actor_type").and_then(Value::as_str) != Some("user") {
        return match claims.get("actor_type") {
            Some(Value::String(_)) => bare_unauthorized(),
            _ => None,
        };
    }
    if claims.get("mfa_enabled") != Some(&Value::Bool(false)) {
        return None;
    }
    let invalid = |message: &str| {
        Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": message }),
        ))
    };
    match claims.get("actor_id") {
        Some(Value::String(id)) if !id.is_empty() => {
            return invalid("The user is already registered and cannot create a new account.");
        }
        Some(Value::String(_)) | None | Some(Value::Null) => {}
        Some(_) => return None,
    }
    match claims.get("auth_identity_id") {
        Some(Value::String(id)) if !id.is_empty() => {}
        Some(Value::String(_)) | None | Some(Value::Null) => return bare_unauthorized(),
        Some(_) => return None,
    }
    let email = claims.get("user_metadata").map(|m| m.get("email"));
    match email {
        // No user metadata, or one without an email (or a falsy one).
        None | Some(None) | Some(Some(Value::Null)) => {
            invalid("Email is required to create a user account.")
        }
        Some(Some(Value::String(e))) if e.is_empty() => {
            invalid("Email is required to create a user account.")
        }
        Some(Some(Value::Bool(false))) => invalid("Email is required to create a user account."),
        Some(Some(_)) => None,
    }
}

async fn login_as(state: Shared, req: Request<Body>, actor: String) -> Response {
    with_body(state, req, "login", move |state, parts, body| async move {
        // A `connect.sid` not signed with Medusa's secret: express-session starts a session it
        // neither saves nor sends back, and the login route reads no session, so the answer is
        // the one without the cookie. A signed one (Medusa stores the session again) stays
        // Medusa's.
        let mut parts = parts;
        if crate::auth_session::unsigned_session_cookie(&parts.headers) {
            parts.headers.remove(header::COOKIE);
        }
        match credentials(&state, &parts, &body) {
            None => Ok(None),
            Some(Err(refusal)) => Ok(Some(refusal)),
            Some(Ok((email, password))) => authenticate(&state, &email, password, &actor).await,
        }
    })
    .await
}

/// The registration for `actor` (`user` is what an invited user does before accepting the
/// invite). The identity rules are the customer's; only the token's `actor_type` differs.
async fn register_as(state: Shared, req: Request<Body>, actor: String) -> Response {
    with_body(
        state,
        req,
        "register",
        move |state, parts, body| async move {
            match credentials(&state, &parts, &body) {
                None => Ok(None),
                Some(Err(refusal)) => Ok(Some(refusal)),
                Some(Ok((email, password))) => {
                    register_identity(&state, &email, password, &actor).await
                }
            }
        },
    )
    .await
}

pub async fn refresh(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "refresh token",
        |state, parts, body| async move { refresh_token(&state, &parts, &body).await },
    )
    .await
}

/// Reads the body, runs the route, and forwards the request as it came when the route declines.
pub(crate) async fn with_body<F, Fut>(
    state: Shared,
    req: Request<Body>,
    what: &str,
    route: F,
) -> Response
where
    F: FnOnce(Shared, Parts, Bytes) -> Fut,
    Fut: std::future::Future<Output = Result<Option<Response>, sqlx::Error>>,
{
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    let answer = route(state.clone(), parts.clone(), bytes.clone()).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    or_forward(&state, req, what, answer).await
}

/// Whether this request may be answered here at all: ported routes on, a secret to sign with, no
/// header only Medusa handles, no cookie (express-session would load and resave a session), no
/// query string.
pub(crate) fn servable(state: &Shared, parts: &Parts) -> bool {
    servable_with_cookie(state, parts) && !parts.headers.contains_key(header::COOKIE)
}

/// [`servable`] for the routes that do not read the query string (login, registration, the
/// provider list, the emailpass callback, password reset): Express parses it and nothing uses it.
pub(crate) fn servable_any_query(state: &Shared, parts: &Parts) -> bool {
    state.ported
        && auth_on()
        && state.jwt_secret.is_some()
        && !public_key_configured()
        && !medusa_http::needs_medusa(&parts.headers)
        && !parts.headers.contains_key(header::COOKIE)
}

/// [`servable`] for the one route that reads the session cookie itself (`DELETE /auth/session`).
pub(crate) fn servable_with_cookie(state: &Shared, parts: &Parts) -> bool {
    state.ported
        && auth_on()
        && state.jwt_secret.is_some()
        && !public_key_configured()
        && !medusa_http::needs_medusa(&parts.headers)
        && parts.uri.query().is_none()
}

/// The auth switch: with `RUSTDUSA_AUTH=off`, every `/auth` route is forwarded to Medusa (login,
/// registration, refresh, password reset and update, sessions), for a store whose auth settings
/// differ from Medusa's defaults this port assumes. The rest of the ported routes stay on; the
/// customer routes still verify bearer tokens themselves.
pub(crate) fn auth_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTDUSA_AUTH").as_deref() != Ok("off"))
}

/// With `JWT_PUBLIC_KEY` set, Medusa signs and verifies with the algorithm of its `jwtOptions`.
fn public_key_configured() -> bool {
    std::env::var("JWT_PUBLIC_KEY").is_ok_and(|v| !v.is_empty())
}

pub(crate) fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().replace(' ', ""))
        .is_some_and(|v| v == "application/json" || v == "application/json;charset=utf-8")
}

/// The email and password of a login or registration request, as the provider reads them from
/// `req.body` (`{}` without a body, or the JSON object; other keys are ignored): `Ok` for
/// non-empty strings, otherwise the provider's own 401, the password checked first (`Password
/// should be a string`), then the email (`Email should be a string`). `None` for what is left to
/// Medusa: a cookie or an `Authorization` header, a body that is not a JSON object.
fn credentials(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Option<Result<(String, String), Response>> {
    if !servable_any_query(state, parts) || parts.headers.contains_key(header::AUTHORIZATION) {
        return None;
    }
    let body = if body.is_empty() {
        Map::new()
    } else if is_json(&parts.headers) {
        match serde_json::from_slice(body).ok()? {
            Value::Object(m) => m,
            _ => return None,
        }
    } else {
        return None;
    };
    let usable = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let Some(password) = usable("password") else {
        return unauthorized("Password should be a string").map(Err);
    };
    let Some(email) = usable("email") else {
        return unauthorized("Email should be a string").map(Err);
    };
    Some(Ok((email, password)))
}

/// The auth identity an `emailpass` provider identity with this email belongs to.
struct Identity {
    id: String,
    app_metadata: Value,
    user_metadata: Value,
    provider_metadata: Value,
}

/// Medusa's `authIdentityService.retrieve({ entity_id })` for `emailpass`. `Ok(Err(()))` when the
/// rows hold a case left to Medusa: a soft-deleted identity (Medusa does not see it, then fails on
/// the unique index), or an auth identity with several `emailpass` provider identities.
async fn find_identity(
    db: &sqlx::PgPool,
    email: &str,
) -> Result<Result<Option<Identity>, ()>, sqlx::Error> {
    /// id, app_metadata, user_metadata, provider_metadata, soft deleted, emailpass identities.
    type Row = (
        String,
        Option<Value>,
        Option<Value>,
        Option<Value>,
        bool,
        i64,
    );
    let row: Option<Row> = sqlx::query_as(
        "select a.id, a.app_metadata, p.user_metadata, p.provider_metadata, \
               (a.deleted_at is not null or p.deleted_at is not null), \
               (select count(*) from provider_identity o \
                 where o.auth_identity_id = a.id and o.provider = $2) \
             from provider_identity p join auth_identity a on a.id = p.auth_identity_id \
             where p.entity_id = $1 and p.provider = $2",
    )
    .bind(email)
    .bind(PROVIDER)
    .fetch_optional(db)
    .await?;
    Ok(match row {
        None => Ok(None),
        Some((_, _, _, _, true, _)) => Err(()),
        Some((_, _, _, _, _, n)) if n != 1 => Err(()),
        Some((id, app, user, provider, _, _)) => Ok(Some(Identity {
            id,
            app_metadata: app.unwrap_or(Value::Null),
            user_metadata: user.unwrap_or(Value::Null),
            provider_metadata: provider.unwrap_or(Value::Null),
        })),
    })
}

/// Whether the identity has an MFA factor enabled: Medusa then starts a challenge.
async fn has_mfa(db: &sqlx::PgPool, identity: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>(
        "select exists (select 1 from auth_mfa_factor where auth_identity_id = $1 \
           and status = 'enabled' and deleted_at is null)",
    )
    .bind(identity)
    .fetch_one(db)
    .await
}

/// `isPasswordMatch_`: `false` when no hash string is stored, `None` when the stored value is not
/// a hash this port reads.
async fn password_matches(identity: &Identity, password: String) -> Option<bool> {
    let Some(stored) = identity
        .provider_metadata
        .get("password")
        .and_then(Value::as_str)
    else {
        return Some(false);
    };
    let stored = stored.to_owned();
    tokio::task::spawn_blocking(move || verify_password(&stored, &password))
        .await
        .ok()?
}

pub(crate) fn unauthorized(message: &str) -> Option<Response> {
    Some(medusa_http::json(
        StatusCode::UNAUTHORIZED,
        &json!({ "type": "unauthorized", "message": message }),
    ))
}

fn token_answer(state: &Shared, claims: Option<Map<String, Value>>) -> Option<Response> {
    let token = sign(&claims?, state.jwt_secret.as_deref()?.as_bytes())?;
    Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "token": token }),
    ))
}

/// The login route with the `emailpass` provider: `authenticate`, then
/// `generateJwtTokenWithChecks` (no verification or MFA configured), for `actor`.
async fn authenticate(
    state: &Shared,
    email: &str,
    password: String,
    actor: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let identity = match find_identity(&state.db, email).await? {
        Err(()) => return Ok(None),
        Ok(None) => return Ok(unauthorized("Invalid email or password")),
        Ok(Some(identity)) => identity,
    };
    match password_matches(&identity, password).await {
        None => return Ok(None),
        Some(false) => return Ok(unauthorized("Invalid email or password")),
        Some(true) => {}
    }
    if has_mfa(&state.db, &identity.id).await? {
        // `applyMfaRequirement_`: a challenge and the actorless token (`auth_mfa_key`).
        return crate::auth_mfa_key::login_challenge(
            state,
            &identity.id,
            actor,
            &identity.app_metadata,
            &identity.user_metadata,
        )
        .await;
    }
    let claims = claims(
        &identity.id,
        actor,
        &identity.app_metadata,
        &identity.user_metadata,
        auth::now(),
    );
    Ok(token_answer(state, claims))
}

/// The registration route with the `emailpass` provider: a new identity, or the same identity
/// again when it has no actor yet and the password matches; then the actorless token for
/// `actor`.
async fn register_identity(
    state: &Shared,
    email: &str,
    password: String,
    actor: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let identity = match find_identity(&state.db, email).await? {
        Err(()) => return Ok(None),
        Ok(Some(identity)) => {
            if is_present(&identity.app_metadata) {
                return Ok(unauthorized("Identity with email already exists"));
            }
            match password_matches(&identity, password).await {
                None => return Ok(None),
                Some(false) => return Ok(unauthorized("Identity with email already exists")),
                Some(true) => {}
            }
            if has_mfa(&state.db, &identity.id).await? {
                return Ok(None);
            }
            identity
        }
        Ok(None) => {
            let Ok(hash) = tokio::task::spawn_blocking(move || hash_password(&password)).await
            else {
                return Ok(None);
            };
            let Some(hash) = hash else { return Ok(None) };
            create_identity(&state.db, email, hash).await?
        }
    };
    let claims = claims(
        &identity.id,
        actor,
        &identity.app_metadata,
        &identity.user_metadata,
        auth::now(),
    );
    Ok(token_answer(state, claims))
}

/// `authIdentityService.create`: the auth identity (no `app_metadata`) and its provider identity
/// (a bare ULID id, the hash in `provider_metadata`), written at the same millisecond. Medusa
/// publishes no event for it.
async fn create_identity(
    db: &sqlx::PgPool,
    email: &str,
    hash: String,
) -> Result<Identity, sqlx::Error> {
    let id = crate::store::new_id("authid");
    let now = chrono::Utc::now();
    let now =
        now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000));
    let provider_metadata = json!({ "password": hash });
    let mut tx = db.begin().await?;
    sqlx::query("insert into auth_identity (id, created_at, updated_at) values ($1, $2, $2)")
        .bind(&id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "insert into provider_identity \
           (id, entity_id, provider, auth_identity_id, provider_metadata, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(ulid::Ulid::new().to_string())
    .bind(email)
    .bind(PROVIDER)
    .bind(&id)
    .bind(&provider_metadata)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Identity {
        id,
        app_metadata: Value::Null,
        user_metadata: Value::Null,
        provider_metadata,
    })
}

/// `POST /auth/token/refresh` for a token with an actor: the route re-reads the auth identity and
/// signs a new token with the actor id of its `app_metadata`.
async fn refresh_token(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    // The body is not read, but Express's JSON parser still refuses one that is not an object.
    let body_ok = body.is_empty()
        || (is_json(&parts.headers)
            && serde_json::from_slice::<Value>(body).is_ok_and(|v| v.is_object()));
    if !servable(state, parts) || !body_ok {
        return Ok(None);
    }
    let Some(context) = bearer_claims(&parts.headers, state.jwt_secret.as_deref()) else {
        return Ok(None);
    };
    let (Some(actor_id), Some(actor_type), Some(identity), Some(provider)) = (
        context.get("actor_id").and_then(Value::as_str),
        context.get("actor_type").and_then(Value::as_str),
        context.get("auth_identity_id").and_then(Value::as_str),
        context.get("auth_provider").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    let completed = context
        .get("mfa_challenge_completed_at")
        .unwrap_or(&Value::Null);
    if actor_id.is_empty()
        || provider != PROVIDER
        || context.get("mfa_enabled") != Some(&Value::Bool(false))
        || !completed.is_null()
        || !context.get("iat").is_some_and(Value::is_number)
    {
        return Ok(None);
    }

    let row: Option<(Option<Value>,)> = sqlx::query_as(
        "select app_metadata from auth_identity where id = $1 and deleted_at is null",
    )
    .bind(identity)
    .fetch_optional(&state.db)
    .await?;
    let Some((app_metadata,)) = row else {
        return Ok(None);
    };
    let providers: Vec<(Option<Value>, Option<Value>, bool)> = sqlx::query_as(
        "select user_metadata, provider_metadata, deleted_at is not null \
         from provider_identity where auth_identity_id = $1 and provider = $2",
    )
    .bind(identity)
    .bind(PROVIDER)
    .fetch_all(&state.db)
    .await?;
    let user_metadata = match providers.as_slice() {
        [] => Value::Null,
        [(user, provider_metadata, false)] => {
            // `validateTokenIssuedAfterCredentialsUpdate`: left to Medusa once a password changed.
            let updated = provider_metadata
                .as_ref()
                .and_then(|m| m.get("password_updated_at"))
                .is_some_and(|v| !v.is_null());
            if updated {
                return Ok(None);
            }
            user.clone().unwrap_or(Value::Null)
        }
        _ => return Ok(None),
    };
    let claims = claims(
        identity,
        actor_type,
        &app_metadata.unwrap_or(Value::Null),
        &user_metadata,
        auth::now(),
    );
    Ok(token_answer(state, claims))
}

/// The claims of a plain, valid bearer token (any actor), as the `authenticate` middleware reads
/// them for the refresh route.
pub(crate) fn bearer_claims(
    headers: &HeaderMap,
    secret: Option<&str>,
) -> Option<Map<String, Value>> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut parts = value.split_ascii_whitespace();
    let (scheme, token) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    match auth::verify(token, secret?.as_bytes(), auth::now())? {
        Value::Object(claims) => Some(claims),
        _ => None,
    }
}

/// `isPresent`: not null, and an object with keys (a string or array that is not empty).
fn is_present(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// The payload `generateJwtTokenForAuthIdentity` signs, in its key order, then `iat` and `exp`
/// as `jsonwebtoken` appends them. The actor id is the identity's `app_metadata.<actor>_id`
/// (none yet on a registration token). `None` for metadata whose JavaScript key order or numbers
/// this port would not reproduce.
pub(crate) fn claims(
    auth_identity_id: &str,
    actor_type: &str,
    app_metadata: &Value,
    user_metadata: &Value,
    iat: i64,
) -> Option<Map<String, Value>> {
    let app = match app_metadata {
        Value::Null => Map::new(),
        Value::Object(m) => m.clone(),
        _ => return None,
    };
    let key = format!("{actor_type}_id");
    // `{ ...app_metadata, [key]: entityId }`: an undefined id adds nothing, a present one keeps
    // its place.
    let actor_id = match app.get(&key) {
        None => String::new(),
        Some(Value::String(id)) => id.clone(),
        Some(_) => return None,
    };
    let user = match user_metadata {
        Value::Null => Map::new(),
        Value::Object(m) => m.clone(),
        _ => return None,
    };
    let mut out = Map::new();
    out.insert("actor_id".into(), actor_id.into());
    out.insert("actor_type".into(), actor_type.into());
    out.insert("auth_identity_id".into(), auth_identity_id.into());
    out.insert("auth_provider".into(), PROVIDER.into());
    out.insert("mfa_enabled".into(), false.into());
    out.insert("mfa_challenge_completed_at".into(), Value::Null);
    out.insert("app_metadata".into(), Value::Object(app));
    out.insert("user_metadata".into(), Value::Object(user));
    out.insert("iat".into(), iat.into());
    out.insert("exp".into(), (iat + EXPIRES_IN).into());
    let mut v = Value::Object(out);
    if !js_key_order(&v) || !crate::store::js_numbers(&mut v) {
        return None;
    }
    match v {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// False when an object holds a key JavaScript would move (array indices come first in an
/// object's key order) or treat specially (`__proto__`).
pub(crate) fn js_key_order(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.iter().all(|(k, v)| {
            let index = (k == "0" || !k.starts_with('0'))
                && !k.is_empty()
                && k.bytes().all(|b| b.is_ascii_digit())
                && k.parse::<u64>().is_ok_and(|n| n < u64::from(u32::MAX));
            !index && k != "__proto__" && js_key_order(v)
        }),
        Value::Array(a) => a.iter().all(js_key_order),
        _ => true,
    }
}

/// `jsonwebtoken.sign` with HS256: `{"alg":"HS256","typ":"JWT"}`, the payload as
/// `JSON.stringify` writes it, base64url without padding.
pub(crate) fn sign(claims: &Map<String, Value>, secret: &[u8]) -> Option<String> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let head = b64.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let body = b64.encode(serde_json::to_vec(claims).ok()?);
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).ok()?;
    mac.update(head.as_bytes());
    mac.update(b".");
    mac.update(body.as_bytes());
    let sig = b64.encode(mac.finalize().into_bytes());
    Some(format!("{head}.{body}.{sig}"))
}

/// The 64-byte key `scrypt-kdf` derives, or `None` for parameters this port does not run
/// (outside what OpenSSL accepts, or more than 256 MiB of memory).
fn scrypt_key(password: &str, salt: &[u8], log_n: u8, r: u32, p: u32) -> Option<[u8; 64]> {
    if !(1..=20).contains(&log_n) || !(1..=32).contains(&r) || !(1..=16).contains(&p) {
        return None;
    }
    if 128u64 * u64::from(r) * (1u64 << log_n) * u64::from(p) > 256 << 20 {
        return None;
    }
    let params = scrypt::Params::new(log_n, r, p, 64).ok()?;
    let mut out = [0u8; 64];
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut out).ok()?;
    Some(out)
}

/// `Scrypt.verify(Buffer.from(hash, "base64"), password)`. `None` when the stored value is not a
/// canonical base64 96-byte key with parameters this port runs (Medusa may answer an error).
pub(crate) fn verify_password(stored: &str, password: &str) -> Option<bool> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(stored)
        .ok()?;
    if key.len() != 96 {
        return None;
    }
    if Sha256::digest(&key[..48])[..16] != key[48..64] {
        return Some(false);
    }
    let r = u32::from_be_bytes(key[8..12].try_into().ok()?);
    let p = u32::from_be_bytes(key[12..16].try_into().ok()?);
    let derived = scrypt_key(password, &key[16..48], key[7], r, p)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&derived[32..]).ok()?;
    mac.update(&key[..64]);
    Some(mac.verify_slice(&key[64..96]).is_ok())
}

/// `Scrypt.kdf(password, { logN: 15, r: 8, p: 1 })` as base64, the emailpass provider's default.
pub(crate) fn hash_password(password: &str) -> Option<String> {
    let mut salt = [0u8; 32];
    getrandom::getrandom(&mut salt).ok()?;
    hash_with(password, &salt, 15, 8, 1)
}

fn hash_with(password: &str, salt: &[u8; 32], log_n: u8, r: u32, p: u32) -> Option<String> {
    let mut key = [0u8; 96];
    key[..6].copy_from_slice(b"scrypt");
    key[7] = log_n;
    key[8..12].copy_from_slice(&r.to_be_bytes());
    key[12..16].copy_from_slice(&p.to_be_bytes());
    key[16..48].copy_from_slice(salt);
    let checksum = Sha256::digest(&key[..48]);
    key[48..64].copy_from_slice(&checksum[..16]);
    let derived = scrypt_key(password, salt, log_n, r, p)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&derived[32..]).ok()?;
    mac.update(&key[..64]);
    key[64..].copy_from_slice(&mac.finalize().into_bytes());
    Some(base64::engine::general_purpose::STANDARD.encode(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_round_trip_and_wrong_password() {
        let hash = hash_with("correct horse", &[7u8; 32], 4, 8, 1).unwrap();
        assert_eq!(verify_password(&hash, "correct horse"), Some(true));
        assert_eq!(verify_password(&hash, "wrong"), Some(false));
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(&hash)
            .unwrap();
        bytes[20] ^= 1;
        let tampered = base64::engine::general_purpose::STANDARD.encode(&bytes);
        assert_eq!(verify_password(&tampered, "correct horse"), Some(false));
        assert_eq!(verify_password("bm90IGEga2V5", "x"), None);
    }

    // In reference/: node --input-type=module -e 'import S from "scrypt-kdf";
    //   console.log(Buffer.from(await S.kdf("pw test", {logN: 4, r: 8, p: 1})).toString("base64"))'
    const NODE_HASH: &str = "c2NyeXB0AAQAAAAIAAAAAdMQzhTn7ZV2MvN7Dl+1vwqO/zrYkNji/EAbmvizutd7/C43GEP8nkmsdnx6z964itTqv+kGVAm3SgfwtL1mwoPNL1x6gljlAD3YU4QO/uJ7";

    #[test]
    fn reads_and_writes_scrypt_kdf_hashes() {
        assert_eq!(verify_password(NODE_HASH, "pw test"), Some(true));
        assert_eq!(verify_password(NODE_HASH, "pw tesT"), Some(false));
        // The same salt and parameters give the same bytes here.
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(NODE_HASH)
            .unwrap();
        let salt: [u8; 32] = bytes[16..48].try_into().unwrap();
        assert_eq!(hash_with("pw test", &salt, 4, 8, 1).unwrap(), NODE_HASH);
    }

    #[test]
    fn claims_in_medusa_order() {
        let app = json!({ "customer_id": "cus_1" });
        let c = claims("authid_1", "customer", &app, &Value::Null, 1000).unwrap();
        assert_eq!(
            serde_json::to_string(&c).unwrap(),
            r#"{"actor_id":"cus_1","actor_type":"customer","auth_identity_id":"authid_1","auth_provider":"emailpass","mfa_enabled":false,"mfa_challenge_completed_at":null,"app_metadata":{"customer_id":"cus_1"},"user_metadata":{},"iat":1000,"exp":87400}"#
        );
        let c = claims("authid_1", "customer", &Value::Null, &Value::Null, 1).unwrap();
        assert_eq!(c["actor_id"], "");
        assert_eq!(c["app_metadata"], json!({}));
        let user = json!({ "user_id": "u" });
        let c = claims("a", "customer", &user, &json!({ "n": 1.0 }), 1).unwrap();
        assert_eq!(c["actor_id"], "");
        assert_eq!(
            serde_json::to_string(&c["user_metadata"]).unwrap(),
            r#"{"n":1}"#
        );
        assert!(claims("a", "customer", &json!({ "1": 1, "a": 2 }), &Value::Null, 1).is_none());
        assert!(
            claims(
                "a",
                "customer",
                &json!({ "customer_id": 5 }),
                &Value::Null,
                1
            )
            .is_none()
        );
    }

    #[test]
    fn signed_token_is_verified() {
        let c = claims("authid_1", "customer", &json!({}), &Value::Null, 1000).unwrap();
        let token = sign(&c, b"s").unwrap();
        assert!(token.starts_with("eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9."));
        assert_eq!(
            auth::verify(&token, b"s", 1001).unwrap()["auth_identity_id"],
            "authid_1"
        );
    }
}
