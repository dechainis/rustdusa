//! Auth verifications and the MFA factor list, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/auth/{verification,mfa}`, `requestVerificationWorkflow` of
//! `@medusajs/core-flows`, the auth module and its built-in `token` verification provider).
//! Notes: `rust/research/auth-verification.md`.
//!
//! - `POST /auth/verification/request` (since 2.16): a logged-in or registering actor (any actor
//!   type, a token with an actor or an auth identity) asks for a code for an entity (an email, a
//!   phone). With the default `token` provider: a row `auth_verification` with the SHA-256 of a
//!   random code (32 bytes, base64url), `auth.verification_requested` with the code (a
//!   subscriber sends it), and `201 { verification }` without the code. Answered for a first
//!   request (no live verification of that identity, entity id and type yet) and a repeated one
//!   of an unverified entity (the row rewritten with a new code, see [`again`]); a verified one
//!   (Medusa returns it as it is) is left to Medusa.
//! - `POST /auth/verification/confirm`: the live `token` verification whose hash matches the code
//!   gets `verified_at` (`200 { entity_id, entity_type, code_provider, verified_at }`); a code
//!   that matches none, or one already verified, answers `400 not_allowed Verification code is
//!   invalid or already used`. An expired code, a row of another provider or several matching
//!   rows are left to Medusa. The code only travels in an event: `scenarios/auth-users.json`
//!   checks the verification, the recorded cases the unknown codes.
//! - `GET /auth/mfa/factors` (since 2.15.3): `{ mfa_factors: [] }` for an identity without
//!   factors; an identity with factors (their serialization, the provider metadata removed) is
//!   left to Medusa, as are the MFA writes (enrollment with TOTP secrets, challenges kept in
//!   the cache module under a lock, recovery codes).
//!
//! The MFA and verification routes are not behind a feature flag in 2.23.1: the auth module
//! always registers the `totp` and `recovery_code` MFA providers and the `token` verification
//! provider. Assumed, as for the other auth routes: Medusa's default auth module options (no
//! `verification.providers` options such as `ttl_seconds`, no MFA options); a store that sets
//! them must switch auth off (`RUSTDUSA_AUTH=off`).

use crate::{
    Shared,
    auth_routes::{bearer_claims, is_json, js_key_order, servable, with_body},
    events::Event,
    medusa_http,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// The `token` provider's default `ttl_seconds`.
const TOKEN_TTL: i64 = 900;

/// `401 {"message":"Unauthorized"}`, the `authenticate` middleware's own answer.
fn unauthorized() -> Option<Response> {
    Some(medusa_http::json(
        StatusCode::UNAUTHORIZED,
        &json!({ "message": "Unauthorized" }),
    ))
}

/// What `authenticate("*", ["session", "bearer"], { allowUnregistered, ... })` lets through, for
/// a request without a cookie: `Ok(claims)` for a verified token with an actor id or an auth
/// identity id, `Err(401)` without an `Authorization` header or for a verified token with
/// neither, `None` for what this port leaves to Medusa (a token it does not verify; with
/// `require_mfa`, a token whose `mfa_enabled` is not `false`).
fn any_actor(
    state: &Shared,
    parts: &Parts,
    require_mfa: bool,
) -> Option<Result<Map<String, Value>, Option<Response>>> {
    if !parts.headers.contains_key(header::AUTHORIZATION) {
        return Some(Err(unauthorized()));
    }
    let claims = bearer_claims(&parts.headers, state.jwt_secret.as_deref())?;
    if require_mfa && !crate::auth::mfa_passed(&Value::Object(claims.clone())) {
        return None;
    }
    let truthy = |key: &str| match claims.get(key) {
        Some(Value::String(s)) => Some(!s.is_empty()),
        None | Some(Value::Null) => Some(false),
        Some(_) => None,
    };
    let (actor, identity) = (truthy("actor_id")?, truthy("auth_identity_id")?);
    // An actor type that is not a string is something `isActorTypePermitted("*")` still lets
    // through; this port does not judge it.
    if !claims.get("actor_type").is_some_and(Value::is_string) {
        return None;
    }
    if actor || identity {
        Some(Ok(claims))
    } else {
        Some(Err(unauthorized()))
    }
}

// ---------------------------------------------------------------------------------------------
// POST /auth/verification/request

pub async fn request(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "verification request",
        |state, parts, body| async move { request_answer(&state, &parts, &body).await },
    )
    .await
}

