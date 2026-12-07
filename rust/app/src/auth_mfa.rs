//! The MFA writes and the Medusa Cloud auth routes, as Medusa 2.23.1 answers them
//! (`@medusajs/medusa/dist/api/auth/mfa`, `.../api/cloud`, the auth module's
//! `AuthModuleService` and its `totp` MFA provider). Notes: `rust/research/mfa-uploads.md`.
//!
//! Assumed, as for the other auth routes ([`crate::auth_routes::auth_on`]): Medusa's default
//! auth module options. Then the module registers the `totp` and `recovery_code` MFA providers
//! and its `mfa.encryption_key` is `AUTH_MFA_ENCRYPTION_KEY` ([`mfa_key`], read from the same
//! environment). Without it no factor can ever be enrolled: `totp`'s `start` throws `MFA
//! encryption key is required to use MFA methods` before it writes anything. A store that sets
//! other MFA options (other providers, TOTP settings) or cloud auth (`authMethodsPerActor`) must
//! switch auth off (`RUSTDUSA_AUTH=off`). What each route answers here:
//!
//! - `POST /auth/mfa/factors`: `totp` for a live identity with an active TOTP factor →
//!   `400 not_allowed An active TOTP factor already exists ...`; without one and without a key →
//!   `400 MFA encryption key is required ...`; with a key, the enrolment
//!   ([`crate::auth_mfa_key::enrol`]); `recovery_code` or an unregistered provider → Medusa's
//!   `500 unknown_error` (the provider service throws a plain `Error`). An identity that does not
//!   exist goes to Medusa.
//! - `POST /auth/mfa/factors/:id/verify`, `DELETE /auth/mfa/factors/:id`: a factor that is not
//!   the identity's → `404 MFA factor with id "<id>" was not found`; the identity's own: the TOTP
//!   check or the disabling ([`crate::auth_mfa_key`]).
//! - `POST /auth/mfa/challenges/:id/verify`: a challenge this process made at a login is verified
//!   in [`crate::auth_mfa_key::verify_challenge`]; otherwise, for an identity that never had a
//!   factor row (deleted ones included) → `404 MFA challenge with id "<id>" was not found`;
//!   anything else is Medusa's (it may hold the challenge in its own memory).
//! - `POST /auth/mfa/recovery-codes`: no enabled factor → `400 not_allowed Recovery codes require
//!   an enabled MFA factor`; with one, new codes ([`crate::auth_mfa_key::recovery_codes`]).
//! - `GET /cloud/auth`: `{ enabled: false }` (no `cloud` in `authMethodsPerActor.user`).
//! - `POST /cloud/auth/users`: the refusals before the identity is known to be a cloud one: a
//!   registered actor, no email in the token's `user_metadata`, an identity whose provider
//!   identities are not exactly one `cloud` one (`401 Only cloud identities ...`). A cloud
//!   identity (the user creation workflow) goes to Medusa.
//!
//! Every route first runs `authenticate` (its 401s, the MFA requirement) and then the body's
//! zod schema ([`zod`]: Medusa's messages for missing fields, wrong types, bounds and unknown
//! keys); a body this port cannot judge goes to Medusa.

use crate::{
    Shared,
    auth_routes::{bearer_claims, is_json, js_key_order, servable, with_body},
    medusa_http,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

/// `401 {"message": ...}`, the `authenticate` middleware's own answers.
fn unauthorized(message: &str) -> Response {
    medusa_http::json(StatusCode::UNAUTHORIZED, &json!({ "message": message }))
}

/// The MFA encryption key Medusa's default auth module options read
/// (`mfa.encryption_key: process.env.AUTH_MFA_ENCRYPTION_KEY`, in `defineConfig`). An empty one
/// is no key: `getEncryptionKey_` refuses it as it refuses none.
pub(crate) fn mfa_key() -> Option<&'static str> {
    static KEY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        std::env::var("AUTH_MFA_ENCRYPTION_KEY")
            .ok()
            .filter(|k| !k.is_empty())
    })
    .as_deref()
}

/// A `MedusaError` as Medusa's error handler writes it: `{ type, message }`.
pub(crate) fn medusa_error(status: StatusCode, kind: &str, message: &str) -> Response {
    medusa_http::json(status, &json!({ "type": kind, "message": message }))
}

