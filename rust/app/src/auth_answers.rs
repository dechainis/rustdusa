//! Medusa's `authenticate` refusals, answered here: the 401s of the admin routes, the store
//! routes that need a customer and the `/auth` routes that authenticate
//! (`@medusajs/framework/dist/http/middlewares/authenticate-middleware.js`, registered by
//! `framework/dist/http/router.js`). Notes: `rust/research/auth-answers.md`.
//!
//! [`gate`] runs before every route of the router. For a request Medusa authenticates it works
//! out what `authenticate` would decide ([`verdict`]): let it through (the route then answers or
//! forwards as before), refuse it (answered here: `401 {"message": ...}` with Medusa's headers),
//! or "cannot tell", which goes on to the route as if the gate were not there.
//!
//! Where Medusa authenticates, and what runs before:
//! - every `/admin` route but the two that opt out (`AUTHENTICATE = false`: `GET
//!   /admin/feature-flags`, `POST /admin/invites/accept`): `authenticate("user", ["bearer",
//!   "session", "api-key"])`, after only the body parsers and CORS. Not the routes Medusa loads
//!   only with a module installed (audit logs, a user's roles) nor `/rbac` (every route file
//!   there needs the RBAC module): without it there is no route, so no CORS headers, and the RBAC
//!   unit owns those;
//! - the store routes with their own `authenticate("customer", ...)` (`/store/customers/me...`,
//!   `POST /store/customers`, `POST /store/carts/:id/customer`, `GET /store/orders`, the order
//!   transfer request and cancel): after the publishable key check, and first among the route's
//!   middlewares (Medusa's route sorter puts `/store/customers/me{*splat}` before the validators);
//! - the `/auth` routes with an `authenticate` in `auth/middlewares.js` (sessions, refresh, MFA,
//!   verification request, `POST /auth/emailpass/user` once its provider check passed).
//!
//! The gate answers only on the paths Medusa routes (its route list, `medusa-routes.json`, as
//! written, case and all), where its CORS middleware adds `Vary: Origin` and
//! `Access-Control-Allow-Credentials` as [`medusa_http::json`] does. Medusa parses the body
//! before it authenticates, so a refusal is answered only when its body parsers would accept the
//! body ([`body_passes_parsers`]). Left to the routes (and so to Medusa): an `Origin`, a session
//! cookie (express-session would resave the session, even on a 401), a token this port cannot
//! judge, `JWT_PUBLIC_KEY`, ported routes off, and for `/auth` the auth switch off.

use crate::{Shared, auth, auth_routes, medusa_http, store};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use std::sync::OnceLock;

/// What `authenticate` decides for a request.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// It calls `next()`: an authenticated actor (or an API key).
    Pass,
    /// It answers `401 {"message": <this>}`.
    Deny(&'static str),
    /// This port cannot tell: the route decides (and forwards).
    Unknown,
}

pub const UNAUTHORIZED: &str = "Unauthorized";
pub const MFA_REQUIRED: &str = "MFA verification is required to complete this request";
pub const SECRET_AS_BEARER: &str = "A secret API key was passed as a Bearer token. Secret API \
keys must be sent using HTTP Basic authentication instead (Authorization: Basic <secret-api-key>).";

/// The arguments of one `authenticate(actorType, authType, options)`. Whether `"session"` is
/// among the auth types does not matter here: a request with express-session's cookie is never
/// judged ([`verdict`]), and without one there is no session context.
#[derive(Clone, Copy, Debug)]
pub struct Rule {
    /// The permitted actor types; `None` for `"*"`.
    pub actors: Option<&'static [&'static str]>,
    pub bearer: bool,
    /// `"api-key"`: only honoured when the actor types are exactly `["user"]`.
    pub api_key: bool,
    pub allow_unregistered: bool,
    /// `requireMfa ?? !allowUnauthenticated` (no route here sets `allowUnauthenticated`).
    pub require_mfa: bool,
}

const USER: &[&str] = &["user"];
const CUSTOMER: &[&str] = &["customer"];

