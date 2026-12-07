//! Customer and admin user password reset (the same routes under `/auth/customer/emailpass` and
//! `/auth/user/emailpass`; the actor only goes into the token and the event), as Medusa 2.23
//! answers it (`@medusajs/medusa/dist/api/auth`,
//! `generateResetPasswordTokenWorkflow` of `@medusajs/core-flows`, the auth module's password reset
//! tokens and the `emailpass` provider's `update`):
//!
//! - `POST /auth/customer/emailpass/reset-password`: always `201 Created`, whether the email has an
//!   identity or not (the workflow runs with `throwOnError: false`, so nothing tells them apart).
//!   For a known email, the provider identity's earlier reset tokens are deleted, a new one is
//!   stored as the SHA-256 of a random `jti` (a v4 UUID) expiring in 15 minutes, and
//!   `auth.password_reset` is published with `{ entity_id, actor_type, token, metadata }`: the
//!   token is an HS256 JWT `{ entity_id, provider, actor_type, purpose: "reset", iat, exp, jti }`
//!   valid for 900 seconds. It only travels in the event (a subscriber mails it).
//! - `POST /auth/customer/emailpass/update`: with that token as a bearer, consumes the stored
//!   token (single use) and writes the new password's scrypt hash with `password_updated_at`,
//!   answering `{ success: true }`; a token that is not a live reset token answers
//!   `401 Invalid token`.
//!
//! What stays Medusa's: a body other than the shapes below, a query string, a cookie, CORS, a token
//! this port does not verify (expired, another algorithm), soft-deleted identities, a stored
//! `provider_metadata` that is not an object, and an update body without a password (Medusa then
//! consumes the token and answers 401). Assumed, as for login: Medusa's default `http` settings
//! (no `jwtOptions`, no `JWT_PUBLIC_KEY`), no provider `hashConfig`, and no RBAC module (only
//! installed on a licensed Medusa Cloud; it adds role checks to the workflow).