/// What `authenticate(actor, ["session", "bearer"], { allowUnregistered, requireMfa })` lets
/// through, for a request without a cookie ([`servable`]): `Ok(claims)` for a verified token of
/// a permitted actor type with an actor id or an auth identity id, `Err(401)` for what it
/// refuses, `None` for what this port leaves to Medusa (a token it does not verify, claims of
/// types it does not judge). `actor` is `None` for `"*"`. The MFA requirement (on unless the
/// route says `requireMfa: false`) refuses a token with `mfa_enabled` and no completed challenge.
pub(crate) fn authenticate(
    state: &Shared,
    parts: &Parts,
    actor: Option<&str>,
    require_mfa: bool,
) -> Option<Result<Map<String, Value>, Response>> {
    if !parts.headers.contains_key(header::AUTHORIZATION) {
        return Some(Err(unauthorized("Unauthorized")));
    }
    let claims = bearer_claims(&parts.headers, state.jwt_secret.as_deref())?;
    let actor_type = claims.get("actor_type")?.as_str()?;
    // `isActorTypePermitted`: another actor type makes the context null, then a plain 401.
    if actor.is_some_and(|a| a != actor_type) {
        return Some(Err(unauthorized("Unauthorized")));
    }
    if require_mfa {
        match claims.get("mfa_enabled") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) => match claims.get("mfa_challenge_completed_at") {
                None | Some(Value::Null) => {
                    return Some(Err(unauthorized(
                        "MFA verification is required to complete this request",
                    )));
                }
                Some(Value::String(s)) if s.is_empty() => {
                    return Some(Err(unauthorized(
                        "MFA verification is required to complete this request",
                    )));
                }
                Some(Value::String(_)) => {}
                Some(_) => return None,
            },
            Some(_) => return None,
        }
    }
    let truthy = |key: &str| match claims.get(key) {
        Some(Value::String(s)) => Some(!s.is_empty()),
        None | Some(Value::Null) => Some(false),
        Some(_) => None,
    };
    let (actor_id, identity) = (truthy("actor_id")?, truthy("auth_identity_id")?);
    if actor_id || identity {
        Some(Ok(claims))
    } else {
        Some(Err(unauthorized("Unauthorized")))
    }
}