/// The body `VerificationRequest` validates (a strict object): `entity_id` and `entity_type`
/// non-empty strings, `code_provider` `"token"` when given (another one is a provider this port
/// does not have), `metadata` an object (default `{}`) whose key order and numbers JavaScript
/// keeps.
fn request_body(body: &[u8]) -> Option<(String, String, Value)> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = value.as_object()?;
    let known = ["entity_id", "entity_type", "code_provider", "metadata"];
    if body.keys().any(|k| !known.contains(&k.as_str())) {
        return None;
    }
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && !s.contains('\0'))
    };
    let (entity_id, entity_type) = (text("entity_id")?, text("entity_type")?);
    if body.contains_key("code_provider") && text("code_provider")? != "token" {
        return None;
    }
    let mut metadata = match body.get("metadata") {
        None => Value::Object(Map::new()),
        Some(Value::Object(m)) => Value::Object(m.clone()),
        Some(_) => return None,
    };
    if !js_key_order(&metadata) || !crate::store::js_numbers(&mut metadata) {
        return None;
    }
    Some((entity_id.to_owned(), entity_type.to_owned(), metadata))
}

async fn request_answer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    if !servable(state, parts) {
        return Ok(None);
    }
    let claims = match any_actor(state, parts, false) {
        None => return Ok(None),
        Some(Err(answer)) => return Ok(answer),
        Some(Ok(claims)) => claims,
    };
    let Some(events) = &state.events else {
        return Ok(None);
    };
    if !is_json(&parts.headers) {
        return Ok(None);
    }
    if let Some(answer) = schema_answer(body, REQUEST_SCHEMA, true) {
        return Ok(answer);
    }
    // `requestAuthVerification` resolves the provider first: one that is not registered (only
    // `token` is by default) throws a plain `Error`, Medusa's unknown error.
    if let Some(answer) = other_provider(body) {
        return Ok(answer);
    }
    let Some((entity_id, entity_type, metadata)) = request_body(body) else {
        return Ok(None);
    };
    // A token with an actor but no auth identity id would ask with `undefined`: left to Medusa.
    let Some(identity) = claims
        .get("auth_identity_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };

    let Some(code) = random_code() else {
        return Ok(None);
    };
    let token_hash = sha256_hex(&code);
    let now = ms_now();
    let id = crate::store::new_id("authver");
    let provider_metadata = json!({ "token_hash": token_hash });
    let mut tx = state.db.begin().await?;
    // The identity must be live (otherwise the insert fails on its relation: Medusa's 404), and
    // this must be its first verification of the entity (otherwise the provider rewrites the
    // row, or returns it once verified).
    let live: Option<String> = sqlx::query_scalar(
        "select id from auth_identity where id = $1 and deleted_at is null for share",
    )
    .bind(identity)
    .fetch_optional(&mut *tx)
    .await?;
    let existing: bool = sqlx::query_scalar(
        "select exists (select 1 from auth_verification where auth_identity_id = $1 \
           and entity_id = $2 and entity_type = $3 and deleted_at is null)",
    )
    .bind(identity)
    .bind(&entity_id)
    .bind(&entity_type)
    .fetch_one(&mut *tx)
    .await?;
    if live.is_none() && !existing {
        // No row at all: the insert fails on its relation, MikroORM's 404; nothing written.
        let any: bool =
            sqlx::query_scalar("select exists (select 1 from auth_identity where id = $1)")
                .bind(identity)
                .fetch_one(&mut *tx)
                .await?;
        if !any {
            return Ok(Some(medusa_http::json(
                StatusCode::NOT_FOUND,
                &json!({
                    "type": "not_found",
                    "message": format!(
                        "You tried to set relationship auth_identity_id: {identity}, but such entity does not exist"
                    ),
                }),
            )));
        }
    }
    if live.is_none() {
        return Ok(None);
    }
    if existing {
        return again(tx, events, identity, &entity_id, &entity_type, &code, now).await;
    }
    sqlx::query(
        "insert into auth_verification (id, auth_identity_id, entity_id, entity_type, \
           code_provider, verified_at, requested_at, provider_metadata, metadata, created_at, \
           updated_at) \
         values ($1, $2, $3, $4, 'token', null, $5, $6, $7, $5, $5)",
    )
    .bind(&id)
    .bind(identity)
    .bind(&entity_id)
    .bind(&entity_type)
    .bind(now)
    .bind(&provider_metadata)
    .bind(&metadata)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let at = medusa_http::iso(now);
    emit_requested(
        events,
        identity,
        &entity_id,
        &entity_type,
        &code,
        now,
        &metadata,
    )
    .await;
    // The created entity as the workflow returns it, `code` and `expires_at` set to undefined.
    Ok(Some(medusa_http::json(
        StatusCode::CREATED,
        &json!({ "verification": {
            "auth_identity_id": identity,
            "entity_id": entity_id,
            "entity_type": entity_type,
            "code_provider": "token",
            "verified_at": null,
            "requested_at": at,
            "provider_metadata": provider_metadata,
            "metadata": metadata,
            "created_at": at,
            "updated_at": at,
            "deleted_at": null,
            "id": id,
        } }),
    )))
}

