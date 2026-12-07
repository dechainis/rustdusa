//! Cookie sessions, as Medusa 2.23 keeps them: `POST /auth/session` and `DELETE /auth/session`
//! (`@medusajs/medusa/dist/api/auth/session`), on express-session 1.19 with connect-redis 11
//! (`@medusajs/framework/dist/http/express-loader.js`).
//!
//! - `POST /auth/session` with a bearer token: express-session makes a new session (no cookie came
//!   in), the route stores the token's claims as `auth_context` and answers `{ user: <claims> }`.
//!   The session is saved under `sess:<id>` as `JSON.stringify(session)`:
//!   `{"cookie":{"originalMaxAge":36000000,"expires":"<ISO>","secure":true,"httpOnly":true,
//!   "path":"/","sameSite":"lax"},"auth_context":{...}}` in production (`secure: false`,
//!   `sameSite: false` in development), with `EX` the seconds left until `expires` (rounded up).
//!   The id is `uid-safe(24)` (32 base64url characters) and the cookie
//!   `connect.sid=s%3A<id>.<HMAC-SHA256(id) with COOKIE_SECRET, base64 without "=">; Path=/;
//!   Expires=<expires as toUTCString>; HttpOnly; Secure; SameSite=Lax` (the last two only in
//!   production), the value encoded as `encodeURIComponent`. In production the cookie is only sent
//!   when the request came over HTTPS (`X-Forwarded-Proto: https`, Medusa trusts the proxy); over
//!   plain HTTP the session is stored all the same and no cookie goes out.
//! - `DELETE /auth/session` with that cookie (made here or by Medusa): the session must hold an
//!   `auth_context` with an actor or an auth identity; it is deleted from Redis and the cookie is
//!   cleared (`connect.sid=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT`), answering
//!   `{ success: true }`.
//!
//! Medusa reads a session made here byte for byte as its own (`/store/customers/me` with the
//! cookie), and this port destroys a session Medusa made. Every other route that receives the
//! cookie is still forwarded: Medusa resaves the session on each request (`resave: true`, the
//! expiry moved by `touch`), which this port does not do.
//!
//! Production is `NODE_ENV` `production`, `prod` or `staging`, or unset: `medusa start` sets it to
//! `production` when unset. A Medusa run with `medusa develop` needs `NODE_ENV=development` here.
//!
//! What stays Medusa's: a request to create a session that already carries a cookie, a token this port does not verify, claims JavaScript would reorder, a cookie that is not
//! a plain signed `connect.sid`, a session that is not a JSON object or has no actor (Medusa
//! refuses it and resaves it). The 401 for no session (no cookie, an unsigned one, one that names
//! no stored session) is answered here; the other 401s are `auth_answers.rs`'s.
//! Assumed: Medusa's default `sessionOptions` and `cookieOptions` (none set), `redisPrefix` unset,
//! `COOKIE_SECRET` as Medusa's `http.cookieSecret`, and the Redis of `REDIS_URL` as its session
//! store.

use crate::{
    Shared,
    auth_routes::{self, servable, servable_with_cookie, with_body},
    medusa_http,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    response::Response,
};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::Sha256;

/// express-session's cookie name and Medusa's `ttl`: ten hours.
const COOKIE: &str = "connect.sid";
const MAX_AGE_MS: i64 = 10 * 60 * 60 * 1000;
const PREFIX: &str = "sess:";

/// `/auth/session`: POST and DELETE here, any other method forwarded as it came.
pub async fn session(State(state): State<Shared>, req: Request<Body>) -> Response {
    match *req.method() {
        Method::POST => {
            with_body(
                state,
                req,
                "create session",
                |state, parts, body| async move { create_session(&state, &parts, &body).await },
            )
            .await
        }
        Method::DELETE => {
            with_body(
                state,
                req,
                "delete session",
                |state, parts, body| async move { delete_session(&state, &parts, &body).await },
            )
            .await
        }
        // No GET route: Express's `finalhandler` 404 page (the query is not in it). With a
        // cookie the session middleware could resave the session: left to Medusa.
        Method::GET
            if state.ported
                && auth_routes::auth_on()
                && !req.headers().contains_key(axum::http::header::COOKIE)
                && !medusa_http::needs_medusa(req.headers()) =>
        {
            crate::rbac::cannot("GET", "/auth/session")
        }
        _ => state.upstream.forward(req).await,
    }
}