use crate::{
    Shared,
    auth_routes::{self, PROVIDER, is_json, servable, unauthorized, with_body},
    events::Event,
    medusa_http,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// `RESET_PASSWORD_TOKEN_TTL_SECONDS` of the workflow.
const RESET_TTL: i64 = 15 * 60;

/// `POST /auth/:actor_type/:auth_provider/reset-password` for `emailpass` with any actor type
/// ([`auth_routes::actor_and_provider`]); the actor only goes into the token and the event. Another
/// provider is refused for `user` ([`auth_routes::other_provider`]) and forwarded otherwise.
pub async fn reset_route(State(state): State<Shared>, req: Request<Body>) -> Response {
    match auth_routes::actor_and_provider(req.uri().path(), Some("reset-password")) {
        Some((actor, provider)) if provider == PROVIDER => reset_as(state, req, actor).await,
        Some((actor, provider)) => {
            with_body(
                state,
                req,
                "password reset",
                move |state, parts, body| async move {
                    if let Some(answer) =
                        auth_routes::other_provider(&state, &parts, &body, &actor, &provider, false)
                    {
                        return Ok(Some(answer));
                    }
                    reset_other_provider(&state, &parts, &body, &provider).await
                },
            )
            .await
        }
        None => state.upstream.forward(req).await,
    }
}

/// The reset of an actor type that may use any provider, with a provider other than `emailpass`
/// (the only one registered by default): the body's schema, then the workflow, whose
/// `createPasswordResetTokenStep` finds no provider identity of that provider and throws; with
/// `throwOnError: false` the answer is `201` all the same. A provider identity of that provider
/// with the identifier (a store with other providers) is left to Medusa.
async fn reset_other_provider(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    provider: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !auth_routes::servable_any_query(state, parts)
        || parts.headers.contains_key(header::AUTHORIZATION)
    {
        return Ok(None);
    }
    let identifier = match reset_body(parts, body) {
        ResetBody::Valid(identifier, _) => identifier,
        ResetBody::Invalid(answer) => return Ok(Some(answer)),
        ResetBody::Unknown => return Ok(None),
    };
    let known: bool = sqlx::query_scalar(
        "select exists (select 1 from provider_identity where provider = $1 and entity_id = $2 \
           and deleted_at is null)",
    )
    .bind(provider)
    .bind(&identifier)
    .fetch_one(&state.db)
    .await?;
    Ok(if known { None } else { created() })
}

/// `POST /auth/:actor_type/:auth_provider/update` for `emailpass` with any actor type: the reset
/// token must be of the route's actor type.
pub async fn update_route(State(state): State<Shared>, req: Request<Body>) -> Response {
    match auth_routes::actor_and_provider(req.uri().path(), Some("update")) {
        Some((actor, provider)) if provider == PROVIDER => update_as(state, req, actor).await,
        Some((actor, provider)) => other_provider(state, req, actor, provider).await,
        None => state.upstream.forward(req).await,
    }
}

/// `validateScopeProviderAssociation`, the first middleware of both routes, for a provider other
/// than `emailpass`.
async fn other_provider(
    state: Shared,
    req: Request<Body>,
    actor: String,
    provider: String,
) -> Response {
    with_body(
        state,
        req,
        "password reset",
        move |state, parts, body| async move {
            Ok(auth_routes::other_provider(
                &state, &parts, &body, &actor, &provider, false,
            ))
        },
    )
    .await
}

async fn reset_as(state: Shared, req: Request<Body>, actor: String) -> Response {
    with_body(
        state,
        req,
        "reset password",
        move |state, parts, body| async move { reset(&state, &parts, &body, &actor).await },
    )
    .await
}

async fn update_as(state: Shared, req: Request<Body>, actor: String) -> Response {
    with_body(
        state,
        req,
        "update password",
        move |state, parts, body| async move {
            update_password(&state, &parts, &body, &actor).await
        },
    )
    .await
}

/// How a template literal prints a value, for the ones this port writes: an array is its
/// elements joined by `,` (`null` inside one is empty), an object `[object Object]`, numbers
/// only when whole and safe.
fn template_literal(v: &Value, in_array: bool) -> Option<String> {
    match v {
        Value::Null => Some(if in_array {
            String::new()
        } else {
            "null".to_owned()
        }),
        Value::Bool(b) => Some(b.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => n
            .as_i64()
            .filter(|i| i.unsigned_abs() <= 1 << 53)
            .map(|i| i.to_string()),
        Value::Object(_) => Some("[object Object]".to_owned()),
        Value::Array(items) => items
            .iter()
            .map(|item| template_literal(item, true))
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join(",")),
    }
}

/// What `validateAndTransformBody(ResetPasswordRequest)` makes of a reset body.
enum ResetBody {
    /// The identifier and the metadata (`{}` by default).
    Valid(String, Value),
    /// Its `400 invalid_data`.
    Invalid(Response),
    Unknown,
}

/// `ResetPasswordRequest`: `{ identifier: z.string(), metadata: z.record(...).optional()
/// .default({}) }`, made strict. Issues in the schema's order, then the unknown keys, at most
/// three, as `zodValidator` writes them. No body is `{}`. Answered: the issues of the values whose
/// printing this port writes (strings, booleans, null, whole numbers); metadata whose key order
/// and numbers JavaScript keeps.
fn reset_body(parts: &Parts, body: &[u8]) -> ResetBody {
    let fields = if body.is_empty() {
        Map::new()
    } else if is_json(&parts.headers) {
        match serde_json::from_slice(body) {
            Ok(Value::Object(m)) => m,
            _ => return ResetBody::Unknown,
        }
    } else {
        return ResetBody::Unknown;
    };
    let printed = |v: &Value| template_literal(v, false);
    let mut issues = Vec::new();
    let identifier = match fields.get("identifier") {
        None => {
            issues.push("Field 'identifier' is required".to_owned());
            None
        }
        Some(Value::String(s)) => Some(s.clone()),
        Some(v) => {
            let Some(got) = printed(v) else {
                return ResetBody::Unknown;
            };
            issues.push(format!(
                "Expected type: 'string' for field 'identifier', got: '{got}'"
            ));
            None
        }
    };
    let mut metadata = match fields.get("metadata") {
        None => Some(Value::Object(Map::new())),
        Some(Value::Object(m)) => Some(Value::Object(m.clone())),
        Some(v) => {
            let Some(got) = printed(v) else {
                return ResetBody::Unknown;
            };
            issues.push(format!(
                "Expected type: 'record' for field 'metadata', got: '{got}'"
            ));
            None
        }
    };
    let unknown: Vec<&str> = fields
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "identifier" && *k != "metadata")
        .collect();
    if !unknown.is_empty() {
        issues.push(format!("Unrecognized fields: '{}'", unknown.join(", ")));
    }
    if !issues.is_empty() {
        if !auth_routes::js_key_order(&Value::Object(fields.clone())) {
            return ResetBody::Unknown;
        }
        issues.truncate(3);
        return ResetBody::Invalid(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "invalid_data",
                "message": format!("Invalid request: {}", issues.join("; ")),
            }),
        ));
    }
    let (Some(identifier), Some(metadata_value)) = (identifier, metadata.as_mut()) else {
        return ResetBody::Unknown;
    };
    if !auth_routes::js_key_order(metadata_value) || !crate::store::js_numbers(metadata_value) {
        return ResetBody::Unknown;
    }
    ResetBody::Valid(identifier, metadata.unwrap_or_default())
}