/// `/admin`: `authenticate("user", ["bearer", "session", "api-key"])`.
pub const ADMIN: Rule = Rule {
    actors: Some(USER),
    bearer: true,
    api_key: true,
    allow_unregistered: false,
    require_mfa: true,
};
/// `authenticate("customer", ["session", "bearer"])`.
const STORE_CUSTOMER: Rule = Rule {
    actors: Some(CUSTOMER),
    api_key: false,
    ..ADMIN
};
/// `POST /store/customers`: the same with `allowUnregistered`.
const STORE_NEW_CUSTOMER: Rule = Rule {
    allow_unregistered: true,
    ..STORE_CUSTOMER
};
/// `authenticate("*", ["session", "bearer"], { allowUnregistered: true })`.
const ANY: Rule = Rule {
    actors: None,
    bearer: true,
    api_key: false,
    allow_unregistered: true,
    require_mfa: true,
};
/// The same with `requireMfa: false`.
const ANY_NO_MFA: Rule = Rule {
    require_mfa: false,
    ..ANY
};
/// `POST /auth/session`: `authenticate("*", "bearer", { allowUnregistered, requireMfa: false })`.
/// (A session would not count; a request with one is never judged here.)
const ANY_BEARER_NO_MFA: Rule = ANY_NO_MFA;
/// `DELETE /auth/session`: `authenticate("*", ["session"], ...)`.
const ANY_SESSION_NO_MFA: Rule = Rule {
    bearer: false,
    ..ANY_NO_MFA
};
/// `POST /auth/:auth_provider/user`: `authenticate("user", "bearer", { allowUnregistered })`.
const USER_BEARER_UNREGISTERED: Rule = Rule {
    actors: Some(USER),
    ..ANY
};

/// The store routes that authenticate a customer, by Medusa route.
const STORE_ROUTES: &[(&str, Rule)] = &[
    ("POST /store/customers", STORE_NEW_CUSTOMER),
    ("GET /store/customers/me", STORE_CUSTOMER),
    ("POST /store/customers/me", STORE_CUSTOMER),
    ("GET /store/customers/me/addresses", STORE_CUSTOMER),
    ("POST /store/customers/me/addresses", STORE_CUSTOMER),
    (
        "GET /store/customers/me/addresses/:address_id",
        STORE_CUSTOMER,
    ),
    (
        "POST /store/customers/me/addresses/:address_id",
        STORE_CUSTOMER,
    ),
    (
        "DELETE /store/customers/me/addresses/:address_id",
        STORE_CUSTOMER,
    ),
    ("POST /store/carts/:id/customer", STORE_CUSTOMER),
    ("GET /store/orders", STORE_CUSTOMER),
    ("POST /store/orders/:id/transfer/request", STORE_CUSTOMER),
    ("POST /store/orders/:id/transfer/cancel", STORE_CUSTOMER),
];

/// The `/auth` routes whose first middleware is `authenticate` (for the static ones, Medusa's
/// sorter also runs it before the `/auth/:actor_type/:auth_provider` middleware they match).
const AUTH_ROUTES: &[(&str, Rule)] = &[
    ("POST /auth/session", ANY_BEARER_NO_MFA),
    ("DELETE /auth/session", ANY_SESSION_NO_MFA),
    ("POST /auth/token/refresh", ANY_NO_MFA),
    ("POST /auth/mfa/challenges/:id/verify", ANY_NO_MFA),
    ("GET /auth/mfa/factors", ANY),
    ("POST /auth/mfa/factors", ANY),
    ("POST /auth/mfa/factors/:id/verify", ANY),
    ("DELETE /auth/mfa/factors/:id", ANY),
    ("POST /auth/mfa/recovery-codes", ANY),
    ("POST /auth/verification/request", ANY_NO_MFA),
    // After `validateScopeProviderAssociation("user")`: only for `emailpass` ([`rule_for`]).
    ("POST /auth/:auth_provider/user", USER_BEARER_UNREGISTERED),
];

/// The admin routes that opt out of authentication (`AUTHENTICATE = false`), and those whose route
/// file Medusa only loads with a module installed (`defineFileConfig({ isDisabled })`: audit logs
/// with the audit module, a user's roles with RBAC). Without the module the route is not there,
/// so Medusa's CORS middleware adds nothing to the 401: left to Medusa.
const ADMIN_LEFT: &[&str] = &[
    "GET /admin/feature-flags",
    "POST /admin/invites/accept",
    "GET /admin/audit-logs",
    "GET /admin/audit-logs/:id",
    "GET /admin/users/:id/roles",
    "POST /admin/users/:id/roles",
    "DELETE /admin/users/:id/roles",
    "DELETE /admin/users/:id/roles/:role_id",
];

