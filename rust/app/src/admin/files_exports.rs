//! Files, product imports, exports and the payment webhook, as Medusa 2.23.1 answers them
//! (`@medusajs/medusa/dist/api/admin/{uploads,products/import*,*/export}`,
//! `.../api/hooks/payment/[provider]`). Notes: `rust/research/mfa-uploads.md` and
//! `rust/research/files-background.md`; the disk, the delayed event and the export's background
//! work are in [`crate::background`].
//!
//! Answered here, each before anything is written:
//!
//! - `POST /admin/uploads` without a multipart body: `400 No files were uploaded` (`multer` left
//!   `req.files` unset), with or without a `fields` query. A multipart body of files named
//!   `files` with plain names (`background::LocalFiles::plain_key`), with `RUSTDUSA_FILE_DIR`
//!   set: each file written as `<Date.now()>-<name>` and `{ files: [{ id, url }] }`, as the local
//!   file provider does. Other parts, names or encodings go to Medusa.
//! - `GET /admin/uploads/:id` (no query): `{ file: { id, url } }` when the file is on disk,
//!   `404 File with key <id> not found` when not. `DELETE /admin/uploads/:id`: the file removed
//!   if it is there (a missing one is no error) and `{ id, object: "file", deleted: true }`.
//! - `POST /admin/products/import` (deprecated) without a multipart body: `400 No file was
//!   uploaded for importing`. With a file, the import workflow runs in Medusa.
//! - `POST /admin/uploads/presigned-urls`: the body's zod messages, and `400 Invalid file type`
//!   for a MIME type `util.MIMEType` cannot parse because it has no `/`. A valid one goes to the
//!   file provider (the local one answers `url: "/admin/uploads"` and a new ULID file name).
//! - `POST /admin/products/imports`: the body's zod messages; a valid body starts the chunked
//!   import workflow in Medusa.
//! - `POST /admin/products/imports/:transaction_id/confirm` and the deprecated
//!   `/admin/products/import/:transaction_id/confirm`: with no `workflow_execution` row of the
//!   import workflow for that transaction, the workflow engine's storage finds nothing and
//!   `setStepSuccess` throws `404 Transaction <id> could not be found.`. A waiting import goes
//!   to Medusa.
//! - `POST /admin/customers/export`: the body's zod messages (`format`); a valid body with no
//!   query or an `email` filter, for customers without orders, answers
//!   `202 { transaction_id: "auto-<ULID>" }` and runs the export in the background
//!   ([`background::plan_customer_export`]).
//! - `POST /hooks/payment/:provider`: a provider that is not an enabled, live payment provider
//!   answers `400 Webhook Error: Payment provider pp_<x> is not configured` (`text/html`, as
//!   `res.send` writes it). An enabled one, with no body or a JSON object: `200 OK` and
//!   `payment.webhook_received` added to the bus with the provider as given, the body, the raw
//!   body (a serialized `Buffer`) and the request headers, delayed five seconds with three
//!   attempts.
//!
//! Left to Medusa entirely: the product, order and inventory item exports (a workflow in the
//! background writes a file and a notification) and the import confirmations of a waiting
//! import (a step of a workflow in the workflow engine).

use crate::{
    Shared,
    admin::admin_user,
    auth_mfa::{json_object, medusa_error, without_cors, zod},
    auth_routes::with_body,
    background::{self, CustomerExport, LocalFiles},
    medusa_http,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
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
    fields_query: bool,
) -> Result<Option<Response>, sqlx::Error> {
    let query_ok = if fields_query {
        plain_fields_query(parts)
    } else {
        parts.uri.query().is_none()
    };
    if multipart(parts)
        || json_object(parts, body).is_none()
        || !query_ok
        || admin_user(state, &parts.headers).await.is_none()
    {
        return Ok(None);
    }
    Ok(Some(medusa_error(
        StatusCode::BAD_REQUEST,
        "invalid_data",
        message,
    )))
}