/// Medusa's cookie options (`resolveSessionCookieSecurity`): `Secure` and `SameSite=Lax` in
/// production or staging (`NODE_ENV` `production`, `prod` or `staging`), neither otherwise.
/// Unset counts as production: `medusa start`, how Medusa is deployed, sets `NODE_ENV` to
/// `production` when it is unset (`medusa develop` to `development`).
fn secure_cookie() -> bool {
    match std::env::var("NODE_ENV") {
        Err(_) => true,
        Ok(env) => env.is_empty() || matches!(env.as_str(), "production" | "prod" | "staging"),
    }
}

/// express-session's `issecure` with `proxy: true`: the first `X-Forwarded-Proto` is `https`
/// (Medusa itself listens on plain HTTP).
fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(',')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .is_some_and(|proto| proto == "https")
}

fn cookie_secret() -> Option<String> {
    std::env::var("COOKIE_SECRET")
        .ok()
        .filter(|s| !s.is_empty())
}

async fn create_session(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    // The route reads no body, but Express's JSON parser refuses one that is not an object.
    let body_ok = body.is_empty()
        || (auth_routes::is_json(&parts.headers)
            && serde_json::from_slice::<Value>(body).is_ok_and(|v| v.is_object()));
    if !servable(state, parts) || !body_ok {
        return Ok(None);
    }
    let (Some(events), Some(secret)) = (&state.events, cookie_secret()) else {
        return Ok(None);
    };
    let Some(claims) = auth_routes::bearer_claims(&parts.headers, state.jwt_secret.as_deref())
    else {
        return Ok(None);
    };
    if !registered_or_identity(&claims) {
        return Ok(None);
    }
    let mut claims = Value::Object(claims);
    if !auth_routes::js_key_order(&claims) || !crate::store::js_numbers(&mut claims) {
        return Ok(None);
    }
    let Some(id) = session_id() else {
        return Ok(None);
    };
    let now = chrono::Utc::now().timestamp_millis();
    let expires = now + MAX_AGE_MS;
    let Some(expires_at) = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(expires) else {
        return Ok(None);
    };
    let secure = secure_cookie();
    let session = session_json(&medusa_http::iso(expires_at), secure, &claims);
    // connect-redis: `EX` is the seconds left until the cookie expires, rounded up.
    let ttl = (MAX_AGE_MS + 999) / 1000;
    let Ok(mut redis) = events.connection().await else {
        return Ok(None);
    };
    let stored: Result<(), _> = redis::cmd("SET")
        .arg(format!("{PREFIX}{id}"))
        .arg(&session)
        .arg("EX")
        .arg(ttl)
        .query_async(&mut redis)
        .await;
    if let Err(err) = stored {
        eprintln!("rustdusa: create session: {err}");
        return Ok(None);
    }
    let mut res = medusa_http::json(StatusCode::OK, &json!({ "user": claims }));
    // A `Secure` cookie is only sent over HTTPS; the session is stored either way.
    if !secure || forwarded_https(&parts.headers) {
        let cookie = format!(
            "{COOKIE}={}; Path=/; Expires={}; HttpOnly{}",
            encode_uri_component(&format!("s:{}", sign(&id, &secret))),
            expires_at.format("%a, %d %b %Y %H:%M:%S GMT"),
            if secure { "; Secure; SameSite=Lax" } else { "" }
        );
        let Ok(cookie) = HeaderValue::from_str(&cookie) else {
            return Ok(None);
        };
        res.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    Ok(Some(res))
}

/// `authenticate` with `allowUnregistered` for any actor type: a registered actor, or an auth
/// identity without one. Anything else is Medusa's 401.
fn registered_or_identity(context: &Map<String, Value>) -> bool {
    let non_empty = |key: &str| {
        context
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    };
    let falsy = |key: &str| match context.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.is_empty(),
        _ => false,
    };
    non_empty("actor_id") || (falsy("actor_id") && non_empty("auth_identity_id"))
}

/// The session as connect-redis stores it: `JSON.stringify` of express-session's `Session`, its
/// `cookie` (`Cookie.prototype.data`, undefined fields left out) first.
fn session_json(expires: &str, secure: bool, auth_context: &Value) -> String {
    let mut cookie = Map::new();
    cookie.insert("originalMaxAge".into(), MAX_AGE_MS.into());
    cookie.insert("expires".into(), expires.into());
    cookie.insert("secure".into(), secure.into());
    cookie.insert("httpOnly".into(), true.into());
    cookie.insert("path".into(), "/".into());
    let same_site = if secure {
        Value::from("lax")
    } else {
        Value::from(false)
    };
    cookie.insert("sameSite".into(), same_site);
    let mut session = Map::new();
    session.insert("cookie".into(), Value::Object(cookie));
    session.insert("auth_context".into(), auth_context.clone());
    Value::Object(session).to_string()
}