/// Medusa's routes (`"<METHOD> <path>"`), split into segments.
fn endpoints() -> &'static [(String, Vec<String>, String)] {
    static ENDPOINTS: OnceLock<Vec<(String, Vec<String>, String)>> = OnceLock::new();
    ENDPOINTS.get_or_init(|| {
        let routes: Value =
            serde_json::from_str(include_str!("../medusa-routes.json")).expect("medusa-routes");
        routes["endpoints"]
            .as_array()
            .expect("endpoints")
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|e| {
                let (method, path) = e.split_once(' ')?;
                let segments = path.split('/').skip(1).map(str::to_owned).collect();
                Some((method.to_owned(), segments, e.to_owned()))
            })
            .collect()
    })
}

/// The Medusa routes `method` and `path` match (a `:param` takes one non-empty segment). None
/// for a path Express would match more loosely than this (a trailing or doubled slash).
fn matching(method: &Method, path: &str) -> Option<Vec<&'static str>> {
    let segments: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) {
        return None;
    }
    let found: Vec<&'static str> = endpoints()
        .iter()
        .filter(|(m, pattern, _)| {
            m == method.as_str()
                && pattern.len() == segments.len()
                && pattern
                    .iter()
                    .zip(&segments)
                    .all(|(p, s)| p.starts_with(':') || p == s)
        })
        .map(|(_, _, e)| e.as_str())
        .collect();
    (!found.is_empty()).then_some(found)
}

/// Where a request is authenticated.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Area {
    Admin,
    Store,
    Auth,
}

/// The `authenticate` Medusa runs first for this request, if any.
fn rule_for(method: &Method, path: &str) -> Option<(Rule, Area)> {
    let found = matching(method, path)?;
    if path.starts_with("/admin/") {
        if found.iter().any(|e| ADMIN_LEFT.contains(e)) {
            return None;
        }
        return Some((ADMIN, Area::Admin));
    }
    let pick = |table: &[(&str, Rule)]| {
        table
            .iter()
            .find(|(route, _)| found.contains(route))
            .map(|(_, rule)| *rule)
    };
    if path.starts_with("/store/") {
        return pick(STORE_ROUTES).map(|r| (r, Area::Store));
    }
    if path.starts_with("/auth/") {
        let rule = pick(AUTH_ROUTES)?;
        // `/auth/:auth_provider/user` checks the provider against `user`'s default list first.
        if found.contains(&"POST /auth/:auth_provider/user") && path != "/auth/emailpass/user" {
            return None;
        }
        return Some((rule, Area::Auth));
    }
    None
}

/// The middleware: answers Medusa's `authenticate` refusals, lets everything else through.
pub async fn gate(State(state): State<Shared>, req: Request<Body>, next: Next) -> Response {
    let Some((rule, area)) = rule_for(req.method(), req.uri().path()) else {
        return next.run(req).await;
    };
    let on = state.ported
        && !medusa_http::needs_medusa(req.headers())
        && (area != Area::Auth || auth_routes::auth_on());
    if !on || (area == Area::Store && !store::answerable(&state, req.headers()).await) {
        return next.run(req).await;
    }
    let message = match verdict(&state, req.headers(), &rule).await {
        Verdict::Deny(message) => message,
        Verdict::Pass | Verdict::Unknown => return next.run(req).await,
    };
    let (parts, body) = req.into_parts();
    let bytes = match body_length(&parts.headers) {
        Some(0) => axum::body::Bytes::new(),
        Some(n) if n <= BODY_LIMIT => match axum::body::to_bytes(body, BODY_LIMIT).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return medusa_http::json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "type": "invalid_data", "message": "request body could not be read" }),
                );
            }
        },
        _ => return next.run(Request::from_parts(parts, body)).await,
    };
    if !body_passes_parsers(&parts.headers, &bytes) {
        return next
            .run(Request::from_parts(parts, Body::from(bytes)))
            .await;
    }
    denied(message)
}

