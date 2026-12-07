//! Admin API writes of users and invites, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/{users,invites}`, the workflows of
//! `@medusajs/core-flows/{user,invite}` and the user module). Notes:
//! `rust/research/admin-customer-writes.md`.
//!
//! - `POST /admin/users/:id`: `updateUsersWorkflow` (names, avatar, metadata merged);
//!   `user.user.updated` when a value changes, `user.updated` always.
//! - `DELETE /admin/users/:id`: `400 not_allowed` for the user itself; another user is soft
//!   deleted (`user.user.deleted`, `user.deleted`) and its auth identity, when it has no other
//!   actor, deleted with its provider identities (`auth.auth-identity.deleted`).
//! - `GET /admin/invites`, `GET /admin/invites/:id`: the plain list and retrieve (the token is
//!   only redacted when the RBAC module is installed, which a plain Medusa does not do).
//! - `POST /admin/invites`: `createInvitesWorkflow`: the invite with a token signed like the user
//!   module's `generateToken` (`{ id, email }`, HS256 with the JWT secret, expiring in a day, a
//!   random v4 `jti`) and `expires_at` a day from now; `user.invite.created`,
//!   `user.user.invite.token_generated` (action `token_generated`), `invite.created`.
//! - `POST /admin/invites/:id/resend`: `refreshInviteTokensWorkflow`: a new token and expiry;
//!   `user.invite.updated`, `user.user.invite.token_generated` (action `created`), `invite.resent`.
//! - `DELETE /admin/invites/:id`: soft deleted; `user.invite.deleted`, `invite.deleted`.
//! - `POST /admin/invites/accept?token=`: `acceptInviteWorkflow` with an unregistered `user`
//!   token: the user created (`user.user.created`, `user.created`), `app_metadata.user_id` set on
//!   the auth identity (no event), the invite soft deleted (`user.invite.deleted`, still
//!   `accepted: false`), `invite.accepted`; the answer is the created user, every column.
//!
//! Answered for a plain admin bearer token ([`crate::admin_customers::admin_actor`]) with Medusa's
//! bus configured, and only `fields` in the query. This assumes the user module's default
//! options (`jwt_secret` is `http.jwtSecret`, no `http.jwtOptions`, no `valid_duration`) and no
//! RBAC module (checked: the admin routes forward when its table exists). The errors that write
//! nothing are answered too: a missing user on update (`404 User with id "<id>" not found`), a
//! missing user or invite on delete (`200`, only the workflow's `user.deleted` / `invite.deleted`),
//! a missing invite on resend (`400 The following invites do not exist`), an invite for a live
//! user's email (`400 User account for following email(s) already exist`), and the accept route's
//! `401` without credentials. Left to Medusa: the other errors a workflow raises (an email taken
//! by a live invite, an invalid or rotated token, an identity already linked), roles on an
//! invite, `null` or `{}` metadata on an update, a user whose identity has another actor or who
//! has rows in the
//! user's link tables, and an accept whose token or identity this port would not read alike.