/// `requestVerificationWorkflow`'s `auth.verification_requested`, from the provider's result:
/// `metadata` is the row's (`result.metadata ?? {}`), `expires_at` `requested_at` plus the TTL.
async fn emit_requested(
    events: &crate::events::Events,
    identity: &str,
    entity_id: &str,
    entity_type: &str,
    code: &str,
    requested_at: chrono::DateTime<chrono::Utc>,
    metadata: &Value,
) {
    let expires_at = medusa_http::iso(requested_at + chrono::Duration::seconds(TOKEN_TTL));
    let metadata = match metadata {
        Value::Null => Value::Object(Map::new()),
        m => m.clone(),
    };
    let event = Event {
        name: "auth.verification_requested",
        data: json!({
            "entity_id": entity_id,
            "entity_type": entity_type,
            "code_provider": "token",
            "auth_identity_id": identity,
            "code": code,
            "expires_at": expires_at,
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
        eprintln!("rustdusa: verification requested, but its event was not published: {err}");
    }
}

/// A repeated request for an entity whose verification is not verified yet: the `token`
/// provider's `request` updates the one live row of (identity, entity id, entity type) (a unique
/// index) with a new `token_hash`, `requested_at` now, `verified_at` null and `code_provider`
/// `token` (MikroORM sets `updated_at`); its `metadata` stays the row's, whatever the request
/// sends. The answer is the updated entity, which `update` returns with its `auth_identity`
/// reference (`{ id }`), still `201`. A verified row (returned as it is, without a code) and
/// metadata JavaScript would print otherwise are left to Medusa.
async fn again(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    events: &crate::events::Events,
    identity: &str,
    entity_id: &str,
    entity_type: &str,
    code: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Response>, sqlx::Error> {
    type Row = (
        String,
        Option<chrono::DateTime<chrono::Utc>>,
        Option<Value>,
        chrono::DateTime<chrono::Utc>,
    );
    let row: Option<Row> = sqlx::query_as(
        "select id, verified_at, metadata, created_at from auth_verification \
         where auth_identity_id = $1 and entity_id = $2 and entity_type = $3 \
           and deleted_at is null for update",
    )
    .bind(identity)
    .bind(entity_id)
    .bind(entity_type)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, None, metadata, created_at)) = row else {
        return Ok(None);
    };
    let mut metadata = metadata.unwrap_or(Value::Null);
    if !metadata.is_null() && (!js_key_order(&metadata) || !crate::store::js_numbers(&mut metadata))
    {
        return Ok(None);
    }
    let provider_metadata = json!({ "token_hash": sha256_hex(code) });
    sqlx::query(
        "update auth_verification set code_provider = 'token', provider_metadata = $2, \
           requested_at = $3, verified_at = null, updated_at = $3 where id = $1",
    )
    .bind(&id)
    .bind(&provider_metadata)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    emit_requested(
        events,
        identity,
        entity_id,
        entity_type,
        code,
        now,
        &metadata,
    )
    .await;
    let at = medusa_http::iso(now);
    Ok(Some(medusa_http::json(
        StatusCode::CREATED,
        &json!({ "verification": {
            "auth_identity_id": identity,
            "auth_identity": { "id": identity },
            "entity_id": entity_id,
            "entity_type": entity_type,
            "code_provider": "token",
            "verified_at": null,
            "requested_at": at,
            "provider_metadata": provider_metadata,
            "metadata": metadata,
            "created_at": medusa_http::iso(created_at),
            "updated_at": at,
            "deleted_at": null,
            "id": id,
        } }),
    )))
}

use crate::validation::{self, Outcome, schemas};

/// `VerificationRequest` (its `metadata` record is not nullable: [`schema_answer`] declines a
/// value that is not an object before the schema sees it).
const REQUEST_SCHEMA: &validation::Object = &schemas::VERIFICATION_REQUEST;

/// `VerificationConfirmRequest`.
const CONFIRM_SCHEMA: &validation::Object = &schemas::VERIFICATION_CONFIRM;

/// `validateAndTransformBody`'s 400 for a body object the schema refuses; `None` when it passes
/// or when this port cannot judge it (`Some(None)` would forward: not used).
fn schema_answer(body: &[u8], schema: &'static validation::Object, record: bool) -> Option<Option<Response>> {
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(body) else {
        return None;
    };
    if !js_key_order(&Value::Object(body.clone())) {
        return None;
    }
    if record && body.get("metadata").is_some_and(|m| !m.is_object()) {
        return None;
    }
    match validation::check(&body, schema) {
        Outcome::Invalid(answer) => Some(Some(answer)),
        Outcome::Valid | Outcome::Unknown => None,
    }
}

/// A valid body naming a `code_provider` other than `token`: the provider service's plain
/// `Error` for a provider that is not registered, `500 unknown_error`.
fn other_provider(body: &[u8]) -> Option<Option<Response>> {
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(body) else {
        return None;
    };
    match body.get("code_provider") {
        Some(Value::String(p)) if !p.is_empty() && p != "token" => Some(Some(medusa_http::json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({
                "code": "unknown_error",
                "type": "unknown_error",
                "message": "An unknown error occurred.",
            }),
        ))),
        _ => None,
    }
}