/// The middleware's refusal: `res.status(401).json({ message })`.
pub fn denied(message: &str) -> Response {
    medusa_http::json(StatusCode::UNAUTHORIZED, &json!({ "message": message }))
}

/// body-parser's default `limit`, `"100kb"`. Routes that raise it raise it: a body this size
/// passes every route's parser.
const BODY_LIMIT: usize = 100 * 1024;

/// The body's length: `Some(0)` without one (no `Content-Length`, no `Transfer-Encoding`),
/// `None` for one whose length is not declared.
fn body_length(headers: &HeaderMap) -> Option<usize> {
    match headers.get(header::CONTENT_LENGTH) {
        Some(len) => len.to_str().ok()?.parse().ok(),
        None => (!headers.contains_key(header::TRANSFER_ENCODING)).then_some(0),
    }
}

/// Whether Medusa's body parsers (`express.json`, `.text`, `.urlencoded`, each for its own
/// content type) take this body without an error. False also for what this port does not judge:
/// an encoded body, a charset other than UTF-8, a URL-encoded body, a body over the limit.
pub fn body_passes_parsers(headers: &HeaderMap, body: &[u8]) -> bool {
    if headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return false;
    }
    if body.is_empty() {
        return true;
    }
    if body.len() > BODY_LIMIT {
        return false;
    }
    let Some(content_type) = headers.get(header::CONTENT_TYPE) else {
        return true;
    };
    let Ok(content_type) = content_type.to_str() else {
        return false;
    };
    let mut params = content_type.split(';');
    let mime = params.next().unwrap_or("").trim().to_ascii_lowercase();
    let mut utf8 = true;
    for param in params {
        if let Some((name, value)) = param.split_once('=')
            && name.trim().eq_ignore_ascii_case("charset")
        {
            utf8 &= value.trim().eq_ignore_ascii_case("utf-8");
        }
    }
    match mime.as_str() {
        // `strict`: the first character an object or an array; then `JSON.parse`. A byte order
        // mark (stripped by the decoder) is left to Medusa.
        "application/json" => {
            utf8 && !body.starts_with(b"\xEF\xBB\xBF")
                && body
                    .iter()
                    .find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
                    .is_some_and(|b| matches!(b, b'{' | b'['))
                && serde_json::from_slice::<serde::de::IgnoredAny>(body).is_ok()
        }
        "text/plain" => utf8,
        "application/x-www-form-urlencoded" => false,
        // Malformed or other types: no parser reads the body.
        _ => !mime.contains(['+', '*']) && !mime.ends_with("/json"),
    }
}

/// What `authenticate(rule)` decides for these headers. Every request with express-session's
/// cookie is `Unknown` (the session, and its resave, are Medusa's).
pub async fn verdict(state: &Shared, headers: &HeaderMap, rule: &Rule) -> Verdict {
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .any(|v| v.as_bytes().windows(11).any(|w| w == b"connect.sid"));
    if cookie {
        return Verdict::Unknown;
    }
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = match (values.next(), values.next()) {
        (None, _) => "",
        (Some(v), None) => match v.to_str() {
            Ok(v) => v,
            Err(_) => return Verdict::Unknown,
        },
        _ => return Verdict::Unknown,
    };
    let exclusively_user = rule.actors == Some(USER);
    if rule.api_key && exclusively_user {
        match secret_api_key(value) {
            Key::None => {}
            Key::Unknown => return Verdict::Unknown,
            Key::Secret(token) => match secret_key_valid(&state.db, &token).await {
                Some(true) => return Verdict::Pass,
                Some(false) => {}
                None => return Verdict::Unknown,
            },
        }
    }
    // No session: a request with the session cookie never gets here.
    let context = if rule.bearer {
        match bearer_token(value) {
            None => None,
            Some(_) if public_key_configured() => return Verdict::Unknown,
            Some(token) => {
                let Some(secret) = state.jwt_secret.as_deref() else {
                    return Verdict::Unknown;
                };
                match jwt(token, secret.as_bytes(), auth::now()) {
                    Jwt::Invalid => None,
                    Jwt::Unknown => return Verdict::Unknown,
                    Jwt::Valid(payload) => permitted(rule, &payload).then_some(payload),
                }
            }
        }
    } else {
        None
    };
    if let Some(context) = context {
        let field = |key: &str| context.as_object().and_then(|m| m.get(key));
        if rule.require_mfa
            && truthy(field("mfa_enabled"))
            && !truthy(field("mfa_challenge_completed_at"))
        {
            return Verdict::Deny(MFA_REQUIRED);
        }
        if truthy(field("actor_id")) {
            return Verdict::Pass;
        }
        if truthy(field("auth_identity_id")) && rule.allow_unregistered {
            return Verdict::Pass;
        }
    }
    if rule.api_key && exclusively_user && bearer_secret_key(value) {
        return Verdict::Deny(SECRET_AS_BEARER);
    }
    Verdict::Deny(UNAUTHORIZED)
}