use super::{NotFound, Resource};
use crate::{
    Shared,
    admin_customers::writes::{answer, bare_prelude, prelude, read},
    auth_reset, auth_routes,
    fields::Node,
    medusa_http,
    store::{
        customer_writes::{
            Published, merged, metadata, now, object_body, stored_metadata, text, update_metadata,
        },
        is_id, new_id, plain_query, reply,
    },
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

const USER_CONFIG: &str = "admin/users#retrieveTransformQueryConfig";
const INVITE_CONFIG: &str = "admin/invites#retrieveTransformQueryConfig";

/// The user module's `DEFAULT_VALID_INVITE_DURATION_SECONDS`.
const INVITE_SECONDS: i64 = 60 * 60 * 24;

pub const INVITES: Resource = Resource {
    module: "user",
    entity: "Invite",
    list_key: "invites",
    one_key: "invite",
    list_config: "admin/invites#listTransformQueryConfig",
    one_config: INVITE_CONFIG,
    default_limit: 50,
    not_found: NotFound::Message("Invite with id: ", " was not found"),
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};

// ---------------------------------------------------------------------------------------------
// Users

/// `GET`, `POST` and `DELETE /admin/users/:id`.
pub async fn user(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::retrieve(state, id, req, &super::users::USERS).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "admin update user",
            |state, parts, body| async move { update_user(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "admin delete user",
            |state, parts, body| async move { delete_user(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// The text columns `AdminUpdateUser` takes.
const USER_TEXT: [&str; 3] = ["first_name", "last_name", "avatar_url"];

async fn user_answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    answer(
        state,
        parts,
        format!("/admin/users/{id}"),
        "user",
        "user",
        "User",
        id,
        node,
        |u| json!({ "user": u }),
    )
    .await
}

pub(crate) async fn update_user(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(body) = object_body(&parts.headers, body) else {
        return Ok(None);
    };
    let mut set = Vec::new();
    let mut meta = None;
    for (key, value) in &body {
        if key == "metadata" {
            meta = Some(update_metadata(value));
        } else {
            match USER_TEXT.into_iter().find(|c| c == key) {
                Some(column) => set.push((column, text(value))),
                None => return Ok(None),
            }
        }
    }
    let (Some(meta), Some(set)) = (
        meta.map_or(Some(None), |m| m.map(Some)),
        set.into_iter()
            .map(|(c, v)| v.map(|v| (c, v)))
            .collect::<Option<Vec<_>>>(),
    ) else {
        return Ok(None);
    };
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = prelude(state, parts, USER_CONFIG, &[]) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row = sqlx::query(
        "select first_name, last_name, avatar_url, metadata from \"user\" \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    // A missing user: the internal service's update throws its 404 (nothing written).
    let Some(row) = row else {
        return Ok(Some(medusa_http::json(
            StatusCode::NOT_FOUND,
            &json!({
                "type": "not_found",
                "message": format!("User with id \"{id}\" not found"),
            }),
        )));
    };
    if read(&state.db, "user", "User", id, &admin.node)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let mut columns: Vec<(&str, Option<String>)> = USER_TEXT
        .into_iter()
        .map(|c| (c, row.get::<Option<String>, _>(c)))
        .collect();
    let Some(stored) = stored_metadata(row.get("metadata")) else {
        return Ok(None);
    };
    let mut changed = false;
    for (column, value) in set {
        let slot = columns
            .iter_mut()
            .find(|(c, _)| *c == column)
            .expect("known column");
        changed |= slot.1 != value;
        slot.1 = value;
    }
    let mut metadata = stored.clone();
    if let Some(new) = &meta {
        let m = merged(&stored, new);
        changed |= stored.as_ref() != Some(&m);
        metadata = Some(m);
    }
    let mut published = Published::of("user");
    if changed {
        let value = |name: &str| {
            columns
                .iter()
                .find(|(c, _)| *c == name)
                .and_then(|(_, v)| v.clone())
        };
        sqlx::query(
            "update \"user\" set first_name = $2, last_name = $3, avatar_url = $4, metadata = $5, \
               updated_at = $6 where id = $1",
        )
        .bind(id)
        .bind(value("first_name"))
        .bind(value("last_name"))
        .bind(value("avatar_url"))
        .bind(metadata.map(Value::Object))
        .bind(now())
        .execute(&mut *tx)
        .await?;
        published.module("user.user.updated", "user", "updated", id);
    }
    tx.commit().await?;
    published.workflow("user.updated", id);
    published
        .emit(admin.events, &format!("user {id} updated"))
        .await;
    user_answer(state, parts, id, &admin.node).await
}

/// The tables that hold a user id (the RBAC link and the settings module's rows): a user with a
/// row in one of them is left to Medusa (`removeRemoteLinkStep`).
const USER_LINKS: [&str; 4] = [
    "user_rbac_role",
    "user_preference",
    "view_configuration",
    "layout_configuration",
];

async fn delete_user(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = bare_prelude(state, parts, body) else {
        return Ok(None);
    };
    if admin.actor == id {
        return Ok(Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "not_allowed", "message": "A user cannot delete itself" }),
        )));
    }
    let mut tx = state.db.begin().await?;
    let live: Option<String> = sqlx::query_scalar(
        "select id from \"user\" where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    for table in USER_LINKS {
        let linked: Option<bool> = sqlx::query_scalar(&format!(
            "select exists(select 1 from \"{table}\" where user_id = $1) \
             where to_regclass('public.{table}') is not null"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .or_else(|_| Ok::<_, sqlx::Error>(Some(true)))?;
        if linked == Some(true) {
            return Ok(None);
        }
    }
    // The auth identity whose `app_metadata.user_id` is this user: deleted (provider identities
    // with it) unless another actor uses it, which is left to Medusa.
    let identities: Vec<(String, Option<Value>)> = sqlx::query_as(
        "select id, app_metadata from auth_identity where app_metadata->>'user_id' = $1",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let identity = match identities.as_slice() {
        [] => None,
        [(identity, app)] => {
            let others = app
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|m| m.iter().any(|(k, v)| k != "user_id" && !v.is_null()));
            if others {
                return Ok(None);
            }
            Some(identity.clone())
        }
        _ => return Ok(None),
    };
    // A user that is not there (or already deleted): `softDeleteUsers` deletes nothing and no
    // module event; the workflow's `user.deleted` is still published, and the answer is the same.
    let Some(_) = live else {
        if identity.is_some() {
            return Ok(None);
        }
        drop(tx);
        let mut published = Published::of("user");
        published.workflow("user.deleted", id);
        published
            .emit(admin.events, &format!("user {id} deleted (none)"))
            .await;
        return Ok(reply(
            StatusCode::OK,
            json!({ "id": id, "object": "user", "deleted": true }),
        ));
    };
    let now = now();
    sqlx::query("update \"user\" set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    if let Some(identity) = &identity {
        sqlx::query("delete from auth_identity where id = $1")
            .bind(identity)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;

    let mut published = Published::of("user");
    published.module("user.user.deleted", "user", "deleted", id);
    published.workflow("user.deleted", id);
    if let Some(identity) = &identity {
        published.module_of(
            "auth",
            "auth.auth-identity.deleted",
            "auth_identity",
            "deleted",
            identity,
        );
    }
    published
        .emit(admin.events, &format!("user {id} deleted"))
        .await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "user", "deleted": true }),
    ))
}

// ---------------------------------------------------------------------------------------------
// Invites

/// `GET` and `POST /admin/invites`.
pub async fn invites(State(state): State<Shared>, req: Request<Body>) -> Response {
    if req.method() == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "admin create invite",
            |state, parts, body| async move { create_invite(&state, &parts, &body).await },
        )
        .await;
    }
    if req.method() == Method::GET {
        return super::list(state, req, &INVITES).await;
    }
    state.upstream.forward(req).await
}