/// No query, or only a `fields` list of plain names: `validateAndTransformQuery` accepts it and
/// the route's refusal comes first (the file entity has no allowed-fields list).
fn plain_fields_query(parts: &Parts) -> bool {
    let Some(query) = parts.uri.query() else {
        return true;
    };
    let pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    matches!(pairs.as_slice(), [(k, v)] if k == "fields"
        && !v.is_empty()
        && v.split(',').all(|f| !f.is_empty()
            && f.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')))
}

pub async fn upload(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "upload", |state, parts, body| async move {
        if multipart(&parts) {
            return multipart_upload(&state, &parts, &body).await;
        }
        no_file(&state, &parts, &body, "No files were uploaded", true).await
    })
    .await
}

/// `upload.array("files")` then `uploadFilesWorkflow`: each file's buffer goes to the provider
/// as base64, which `decodeFileContent` turns back into the same bytes, and is written under
/// `<Date.now()>-<originalname>` (`access: "public"`).
async fn multipart_upload(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(files) = LocalFiles::get() else {
        return Ok(None);
    };
    if parts.uri.query().is_some() || admin_user(state, &parts.headers).await.is_none() {
        return Ok(None);
    }
    let Some(uploads) = form_files(&parts.headers, body) else {
        return Ok(None);
    };
    let mut answer = Vec::with_capacity(uploads.len());
    for (name, content) in uploads {
        let key = format!("{}-{name}", background::now_ms());
        if let Err(err) = files.write(&key, content).await {
            eprintln!("rustdusa: upload of {key} failed: {err}");
            return Ok(Some(unknown_error()));
        }
        answer.push(json!({ "id": key, "url": files.url(&key) }));
    }
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "files": answer }),
    )))
}

/// Medusa's error handler for a plain `Error`.
fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({
            "code": "unknown_error",
            "type": "unknown_error",
            "message": "An unknown error occurred.",
        }),
    )
}

/// The files of a `multipart/form-data` body, when every part is a file of the field `files`
/// with a plain file name (and at most a `Content-Type` besides its disposition), as `multer`
/// would hand them to the route. Anything else (text fields, other field names, encoded or
/// unusual names, a malformed body, no file at all) is `None`.
fn form_files<'a>(headers: &HeaderMap, body: &'a [u8]) -> Option<Vec<(String, &'a [u8])>> {
    let content_type = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let mut params = content_type.split(';');
    if !params
        .next()?
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return None;
    }
    let mut boundary = None;
    for p in params {
        let (k, v) = p.trim().split_once('=')?;
        if !k.eq_ignore_ascii_case("boundary") || boundary.is_some() {
            return None;
        }
        let v = v
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(v);
        boundary = Some(v.to_owned());
    }
    let boundary = boundary.filter(|b| !b.is_empty() && b.len() <= 70)?;
    let first = format!("--{boundary}\r\n");
    let delimiter = format!("\r\n--{boundary}");
    let mut rest = body.strip_prefix(first.as_bytes())?;
    let mut out = Vec::new();
    loop {
        let end_of_headers = find(rest, b"\r\n\r\n")?;
        let head = std::str::from_utf8(&rest[..end_of_headers]).ok()?;
        let after = &rest[end_of_headers + 4..];
        let end = find(after, delimiter.as_bytes())?;
        let mut name = None;
        for line in head.split("\r\n") {
            let (key, value) = line.split_once(':')?;
            if key.eq_ignore_ascii_case("content-disposition") && name.is_none() {
                name = Some(file_name(value)?);
            } else if !key.eq_ignore_ascii_case("content-type") {
                return None;
            }
        }
        out.push((name?, &after[..end]));
        rest = &after[end + delimiter.len()..];
        if let Some(tail) = rest.strip_prefix(b"--") {
            if !(tail.is_empty() || tail == b"\r\n") {
                return None;
            }
            break;
        }
        rest = rest.strip_prefix(b"\r\n")?;
    }
    Some(out)
}