/// With `JWT_PUBLIC_KEY` set, Medusa verifies with it and its `jwtVerifyOptions`.
fn public_key_configured() -> bool {
    std::env::var("JWT_PUBLIC_KEY").is_ok_and(|v| !v.is_empty())
}

/// `isActorTypePermitted`: `"*"`, or the token's `actor_type` in the list.
fn permitted(rule: &Rule, payload: &Value) -> bool {
    match rule.actors {
        None => true,
        Some(actors) => payload
            .get("actor_type")
            .and_then(Value::as_str)
            .is_some_and(|t| actors.contains(&t)),
    }
}

/// JavaScript truthiness of a claim (`undefined` when missing).
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(_) => true,
    }
}

/// What `getApiKeyInfo` reads from the `Authorization` header.
enum Key {
    /// Not a secret key: the middleware goes on to the token.
    None,
    /// `apiKeyModule.authenticate(<this>)`.
    Secret(String),
    Unknown,
}

/// `getApiKeyInfo` up to the key lookup: `Basic <token>` (split on single spaces), the token
/// base64-decoded unless it starts with `sk_`, one trailing `:` dropped, and it must start with
/// `sk_`. Base64 is read strictly here (Node's decoder skips what it does not know): anything
/// else is `Unknown`.
fn secret_api_key(value: &str) -> Key {
    let mut parts = value.split(' ');
    let (scheme, token) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if !scheme.eq_ignore_ascii_case("basic") || token.is_empty() {
        return Key::None;
    }
    let mut normalized = if token.starts_with("sk_") {
        token.to_owned()
    } else {
        let decoded = if token.ends_with('=') {
            base64::engine::general_purpose::STANDARD.decode(token)
        } else {
            base64::engine::general_purpose::STANDARD_NO_PAD.decode(token)
        };
        let Ok(bytes) = decoded else {
            return Key::Unknown;
        };
        if !bytes.starts_with(b"sk_") {
            return Key::None;
        }
        match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(_) => return Key::Unknown,
        }
    };
    if normalized.ends_with(':') {
        normalized.pop();
    }
    if !normalized.starts_with("sk_") {
        return Key::None;
    }
    Key::Secret(normalized)
}

/// `ApiKeyModuleService.authenticate`: a live secret key (not deleted, not revoked or revoked in
/// the future) with the token's redaction whose stored hash is the token's. `None` when this port
/// cannot tell (a token that is not ASCII, a failed hash).
async fn secret_key_valid(db: &sqlx::PgPool, token: &str) -> Option<bool> {
    if !token.is_ascii() {
        return None;
    }
    // `redactKey`: `[key.slice(0, 6), key.slice(-3)].join("***")`.
    let redacted = format!(
        "{}***{}",
        &token[..token.len().min(6)],
        &token[token.len().saturating_sub(3)..]
    );
    let keys: Vec<(String, String)> = sqlx::query_as(
        "select token, salt from api_key where type = 'secret' and redacted = $1 \
         and deleted_at is null and (revoked_at is null or revoked_at > now())",
    )
    .bind(&redacted)
    .fetch_all(db)
    .await
    .map_err(|err| eprintln!("rustdusa: api key check: {err}"))
    .ok()?;
    for (stored, salt) in keys {
        let token = token.to_owned();
        let hash = tokio::task::spawn_blocking(move || {
            crate::admin::api_key_writes::secret_hash(&token, &salt)
        })
        .await
        .ok()??;
        if hash == stored {
            return Some(true);
        }
    }
    Some(false)
}