/// The request body as Medusa's JSON parser leaves it, when this port can tell: no body and no
/// content type is `{}`, a JSON body must be an object whose key order JavaScript keeps.
pub(crate) fn json_object(parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
    if body.is_empty() {
        return (!parts.headers.contains_key(header::CONTENT_TYPE)).then(Map::new);
    }
    if !is_json(&parts.headers) {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    if !js_key_order(&value) {
        return None;
    }
    match value {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// The token's auth identity id, when it is a non-empty string (an empty one makes Medusa's
/// filters match nothing or everything: left to it).
fn identity(claims: &Map<String, Value>) -> Option<String> {
    claims
        .get("auth_identity_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// The steps every MFA route runs before its own: [`servable`], `authenticate`, the body's
/// schema. `Err(Some)` is an answer, `Err(None)` a decline.
fn prelude(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    require_mfa: bool,
    schema: &[zod::Field],
) -> Result<(String, Map<String, Value>), Option<Response>> {
    if !servable(state, parts) {
        return Err(None);
    }
    let claims = match authenticate(state, parts, None, require_mfa) {
        None => return Err(None),
        Some(Err(answer)) => return Err(Some(answer)),
        Some(Ok(claims)) => claims,
    };
    let body = json_object(parts, body).ok_or(None)?;
    match zod::check(&body, schema) {
        zod::Outcome::Valid => {}
        zod::Outcome::Invalid(answer) => return Err(Some(answer)),
        zod::Outcome::Unknown => return Err(None),
    }
    Ok((identity(&claims).ok_or(None)?, body))
}

/// An id from the path, when Express would hand the route the same string (no escapes).
fn plain_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('%')
}

fn factor_not_found(id: &str) -> Response {
    medusa_error(
        StatusCode::NOT_FOUND,
        "not_found",
        &format!("MFA factor with id \"{id}\" was not found"),
    )
}

// ---------------------------------------------------------------------------------------------
// POST /auth/mfa/factors

const CREATE_FACTOR: &[zod::Field] = &[
    zod::Field::required("provider", zod::Kind::Str { min: 1 }),
    zod::Field::optional("label", zod::Kind::NullableStr),
    zod::Field::optional("issuer", zod::Kind::Str { min: 0 }),
    zod::Field::optional("metadata", zod::Kind::NullableRecord),
];

/// `startAuthMfa`: the identity must exist (`authIdentityService.retrieve`), then the provider's
/// `start`.
pub async fn create_factor(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "mfa factor create",
        |state, parts, body| async move {
            let (identity, body) = match prelude(&state, &parts, &body, true, CREATE_FACTOR) {
                Ok(v) => v,
                Err(answer) => return Ok(answer),
            };
            let provider = body
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let live: bool = sqlx::query_scalar(
                "select exists (select 1 from auth_identity where id = $1 and deleted_at is null)",
            )
            .bind(&identity)
            .fetch_one(&state.db)
            .await?;
            if !live {
                return Ok(None);
            }
            if provider != "totp" {
                // `recovery_code` has no `start`; any other name is not registered. Both throw a
                // plain `Error`, which Medusa's error handler turns into its unknown error.
                return Ok(Some(medusa_http::json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({
                        "code": "unknown_error",
                        "type": "unknown_error",
                        "message": "An unknown error occurred.",
                    }),
                )));
            }
            // `start` refuses a second active TOTP factor before it needs the key.
            let active: bool = sqlx::query_scalar(
                "select exists (select 1 from auth_mfa_factor where auth_identity_id = $1 \
               and provider = 'totp' and status in ('pending', 'enabled') and deleted_at is null)",
            )
            .bind(&identity)
            .fetch_one(&state.db)
            .await?;
            if active {
                return Ok(Some(medusa_error(
                    StatusCode::BAD_REQUEST,
                    "not_allowed",
                    "An active TOTP factor already exists for this auth identity",
                )));
            }
            if mfa_key().is_some() {
                // With a key, `start` enrols the factor (a random secret, encrypted).
                return crate::auth_mfa_key::enrol(&state, &identity, &body).await;
            }
            Ok(Some(medusa_error(
                StatusCode::BAD_REQUEST,
                "invalid_data",
                "MFA encryption key is required to use MFA methods",
            )))
        },
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// POST /auth/mfa/factors/:id/verify, DELETE /auth/mfa/factors/:id

const VERIFY_FACTOR: &[zod::Field] = &[zod::Field::required("code", zod::Kind::Str { min: 1 })];

const DISABLE_FACTOR: &[zod::Field] = &[
    zod::Field::optional("method", zod::Kind::Str { min: 1 }),
    zod::Field::optional("code", zod::Kind::Str { min: 1 }),
];

/// Whether the identity has a live factor with this id (`retrieveAuthMfa({ id, auth_identity_id })`).
async fn own_factor(state: &Shared, id: &str, identity: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists (select 1 from auth_mfa_factor where id = $1 and auth_identity_id = $2 \
           and deleted_at is null)",
    )
    .bind(id)
    .bind(identity)
    .fetch_one(&state.db)
    .await
}

pub async fn verify_factor(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "mfa factor verify",
        |state, parts, body| async move {
            factor_route(&state, &parts, &body, &id, VERIFY_FACTOR).await
        },
    )
    .await
}

pub async fn disable_factor(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "mfa factor disable",
        |state, parts, body| async move {
            factor_route(&state, &parts, &body, &id, DISABLE_FACTOR).await
        },
    )
    .await
}

/// Both factor routes: the 404 for a factor that is not the identity's, then the verification
/// of a TOTP code or the disabling ([`crate::auth_mfa_key`]).
async fn factor_route(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
    schema: &[zod::Field],
) -> Result<Option<Response>, sqlx::Error> {
    if !plain_id(id) {
        return Ok(None);
    }
    let (identity, body) = match prelude(state, parts, body, true, schema) {
        Ok(v) => v,
        Err(answer) => return Ok(answer),
    };
    if !own_factor(state, id, &identity).await? {
        return Ok(Some(factor_not_found(id)));
    }
    if std::ptr::eq(schema, VERIFY_FACTOR) {
        let code = body.get("code").and_then(Value::as_str).unwrap_or_default();
        crate::auth_mfa_key::verify(state, &identity, id, code).await
    } else {
        crate::auth_mfa_key::disable(state, &identity, id).await
    }
}

// ---------------------------------------------------------------------------------------------
// POST /auth/mfa/challenges/:id/verify

const VERIFY_CHALLENGE: &[zod::Field] = &[
    zod::Field::required("method", zod::Kind::Str { min: 1 }),
    zod::Field::required("code", zod::Kind::Str { min: 1 }),
];

pub async fn verify_challenge(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "mfa challenge verify",
        |state, parts, body| async move {
            if !plain_id(&id) {
                return Ok(None);
            }
            // `requireMfa: false`: the token of a login waiting for its second factor.
            let (identity, body) = match prelude(&state, &parts, &body, false, VERIFY_CHALLENGE) {
                Ok(v) => v,
                Err(answer) => return Ok(answer),
            };
            // A challenge this process made at a login is verified here, whatever the outcome.
            let claims = bearer_claims(&parts.headers, state.jwt_secret.as_deref());
            let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or_default();
            if let Some(claims) = claims {
                let answer = crate::auth_mfa_key::verify_challenge(
                    &state,
                    &claims,
                    &id,
                    field("method"),
                    field("code"),
                )
                .await?;
                if answer.is_some() {
                    return Ok(answer);
                }
            }
            let ever: bool = sqlx::query_scalar(
                "select exists (select 1 from auth_mfa_factor where auth_identity_id = $1)",
            )
            .bind(&identity)
            .fetch_one(&state.db)
            .await?;
            if ever {
                return Ok(None);
            }
            Ok(Some(medusa_error(
                StatusCode::NOT_FOUND,
                "not_found",
                &format!("MFA challenge with id \"{id}\" was not found"),
            )))
        },
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// POST /auth/mfa/recovery-codes

const RECOVERY_CODES: &[zod::Field] = &[zod::Field::optional(
    "count",
    zod::Kind::Int { min: 1, max: 50 },
)];

pub async fn recovery_codes(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "mfa recovery codes",
        |state, parts, body| async move {
            let (identity, body) = match prelude(&state, &parts, &body, true, RECOVERY_CODES) {
                Ok(v) => v,
                Err(answer) => return Ok(answer),
            };
            let enabled: bool = sqlx::query_scalar(
                "select exists (select 1 from auth_mfa_factor where auth_identity_id = $1 \
               and status = 'enabled' and deleted_at is null)",
            )
            .bind(&identity)
            .fetch_one(&state.db)
            .await?;
            if enabled {
                return crate::auth_mfa_key::recovery_codes(&state, &identity, body.get("count"))
                    .await;
            }
            Ok(Some(medusa_error(
                StatusCode::BAD_REQUEST,
                "not_allowed",
                "Recovery codes require an enabled MFA factor",
            )))
        },
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// GET /cloud/auth, POST /cloud/auth/users

/// An answer on a path outside `/store`, `/admin` and `/auth`, where Medusa runs no CORS
/// middleware: without its `Vary: Origin` and `Access-Control-Allow-Credentials`.
pub(crate) fn without_cors(mut answer: Response) -> Response {
    let headers = answer.headers_mut();
    headers.remove(header::VARY);
    headers.remove(header::ACCESS_CONTROL_ALLOW_CREDENTIALS);
    answer
}

/// `GET /cloud/auth`: no middleware; `enabled` is whether `authMethodsPerActor.user` has `cloud`,
/// which Medusa's default configuration does not set.
pub async fn cloud_auth(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "cloud auth", |state, parts, body| async move {
        // No middleware: a query string changes nothing (unlike `servable`, which refuses one).
        let plain = state.ported
            && crate::auth_routes::auth_on()
            && !medusa_http::needs_medusa(&parts.headers)
            && !parts.headers.contains_key(header::COOKIE);
        if !plain || !body.is_empty() {
            return Ok(None);
        }
        Ok(Some(without_cors(medusa_http::json(
            StatusCode::OK,
            &json!({ "enabled": false }),
        ))))
    })
    .await
}

/// `POST /cloud/auth/users`, behind `authenticate("user", ["session", "bearer"],
/// { allowUnregistered })`. The body is not read.
pub async fn cloud_users(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "cloud users", |state, parts, body| async move {
        Ok(cloud_users_answer(&state, &parts, &body)
            .await?
            .map(without_cors))
    })
    .await
}

async fn cloud_users_answer(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    {
        if !servable(state, parts) || json_object(parts, body).is_none() {
            return Ok(None);
        }
        let claims = match authenticate(state, parts, Some("user"), true) {
            None => return Ok(None),
            Some(Err(answer)) => return Ok(Some(answer)),
            Some(Ok(claims)) => claims,
        };
        let invalid = |m: &str| {
            Ok(Some(medusa_error(
                StatusCode::BAD_REQUEST,
                "invalid_data",
                m,
            )))
        };
        if claims
            .get("actor_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return invalid("The user is already registered and cannot create a new account.");
        }
        // `req.auth_context.user_metadata.email`: without an object it is a TypeError (500).
        let Some(Value::Object(user_metadata)) = claims.get("user_metadata") else {
            return Ok(None);
        };
        match user_metadata.get("email") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => {
                return invalid("Email is required to create a user account.");
            }
            Some(Value::String(s)) if s.is_empty() => {
                return invalid("Email is required to create a user account.");
            }
            Some(Value::String(_)) => {}
            Some(_) => return Ok(None),
        }
        let Some(identity) = identity(&claims) else {
            return Ok(None);
        };
        // `query.graph({ entity: "auth_identity", fields: ["provider_identities.provider"] })`:
        // live provider identities of a live identity.
        let providers: Vec<String> = sqlx::query_scalar(
            "select p.provider from provider_identity p join auth_identity a \
               on a.id = p.auth_identity_id and a.deleted_at is null \
             where a.id = $1 and p.deleted_at is null",
        )
        .bind(&identity)
        .fetch_all(&state.db)
        .await?;
        if providers.len() == 1 && providers[0] == "cloud" {
            return Ok(None);
        }
        Ok(Some(medusa_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Only cloud identities can create a user account",
        )))
    }
}

