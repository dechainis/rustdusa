//! Files, product imports, exports and the payment webhook, as Medusa 2.23.1 answers them
//! (`@medusajs/medusa/dist/api/admin/{uploads,products/import*,*/export}`,
//! `.../api/hooks/payment/[provider]`). Notes: `rust/research/mfa-uploads.md`.
//!
//! Answered here, each before anything is written:
//!
//! - `POST /admin/uploads` without a multipart body: `400 No files were uploaded` (`multer` left
//!   `req.files` unset). A multipart upload goes to Medusa: the file module's provider (local by
//!   default) writes the file under a name made of `Date.now()`, in Medusa's own directory.
//! - `POST /admin/products/import` (deprecated) without a multipart body: `400 No file was
//!   uploaded for importing`. With a file, the import workflow runs in Medusa.
//! - `POST /admin/uploads/presigned-urls`: the body's zod messages, and `400 Invalid file type`
//!   for a MIME type `util.MIMEType` cannot parse because it has no `/`. A valid one goes to the
//!   file provider (the local one answers `url: "/admin/uploads"` and a new ULID file name).
//! - `POST /admin/products/imports`: the body's zod messages; a valid body starts the chunked
//!   import workflow in Medusa.
//! - `POST /admin/customers/export`: the body's zod messages (`format`); a valid body starts the
//!   export workflow in Medusa.
//! - `POST /hooks/payment/:provider`: a provider that is not an enabled, live payment provider
//!   answers `400 Webhook Error: Payment provider pp_<x> is not configured` (`text/html`, as
//!   `res.send` writes it). An enabled one emits `payment.webhook_received` with the request's
//!   headers and raw body, delayed five seconds with three attempts: left to Medusa.
//!
//! Left to Medusa entirely: `GET` and `DELETE /admin/uploads/:id` (the provider reads or
//! removes a file on Medusa's disk), the product, order and inventory item exports (a workflow
//! in the background writes a file and a notification), and the import confirmations (a step of
//! a workflow waiting in the workflow engine).

use crate::{
    Shared,
    admin::admin_user,
    auth_mfa::{json_object, medusa_error, without_cors, zod},
    auth_routes::with_body,
    medusa_http,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

/// The admin user may be answered here and the request has no query string (the routes'
/// `validateAndTransformQuery`, where there is one, is left to Medusa).
async fn admin_answerable(state: &Shared, parts: &Parts) -> bool {
    parts.uri.query().is_none() && admin_user(state, &parts.headers).await.is_some()
}

/// Whether the body is one `multer` would read: `multipart/form-data`.
fn multipart(parts: &Parts) -> bool {
    parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim_start()
                .to_ascii_lowercase()
                .starts_with("multipart/")
        })
}

/// The route's refusal when `multer` found no file: only for a body that is not multipart and
/// that Medusa's JSON parser reads (none, or a JSON object).
async fn no_file(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    message: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if multipart(parts)
        || json_object(parts, body).is_none()
        || !admin_answerable(state, parts).await
    {
        return Ok(None);
    }
    Ok(Some(medusa_error(
        StatusCode::BAD_REQUEST,
        "invalid_data",
        message,
    )))
}

pub async fn upload(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "upload", |state, parts, body| async move {
        no_file(&state, &parts, &body, "No files were uploaded").await
    })
    .await
}

pub async fn product_import(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "product import",
        |state, parts, body| async move {
            no_file(&state, &parts, &body, "No file was uploaded for importing").await
        },
    )
    .await
}

/// The body of an admin route with a zod schema: `Some(Err(answer))` for its 400, `Some(Ok)` for
/// a valid body, `None` for what this port does not judge.
async fn validated(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    schema: &[zod::Field],
) -> Option<Result<Map<String, Value>, Response>> {
    let body = json_object(parts, body)?;
    if !admin_answerable(state, parts).await {
        return None;
    }
    match zod::check(&body, schema) {
        zod::Outcome::Valid => Some(Ok(body)),
        zod::Outcome::Invalid(answer) => Some(Err(answer)),
        zod::Outcome::Unknown => None,
    }
}

const PRESIGNED: &[zod::Field] = &[
    zod::Field::required("originalname", zod::Kind::Str { min: 0 }),
    zod::Field::required("mime_type", zod::Kind::Str { min: 0 }),
    zod::Field::required("size", zod::Kind::Num),
    zod::Field::optional("access", zod::Kind::Enum(&["public", "private"])),
];

pub async fn presigned_urls(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "presigned urls",
        |state, parts, body| async move {
            let body = match validated(&state, &parts, &body, PRESIGNED).await {
                None => return Ok(None),
                Some(Err(answer)) => return Ok(Some(answer)),
                Some(Ok(body)) => body,
            };
            let mime = body
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if mime.contains('/') {
                return Ok(None);
            }
            // `new MIMEType(...)` throws; the route's MedusaError carries a code too.
            Ok(Some(medusa_http::json(
                StatusCode::BAD_REQUEST,
                &json!({
                    "code": "invalid_data",
                    "type": "invalid_data",
                    "message": format!("Invalid file type \"{mime}\""),
                }),
            )))
        },
    )
    .await
}

const IMPORTS: &[zod::Field] = &[
    zod::Field::required("file_key", zod::Kind::Str { min: 0 }),
    zod::Field::required("originalname", zod::Kind::Str { min: 0 }),
    zod::Field::required("extension", zod::Kind::Str { min: 0 }),
    zod::Field::required("size", zod::Kind::Num),
    zod::Field::required("mime_type", zod::Kind::Str { min: 0 }),
];

pub async fn product_imports(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "product imports",
        |state, parts, body| async move {
            Ok(match validated(&state, &parts, &body, IMPORTS).await {
                Some(Err(answer)) => Some(answer),
                _ => None,
            })
        },
    )
    .await
}

const CUSTOMER_EXPORT: &[zod::Field] = &[
    zod::Field::optional("format", zod::Kind::Enum(&["csv", "json"])),
    zod::Field::optional("batch_size", zod::Kind::NumOrStr),
];

pub async fn customer_export(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "customer export",
        |state, parts, body| async move {
            Ok(
                match validated(&state, &parts, &body, CUSTOMER_EXPORT).await {
                    Some(Err(answer)) => Some(answer),
                    _ => None,
                },
            )
        },
    )
    .await
}

/// `POST /hooks/payment/:provider` (`preserveRawBody`, no authentication): the provider check
/// inside the route's `try`, whose `catch` answers with `res.send`.
pub async fn payment_hook(
    State(state): State<Shared>,
    Path(provider): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "payment hook",
        |state, parts, body| async move {
            if !state.ported
                || medusa_http::needs_medusa(&parts.headers)
                || medusa_http::has_session_cookie(&parts.headers)
                || parts.uri.query().is_some()
                || provider.is_empty()
                || provider.contains('%')
                || json_object(&parts, &body).is_none()
            {
                return Ok(None);
            }
            let id = if provider.starts_with("pp_") {
                provider.clone()
            } else {
                format!("pp_{provider}")
            };
            let enabled: bool = sqlx::query_scalar(
                "select exists (select 1 from payment_provider where id = $1 and is_enabled \
               and deleted_at is null)",
            )
            .bind(&id)
            .fetch_one(&state.db)
            .await?;
            if enabled {
                return Ok(None);
            }
            // `/hooks` has no CORS middleware.
            Ok(Some(without_cors(medusa_http::html(
                StatusCode::BAD_REQUEST,
                &format!("Webhook Error: Payment provider {id} is not configured"),
            ))))
        },
    )
    .await
}