async fn reset(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    actor: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !auth_routes::servable_any_query(state, parts)
        || parts.headers.contains_key(header::AUTHORIZATION)
    {
        return Ok(None);
    }
    let (identifier, metadata) = match reset_body(parts, body) {
        ResetBody::Valid(identifier, metadata) => (identifier, metadata),
        ResetBody::Invalid(answer) => return Ok(Some(answer)),
        ResetBody::Unknown => return Ok(None),
    };
    Ok(match issue(state, &identifier, actor, metadata).await? {
        // No identity (or only a soft-deleted one, which Medusa does not see): the step throws, the
        // workflow swallows it, and the answer is the same.
        Issued::NoIdentity => created(),
        Issued::Declined => None,
        Issued::Token(_) => created(),
    })
}

/// What [`issue`] did.
pub(crate) enum Issued {
    /// No live `emailpass` provider identity has this email: `createPasswordResetTokenStep` throws.
    NoIdentity,
    /// A case left to Medusa (a soft-deleted auth identity, no bus or secret): nothing written.
    Declined,
    /// The token row is stored and `auth.password_reset` published; the signed token.
    Token(String),
}

/// `generateResetPasswordTokenWorkflow` without RBAC: the reset token row for the provider
/// identity of `identifier`, the signed token and the `auth.password_reset` event with
/// `{ entity_id, actor_type, token, metadata }`. Shared by the auth route (which answers 201
/// whatever happens) and `POST /admin/users/:id/reset-password` (which answers the token).
pub(crate) async fn issue(
    state: &Shared,
    identifier: &str,
    actor: &str,
    metadata: Value,
) -> Result<Issued, sqlx::Error> {
    let (Some(events), Some(secret)) = (&state.events, state.jwt_secret.as_deref()) else {
        return Ok(Issued::Declined);
    };

    // `createPasswordResetToken_`: the live provider identity with this email.
    let row: Option<(String, String, bool, bool)> = sqlx::query_as(
        "select p.id, p.auth_identity_id, p.deleted_at is not null, a.deleted_at is not null \
         from provider_identity p join auth_identity a on a.id = p.auth_identity_id \
         where p.entity_id = $1 and p.provider = $2",
    )
    .bind(identifier)
    .bind(PROVIDER)
    .fetch_optional(&state.db)
    .await?;
    let (provider_identity, auth_identity) = match row {
        None | Some((_, _, true, _)) => return Ok(Issued::NoIdentity),
        Some((_, _, false, true)) => return Ok(Issued::Declined),
        Some((id, auth, false, false)) => (id, auth),
    };

    let Some(jti) = uuid_v4() else {
        return Ok(Issued::Declined);
    };
    let iat = crate::auth::now();
    let mut claims = Map::new();
    claims.insert("entity_id".into(), identifier.into());
    claims.insert("provider".into(), PROVIDER.into());
    claims.insert("actor_type".into(), actor.into());
    claims.insert("purpose".into(), "reset".into());
    claims.insert("iat".into(), iat.into());
    claims.insert("exp".into(), (iat + RESET_TTL).into());
    claims.insert("jti".into(), jti.clone().into());
    let Some(token) = auth_routes::sign(&claims, secret.as_bytes()) else {
        return Ok(Issued::Declined);
    };
    let now = ms_now();
    let expires_at = now + chrono::Duration::seconds(RESET_TTL);
    let mut tx = state.db.begin().await?;
    // `invalidatePasswordResetTokens_`: a new token replaces the earlier ones (a hard delete).
    sqlx::query(
        "delete from auth_password_reset_token \
         where provider_identity_id = $1 and deleted_at is null",
    )
    .bind(&provider_identity)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into auth_password_reset_token \
           (id, auth_identity_id, provider_identity_id, entity_id, token_hash, expires_at, \
            created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(crate::store::new_id("authprt"))
    .bind(&auth_identity)
    .bind(&provider_identity)
    .bind(identifier)
    .bind(token_hash(&jti))
    .bind(expires_at)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let event = Event {
        name: "auth.password_reset",
        data: json!({
            "entity_id": identifier,
            "actor_type": actor,
            "token": token,
            "metadata": metadata,
        }),
        metadata: [(
            "eventGroupId".to_owned(),
            ulid::Ulid::new().to_string().into(),
        )]
        .into_iter()
        .collect(),
        internal: false,
    };
    if let Err(err) = events.emit(vec![event]).await {
        eprintln!("rustdusa: reset password, but auth.password_reset was not published: {err}");
    }
    Ok(Issued::Token(token))
}

/// `res.sendStatus(201)`.
fn created() -> Option<Response> {
    Some(medusa_http::text(StatusCode::CREATED, "Created"))
}

/// The update body this port serves: exactly `{ password }`, a non-empty string. (`emailpass`
/// reads only `password`; without one Medusa consumes the token and answers 401.)
fn update_body(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = value.as_object()?;
    let password = body.get("password")?.as_str()?;
    (body.len() == 1 && !password.is_empty()).then(|| password.to_owned())
}

/// A claim as `validateToken` tests it: `Some(None)` when JavaScript reads it as falsy, `None` for
/// a value this port does not judge (a number, an object).
fn truthy_str(claims: &Map<String, Value>, key: &str) -> Option<Option<String>> {
    match claims.get(key) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Some(None),
        Some(Value::String(s)) if s.is_empty() => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => None,
    }
}