/// `generateVerificationToken`: 32 random bytes, base64url without padding.
fn random_code() -> Option<String> {
    let mut b = [0u8; 32];
    getrandom::getrandom(&mut b).ok()?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b))
}

/// `hashVerificationToken`: SHA-256, lower-case hex.
fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn ms_now() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

// ---------------------------------------------------------------------------------------------
// POST /auth/verification/confirm

pub async fn confirm(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "verification confirm",
        |state, parts, body| async move { confirm_answer(&state, &parts, &body).await },
    )
    .await
}

/// The body `VerificationConfirmRequest` validates: `code` a non-empty string, `code_provider`
/// `"token"` when given (the default; another one is resolved from the container, and a missing
/// one is a 500).
fn confirm_body(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = value.as_object()?;
    if body.keys().any(|k| k != "code" && k != "code_provider") {
        return None;
    }
    if body.contains_key("code_provider") && body.get("code_provider")?.as_str()? != "token" {
        return None;
    }
    let code = body.get("code")?.as_str()?;
    (!code.is_empty()).then(|| code.to_owned())
}

/// `authenticate` with `allowUnauthenticated` lets every request through and the `token`
/// provider does not read the identity, so the credential does not matter.
async fn confirm_answer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    if !servable(state, parts) || !is_json(&parts.headers) {
        return Ok(None);
    }
    if let Some(answer) = schema_answer(body, CONFIRM_SCHEMA, false) {
        return Ok(answer);
    }
    if let Some(answer) = other_provider(body) {
        return Ok(answer);
    }
    let Some(code) = confirm_body(body) else {
        return Ok(None);
    };
    let invalid = || {
        Some(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "not_allowed",
                "message": "Verification code is invalid or already used",
            }),
        ))
    };
    type Row = (
        String,
        String,
        String,
        String,
        Option<chrono::DateTime<chrono::Utc>>,
        chrono::DateTime<chrono::Utc>,
    );
    let mut tx = state.db.begin().await?;
    // `list({ provider_metadata: { token_hash } })[0]`: live rows, no order.
    let rows: Vec<Row> = sqlx::query_as(
        "select id, entity_id, entity_type, code_provider, verified_at, requested_at \
         from auth_verification \
         where provider_metadata->>'token_hash' = $1 and deleted_at is null for update",
    )
    .bind(sha256_hex(&code))
    .fetch_all(&mut *tx)
    .await?;
    let (id, entity_id, entity_type, code_provider, verified_at, requested_at) =
        match rows.as_slice() {
            [] => return Ok(invalid()),
            [row] => row.clone(),
            // Which row Medusa takes is not defined.
            _ => return Ok(None),
        };
    if verified_at.is_some() {
        return Ok(invalid());
    }
    // A row of another provider (only `token` writes them by default), or an expired code: left
    // to Medusa (the expiry depends on the moment Medusa answers).
    let now = ms_now();
    if code_provider != "token" || requested_at + chrono::Duration::seconds(TOKEN_TTL) <= now {
        return Ok(None);
    }
    sqlx::query("update auth_verification set verified_at = $2, updated_at = $2 where id = $1")
        .bind(&id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({
            "entity_id": entity_id,
            "entity_type": entity_type,
            "code_provider": code_provider,
            "verified_at": medusa_http::iso(now),
        }),
    )))
}