async fn delete_session(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    if !servable_with_cookie(state, parts) {
        return Ok(None);
    }
    let (Some(events), Some(secret)) = (&state.events, cookie_secret()) else {
        return Ok(None);
    };
    // No session: express-session makes a fresh one it does not save (no cookie goes out), and
    // `authenticate("*", ["session"])` refuses the request.
    let refused = || {
        crate::auth_answers::body_passes_parsers(&parts.headers, body)
            .then(|| crate::auth_answers::denied(crate::auth_answers::UNAUTHORIZED))
    };
    let id = match session_cookie_state(&parts.headers, &secret) {
        SessionCookie::Signed(id) => id,
        SessionCookie::Absent | SessionCookie::Unsigned => return Ok(refused()),
        SessionCookie::Unknown => return Ok(None),
    };
    let Ok(mut redis) = events.connection().await else {
        return Ok(None);
    };
    let key = format!("{PREFIX}{id}");
    let stored: Option<String> = match redis::cmd("GET").arg(&key).query_async(&mut redis).await {
        Ok(v) => v,
        Err(err) => {
            eprintln!("rustdusa: delete session: {err}");
            return Ok(None);
        }
    };
    let Some(stored) = stored else {
        // A signed cookie of a session that is not stored (expired, destroyed): the same.
        return Ok(refused());
    };
    let Ok(session) = serde_json::from_str::<Value>(&stored) else {
        return Ok(None);
    };
    // `getAuthContextFromSession` for any actor type, then `allowUnregistered`.
    let Some(context) = session.get("auth_context").and_then(Value::as_object) else {
        return Ok(None);
    };
    if !registered_or_identity(context) {
        return Ok(None);
    }
    let deleted: Result<i64, _> = redis::cmd("DEL").arg(&key).query_async(&mut redis).await;
    if let Err(err) = deleted {
        eprintln!("rustdusa: delete session: {err}");
        return Ok(None);
    }
    let mut res = medusa_http::json(StatusCode::OK, &json!({ "success": true }));
    res.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("connect.sid=; Path=/; Expires=Thu, 01 Jan 1970 00:00:00 GMT"),
    );
    Ok(Some(res))
}

/// What express-session's `getcookie` (with `cookie.parse` 0.7) finds in a request.
enum SessionCookie {
    /// No `connect.sid` (or no `Cookie` header).
    Absent,
    /// A `connect.sid` that is not `s:` and a value signed with the secret: no session id.
    Unsigned,
    /// The session id of a signed cookie.
    Signed(String),
    /// What this port does not read the same way (quotes, escapes JavaScript would keep, several
    /// `Cookie` headers).
    Unknown,
}

fn session_cookie_state(headers: &HeaderMap, secret: &str) -> SessionCookie {
    let mut all = headers.get_all(header::COOKIE).iter();
    let Some(first) = all.next() else {
        return SessionCookie::Absent;
    };
    let (Ok(header), None) = (first.to_str(), all.next()) else {
        return SessionCookie::Unknown;
    };
    // `cookie.parse`: the first pair of a name wins.
    let Some(raw) = header.split(';').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name.trim() == COOKIE).then(|| value.trim())
    }) else {
        return SessionCookie::Absent;
    };
    if raw.contains('"') {
        return SessionCookie::Unknown;
    }
    let Some(value) = decode_uri_component(raw) else {
        return SessionCookie::Unknown;
    };
    match value
        .strip_prefix("s:")
        .and_then(|signed| unsign(signed, secret))
    {
        Some(id) => SessionCookie::Signed(id),
        None => SessionCookie::Unsigned,
    }
}

/// Whether the request's only session cookie is a `connect.sid` not signed with Medusa's
/// `COOKIE_SECRET`: express-session then starts a new session that it neither saves
/// (`saveUninitialized: false`) nor sends back, and `authenticate` goes on to the bearer token,
/// as if no cookie had come.
pub(crate) fn unsigned_session_cookie(headers: &HeaderMap) -> bool {
    cookie_secret()
        .is_some_and(|secret| matches!(session_cookie_state(headers, &secret), SessionCookie::Unsigned))
}