/// `isBearerSecretApiKey`: `Bearer sk_...` (split on single spaces).
fn bearer_secret_key(value: &str) -> bool {
    let mut parts = value.split(' ');
    let (scheme, token) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    scheme.eq_ignore_ascii_case("bearer") && token.starts_with("sk_")
}

/// `getAuthContextFromJwtToken`'s `/(\S+)\s+(\S+)/`: the first two runs of non-blank characters
/// (the header is visible ASCII, so `\s` is a space or a tab), the token when the first is
/// `bearer` in any case.
fn bearer_token(value: &str) -> Option<&str> {
    let mut words = value.split([' ', '\t']).filter(|w| !w.is_empty());
    let (scheme, token) = (words.next()?, words.next()?);
    scheme.eq_ignore_ascii_case("bearer").then_some(token)
}

/// What `jsonwebtoken.verify(token, secret, { ignoreExpiration: false, ignoreNotBefore: false })`
/// (9.0) gives with a string secret.
#[derive(Debug)]
pub enum Jwt {
    /// It returns this payload.
    Valid(Value),
    /// It throws.
    Invalid,
    /// This port cannot tell (JSON that JavaScript reads and `serde_json` does not).
    Unknown,
}

/// [`Jwt`] for `token`. The steps that decide, in their order: three parts in jws's alphabet,
/// a header that parses (decoded as Latin-1, as jws does) and is truthy, a signature, `alg` one
/// of `HS256`, `HS384`, `HS512` (a string secret), the signature itself (the base64url HMAC,
/// compared as a string), then the payload's `nbf` and `exp` (numbers, whole seconds, no
/// tolerance). A payload that is not a JSON object stays a string (a `typ: "JWT"` header makes
/// it `JSON.parse`d), and has no claims.
pub fn jwt(token: &str, secret: &[u8], now: i64) -> Jwt {
    let parts: Vec<&str> = token.split('.').collect();
    let [head, body, sig] = parts[..] else {
        return Jwt::Invalid;
    };
    let alphabet = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    if head.is_empty() || body.is_empty() || !alphabet(head) || !alphabet(body) || !alphabet(sig) {
        return Jwt::Invalid;
    }
    let Some(header_bytes) = base64url(head) else {
        return Jwt::Invalid;
    };
    let latin1: String = header_bytes.iter().map(|&b| b as char).collect();
    let header: Value = match serde_json::from_str(&latin1) {
        Ok(h) => h,
        Err(_) if latin1.contains("\\u") => return Jwt::Unknown,
        Err(_) => return Jwt::Invalid,
    };
    if !truthy(Some(&header)) || sig.is_empty() {
        return Jwt::Invalid;
    }
    let signed = format!("{head}.{body}");
    let Some(expected) = header
        .get("alg")
        .and_then(Value::as_str)
        .and_then(|alg| hmac(alg, secret, &signed))
    else {
        return Jwt::Invalid;
    };
    if expected != sig {
        return Jwt::Invalid;
    }
    let Some(payload_bytes) = base64url(body) else {
        return Jwt::Invalid;
    };
    let text = String::from_utf8_lossy(&payload_bytes).into_owned();
    let typ_jwt = header.get("typ").and_then(Value::as_str) == Some("JWT");
    let payload = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Null) if typ_jwt => return Jwt::Invalid,
        Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
        Ok(v) if typ_jwt => v,
        Ok(_) => Value::String(text),
        // JavaScript reads lone surrogates `serde_json` refuses; anything else fails in both.
        Err(_) if text.contains("\\u") => return Jwt::Unknown,
        Err(_) if typ_jwt => return Jwt::Invalid,
        Err(_) => Value::String(text),
    };
    if let Some(claims) = payload.as_object() {
        if let Some(nbf) = claims.get("nbf") {
            match nbf.as_f64() {
                Some(nbf) if nbf <= now as f64 => {}
                _ => return Jwt::Invalid,
            }
        }
        if let Some(exp) = claims.get("exp") {
            match exp.as_f64() {
                Some(exp) if (now as f64) < exp => {}
                _ => return Jwt::Invalid,
            }
        }
    }
    Jwt::Valid(payload)
}

