//! The admin user routes added in Medusa 2.20 and the user's own update
//! (`@medusajs/medusa/dist/api/admin/users`). Notes: `rust/research/auth-verification.md`.
//!
//! - `GET /admin/users/:id/auth-providers`: the providers of the auth identities whose
//!   `app_metadata.user_id` is the id (`{ providers: ["emailpass"] }`, `[]` for an unknown id;
//!   the route checks no user).
//! - `POST /admin/users/:id/reset-password`: `404 User with id: <id> was not found`, or
//!   `generateResetPasswordTokenWorkflow` for the user's email with the `emailpass` provider and
//!   the `user` actor (the same token row and `auth.password_reset` event as
//!   `POST /auth/user/emailpass/reset-password`, see `auth_reset.rs`), answering `{ token }`.
//! - `POST /admin/users/me`: `updateUsersWorkflow` on the token's own user, then the refetch:
//!   what `POST /admin/users/:id` does (`users_writes.rs`) without the `user:update` permission
//!   check (RBAC is not installed on a plain Medusa, and these routes forward when it is).
//!
//! Answered for a plain admin bearer token ([`crate::admin_customers::admin_actor`]), no cookie;
//! the two `:id` routes take no query (they have no validator, but this port does not judge
//! one). Left to Medusa: a user whose email has no live `emailpass` identity (the workflow's step
//! throws), identities with several providers (their order), and everything `users_writes.rs`
//! leaves to it on an update. The role routes (`/admin/users/:id/roles`) are RBAC's, behind its
//! feature flag (a plain Medusa answers Express's 404): forwarded.

use crate::{
    Shared, admin::users_writes, admin_customers::admin_actor, auth_reset, auth_routes,
    medusa_http, store::is_id,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Value, json};

/// The admin of a request to one of the `:id` routes: no cookie, no query.
fn admin(state: &Shared, parts: &Parts) -> Option<String> {
    if parts.headers.contains_key(header::COOKIE) || parts.uri.query().is_some() {
        return None;
    }
    admin_actor(state, &parts.headers).map(|a| a.actor_id)
}

/// `GET /admin/users/:id/auth-providers`.
pub async fn auth_providers(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(
        state,
        req,
        "admin user auth providers",
        |state, parts, body| async move {
            // The route has no query validator: Express parses the query and nothing reads it.
            if !body.is_empty()
                || !is_id(&id)
                || parts.headers.contains_key(header::COOKIE)
                || admin_actor(&state, &parts.headers).is_none()
            {
                return Ok(None);
            }
            // `query.graph({ entity: "auth_identity", filters: { app_metadata: { user_id } } })`:
            // live identities and their live provider identities.
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "select a.id, p.provider from auth_identity a \
             left join provider_identity p on p.auth_identity_id = a.id and p.deleted_at is null \
             where a.app_metadata->>'user_id' = $1 and a.deleted_at is null",
            )
            .bind(&id)
            .fetch_all(&state.db)
            .await?;
            // Several identities or providers come back in an order this port does not choose.
            if rows.len() > 1 {
                return Ok(None);
            }
            let providers: Vec<Value> = rows
                .into_iter()
                .filter_map(|(_, provider)| provider.map(Value::String))
                .collect();
            Ok(Some(medusa_http::json(
                StatusCode::OK,
                &json!({ "providers": providers }),
            )))
        },
    )
    .await
}

/// `POST /admin/users/:id/reset-password`.
pub async fn reset_password(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(
        state,
        req,
        "admin user reset password",
        |state, parts, body| async move {
            // The route reads no body, but Express's JSON parser refuses one that is not an object.
            if !auth_routes::empty_or_object(&parts, &body)
                || !is_id(&id)
                || admin(&state, &parts).is_none()
                || state.events.is_none()
            {
                return Ok(None);
            }
            let email: Option<String> = sqlx::query_scalar(
                "select email from \"user\" where id = $1 and deleted_at is null",
            )
            .bind(&id)
            .fetch_optional(&state.db)
            .await?;
            let Some(email) = email else {
                return Ok(Some(medusa_http::json(
                    StatusCode::NOT_FOUND,
                    &json!({
                        "type": "not_found",
                        "message": format!("User with id: {id} was not found"),
                    }),
                )));
            };
            Ok(
                match auth_reset::issue(&state, &email, "user", json!({})).await? {
                    auth_reset::Issued::Token(token) => Some(medusa_http::json(
                        StatusCode::OK,
                        &json!({ "token": token }),
                    )),
                    auth_reset::Issued::NoIdentity | auth_reset::Issued::Declined => None,
                },
            )
        },
    )
    .await
}

/// `POST /admin/users/me`: the update of `POST /admin/users/:id` on the token's own user.
pub async fn update_me(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "admin update me",
        |state, parts, body| async move {
            let Some(me) = admin_actor(&state, &parts.headers) else {
                return Ok(None);
            };
            users_writes::update_user(&state, &parts, &body, &me.actor_id).await
        },
    )
    .await
}
