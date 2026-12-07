//! Who is asking: Medusa's `authenticate` middleware (`@medusajs/framework`), for the cases a
//! ported route answers.
//!
//! Medusa accepts a session cookie, a bearer JWT or, on admin routes, a secret API key. Here only
//! a plain, valid bearer JWT signed with `JWT_SECRET` (HS256, what Medusa issues by default) is
//! recognized. Anything else (a cookie, another scheme or algorithm, an expired or malformed
//! token, a pending MFA challenge) is "not for us": the route forwards the request and Medusa
//! decides, so its 401s and its other auth paths stay its own.

use axum::http::{HeaderMap, header};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

/// The claims of a verified token, Medusa's `req.auth_context`.
pub struct AuthContext {
    pub actor_id: String,
}

/// The authenticated actor of `actor_type` (`customer`, `user`), or `None` when this request's
/// credentials are not a plain valid bearer token for a registered actor of that type.
pub fn bearer(headers: &HeaderMap, secret: Option<&str>, actor_type: &str) -> Option<AuthContext> {
    // A session cookie is checked before the token: leave any request with cookies to Medusa.
    if headers.contains_key(header::COOKIE) {
        return None;
    }
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let mut parts = value.split_ascii_whitespace();
    let (scheme, token) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let claims = verify(token, secret?.as_bytes(), now())?;
    if claims.get("actor_type")?.as_str()? != actor_type {
        return None;
    }
    // A token with MFA pending goes through Medusa's MFA checks; one whose challenge was
    // completed passes `getMfaRequirementError` (no route of Medusa's sets `maxAgeSeconds`).
    if !mfa_passed(&claims) {
        return None;
    }
    let actor_id = claims.get("actor_id")?.as_str()?;
    (!actor_id.is_empty()).then(|| AuthContext {
        actor_id: actor_id.to_owned(),
    })
}

/// Whether a verified token passes the `requireMfa` check of `authenticate`: MFA off
/// (`mfa_enabled` false or absent), or on with a completed challenge (a non-empty
/// `mfa_challenge_completed_at`). Other values are not judged here.
pub(crate) fn mfa_passed(claims: &Value) -> bool {
    match claims.get("mfa_enabled") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::Bool(true)) => claims
            .get("mfa_challenge_completed_at")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        Some(_) => false,
    }
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The claims of an HS256 JWT with a valid signature that has not expired, as `jsonwebtoken`'s
/// `verify` accepts it (`exp` and `nbf` in whole seconds, no leeway).
pub(crate) fn verify(token: &str, secret: &[u8], now: i64) -> Option<Value> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut parts = token.split('.');
    let (head, body, sig) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let header: Value = serde_json::from_slice(&b64.decode(head).ok()?).ok()?;
    if header.get("alg")?.as_str()? != "HS256" {
        return None;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).ok()?;
    mac.update(head.as_bytes());
    mac.update(b".");
    mac.update(body.as_bytes());
    mac.verify_slice(&b64.decode(sig).ok()?).ok()?;

    let claims: Value = serde_json::from_slice(&b64.decode(body).ok()?).ok()?;
    claims.as_object()?;
    // Medusa's tokens always expire; one without a numeric `exp` is left to Medusa.
    let exp = claims.get("exp")?.as_i64()?;
    if now >= exp {
        return None;
    }
    if claims.get("nbf").is_some() {
        return None;
    }
    Some(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    // node -e 'console.log(require("jsonwebtoken").sign({actor_id:"cus_1",actor_type:"customer",
    //   iat:1000,exp:2000},"supersecret"))'
    const TOKEN: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJhY3Rvcl9pZCI6ImN1c18xIiwiYWN0b3JfdHlwZSI6ImN1c3RvbWVyIiwiaWF0IjoxMDAwLCJleHAiOjIwMDB9.SIG";

    fn sign(head_body: &str, secret: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret).unwrap();
        mac.update(head_body.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    fn token() -> String {
        let head_body = TOKEN.rsplit_once('.').unwrap().0;
        format!("{head_body}.{}", sign(head_body, b"supersecret"))
    }

    #[test]
    fn valid_token_gives_claims() {
        let claims = verify(&token(), b"supersecret", 1500).unwrap();
        assert_eq!(claims["actor_id"], "cus_1");
    }

    #[test]
    fn expired_wrong_secret_or_tampered_is_refused() {
        assert!(
            verify(&token(), b"supersecret", 2000).is_none(),
            "expired at exp"
        );
        assert!(verify(&token(), b"other", 1500).is_none());
        assert!(
            verify(TOKEN, b"supersecret", 1500).is_none(),
            "bad signature"
        );
        assert!(verify("a.b", b"supersecret", 1500).is_none());
    }

    #[test]
    fn only_a_plain_bearer_token_of_the_right_actor() {
        let far = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJhY3Rvcl9pZCI6ImN1c18xIiwiYWN0b3JfdHlwZSI6ImN1c3RvbWVyIiwiaWF0IjoxMDAwLCJleHAiOjk5OTk5OTk5OTl9";
        let tok = format!("{far}.{}", sign(far, b"s"));
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {tok}").parse().unwrap(),
        );
        assert_eq!(bearer(&h, Some("s"), "customer").unwrap().actor_id, "cus_1");
        assert!(bearer(&h, Some("s"), "user").is_none(), "wrong actor type");
        assert!(
            bearer(&h, None, "customer").is_none(),
            "no secret configured"
        );
        h.insert(header::COOKIE, "connect.sid=x".parse().unwrap());
        assert!(
            bearer(&h, Some("s"), "customer").is_none(),
            "cookies go to Medusa"
        );
    }
}
