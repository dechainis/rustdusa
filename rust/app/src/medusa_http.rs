//! What a Medusa Store API JSON answer looks like on the wire: the headers its HTTP stack adds and
//! Express's weak ETag. Ported routes answer through [`json`] so they cannot drift from it.

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use base64::Engine;
use sha1::{Digest, Sha1};

/// A JSON answer as Medusa (Express `res.json`) sends it.
pub fn json(status: StatusCode, value: &serde_json::Value) -> Response {
    let body = serde_json::to_vec(value).expect("json");
    answer(status, body, "application/json; charset=utf-8")
}

/// A plain text answer as Express's `res.sendStatus` sends it (`201 Created`).
pub fn text(status: StatusCode, body: &str) -> Response {
    answer(
        status,
        body.as_bytes().to_vec(),
        "text/plain; charset=utf-8",
    )
}

/// A string answer as Express's `res.send` sends it (`text/html`).
pub fn html(status: StatusCode, body: &str) -> Response {
    answer(status, body.as_bytes().to_vec(), "text/html; charset=utf-8")
}

fn answer(status: StatusCode, body: Vec<u8>, content_type: &'static str) -> Response {
    let mut res = Response::new(Body::from(body.clone()));
    *res.status_mut() = status;
    let h = res.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    h.insert(
        "content-security-policy",
        HeaderValue::from_static("frame-ancestors 'self'"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Origin"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(
        header::ETAG,
        HeaderValue::from_str(&etag(&body)).expect("etag"),
    );
    if mark_served() {
        h.insert("x-rustdusa-served", HeaderValue::from_static("1"));
    }
    res
}

/// With `RUSTDUSA_MARK=1` (the scenario checker sets it), answers built here carry
/// `x-rustdusa-served: 1`, so a check can tell them from forwarded ones. Off otherwise: Medusa
/// sends no such header.
pub(crate) fn mark_served() -> bool {
    static MARK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MARK.get_or_init(|| std::env::var("RUSTDUSA_MARK").as_deref() == Ok("1"))
}

/// Medusa's error answer for a missing record: `{"type":"not_found","message":...}` with a 404.
pub fn not_found(message: String) -> Response {
    json(
        StatusCode::NOT_FOUND,
        &serde_json::json!({ "type": "not_found", "message": message }),
    )
}

/// Express's default weak ETag: `W/"<length in hex>-<first 27 chars of base64 sha1>"`.
pub fn etag(body: &[u8]) -> String {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha1::digest(body));
    format!("W/\"{:x}-{}\"", body.len(), &hash[..27])
}

/// Requests a ported route leaves to Medusa whatever their path: CORS (`Origin`), conditional
/// requests (`If-None-Match`, answered 304 by Express) and a requested locale (translations).
pub fn needs_medusa(headers: &HeaderMap) -> bool {
    headers.contains_key(header::ORIGIN)
        || headers.contains_key(header::IF_NONE_MATCH)
        || headers.contains_key("x-medusa-locale")
}

/// Whether the request carries express-session's cookie. Medusa then loads the session, moves its
/// expiry and stores it again in Redis (`resave: true`) on every request, whatever the route: a
/// request answered here would not, and the session would expire early. Such requests go to
/// Medusa (see `rust/research/auth.md`).
pub fn has_session_cookie(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .any(|c| c.trim_start().starts_with("connect.sid="))
}

/// Medusa serializes dates with `Date.toISOString()`: milliseconds, truncated, in UTC.
pub fn iso(ts: chrono::DateTime<chrono::Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etag_matches_express() {
        // node -e 'console.log(require("etag")(JSON.stringify({a:1}), { weak: true }))'
        assert_eq!(etag(br#"{"a":1}"#), "W/\"7-n4nHQM60bXQYySSnisV5QdXpZSA\"");
    }

    #[test]
    fn iso_truncates_like_postgres_date() {
        // node: require("postgres-date")("2026-11-14 00:48:55.036999+00").toISOString()
        let ts = chrono::DateTime::parse_from_rfc3339("2026-11-14T00:48:55.036999Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(iso(ts), "2026-11-14T00:48:55.036Z");
    }
}