/// `GET` and `DELETE /admin/invites/:id`.
pub async fn invite(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::retrieve(state, id, req, &INVITES).await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "admin delete invite",
            |state, parts, body| async move { delete_invite(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// `POST /admin/invites/:id/resend`.
pub async fn resend(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(
        state,
        req,
        "admin resend invite",
        |state, parts, body| async move { resend_invite(&state, &parts, &body, &id).await },
    )
    .await
}

async fn invite_answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    answer(
        state,
        parts,
        format!("/admin/invites/{id}"),
        "invite",
        "user",
        "Invite",
        id,
        node,
        |i| json!({ "invite": i }),
    )
    .await
}

/// The user module's `generateToken({ id, email })`: `jsonwebtoken.sign` with HS256, the
/// payload's keys, then `iat`, `exp` a day later and a v4 `jti`. With the expiry the invite
/// stores: `Date.now()` plus a day, in milliseconds.
fn invite_token(
    secret: &str,
    id: &str,
    email: &str,
) -> Option<(String, chrono::DateTime<chrono::Utc>)> {
    let now = now();
    let iat = now.timestamp();
    let mut claims = Map::new();
    claims.insert("id".into(), id.into());
    claims.insert("email".into(), email.into());
    claims.insert("iat".into(), iat.into());
    claims.insert("exp".into(), (iat + INVITE_SECONDS).into());
    claims.insert("jti".into(), auth_reset::uuid_v4()?.into());
    let token = auth_routes::sign(&claims, secret.as_bytes())?;
    Some((token, now + chrono::Duration::seconds(INVITE_SECONDS)))
}

/// The body of `AdminCreateInvite` this port takes: an email (any string, as zod's `string()`)
/// and metadata (an object or `null`). Roles go to Medusa.
fn invite_body(body: &Map<String, Value>) -> Option<(String, Option<Map<String, Value>>)> {
    let mut email = None;
    let mut meta = None;
    for (key, value) in body {
        match key.as_str() {
            "email" => email = Some(text(value)??),
            "metadata" if value.is_null() => {}
            "metadata" => meta = Some(metadata(value)?),
            _ => return None,
        }
    }
    Some((email?, meta))
}

async fn create_invite(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some((email, meta)) = object_body(&parts.headers, body).and_then(|b| invite_body(&b))
    else {
        return Ok(None);
    };
    let (Some(admin), Some(secret)) = (
        prelude(state, parts, INVITE_CONFIG, &[]),
        state.jwt_secret.as_deref(),
    ) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    // A user with this email is the module's 400; a live invite with it, the unique index's.
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from \"user\" where email = $1 and deleted_at is null) \
           or exists(select 1 from invite where email = $1 and deleted_at is null)",
    )
    .bind(&email)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        // `createInvites_`: a live user with the email is the module's 400 (nothing written); a
        // live invite with it, the unique index's error, left to Medusa.
        let user: bool = sqlx::query_scalar(
            "select exists(select 1 from \"user\" where email = $1 and deleted_at is null)",
        )
        .bind(&email)
        .fetch_one(&mut *tx)
        .await?;
        if !user {
            return Ok(None);
        }
        return Ok(Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "invalid_data",
                "message": format!("User account for following email(s) already exist: {email}"),
            }),
        )));
    }
    let id = new_id("invite");
    let Some((token, expires_at)) = invite_token(secret, &id, &email) else {
        return Ok(None);
    };
    sqlx::query(
        "insert into invite (id, email, accepted, token, expires_at, metadata, created_at, \
           updated_at) values ($1, $2, false, $3, $4, $5, $6, $6)",
    )
    .bind(&id)
    .bind(&email)
    .bind(&token)
    .bind(expires_at)
    .bind(meta.map(Value::Object))
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut published = Published::of("user");
    published.module("user.invite.created", "invite", "created", &id);
    published.module(
        "user.user.invite.token_generated",
        "invite",
        "token_generated",
        &id,
    );
    published.workflow("invite.created", &id);
    published
        .emit(admin.events, &format!("invite {id} created"))
        .await;
    invite_answer(state, parts, &id, &admin.node).await
}