// ---------------------------------------------------------------------------------------------
// GET /auth/mfa/factors

/// `GET /auth/mfa/factors`: `authenticate("*", ["session", "bearer"], { allowUnregistered })`
/// (MFA required when enabled), then `listAuthMfa({ auth_identity_id })`.
pub async fn mfa_factors(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "mfa factors", |state, parts, body| async move {
        if !servable(&state, &parts) || !body.is_empty() {
            return Ok(None);
        }
        let claims = match any_actor(&state, &parts, true) {
            None => return Ok(None),
            Some(Err(answer)) => return Ok(answer),
            Some(Ok(claims)) => claims,
        };
        // Without an identity id the filter is `undefined`: every factor. Left to Medusa.
        let Some(identity) = claims
            .get("auth_identity_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let any: bool = sqlx::query_scalar(
            "select exists (select 1 from auth_mfa_factor \
               where auth_identity_id = $1 and deleted_at is null)",
        )
        .bind(identity)
        .fetch_one(&state.db)
        .await?;
        if any {
            // One factor is answered by `auth_mfa_key`; several come in the table's order.
            return crate::auth_mfa_key::factor_list(&state, identity).await;
        }
        Ok(Some(medusa_http::json(
            StatusCode::OK,
            &json!({ "mfa_factors": [] }),
        )))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_hashes() {
        assert_eq!(random_code().unwrap().len(), 43);
        // node -e 'console.log(require("crypto").createHash("sha256").update("abc").digest("hex"))'
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn bodies() {
        let (id, kind, meta) =
            request_body(br#"{"entity_id":"a@b.c","entity_type":"email"}"#).unwrap();
        assert_eq!(
            (id.as_str(), kind.as_str(), meta),
            ("a@b.c", "email", json!({}))
        );
        assert!(request_body(br#"{"entity_id":"a","entity_type":"email","code_provider":"token","metadata":{"n":1.0}}"#).is_some());
        assert!(
            request_body(br#"{"entity_id":"a","entity_type":"email","code_provider":"sms"}"#)
                .is_none()
        );
        assert!(request_body(br#"{"entity_id":"","entity_type":"email"}"#).is_none());
        assert!(request_body(br#"{"entity_id":"a","entity_type":"email","x":1}"#).is_none());
        assert!(
            request_body(br#"{"entity_id":"a","entity_type":"email","metadata":null}"#).is_none()
        );
        assert_eq!(confirm_body(br#"{"code":"abc"}"#).unwrap(), "abc");
        assert!(confirm_body(br#"{"code":"abc","code_provider":"token"}"#).is_some());
        assert!(confirm_body(br#"{"code":"abc","code_provider":"sms"}"#).is_none());
        assert!(confirm_body(br#"{"code":""}"#).is_none());
        assert!(confirm_body(br#"{}"#).is_none());
    }
}