/// The session id of a request's `connect.sid` cookie, signed with `secret`. `None` for anything
/// but one plain, signed cookie value.
#[cfg(test)]
fn session_cookie(headers: &HeaderMap, secret: &str) -> Option<String> {
    match session_cookie_state(headers, secret) {
        SessionCookie::Signed(id) => Some(id),
        _ => None,
    }
}

/// cookie-signature's `unsign`: the value before the last `.` when signing it gives the same.
fn unsign(signed: &str, secret: &str) -> Option<String> {
    let (value, _) = signed.rsplit_once('.')?;
    (sign(value, secret) == signed).then(|| value.to_owned())
}

/// cookie-signature's `sign`: `<value>.<HMAC-SHA256 base64 without trailing "=">`.
fn sign(value: &str, secret: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(value.as_bytes());
    let sig = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    format!("{value}.{}", sig.trim_end_matches('='))
}

/// `uid-safe(24)`: 24 random bytes, base64url without padding.
fn session_id() -> Option<String> {
    let mut b = [0u8; 24];
    getrandom::getrandom(&mut b).ok()?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

/// JavaScript's `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `decodeURIComponent` as `cookie.parse` applies it (only to a value with a `%`). `None` where
/// JavaScript would throw, so the cookie stays Medusa's.
fn decode_uri_component(s: &str) -> Option<String> {
    if !s.contains('%') {
        return Some(s.to_owned());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_as_cookie_signature() {
        // In reference/: node -e 'const s = require("express-session/node_modules/cookie-signature");
        //   console.log(s.sign("abc", "supersecret"));
        //   console.log(require("cookie").serialize("connect.sid", "s:" + s.sign("abc+/", "supersecret")))'
        let signed = sign("abc", "supersecret");
        assert_eq!(signed, "abc.5FkiS7e9udwyOUIqJpOn7DmV+bf562CLELPgSIQEg9E");
        assert_eq!(
            encode_uri_component(&format!("s:{}", sign("abc+/", "supersecret"))),
            "s%3Aabc%2B%2F.lu4chmq9j0kPOdTHxRVv9RivTvura9PhO2YlwHHJsHs"
        );
        assert_eq!(unsign(&signed, "supersecret").unwrap(), "abc");
        assert!(unsign(&signed, "other").is_none());
        assert!(unsign("abc", "supersecret").is_none());
    }

    #[test]
    fn reads_the_signed_cookie() {
        let mut h = HeaderMap::new();
        let value = encode_uri_component(&format!("s:{}", sign("sid1", "k")));
        assert!(value.starts_with("s%3Asid1."));
        h.insert(
            header::COOKIE,
            format!("a=1; {COOKIE}={value}; {COOKIE}=x")
                .parse()
                .unwrap(),
        );
        assert_eq!(session_cookie(&h, "k").unwrap(), "sid1");
        assert!(session_cookie(&h, "j").is_none());
        h.insert(header::COOKIE, "connect.sid=s%3Anone.x".parse().unwrap());
        assert!(session_cookie(&h, "k").is_none());
    }

    #[test]
    fn session_as_connect_redis_stores_it() {
        let context = json!({ "actor_id": "cus_1", "iat": 1 });
        assert_eq!(
            session_json("2026-12-04T10:00:00.000Z", false, &context),
            r#"{"cookie":{"originalMaxAge":36000000,"expires":"2026-12-04T10:00:00.000Z","secure":false,"httpOnly":true,"path":"/","sameSite":false},"auth_context":{"actor_id":"cus_1","iat":1}}"#
        );
        // What `medusa start` stored (production cookie options), but for `expires`.
        assert_eq!(
            session_json("2026-12-05T14:10:56.215Z", true, &context),
            r#"{"cookie":{"originalMaxAge":36000000,"expires":"2026-12-05T14:10:56.215Z","secure":true,"httpOnly":true,"path":"/","sameSite":"lax"},"auth_context":{"actor_id":"cus_1","iat":1}}"#
        );
        assert_eq!(session_id().unwrap().len(), 32);
    }

    #[test]
    fn who_may_have_a_session() {
        let m = |v: Value| v.as_object().unwrap().clone();
        assert!(registered_or_identity(&m(json!({ "actor_id": "cus_1" }))));
        assert!(registered_or_identity(&m(
            json!({ "actor_id": "", "auth_identity_id": "authid_1" })
        )));
        assert!(!registered_or_identity(&m(json!({ "actor_id": "" }))));
        assert!(!registered_or_identity(&m(
            json!({ "actor_id": 5, "auth_identity_id": "a" })
        )));
    }
}