async fn resend_invite(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !body.is_empty() || !is_id(id) {
        return Ok(None);
    }
    let (Some(admin), Some(secret)) = (
        prelude(state, parts, INVITE_CONFIG, &[]),
        state.jwt_secret.as_deref(),
    ) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let email: Option<String> = sqlx::query_scalar(
        "select email from invite where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    // A missing invite: `refreshInviteTokens_` throws its 400 before writing.
    let Some(email) = email else {
        return Ok(Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "invalid_data",
                "message": format!("The following invites do not exist: {id}"),
            }),
        )));
    };
    if read(&state.db, "user", "Invite", id, &admin.node)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let Some((token, expires_at)) = invite_token(secret, id, &email) else {
        return Ok(None);
    };
    sqlx::query("update invite set token = $2, expires_at = $3, updated_at = $4 where id = $1")
        .bind(id)
        .bind(&token)
        .bind(expires_at)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut published = Published::of("user");
    published.module("user.invite.updated", "invite", "updated", id);
    published.module("user.user.invite.token_generated", "invite", "created", id);
    published.workflow("invite.resent", id);
    published
        .emit(admin.events, &format!("invite {id} resent"))
        .await;
    invite_answer(state, parts, id, &admin.node).await
}

async fn delete_invite(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(admin) = bare_prelude(state, parts, body) else {
        return Ok(None);
    };
    let deleted = sqlx::query(
        "update invite set deleted_at = $2, updated_at = $2 where id = $1 and deleted_at is null",
    )
    .bind(id)
    .bind(now())
    .execute(&state.db)
    .await?;
    // `softDeleteInvites` of a missing id deletes nothing and publishes no module event; the
    // workflow's `invite.deleted` still goes out and the answer is the same.
    let mut published = Published::of("user");
    if deleted.rows_affected() == 1 {
        published.module("user.invite.deleted", "invite", "deleted", id);
    }
    published.workflow("invite.deleted", id);
    published
        .emit(admin.events, &format!("invite {id} deleted"))
        .await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "invite", "deleted": true }),
    ))
}