/// The file name of `form-data; name="files"; filename="<plain>"`.
fn file_name(disposition: &str) -> Option<String> {
    let mut params = disposition.split(';');
    if !params.next()?.trim().eq_ignore_ascii_case("form-data") {
        return None;
    }
    let (mut field, mut file) = (None, None);
    for p in params {
        let (k, v) = p.trim().split_once('=')?;
        let v = v.strip_prefix('"')?.strip_suffix('"')?;
        match k {
            "name" if field.is_none() => field = Some(v),
            "filename" if file.is_none() => file = Some(v),
            _ => return None,
        }
    }
    if field? != "files" {
        return None;
    }
    file.filter(|f| LocalFiles::plain_key(f)).map(str::to_owned)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `GET /admin/uploads/:id` (`retrieveFile`: the local provider's `getPresignedDownloadUrl`)
/// and `DELETE /admin/uploads/:id` (`deleteFilesWorkflow`: the provider's `delete`).
pub async fn upload_file(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    with_body(
        state,
        req,
        "upload file",
        move |state, parts, body| async move {
            let Some(files) = LocalFiles::get() else {
                return Ok(None);
            };
            if !(method == Method::GET || method == Method::DELETE)
                || parts.uri.path().contains('%')
                || !LocalFiles::plain_key(&id)
                || json_object(&parts, &body).is_none()
                || !admin_answerable(&state, &parts).await
            {
                return Ok(None);
            }
            let path = files.path(&id);
            let found = match tokio::fs::metadata(&path).await {
                Ok(meta) => Some(meta.is_file()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return Ok(None),
            };
            // A directory passes `fs.access` too: left to Medusa.
            if found == Some(false) {
                return Ok(None);
            }
            if method == Method::GET {
                return Ok(Some(match found {
                    Some(_) => medusa_http::json(
                        StatusCode::OK,
                        &json!({ "file": { "id": id, "url": files.url(&id) } }),
                    ),
                    None => medusa_error(
                        StatusCode::NOT_FOUND,
                        "not_found",
                        &format!("File with key {id} not found"),
                    ),
                }));
            }
            if found.is_some()
                && let Err(err) = tokio::fs::remove_file(&path).await
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Ok(None);
            }
            Ok(Some(medusa_http::json(
                StatusCode::OK,
                &json!({ "id": id, "object": "file", "deleted": true }),
            )))
        },
    )
    .await
}

/// `POST /admin/products/imports/:transaction_id/confirm`.
pub async fn product_imports_confirm(
    State(state): State<Shared>,
    Path(transaction): Path<String>,
    req: Request<Body>,
) -> Response {
    import_confirm(state, transaction, req, "import-products-as-chunks").await
}

/// `POST /admin/products/import/:transaction_id/confirm` (deprecated).
pub async fn product_import_confirm(
    State(state): State<Shared>,
    Path(transaction): Path<String>,
    req: Request<Body>,
) -> Response {
    import_confirm(state, transaction, req, "import-products").await
}

/// `workflowEngineService.setStepSuccess` on the import's confirmation step: the Redis workflow
/// engine's storage looks the transaction up in `workflow_execution` (and Redis, whose state
/// only counts next to a row); with no row, the transaction is not found.
async fn import_confirm(
    state: Shared,
    transaction: String,
    req: Request<Body>,
    workflow: &'static str,
) -> Response {
    with_body(
        state,
        req,
        "import confirm",
        move |state, parts, body| async move {
            if parts.uri.path().contains('%')
                || transaction.is_empty()
                || json_object(&parts, &body).is_none()
                || !admin_answerable(&state, &parts).await
            {
                return Ok(None);
            }
            let exists: bool = sqlx::query_scalar(
                "select exists (select 1 from workflow_execution where workflow_id = $1 \
                 and transaction_id = $2 and deleted_at is null)",
            )
            .bind(workflow)
            .bind(&transaction)
            .fetch_one(&state.db)
            .await?;
            if exists {
                return Ok(None);
            }
            Ok(Some(medusa_error(
                StatusCode::NOT_FOUND,
                "not_found",
                &format!("Transaction {transaction} could not be found."),
            )))
        },
    )
    .await
}

pub async fn product_import(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "product import",
        |state, parts, body| async move {
            no_file(
                &state,
                &parts,
                &body,
                "No file was uploaded for importing",
                false,
            )
            .await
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

/// `POST /admin/customers/export`: `validateAndTransformBody` (the zod messages, before the
/// query is read), then `validateAndTransformQuery`; a valid request starts
/// `exportCustomersWorkflow` and answers its transaction id.
pub async fn customer_export(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "customer export",
        |state, parts, body| async move {
            let Some(body) = json_object(&parts, &body) else {
                return Ok(None);
            };
            let Some(admin) = admin_user(&state, &parts.headers).await else {
                return Ok(None);
            };
            match zod::check(&body, CUSTOMER_EXPORT) {
                zod::Outcome::Valid => {}
                zod::Outcome::Invalid(answer) => return Ok(Some(answer)),
                zod::Outcome::Unknown => return Ok(None),
            }
            let (Some(files), Some(_)) = (LocalFiles::get(), state.events.as_ref()) else {
                return Ok(None);
            };
            let Some(email) = export_filter(&parts) else {
                return Ok(None);
            };
            let batch_size = match body.get("batch_size") {
                None => None,
                Some(v) => match parse_int(v) {
                    Some(n) if n > 0 => Some(n),
                    _ => return Ok(None),
                },
            };
            let export = CustomerExport {
                to: admin.actor_id,
                csv: body.get("format").and_then(Value::as_str) == Some("csv"),
                batch_size,
                email,
            };
            let Some(planned) = background::plan_customer_export(&state, &export).await? else {
                return Ok(None);
            };
            background::finish_customer_export(state.clone(), planned, files);
            Ok(Some(medusa_http::json(
                StatusCode::ACCEPTED,
                &json!({ "transaction_id": format!("auto-{}", ulid::Ulid::new()) }),
            )))
        },
    )
    .await
}

/// The export's filters this port reads: none (`Some(None)`), or one `email` (`Some(Some)`).
/// Other filters, pagination or `fields` go to Medusa (`None`).
fn export_filter(parts: &Parts) -> Option<Option<String>> {
    let Some(query) = parts.uri.query() else {
        return Some(None);
    };
    let pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    match pairs.as_slice() {
        [(k, v)] if k == "email" && !v.is_empty() && !v.contains(['[', ']']) => {
            Some(Some(v.clone()))
        }
        _ => None,
    }
}

/// `parseInt(batch_size)` for the values this port reads: a whole number, or a string of
/// digits.
fn parse_int(v: &Value) -> Option<usize> {
    match v {
        Value::Number(n) => n.as_u64().and_then(|n| usize::try_from(n).ok()),
        Value::String(s)
            if !s.is_empty() && s.len() < 10 && s.bytes().all(|b| b.is_ascii_digit()) =>
        {
            s.parse().ok()
        }
        _ => None,
    }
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
                return webhook_received(&state, &parts, &provider, &body).await;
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

/// An enabled provider: `eventBus.emit({ name: "payment.webhook_received", data: { provider,
/// payload: { data: req.body, rawData: req.rawBody, headers: req.headers } } }, { delay: 5000,
/// attempts: 3 })` (the payment module's `webhook_delay` and `webhook_retries` are unset), then
/// `res.sendStatus(200)`. Answered for no body (`req.body` is `{}`, no raw body) or a JSON
/// object whose numbers are integers (re-serialized as JavaScript would), with headers Node
/// would hand over as they came: lower-case names, each once, ASCII values.
async fn webhook_received(
    state: &Shared,
    parts: &Parts,
    provider: &str,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    if state.events.is_none() || parts.uri.path().contains('%') {
        return Ok(None);
    }
    let Some(data) = json_object(parts, body) else {
        return Ok(None);
    };
    let data = Value::Object(data);
    if !integers_only(&data) {
        return Ok(None);
    }
    let mut headers = Map::new();
    for (name, value) in &parts.headers {
        let Ok(value) = value.to_str() else {
            return Ok(None);
        };
        if headers.contains_key(name.as_str()) || !value.is_ascii() {
            return Ok(None);
        }
        headers.insert(name.as_str().to_owned(), Value::from(value));
    }
    let mut payload = Map::new();
    payload.insert("data".into(), data);
    if !body.is_empty() {
        let bytes: Vec<Value> = body.iter().map(|b| Value::from(*b)).collect();
        payload.insert("rawData".into(), json!({ "type": "Buffer", "data": bytes }));
    }
    payload.insert("headers".into(), Value::Object(headers));
    let event = json!({ "provider": provider, "payload": payload });
    if let Err(err) =
        background::emit_delayed(state, "payment.webhook_received", event, 5000, 3).await
    {
        eprintln!("rustdusa: payment webhook event not published: {err}");
        return Ok(Some(without_cors(medusa_http::html(
            StatusCode::BAD_REQUEST,
            &format!("Webhook Error: {err}"),
        ))));
    }
    Ok(Some(without_cors(medusa_http::text(StatusCode::OK, "OK"))))
}

/// Whether every number is an integer JavaScript holds exactly, so that `JSON.stringify` of the
/// parsed body writes it as this port does.
fn integers_only(v: &Value) -> bool {
    match v {
        Value::Number(n) => {
            n.as_i64().is_some_and(|i| i.unsigned_abs() <= 1 << 53)
                || n.as_u64().is_some_and(|u| u <= 1 << 53)
        }
        Value::Array(a) => a.iter().all(integers_only),
        Value::Object(m) => m.values().all(integers_only),
        _ => true,
    }
}
