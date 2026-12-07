//! Medusa's RBAC routes (`@medusajs/medusa/dist/api/rbac`, and
//! `api/admin/users/[id]/roles`, `[role_id]`) on a Medusa without the RBAC module.
//!
//! Every one of their route files ends with
//! `defineFileConfig({ isDisabled: () => !MedusaModule.isInstalled(Modules.RBAC) })`. The RBAC
//! module is not a default module: it is installed by naming `@medusajs/medusa/rbac` in
//! `medusa-config`'s `modules`, or on Medusa Cloud (`EXECUTION_CONTEXT=medusa-cloud`) when the
//! license (`MEDUSA_LICENSE_KEY`) carries the `rbac` feature (`utils/dist/common/define-config.js`).
//! Without it the loader skips the route files and their middlewares (`framework/dist/http/
//! router.js`, `#isRouteFileDisabled`), so nothing answers these paths; what a request meets is:
//!
//! 1. the body parsers, for every path (`json`, `text`, `urlencoded`): a malformed JSON body is a
//!    `400` before anything else;
//! 2. the namespace's authentication: `/admin` takes `authenticate("user", ["bearer", "session",
//!    "api-key"])`, `/rbac` takes `authenticate(http.rbacActorTypes ?? ["user"], ["bearer",
//!    "session"])`. No route matches, so none opted out: a request without credentials is Medusa's
//!    `401`. The CORS middlewares find no route either and add nothing;
//! 3. Express's final handler (`finalhandler` 2.1.1): `404` with an HTML page
//!    `Cannot <METHOD> <pathname>` (the pathname through `encodeurl` and `escape-html`), with
//!    `Content-Security-Policy: default-src 'none'` and `X-Content-Type-Options: nosniff`, and the
//!    `X-Frame-Options: SAMEORIGIN` Medusa sets on every answer. No ETag, no `Vary`.
//!
//! Served here: that `404`, for the 28 endpoints' methods, when [`crate::admin::admin_user`]
//! accepts the request (a plain valid bearer token of a `user`, no cookie, no `Origin`,
//! `If-None-Match` or locale header, and no `rbac_role` table: the same check that sends every
//! ported admin route to Medusa once the RBAC module is installed), the path has only characters
//! `encodeurl` and `escape-html` leave as they are, and the body is empty or a JSON object sent
//! as `application/json` (which the JSON parser accepts). Left to Medusa: every request with the
//! RBAC module installed (the real routes: roles, policies, assignments, permissions), its 401s,
//! sessions, secret API keys, other bodies (its parser errors) and a deployment whose
//! `http.rbacActorTypes` is not the default (`["user"]`).

use crate::{Shared, admin, auth_routes, medusa_http};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header, request::Parts},
    response::Response,
};

/// body-parser's default `limit` (`100kb`): a larger JSON body is Medusa's `413`.
const BODY_LIMIT: usize = 100 * 1024;

/// The methods Medusa's route files would export for a path, and so the methods this answers on
/// it (every other method is forwarded, as for any path this port does not know).
fn methods_for(route: &str) -> &'static [Method] {
    const GET: &[Method] = &[Method::GET];
    const GET_POST: &[Method] = &[Method::GET, Method::POST];
    const DELETE: &[Method] = &[Method::DELETE];
    const ALL: &[Method] = &[Method::GET, Method::POST, Method::DELETE];
    match route {
        "me/permissions" | "policies/assignable" | "roles/assignable" | "policies/roles" => GET,
        "policies" | "roles" => GET_POST,
        "policies/one" | "roles/one" | "roles/policies" | "roles/users" | "roles/assignments"
        | "users/roles" => ALL,
        "roles/policy" | "users/role" => DELETE,
        _ => &[],
    }
}

/// A handler for one route shape (the keys of [`methods_for`]).
pub fn route(
    shape: &'static str,
) -> impl Fn(State<Shared>, Request<Body>) -> std::pin::Pin<Box<dyn Future<Output = Response> + Send>>
+ Clone
+ Send
+ Sync
+ 'static {
    move |State(state), req| Box::pin(disabled(state, req, shape))
}

async fn disabled(state: Shared, req: Request<Body>, shape: &'static str) -> Response {
    if !methods_for(shape).contains(req.method()) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "rbac route", |state, parts, body| async move {
        Ok(not_installed(&state, &parts, &body).await)
    })
    .await
}

/// Express's `404` for a path no route answers, when this request would reach it.
async fn not_installed(state: &Shared, parts: &Parts, body: &Bytes) -> Option<Response> {
    if parts.headers.contains_key(header::CONTENT_ENCODING) || !body_parses(parts, body) {
        return None;
    }
    let path = parts.uri.path();
    if !path.bytes().all(plain_byte) {
        return None;
    }
    admin::admin_user(state, &parts.headers).await?;
    Some(cannot(parts.method.as_str(), path))
}

/// Whether Medusa's body parsers take this body without an error: no body at all, or a JSON
/// object within the size limit sent as JSON.
fn body_parses(parts: &Parts, body: &[u8]) -> bool {
    body.is_empty()
        || (body.len() <= BODY_LIMIT && crate::admin::writes::object_body(parts, body).is_some())
}

/// Bytes `encodeurl` and `escape-html` both leave as they are (a conservative subset).
fn plain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~')
}

/// `finalhandler`'s answer to a request no route took: `Cannot <METHOD> <pathname>` in its HTML
/// page. `path` must need no escaping ([`plain_byte`]).
pub(crate) fn cannot(method: &str, path: &str) -> Response {
    let mut res = Response::new(Body::from(page(method, path)));
    *res.status_mut() = StatusCode::NOT_FOUND;
    let h = res.headers_mut();
    h.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    h.insert(
        "content-security-policy",
        HeaderValue::from_static("default-src 'none'"),
    );
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if medusa_http::mark_served() {
        h.insert("x-rustdusa-served", HeaderValue::from_static("1"));
    }
    res
}

/// `finalhandler`'s `createHtmlDocument("Cannot <METHOD> <path>")`.
fn page(method: &str, path: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <title>Error</title>\n</head>\n<body>\n<pre>Cannot {method} {path}</pre>\n</body>\n</html>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cannot_matches_finalhandler() {
        // The recorded body of `zzzzzzz-auth-users-061-admin-roles`.
        assert_eq!(
            page("GET", "/admin/users/user_01/roles"),
            "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n\
             </head>\n<body>\n<pre>Cannot GET /admin/users/user_01/roles</pre>\n</body>\n</html>\n"
        );
        let res = cannot("GET", "/rbac/roles");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            res.headers()["content-security-policy"],
            "default-src 'none'"
        );
    }

    #[test]
    fn methods_cover_the_28_endpoints() {
        let shapes = [
            "me/permissions",
            "policies",
            "policies/one",
            "policies/roles",
            "policies/assignable",
            "roles",
            "roles/one",
            "roles/assignable",
            "roles/policies",
            "roles/policy",
            "roles/users",
            "roles/assignments",
            "users/roles",
            "users/role",
        ];
        let n: usize = shapes.iter().map(|s| methods_for(s).len()).sum();
        assert_eq!(n, 28);
    }
}