/// Node's `Buffer.from(s, "base64")` for jws's alphabet: base64url without padding, a lone last
/// character ignored, trailing bits dropped.
fn base64url(s: &str) -> Option<Vec<u8>> {
    let s = if s.len() % 4 == 1 {
        &s[..s.len() - 1]
    } else {
        s
    };
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    engine.decode(s).ok()
}

/// The base64url HMAC of `data` for an `HS*` algorithm, as jwa signs.
fn hmac(alg: &str, secret: &[u8], data: &str) -> Option<String> {
    fn sign<M: Mac + hmac::digest::KeyInit>(secret: &[u8], data: &str) -> Option<Vec<u8>> {
        let mut mac = <M as hmac::digest::KeyInit>::new_from_slice(secret).ok()?;
        mac.update(data.as_bytes());
        Some(mac.finalize().into_bytes().to_vec())
    }
    let bytes = match alg {
        "HS256" => sign::<Hmac<sha2::Sha256>>(secret, data)?,
        "HS384" => sign::<Hmac<sha2::Sha384>>(secret, data)?,
        "HS512" => sign::<Hmac<sha2::Sha512>>(secret, data)?,
        _ => return None,
    };
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// What `getAuthContextFromJwtToken(header, secret, ["bearer"], actors)` returns: `Some(Some)`
/// for a verified token of a permitted actor type, `Some(None)` for null, `None` when this port
/// cannot tell. For routes that verify a token themselves (`validateToken`).
pub fn bearer_context(
    headers: &HeaderMap,
    secret: Option<&str>,
    actor: &str,
) -> Option<Option<Value>> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = match (values.next(), values.next()) {
        (None, _) => return Some(None),
        (Some(v), None) => v.to_str().ok()?,
        _ => return None,
    };
    let Some(token) = bearer_token(value) else {
        return Some(None);
    };
    if public_key_configured() {
        return None;
    }
    match jwt(token, secret?.as_bytes(), auth::now()) {
        Jwt::Invalid => Some(None),
        Jwt::Unknown => None,
        Jwt::Valid(payload) => {
            let permitted = payload.get("actor_type").and_then(Value::as_str) == Some(actor);
            Some(permitted.then_some(payload))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(header: &str, payload: &str, secret: &[u8]) -> String {
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let signed = format!("{}.{}", b64.encode(header), b64.encode(payload));
        let sig = hmac("HS256", secret, &signed).unwrap();
        format!("{signed}.{sig}")
    }

    const HS256: &str = r#"{"alg":"HS256","typ":"JWT"}"#;

    #[test]
    fn jwt_as_jsonwebtoken_verifies() {
        let t = token(HS256, r#"{"actor_id":"u","exp":2000}"#, b"s");
        assert!(matches!(jwt(&t, b"s", 1999), Jwt::Valid(_)));
        assert!(
            matches!(jwt(&t, b"s", 2000), Jwt::Invalid),
            "expired at exp"
        );
        assert!(matches!(jwt(&t, b"other", 1), Jwt::Invalid));
        // No `exp`: valid. A future `nbf`: not yet.
        assert!(matches!(
            jwt(&token(HS256, "{}", b"s"), b"s", 1),
            Jwt::Valid(_)
        ));
        let nbf = token(HS256, r#"{"nbf":10}"#, b"s");
        assert!(matches!(jwt(&nbf, b"s", 9), Jwt::Invalid));
        assert!(matches!(jwt(&nbf, b"s", 10), Jwt::Valid(_)));
        let bad_exp = token(HS256, r#"{"exp":"2000"}"#, b"s");
        assert!(matches!(jwt(&bad_exp, b"s", 1), Jwt::Invalid));
        // Unsigned, another algorithm, malformed.
        let none = token(r#"{"alg":"none"}"#, "{}", b"s");
        assert!(matches!(jwt(&none, b"s", 1), Jwt::Invalid));
        let unsigned = format!("{}.", t.rsplit_once('.').unwrap().0);
        assert!(matches!(jwt(&unsigned, b"s", 1), Jwt::Invalid));
        assert!(matches!(jwt("nope", b"s", 1), Jwt::Invalid));
        assert!(matches!(jwt("a.b.c.d", b"s", 1), Jwt::Invalid));
        // A payload that is not an object, without `typ`, stays a string.
        let plain = token(r#"{"alg":"HS256"}"#, "hello", b"s");
        assert!(matches!(jwt(&plain, b"s", 1), Jwt::Valid(Value::String(_))));
        let plain_jwt = token(HS256, "hello", b"s");
        assert!(matches!(jwt(&plain_jwt, b"s", 1), Jwt::Invalid));
        let number = token(r#"{"alg":"HS256"}"#, "5", b"s");
        assert!(matches!(
            jwt(&number, b"s", 1),
            Jwt::Valid(Value::String(_))
        ));
        let null = token(HS256, "null", b"s");
        assert!(matches!(jwt(&null, b"s", 1), Jwt::Invalid));
    }

    #[test]
    fn bearer_and_basic_headers() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("  bearer\tabc extra"), Some("abc"));
        assert_eq!(bearer_token("Bearer"), None);
        assert_eq!(bearer_token("Basic abc"), None);
        assert!(bearer_secret_key("Bearer sk_123"));
        assert!(!bearer_secret_key("Bearer  sk_123"));
        assert!(matches!(secret_api_key("Basic c2tfbm9wZTo="), Key::Secret(t) if t == "sk_nope"));
        assert!(matches!(secret_api_key("Basic sk_x:"), Key::Secret(t) if t == "sk_x"));
        assert!(matches!(secret_api_key("Basic dXNlcjpwYXNz"), Key::None));
        assert!(matches!(secret_api_key("Bearer sk_x"), Key::None));
        assert!(matches!(secret_api_key("Basic !!"), Key::Unknown));
    }

    #[test]
    fn routes_medusa_authenticates() {
        let get = Method::GET;
        let post = Method::POST;
        assert_eq!(rule_for(&get, "/admin/products").unwrap().1, Area::Admin);
        assert_eq!(
            rule_for(&get, "/admin/products/prod_1").unwrap().1,
            Area::Admin
        );
        assert!(rule_for(&get, "/admin/products/").is_none());
        assert!(rule_for(&get, "/admin/feature-flags").is_none());
        assert!(rule_for(&post, "/admin/invites/accept").is_none());
        assert!(rule_for(&get, "/admin/nope").is_none());
        assert!(rule_for(&get, "/admin/audit-logs").is_none());
        assert!(rule_for(&get, "/admin/users/user_1/roles").is_none());
        assert!(rule_for(&get, "/rbac/roles").is_none());
        assert_eq!(rule_for(&get, "/store/orders").unwrap().1, Area::Store);
        assert!(rule_for(&get, "/store/orders/order_1").is_none());
        assert!(rule_for(&get, "/store/products").is_none());
        assert_eq!(rule_for(&post, "/auth/session").unwrap().1, Area::Auth);
        assert_eq!(
            rule_for(&post, "/auth/token/refresh").unwrap().1,
            Area::Auth
        );
        assert!(rule_for(&post, "/auth/emailpass/user").is_some());
        assert!(rule_for(&post, "/auth/oauthx/user").is_none());
        assert!(rule_for(&post, "/auth/customer/emailpass").is_none());
    }

    #[test]
    fn bodies_the_parsers_take() {
        let mut h = HeaderMap::new();
        assert!(body_passes_parsers(&h, b""));
        assert!(body_passes_parsers(&h, b"anything"));
        h.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        assert!(body_passes_parsers(&h, br#"{"a":1}"#));
        assert!(body_passes_parsers(&h, b" [1]"));
        assert!(!body_passes_parsers(&h, b"1"));
        assert!(!body_passes_parsers(&h, b"{nope"));
        h.insert(
            header::CONTENT_TYPE,
            "application/json; charset=latin1".parse().unwrap(),
        );
        assert!(!body_passes_parsers(&h, b"{}"));
        h.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
        assert!(body_passes_parsers(&h, b"x"));
    }

    #[test]
    fn truthiness() {
        assert!(!truthy(None));
        assert!(!truthy(Some(&json!(""))));
        assert!(!truthy(Some(&json!(0))));
        assert!(truthy(Some(&json!("x"))));
        assert!(truthy(Some(&json!({}))));
    }
}