/// `POST /admin/invites/accept?token=<invite token>` with the token of a registration
/// (`authenticate("user", ["session", "bearer"], { allowUnregistered: true })`).
pub async fn accept(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "admin accept invite",
        |state, parts, body| async move { accept_invite(&state, &parts, &body).await },
    )
    .await
}

/// The auth identity of an unregistered `user` token: no actor, no MFA.
fn registration(state: &Shared, parts: &Parts) -> Option<String> {
    if parts.headers.contains_key(header::COOKIE) || medusa_http::needs_medusa(&parts.headers) {
        return None;
    }
    let claims = auth_routes::bearer_claims(&parts.headers, state.jwt_secret.as_deref())?;
    let actorless = matches!(
        claims.get("actor_id").map(Value::as_str),
        None | Some(Some(""))
    );
    let no_mfa = claims
        .get("mfa_enabled")
        .is_none_or(|v| v.is_null() || v == &Value::Bool(false));
    let identity = claims.get("auth_identity_id")?.as_str()?;
    (claims.get("actor_type")?.as_str()? == "user" && actorless && no_mfa && is_id(identity))
        .then(|| identity.to_owned())
}

async fn accept_invite(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    // The route's own `authenticate`: no credentials at all is its plain 401 (after the body
    // parsers, which take an empty body or a JSON one).
    let parsed = body.is_empty()
        || (auth_routes::is_json(&parts.headers) && serde_json::from_slice::<Value>(body).is_ok());
    if state.ported
        && parsed
        && !parts.headers.contains_key(header::AUTHORIZATION)
        && !parts.headers.contains_key(header::COOKIE)
        && !medusa_http::needs_medusa(&parts.headers)
    {
        return Ok(Some(medusa_http::json(
            StatusCode::UNAUTHORIZED,
            &json!({ "message": "Unauthorized" }),
        )));
    }
    let (Some(events), Some(secret), true) = (
        state.events.as_ref(),
        state.jwt_secret.as_deref(),
        state.ported && crate::admin::rbac_absent(),
    ) else {
        return Ok(None);
    };
    // The query: the token alone (`fields` is validated but unused; left to Medusa).
    let Some(token) = plain_query(parts.uri.query()).and_then(|mut q| {
        let token = q.remove("token")?;
        q.is_empty().then_some(token)
    }) else {
        return Ok(None);
    };
    let Some(identity) = registration(state, parts) else {
        return Ok(None);
    };
    // `AdminInviteAccept`: strings for the email and the names (`null` left to Medusa).
    let Some(fields) = object_body(&parts.headers, body).and_then(|b| {
        let mut out: Vec<(&'static str, String)> = Vec::new();
        for (key, value) in &b {
            let column = ["email", "first_name", "last_name"]
                .into_iter()
                .find(|c| c == key)?;
            out.push((column, text(value)??));
        }
        Some(out)
    }) else {
        return Ok(None);
    };
    let field = |name: &str| {
        fields
            .iter()
            .find(|(c, _)| *c == name)
            .map(|(_, v)| v.clone())
    };
    // `validateInviteToken`: the signature and expiry, the live invite of its id, the same token
    // as stored (not rotated by a resend), not expired. Any failure is the route's 401, left to
    // Medusa.
    let Some(invite_id) = crate::auth::verify(&token, secret.as_bytes(), crate::auth::now())
        .and_then(|claims| Some(claims.get("id")?.as_str()?.to_owned()))
    else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let invite: Option<(String, String, bool)> = sqlx::query_as(
        "select email, token, expires_at >= now() from invite \
         where id = $1 and deleted_at is null for update",
    )
    .bind(&invite_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((invite_email, stored_token, true)) = invite else {
        return Ok(None);
    };
    if stored_token != token {
        return Ok(None);
    }
    let email = field("email").unwrap_or(invite_email);
    let user_taken: bool = sqlx::query_scalar(
        "select exists(select 1 from \"user\" where email = $1 and deleted_at is null)",
    )
    .bind(&email)
    .fetch_one(&mut *tx)
    .await?;
    if user_taken {
        return Ok(None);
    }
    // `setAuthAppMetadataStep`: throws when `user_id` is already defined (null included).
    let app: Option<Option<Value>> = sqlx::query_scalar(
        "select app_metadata from auth_identity where id = $1 and deleted_at is null for update",
    )
    .bind(&identity)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(app) = app else {
        return Ok(None);
    };
    let mut app = match app {
        None | Some(Value::Null) => Map::new(),
        Some(v) => match metadata(&v) {
            Some(m) => m,
            None => return Ok(None),
        },
    };
    if app.contains_key("user_id") {
        return Ok(None);
    }

    let user = new_id("user");
    let now = now();
    sqlx::query(
        "insert into \"user\" (id, first_name, last_name, email, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&user)
    .bind(field("first_name"))
    .bind(field("last_name"))
    .bind(&email)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    app.insert("user_id".into(), user.clone().into());
    sqlx::query("update auth_identity set app_metadata = $2, updated_at = $3 where id = $1")
        .bind(&identity)
        .bind(Value::Object(app))
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update invite set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(&invite_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut published = Published::of("user");
    published.module("user.user.created", "user", "created", &user);
    published.workflow("user.created", &user);
    published.module("user.invite.deleted", "invite", "deleted", &invite_id);
    published.workflow("invite.accepted", &invite_id);
    published
        .emit(events, &format!("invite {invite_id} accepted"))
        .await;

    // The answer is the created user as the module serializes it: every column.
    let star = Node {
        fields: vec!["*".to_owned()],
        children: Vec::new(),
    };
    Ok(Some(
        match read(&state.db, "user", "User", &user, &star).await? {
            Some(u) => reply(StatusCode::OK, json!({ "user": u }))
                .unwrap_or_else(crate::store::customer_writes::unknown_error),
            None => crate::store::customer_writes::unknown_error(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_tokens_verify() {
        let (token, expires) = invite_token("supersecret", "invite_1", "a@b.co").unwrap();
        let claims = crate::auth::verify(&token, b"supersecret", crate::auth::now()).unwrap();
        let keys: Vec<&String> = claims.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["id", "email", "iat", "exp", "jti"]);
        assert_eq!(
            claims["exp"].as_i64().unwrap() - claims["iat"].as_i64().unwrap(),
            INVITE_SECONDS
        );
        assert!(expires > chrono::Utc::now());
    }

    #[test]
    fn invite_bodies() {
        let body = |s: &str| serde_json::from_str::<Map<String, Value>>(s).unwrap();
        assert!(invite_body(&body(r#"{"email":"x","metadata":null}"#)).is_some());
        for bad in [
            r#"{}"#,
            r#"{"email":null}"#,
            r#"{"email":"x","roles":[]}"#,
            r#"{"email":"x","metadata":[]}"#,
        ] {
            assert!(invite_body(&body(bad)).is_none(), "{bad}");
        }
    }
}