fn invalid_token() -> Option<Response> {
    unauthorized("Invalid token")
}

/// `validateToken` then the update route with the `emailpass` provider.
async fn update_password(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    actor: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !servable(state, parts) || !crate::auth_answers::body_passes_parsers(&parts.headers, body) {
        return Ok(None);
    }
    // `getAuthContextFromJwtToken` for the route's actor type: no token, one that does not verify
    // (expired, malformed, signed otherwise) or of another actor is `Invalid token`; one this
    // port cannot judge is Medusa's.
    let claims = match crate::auth_answers::bearer_context(
        &parts.headers,
        state.jwt_secret.as_deref(),
        actor,
    ) {
        None => return Ok(None),
        Some(None) => return Ok(invalid_token()),
        Some(Some(Value::Object(claims))) => claims,
        // A payload that is not an object has no `entity_id`.
        Some(Some(_)) => return Ok(invalid_token()),
    };
    let (Some(entity_id), Some(jti)) =
        (truthy_str(&claims, "entity_id"), truthy_str(&claims, "jti"))
    else {
        return Ok(None);
    };
    // Then the entity, the purpose and the jti.
    let purpose_ok = claims.get("purpose").and_then(Value::as_str) == Some("reset");
    let (Some(entity_id), Some(jti), true) = (entity_id, jti, purpose_ok) else {
        return Ok(invalid_token());
    };

    // `consumePasswordResetToken_`.
    let row: Option<(String, String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
        "select id, provider_identity_id, expires_at from auth_password_reset_token \
         where token_hash = $1 and deleted_at is null",
    )
    .bind(token_hash(&jti))
    .fetch_optional(&state.db)
    .await?;
    let Some((token_id, provider_identity, expires_at)) = row else {
        return Ok(invalid_token());
    };
    if expires_at <= chrono::Utc::now() {
        sqlx::query("delete from auth_password_reset_token where id = $1")
            .bind(&token_id)
            .execute(&state.db)
            .await?;
        return Ok(invalid_token());
    }
    let identity: Option<(String, String, bool)> = sqlx::query_as(
        "select provider, entity_id, deleted_at is not null from provider_identity where id = $1",
    )
    .bind(&provider_identity)
    .fetch_optional(&state.db)
    .await?;
    match identity {
        Some((provider, entity, false)) => {
            if provider != PROVIDER || entity != entity_id {
                return Ok(invalid_token());
            }
        }
        // A soft-deleted or missing identity: Medusa's `retrieve` throws; left to it.
        _ => return Ok(None),
    }
    // The provider's `update`: the identity it reads back must be the one this port knows.
    let found: Option<(Option<Value>, bool, i64)> = sqlx::query_as(
        "select p.provider_metadata, (a.deleted_at is not null or p.deleted_at is not null), \
                (select count(*) from provider_identity o \
                  where o.auth_identity_id = a.id and o.provider = $2) \
         from provider_identity p join auth_identity a on a.id = p.auth_identity_id \
         where p.id = $1",
    )
    .bind(&provider_identity)
    .bind(PROVIDER)
    .fetch_optional(&state.db)
    .await?;
    let mut provider_metadata = match found {
        Some((None, false, 1)) | Some((Some(Value::Null), false, 1)) => Map::new(),
        Some((Some(Value::Object(m)), false, 1)) => m,
        _ => return Ok(None),
    };
    // The token is good: Medusa consumes it, then `emailpass` reads the password. Without one it
    // answers 401 after consuming the token: left to Medusa.
    let password = if is_json(&parts.headers) {
        update_body(body)
    } else {
        None
    };
    let Some(password) = password else {
        return Ok(None);
    };
    let Ok(Some(hash)) =
        tokio::task::spawn_blocking(move || auth_routes::hash_password(&password)).await
    else {
        return Ok(None);
    };
    let now = ms_now();
    // `{ ...providerMetadata, password, password_updated_at }`.
    provider_metadata.insert("password".into(), hash.into());
    provider_metadata.insert("password_updated_at".into(), medusa_http::iso(now).into());

    let mut tx = state.db.begin().await?;
    sqlx::query("delete from auth_password_reset_token where id = $1")
        .bind(&token_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "update provider_identity set provider_metadata = $1, updated_at = $2 where id = $3",
    )
    .bind(Value::Object(provider_metadata))
    .bind(now)
    .bind(&provider_identity)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "success": true }),
    )))
}

