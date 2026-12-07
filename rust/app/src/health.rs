//! `GET /health`, as `medusa start` answers it (`@medusajs/medusa/dist/commands/start.js`):
//!
//! ```js
//! app.get("/health", (_, res) => { res.status(200).send("OK") })
//! ```
//!
//! registered after every loader, so the request goes through the app-wide middlewares only: the
//! security headers (`X-Content-Type-Options`, `X-Frame-Options`, `Content-Security-Policy`),
//! express-session, and no CORS (that runs on `/store`, `/admin` and `/auth`). Express's
//! `res.send` of a string adds `text/html` and its weak ETag.
//!
//! It is what load balancers, `rust-anything app replay --ready` and the scenario checker poll
//! before the first request: without it rustdusa is not "up" unless Medusa is (ADR-014).
//!
//! Left to Medusa: a session cookie signed with its secret (express-session reads the session
//! and, with `resave`, stores it again), `If-None-Match` (Express's 304), `Origin` and a locale
//! ([`medusa_http::needs_medusa`]), and every method but GET (Express answers HEAD from the GET
//! route; the others are its 404).

use crate::{Shared, auth_session, medusa_http};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    response::Response,
};

pub async fn health(State(state): State<Shared>, req: Request<Body>) -> Response {
    let headers = req.headers();
    let cookie_ok =
        !headers.contains_key(header::COOKIE) || auth_session::unsigned_session_cookie(headers);
    if !state.ported || medusa_http::needs_medusa(headers) || !cookie_ok {
        return state.upstream.forward(req).await;
    }
    answer()
}

/// `res.status(200).send("OK")` behind Medusa's security headers, without CORS.
fn answer() -> Response {
    let mut res = medusa_http::html(StatusCode::OK, "OK");
    let h = res.headers_mut();
    h.remove(header::VARY);
    h.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    res
}

#[cfg(test)]
mod tests {
    #[test]
    fn answers_ok_as_express_sends_it() {
        let res = super::answer();
        assert_eq!(res.status(), 200);
        let h = res.headers();
        assert_eq!(h["content-type"], "text/html; charset=utf-8");
        assert_eq!(h["etag"], "W/\"2-nOO9QiTIwXgNtWtBJezz8kv3SLc\"");
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert!(h.get("vary").is_none());
        assert!(h.get("access-control-allow-credentials").is_none());
    }
}