// ---------------------------------------------------------------------------------------------

/// A flat zod object schema as `validateAndTransformBody` runs it (`zodValidator`: the schema made
/// strict, at most three issues, `Invalid request: ` and the messages of `formatError` joined by
/// `; `). Only what was recorded against Medusa is written; anything else is `Unknown`.
pub(crate) mod zod {
    use crate::medusa_http;
    use axum::{http::StatusCode, response::Response};
    use serde_json::{Map, Value, json};

    pub enum Kind {
        /// `z.string()`, with `.min(n)` when `min > 0`.
        Str { min: usize },
        /// `z.string().nullable()`.
        NullableStr,
        /// `z.number()`.
        Num,
        /// `z.number().int().min(min).max(max)`.
        Int { min: i64, max: i64 },
        /// `z.enum([...])` of strings.
        Enum(&'static [&'static str]),
        /// `z.record(...).nullable()`: an object or null; another type is not written here.
        NullableRecord,
        /// `z.union([z.number(), z.string()])`; another type is not written here.
        NumOrStr,
    }

    pub struct Field {
        name: &'static str,
        kind: Kind,
        required: bool,
    }

    impl Field {
        pub const fn required(name: &'static str, kind: Kind) -> Field {
            Field {
                name,
                kind,
                required: true,
            }
        }
        pub const fn optional(name: &'static str, kind: Kind) -> Field {
            Field {
                name,
                kind,
                required: false,
            }
        }
    }

    pub enum Outcome {
        Valid,
        Invalid(Response),
        Unknown,
    }

    /// How a template literal prints a received value, for the values this port writes.
    fn printed(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Null => Some("null".into()),
            Value::Object(_) => Some("[object Object]".into()),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    return (i.unsigned_abs() <= 1 << 53).then(|| i.to_string());
                }
                let f = n.as_f64()?;
                // Rust's shortest form is JavaScript's between 1e-6 and 1e21.
                (f.fract() != 0.0 && f.abs() >= 1e-6 && f.abs() < 1e21).then(|| f.to_string())
            }
            _ => None,
        }
    }

    fn wrong_type(expected: &str, name: &str, v: &Value) -> Option<String> {
        Some(format!(
            "Expected type: '{expected}' for field '{name}', got: '{}'",
            printed(v)?
        ))
    }

    /// The issue of one field, `Some(None)` when it has one this port does not write.
    fn issue(field: &Field, v: Option<&Value>) -> Option<Option<String>> {
        let name = field.name;
        let Some(v) = v else {
            return Some(
                field
                    .required
                    .then(|| format!("Field '{name}' is required")),
            );
        };
        let message = match &field.kind {
            Kind::NullableRecord => match v {
                Value::Object(_) | Value::Null => return Some(None),
                _ => return None,
            },
            Kind::NumOrStr => match v {
                Value::Number(_) | Value::String(_) => return Some(None),
                _ => return None,
            },
            Kind::Str { min } => match v {
                Value::String(s) if s.encode_utf16().count() < *min => {
                    format!("Value for field '{name}' too small, expected at least: '{min}'")
                }
                Value::String(_) => return Some(None),
                _ => return wrong_type("string", name, v).map(Some),
            },
            Kind::NullableStr => match v {
                Value::String(_) | Value::Null => return Some(None),
                _ => return wrong_type("string", name, v).map(Some),
            },
            Kind::Num => match v {
                Value::Number(_) => return Some(None),
                _ => return wrong_type("number", name, v).map(Some),
            },
            Kind::Int { min, max } => match v {
                Value::Number(n) => {
                    if let Some(i) = n.as_i64() {
                        if i.unsigned_abs() > 1 << 53 {
                            return None;
                        }
                        if i < *min {
                            format!(
                                "Value for field '{name}' too small, expected at least: '{min}'"
                            )
                        } else if i > *max {
                            format!("Value for field '{name}' too big, expected at most: '{max}'")
                        } else {
                            return Some(None);
                        }
                    } else {
                        // A fraction fails the integer check alone, inside the bounds or not
                        // (recorded: 1.5 and 0.5 with `min(1)`).
                        return wrong_type("int", name, v).map(Some);
                    }
                }
                _ => return wrong_type("number", name, v).map(Some),
            },
            Kind::Enum(values) => match v {
                Value::String(s) if values.contains(&s.as_str()) => return Some(None),
                Value::String(s) => format!(
                    "Expected: '{}' for field '{name}', but got: '{s}'",
                    values.join(", ")
                ),
                _ => return None,
            },
        };
        Some(Some(message))
    }

    pub fn check(body: &Map<String, Value>, schema: &[Field]) -> Outcome {
        let mut issues = Vec::new();
        for field in schema {
            match issue(field, body.get(field.name)) {
                None => return Outcome::Unknown,
                Some(Some(m)) => issues.push(m),
                Some(None) => {}
            }
        }
        let unknown: Vec<&str> = body
            .keys()
            .map(String::as_str)
            .filter(|k| !schema.iter().any(|f| f.name == *k))
            .collect();
        if !unknown.is_empty() {
            // The strict object's issue comes after the fields' (recorded).
            issues.push(format!("Unrecognized fields: '{}'", unknown.join(", ")));
        }
        if issues.is_empty() {
            return Outcome::Valid;
        }
        issues.truncate(3);
        Outcome::Invalid(medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({
                "type": "invalid_data",
                "message": format!("Invalid request: {}", issues.join("; ")),
            }),
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn message(body: Value, schema: &[Field]) -> Option<String> {
            let Value::Object(body) = body else { panic!() };
            match check(&body, schema) {
                Outcome::Valid => Some(String::new()),
                Outcome::Unknown => None,
                Outcome::Invalid(r) => {
                    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
                    Some("invalid".into())
                }
            }
        }

        #[test]
        fn issues_as_recorded() {
            let count = [Field::optional("count", Kind::Int { min: 1, max: 50 })];
            assert_eq!(message(json!({}), &count).unwrap(), "");
            assert_eq!(message(json!({"count": 0}), &count).unwrap(), "invalid");
            assert_eq!(message(json!({"count": 1.5}), &count).unwrap(), "invalid");
            assert_eq!(message(json!({"count": 0.5}), &count).unwrap(), "invalid");
            assert!(message(json!({"count": [1]}), &count).is_none());
            assert_eq!(
                issue(&count[0], Some(&json!("x"))).unwrap().unwrap(),
                "Expected type: 'number' for field 'count', got: 'x'"
            );
            assert_eq!(
                issue(&count[0], Some(&json!(1.5))).unwrap().unwrap(),
                "Expected type: 'int' for field 'count', got: '1.5'"
            );
            assert_eq!(
                issue(&count[0], Some(&json!(51))).unwrap().unwrap(),
                "Value for field 'count' too big, expected at most: '50'"
            );
            let code = [Field::required("code", Kind::Str { min: 1 })];
            assert!(message(json!({"code": "1", "x": 1}), &code).is_some());
            assert_eq!(message(json!({"x": 1}), &code).unwrap(), "invalid");
            assert_eq!(
                issue(&code[0], None).unwrap().unwrap(),
                "Field 'code' is required"
            );
            assert_eq!(
                issue(&code[0], Some(&json!(""))).unwrap().unwrap(),
                "Value for field 'code' too small, expected at least: '1'"
            );
            assert_eq!(
                issue(&code[0], Some(&json!(123))).unwrap().unwrap(),
                "Expected type: 'string' for field 'code', got: '123'"
            );
            let format = Field::optional("format", Kind::Enum(&["csv", "json"]));
            assert_eq!(
                issue(&format, Some(&json!("xml"))).unwrap().unwrap(),
                "Expected: 'csv, json' for field 'format', but got: 'xml'"
            );
        }
    }
}