/// `hashVerificationToken_`: SHA-256 of the jti, lower-case hex.
fn token_hash(jti: &str) -> String {
    Sha256::digest(jti.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `crypto.randomUUID()`: a random version 4 UUID in lower case.
pub(crate) fn uuid_v4() -> Option<String> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).ok()?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// Now as a JavaScript date: whole milliseconds.
fn ms_now() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_node_sha256_hex() {
        // node -e 'console.log(require("crypto").createHash("sha256").update("abc").digest("hex"))'
        assert_eq!(
            token_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn uuid_is_version_4() {
        let u = uuid_v4().unwrap();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_eq!(u, u.to_lowercase());
    }

    #[test]
    fn bodies() {
        let parts = Request::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let valid = |b: &[u8]| match reset_body(&parts, b) {
            ResetBody::Valid(i, m) => Some((i, m)),
            _ => None,
        };
        let invalid = |b: &[u8]| matches!(reset_body(&parts, b), ResetBody::Invalid(_));
        assert_eq!(
            valid(br#"{"identifier":"a@b.c"}"#).unwrap(),
            ("a@b.c".to_owned(), json!({}))
        );
        assert_eq!(
            valid(br#"{"identifier":"a@b.c","metadata":{"n":1.0}}"#)
                .unwrap()
                .1,
            json!({ "n": 1 })
        );
        assert_eq!(valid(br#"{"identifier":""}"#).unwrap().0, "");
        assert!(invalid(br#"{"identifier":"a","x":1}"#));
        assert!(invalid(br#"{"identifier":"a","metadata":null}"#));
        assert!(invalid(br#"{"email":"a"}"#));
        assert!(invalid(b""));
        assert!(matches!(
            reset_body(&parts, br#"{"identifier":"a","metadata":{"1":2}}"#),
            ResetBody::Unknown
        ));
        assert_eq!(update_body(br#"{"password":"p"}"#).unwrap(), "p");
        assert!(update_body(br#"{"password":""}"#).is_none());
        assert!(update_body(br#"{"password":"p","email":"x"}"#).is_none());
    }
}
