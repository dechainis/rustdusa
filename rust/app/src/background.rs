//! What Medusa 2.23.1 does after (or besides) answering a request, for the routes of
//! `admin/files_exports.rs` and `admin/exports.rs`: the local file provider's disk, an event
//! added to the bus with a delay, and the export workflows that run in the background. Notes:
//! `rust/research/files-background.md` and `rust/research/exports.md`.
//!
//! - **Local files** (`@medusajs/file-local`, the file module's default provider): files live in
//!   `<Medusa's cwd>/static` (`upload_dir`, and `private_upload_dir` for the private ones, the same
//!   directory by default) and their URL is `http://localhost:9000/static/<key>` (`backend_url`).
//!   rustdusa reads and writes the same directory, named by `RUSTDUSA_FILE_DIR`; without it every
//!   route that touches a file goes to Medusa. A store that configures the provider (another
//!   directory, a backend URL, another provider such as S3) must leave `RUSTDUSA_FILE_DIR` unset.
//! - **Delayed events**: `eventBus.emit(event, { delay, attempts })` adds the job with BullMQ's
//!   `addDelayedJob` script (`bullmq/add-delayed-job.lua`, dumped by
//!   `reference/src/scripts/dump-bullmq-delayed.js`) and the options
//!   `{ removeOnComplete: true, attempts, priority: 100, delay }`.
//! - **Exports** (`exportCustomersWorkflow` here, the product, inventory and order ones in
//!   `admin/exports.rs`): the rows, then the file (`private-<ms>-<ms>-<kind>-exports.<ext>`),
//!   then a `feed` notification to the admin user that asked, with its two module events. The
//!   reads are done before answering (so a case this port does not cover is forwarded before
//!   anything is written); the file, the notification and the events are written in the
//!   background, after the `202`, as Medusa's asynchronous step does. `json2csv` and
//!   `Date.prototype.toString()` are below.

use crate::{Shared, fields, graph::Graph, store::payment_collections::module_event};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// `Date.now()`.
pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

// ---------------------------------------------------------------------------------------------
// The local file provider

/// The local file provider with its default options, on the directory `RUSTDUSA_FILE_DIR`.
pub struct LocalFiles {
    dir: PathBuf,
}

/// The provider's `backend_url` default.
const BACKEND_URL: &str = "http://localhost:9000/static";

impl LocalFiles {
    /// `None` without `RUSTDUSA_FILE_DIR`: the routes that touch files go to Medusa.
    pub fn get() -> Option<&'static LocalFiles> {
        static FILES: OnceLock<Option<LocalFiles>> = OnceLock::new();
        FILES
            .get_or_init(|| {
                std::env::var("RUSTDUSA_FILE_DIR")
                    .ok()
                    .filter(|d| !d.is_empty())
                    .map(|d| LocalFiles { dir: d.into() })
            })
            .as_ref()
    }

    /// A key this port handles: characters that need no escaping in a URL or a path and no
    /// directory (`path.parse` would split one off), not `.` or `..` (which `getUploadFilePath`
    /// resolves to the directory itself or refuses).
    pub fn plain_key(key: &str) -> bool {
        !key.is_empty()
            && key != "."
            && key != ".."
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }

    /// `getUploadFileUrl`: the backend URL with the key joined to its path.
    pub fn url(&self, key: &str) -> String {
        format!("{BACKEND_URL}/{key}")
    }

    pub fn path(&self, key: &str) -> PathBuf {
        self.dir.join(key)
    }

    /// `upload`: `ensureDirExists`, then the file written whole.
    pub async fn write(&self, key: &str, bytes: &[u8]) -> std::io::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        tokio::fs::write(self.path(key), bytes).await
    }
}

// ---------------------------------------------------------------------------------------------
// Delayed events

const PREFIX: &str = "RedisEventBusService:events-queue:";
const DELAYED_SCRIPT: &str = include_str!("../bullmq/add-delayed-job.lua");

/// Adds one event to the bus as `eventBus.emit({ name, data }, { delay, attempts })` does: not
/// grouped, metadata `{ created_at, published_at }`, the default priority.
pub async fn emit_delayed(
    state: &Shared,
    name: &str,
    data: Value,
    delay_ms: u32,
    attempts: u32,
) -> Result<(), redis::RedisError> {
    let Some(bus) = state.events.as_ref() else {
        return Ok(());
    };
    let mut connection = bus.connection().await?;
    let now = now_ms();
    let stamp = crate::medusa_http::iso(chrono::Utc::now());
    let payload = json!({
        "data": data,
        "metadata": { "created_at": stamp, "published_at": stamp },
    })
    .to_string();
    let script = redis::Script::new(DELAYED_SCRIPT);
    let mut invocation = script.prepare_invoke();
    for key in ["marker", "meta", "id", "delayed", "completed", "events"] {
        invocation.key(format!("{PREFIX}{key}"));
    }
    invocation
        .arg(job_arguments(name, now as f64))
        .arg(payload)
        .arg(delayed_options(attempts, delay_ms));
    let _: redis::Value = invocation.invoke_async(&mut connection).await?;
    Ok(())
}

/// The msgpack `[prefix, "", name, timestamp, nil x 6]` BullMQ sends (as in `events.rs`).
fn job_arguments(name: &str, timestamp_ms: f64) -> Vec<u8> {
    let mut out = vec![0x9a];
    pack_str(&mut out, PREFIX);
    pack_str(&mut out, "");
    pack_str(&mut out, name);
    out.push(0xcb);
    out.extend_from_slice(&timestamp_ms.to_be_bytes());
    out.extend_from_slice(&[0xc0; 6]);
    out
}

/// `{ removeOnComplete: true, attempts, priority: 100, delay }`: the bus's defaults, then the
/// emit's options (`attempts` keeps its place, `delay` is new), packed as msgpackr packs them.
fn delayed_options(attempts: u32, delay_ms: u32) -> Vec<u8> {
    let mut out = vec![0x84];
    pack_str(&mut out, "removeOnComplete");
    out.push(0xc3);
    pack_str(&mut out, "attempts");
    pack_uint(&mut out, attempts);
    pack_str(&mut out, "priority");
    pack_uint(&mut out, 100);
    pack_str(&mut out, "delay");
    pack_uint(&mut out, delay_ms);
    out
}

fn pack_uint(out: &mut Vec<u8>, n: u32) {
    match n {
        0..=127 => out.push(n as u8),
        128..=255 => out.extend_from_slice(&[0xcc, n as u8]),
        256..=65535 => {
            out.push(0xcd);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        _ => {
            out.push(0xce);
            out.extend_from_slice(&n.to_be_bytes());
        }
    }
}

fn pack_str(out: &mut Vec<u8>, s: &str) {
    match s.len() {
        n @ 0..=31 => out.push(0xa0 | n as u8),
        n @ 32..=255 => out.extend_from_slice(&[0xd9, n as u8]),
        n => {
            out.push(0xda);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
    }
    out.extend_from_slice(s.as_bytes());
}

// ---------------------------------------------------------------------------------------------
// The customer export

/// What `exportCustomersStep` asks `query.graph` for (its `DEFAULT_FIELDS`, then the route's
/// default fields, deduplicated: only `deleted_at` is new), without the `orders.*` fields, which
/// are read by the order reader ([`customer_orders`]).
const CUSTOMER_FIELDS: [&str; 15] = [
    "id",
    "email",
    "first_name",
    "last_name",
    "company_name",
    "phone",
    "has_account",
    "created_by",
    "created_at",
    "updated_at",
    "metadata",
    "addresses.*",
    "groups.id",
    "groups.name",
    "deleted_at",
];

/// The `orders.*` fields of `DEFAULT_FIELDS`, in their order; the link then adds `customer_id`.
const CUSTOMER_ORDER_FIELDS: [&str; 7] = [
    "id",
    "display_id",
    "status",
    "email",
    "currency_code",
    "total",
    "created_at",
];

pub struct CustomerExport {
    /// `req.auth_context.actor_id`, the notification's `to`.
    pub to: String,
    pub csv: bool,
    /// The body's `batch_size`, already `parseInt`-ed.
    pub batch_size: Option<usize>,
    /// The `email` filter of the query string.
    pub email: Option<String>,
}

/// The one enabled provider of the `feed` channel, which `sendNotificationsStep` uses; `None`
/// (forwarded) for none or several.
pub async fn feed_provider(db: &sqlx::PgPool) -> Result<Option<String>, sqlx::Error> {
    let provider: Vec<String> = sqlx::query_scalar(
        "select id from notification_provider where is_enabled and 'feed' = any(channels) \
         and deleted_at is null",
    )
    .fetch_all(db)
    .await?;
    Ok(match provider.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    })
}

/// The file's content and the notification, when this port covers the export: the reader can
/// write every record and every order of theirs, and the `feed` channel has exactly one enabled
/// provider. `Ok(None)`: Medusa runs it.
///
/// Every list the export makes goes through the customer and order modules' `list`, which order
/// by the primary key when the caller gives no order (`applyDefaultOrdering` of
/// `MedusaInternalService`): the ids are collected by `id`, each batch is read in `id` order,
/// and each customer's orders come by `id`.
pub async fn plan_customer_export(
    state: &Shared,
    export: &CustomerExport,
) -> Result<Option<PlannedExport>, sqlx::Error> {
    let db = &state.db;
    let Some(provider) = feed_provider(db).await? else {
        return Ok(None);
    };
    // `collectCustomerIdsToExportStep`: pages of `batch_size` (200 by default).
    let page = export.batch_size.unwrap_or(200) as i64;
    let mut ids: Vec<String> = Vec::new();
    loop {
        let found: Vec<String> = sqlx::query_scalar(
            "select id from customer where deleted_at is null \
             and ($1::text is null or email = $1) order by id asc limit $2 offset $3",
        )
        .bind(&export.email)
        .bind(page)
        .bind(ids.len() as i64)
        .fetch_all(db)
        .await?;
        let n = found.len() as i64;
        ids.extend(found);
        if n < page {
            break;
        }
    }
    // `exportCustomersStep`: batches of `batch_size` (50 by default).
    let batch = export.batch_size.unwrap_or(50);
    let node = fields::tree(&CUSTOMER_FIELDS.map(str::to_owned));
    let mut content = String::new();
    if !export.csv {
        content.push('[');
    }
    let mut written = false;
    for chunk in ids.chunks(batch) {
        let graph =
            Graph::new(db, "customer").with_joiner_aliases(crate::admin_customers::JOINER_ALIASES);
        let Some(records) = graph.fetch("Customer", chunk, &node).await? else {
            return Ok(None);
        };
        let mut records: Vec<Value> = records;
        for r in records.iter_mut() {
            if !crate::store::js_numbers(r) {
                return Ok(None);
            }
            let Value::Object(m) = r else { return Ok(None) };
            let Some(id) = m.get("id").and_then(Value::as_str).map(str::to_owned) else {
                return Ok(None);
            };
            let Some(orders) = customer_orders(db, &id).await? else {
                return Ok(None);
            };
            m.insert("orders".into(), Value::Array(orders));
        }
        if records.is_empty() {
            continue;
        }
        if export.csv {
            let Some(csv) = json2csv(&records, !written, None) else {
                return Ok(None);
            };
            if written {
                content.push('\n');
            }
            content.push_str(&csv);
        } else {
            if written {
                content.push(',');
            }
            let chunk: Vec<String> = records.iter().map(Value::to_string).collect();
            content.push_str(&chunk.join(","));
        }
        written = true;
    }
    if !export.csv {
        content.push(']');
    }
    let (extension, mime) = if export.csv {
        ("csv", "text/csv")
    } else {
        ("json", "application/json")
    };
    Ok(Some(PlannedExport {
        content,
        file: format!("customer-exports.{extension}"),
        mime,
        title: "Customer export",
        to: export.to.clone(),
        provider,
    }))
}

/// A customer's `orders` as the export's `query.graph` writes them: the order module's orders
/// of the customer by `id`, each with `CUSTOMER_ORDER_FIELDS` (its `total` worked out by the
/// order module, see [`crate::store::orders`]) and then the link's `customer_id`. `None` for an
/// order the order reader declines, or a draft order (not checked).
async fn customer_orders(
    db: &sqlx::PgPool,
    customer: &str,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    use crate::store::orders::{self, Mode, Shape};
    let found = sqlx::query(
        "select id, is_draft_order from \"order\" where customer_id = $1 and deleted_at is null \
         order by id asc",
    )
    .bind(customer)
    .fetch_all(db)
    .await?;
    let node = fields::tree(&CUSTOMER_ORDER_FIELDS.map(str::to_owned));
    let mut out = Vec::with_capacity(found.len());
    for row in found {
        use sqlx::Row;
        if row.get::<bool, _>("is_draft_order") {
            return Ok(None);
        }
        let id: String = row.get("id");
        let Some(shape) = Shape::of(&node, &node) else {
            return Ok(None);
        };
        let Some(order) = orders::read(db, &id, shape, Mode::Graph, true).await? else {
            return Ok(None);
        };
        let mut record = Map::new();
        for f in CUSTOMER_ORDER_FIELDS {
            let Some(v) = order.get(f) else {
                return Ok(None);
            };
            record.insert(f.to_owned(), v.clone());
        }
        record.insert("customer_id".into(), Value::from(customer));
        let mut record = Value::Object(record);
        if !crate::store::js_numbers(&mut record) {
            return Ok(None);
        }
        out.push(record);
    }
    Ok(Some(out))
}

// ---------------------------------------------------------------------------------------------
// The end of every export workflow

/// An export whose reads are done: the file's content, and what its notification says.
pub struct PlannedExport {
    pub content: String,
    /// The file name after `<Date.now()>-`.
    pub file: String,
    pub mime: &'static str,
    /// The notification's title (`Customer export`, ...); its description is
    /// `<title> completed successfully!`.
    pub title: &'static str,
    pub to: String,
    pub provider: String,
}

/// The export's writes, in the background, as the workflows' asynchronous step and the steps
/// after it do: the file through the provider's upload stream (`private-<Date.now()>-<filename>`),
/// `useQueryGraphStep` on the file (its URL), then `sendNotificationsStep` (the row created
/// `pending`, the local provider "sends" it, the row updated to `success`) and the notification
/// module's two events, released when the workflow ends.
pub fn finish_export(state: Shared, planned: PlannedExport, files: &'static LocalFiles) {
    tokio::spawn(async move {
        if let Err(err) = write_export(&state, planned, files).await {
            eprintln!("rustdusa: export failed in the background: {err}");
        }
    });
}

async fn write_export(
    state: &Shared,
    planned: PlannedExport,
    files: &'static LocalFiles,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let filename = format!("{}-{}", now_ms(), planned.file);
    let key = format!("private-{}-{filename}", now_ms());
    files.write(&key, planned.content.as_bytes()).await?;
    let url = files.url(&key);
    let id = format!("noti_{}", ulid::Ulid::new());
    let data = json!({
        "title": planned.title,
        "description": format!("{} completed successfully!", planned.title),
        "file": { "filename": filename, "url": url, "mimeType": planned.mime },
    });
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "insert into notification (id, \"to\", channel, template, data, provider_id, status, \
         created_at, updated_at) values ($1, $2, 'feed', 'admin-ui', $3, $4, 'pending', $5, $5)",
    )
    .bind(&id)
    .bind(&planned.to)
    .bind(&data)
    .bind(&planned.provider)
    .bind(chrono::Utc::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    sqlx::query("update notification set status = 'success', updated_at = $2 where id = $1")
        .bind(&id)
        .bind(chrono::Utc::now())
        .execute(&state.db)
        .await?;
    if let Some(bus) = state.events.as_ref() {
        let group = format!("{}", ulid::Ulid::new());
        bus.emit(vec![
            module_event(
                "notification.notification.created",
                &id,
                ("notification", "notification", "created"),
                &group,
            ),
            module_event(
                "notification.notification.updated",
                &id,
                ("notification", "notification", "updated"),
                &group,
            ),
        ])
        .await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// `Date.prototype.toString()`

/// A date as JavaScript's `Date.prototype.toString()` writes it in Medusa's process, which the
/// product and inventory exports put in their files (`json2csv` calls `toString` on a `Date`):
/// `Fri Dec 04 2026 15:05:32 GMT-0500 (Peru Standard Time)`, in the process's local time zone
/// with ICU's long name for it. `None` (the export goes to Medusa) for a zone this port has not
/// checked: only UTC and `America/Lima` (fixed at -05:00 since 1994), read from `TZ` or the
/// system's `/etc/localtime`, as Node reads them. rustdusa runs beside Medusa with the same
/// environment.
pub fn js_date_string(iso: &str) -> Option<String> {
    let (name, offset, from_year) = local_zone()?;
    let at = chrono::DateTime::parse_from_rfc3339(iso).ok()?;
    let local = at.with_timezone(&chrono::FixedOffset::east_opt(*offset)?);
    use chrono::Datelike;
    if local.year() < *from_year || local.year() > 9999 {
        return None;
    }
    Some(format!(
        "{} GMT{} ({name})",
        local.format("%a %b %d %Y %H:%M:%S"),
        local.format("%z")
    ))
}

/// The process's time zone, when it is one [`js_date_string`] writes: ICU's name, the offset in
/// seconds and the first year the offset holds.
fn local_zone() -> Option<&'static (&'static str, i32, i32)> {
    static ZONE: OnceLock<Option<(&'static str, i32, i32)>> = OnceLock::new();
    ZONE.get_or_init(|| {
        let name = match std::env::var("TZ") {
            Ok(tz) => tz.trim_start_matches(':').to_owned(),
            Err(_) => {
                let link = std::fs::read_link("/etc/localtime").ok()?;
                let link = link.to_str()?;
                link.split_once("zoneinfo/")?.1.to_owned()
            }
        };
        match name.as_str() {
            "UTC" | "Etc/UTC" | "Etc/Universal" | "Universal" | "Etc/Zulu" | "Zulu" => {
                Some(("Coordinated Universal Time", 0, 1000))
            }
            "America/Lima" => Some(("Peru Standard Time", -5 * 3600, 1995)),
            _ => None,
        }
    })
    .as_ref()
}

// ---------------------------------------------------------------------------------------------
// json-2-csv 5.6.0, with the options the export steps pass

/// `json2csv(records, { keys, prependHeader, arrayIndexesAsKeys: true, expandNestedObjects:
/// true, expandArrayObjects: true, unwindArrays: false, preventCsvInjection: true,
/// emptyFieldValue: "" })`. Without `keys` (the customer, inventory and order exports) the
/// header is [`export_keys`] of these records; the product export passes the keys it collected
/// over every product. `None` for values this port has not checked (keys with dots or
/// backslashes, numbers JavaScript would print with an exponent, arrays of arrays).
pub fn json2csv(
    records: &[Value],
    prepend_header: bool,
    keys: Option<&[String]>,
) -> Option<String> {
    let header = match keys {
        Some(keys) => keys.to_vec(),
        None => export_keys(records)?,
    };
    let mut lines = Vec::with_capacity(records.len() + 1);
    if prepend_header {
        lines.push(header.iter().map(|h| wrap(h)).collect::<Vec<_>>().join(","));
    }
    for record in records {
        let mut cells = Vec::with_capacity(header.len());
        for field in &header {
            cells.push(wrap(&cell(evaluate(record, field))?));
        }
        lines.push(cells.join(","));
    }
    Some(lines.join("\n"))
}

/// `deeks.deepKeysFromList` of the records, flattened and deduplicated in first-seen order (what
/// `json2csv` makes its header of, and what `appendProductExportKeys` collects).
pub fn export_keys(records: &[Value]) -> Option<Vec<String>> {
    let mut header: Vec<String> = Vec::new();
    for record in records {
        let Value::Object(m) = record else {
            return None;
        };
        let mut keys = Vec::new();
        deep_keys("", m, &mut keys)?;
        for k in keys {
            if !header.contains(&k) {
                header.push(k);
            }
        }
    }
    Some(header)
}

/// `deeks.deepKeys` with `arrayIndexesAsKeys`, `expandNestedObjects`, `expandArrayObjects` and
/// `ignoreEmptyArraysWhenExpanding`: nested objects with keys and non-empty arrays are walked
/// (array items by index), empty arrays give no key, the rest are leaves.
fn deep_keys(base: &str, object: &Map<String, Value>, out: &mut Vec<String>) -> Option<()> {
    for (key, value) in object {
        if key.contains(['.', '\\']) || key.is_empty() {
            return None;
        }
        let name = if base.is_empty() {
            key.clone()
        } else {
            format!("{base}.{key}")
        };
        match value {
            Value::Object(inner) if !inner.is_empty() => deep_keys(&name, inner, out)?,
            Value::Array(items) if !items.is_empty() => {
                for (i, item) in items.iter().enumerate() {
                    let path = format!("{name}.{i}");
                    match item {
                        Value::Object(inner) => deep_keys(&path, inner, out)?,
                        Value::Array(_) => return None,
                        _ => push_unique(out, path),
                    }
                }
            }
            Value::Array(_) => {}
            _ => push_unique(out, name),
        }
    }
    Some(())
}

fn push_unique(out: &mut Vec<String>, key: String) {
    if !out.contains(&key) {
        out.push(key);
    }
}

/// `doc-path`'s `evaluatePath` for keys without dots: each segment indexes an object or an
/// array; a missing step is `None` (which the converter writes as the empty value).
fn evaluate<'a>(record: &'a Value, path: &str) -> Option<&'a Value> {
    let mut node = record;
    for segment in path.split('.') {
        node = match node {
            Value::Object(m) => m.get(segment)?,
            Value::Array(a) => a.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(node)
}

/// One value as `processRecords` writes it: empty fields (`undefined`, `null`, `""`, an empty
/// array) as `""`, strings without a leading formula character unless they read as a number,
/// numbers and booleans by `toString`, an object by `JSON.stringify` (an empty one as `{}`).
/// A non-empty array (which the converter may unwrap) is not checked.
fn cell(value: Option<&Value>) -> Option<String> {
    Some(match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) if s.is_empty() => String::new(),
        Some(Value::String(s)) => {
            if js_number_string(s) {
                s.clone()
            } else {
                strip_formula(s)
            }
        }
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) if i.unsigned_abs() <= (1 << 53) => i.to_string(),
            Some(_) => return None,
            // A fraction: `toString` writes what `JSON.stringify` writes, which the readers'
            // `js_numbers` already checked; an exponent is left to Medusa.
            None => {
                let text = n.to_string();
                if n.as_u64().is_some() || text.contains(['e', 'E']) {
                    return None;
                }
                text
            }
        },
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        // An object under a key that is a leaf in another record (`Variant Metadata` of a variant
        // with metadata, beside variants without): `JSON.stringify`, whose text is serde's for
        // values the readers' `js_numbers` checked (keys in the stored order).
        Some(v @ Value::Object(_)) => v.to_string(),
        Some(_) => return None,
    })
}

/// `fieldValue.replace(/^[ \t\r]*[=+\-@\t\r]+/g, '')`.
fn strip_formula(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && matches!(bytes[i], b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r') {
        i += 1;
    }
    if i == start {
        // No formula character after the blanks: the expression still matches when the blanks
        // end with a tab or a carriage return (backtracking gives it to the second class).
        if start > 0 && matches!(bytes[start - 1], b'\t' | b'\r') {
            return s[start..].to_owned();
        }
        return s.to_owned();
    }
    s[i..].to_owned()
}

/// `!isNaN(Number(s))` for a non-empty string: JavaScript's string to number conversion.
fn js_number_string(s: &str) -> bool {
    // JavaScript's white space and line terminators (not U+0085, which Rust counts).
    let t = s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
    if t.is_empty() {
        return true;
    }
    if matches!(t, "Infinity" | "+Infinity" | "-Infinity") {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            return !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix));
        }
    }
    let unsigned = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mantissa, exponent) = match unsigned.find(['e', 'E']) {
        Some(i) => (&unsigned[..i], Some(&unsigned[i + 1..])),
        None => (unsigned, None),
    };
    let (int, frac) = match mantissa.find('.') {
        Some(i) => (&mantissa[..i], &mantissa[i + 1..]),
        None => (mantissa, ""),
    };
    let digits = |d: &str| d.chars().all(|c| c.is_ascii_digit());
    if int.is_empty() && frac.is_empty() || !digits(int) || !digits(frac) {
        return false;
    }
    match exponent {
        None => true,
        Some(e) => {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && digits(e)
        }
    }
}

/// `wrapFieldValueIfNecessary`: quotes doubled, and the value quoted when it holds a comma, a
/// quote or a line break.
fn wrap(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_as_medusa_wrote_it() {
        // From a plain Medusa's customer export of the fixture (format csv, no filter), with
        // the three customers cut to the columns that matter.
        let records = vec![
            json!({"id": "a", "phone": "+49 30 000000", "metadata": null,
                   "addresses": [{"id": "x", "city": "Berlin"}, {"id": "y", "city": "Hamburg"}],
                   "groups": [], "orders": []}),
            json!({"id": "b", "phone": null, "metadata": null, "addresses": [], "groups": [],
                   "orders": [{"id": "o", "total": 50}]}),
        ];
        let csv = json2csv(&records, true, None).unwrap();
        assert_eq!(
            csv,
            "id,phone,metadata,addresses.0.id,addresses.0.city,addresses.1.id,addresses.1.city,orders.0.id,orders.0.total\n\
             a,49 30 000000,,x,Berlin,y,Hamburg,,\n\
             b,,,,,,,o,50"
        );
    }

    #[test]
    fn csv_values() {
        assert_eq!(strip_formula("=SUM(A1)"), "SUM(A1)");
        assert_eq!(strip_formula("  @x"), "x");
        assert_eq!(strip_formula("  x"), "  x");
        assert!(js_number_string("-12.5e3"));
        assert!(js_number_string(" 0x1F "));
        assert!(!js_number_string("+49 30"));
        assert!(!js_number_string("."));
        assert_eq!(wrap("a,b"), "\"a,b\"");
        assert_eq!(wrap("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(cell(Some(&json!("-5"))).unwrap(), "-5");
        assert_eq!(cell(Some(&json!({}))).unwrap(), "{}");
    }

    #[test]
    fn delayed_options_are_packed_like_msgpackr() {
        let packed = delayed_options(3, 5000);
        let mut expect = vec![0x84, 0xb0];
        expect.extend_from_slice(b"removeOnComplete");
        expect.push(0xc3);
        expect.push(0xa8);
        expect.extend_from_slice(b"attempts");
        expect.push(0x03);
        expect.push(0xa8);
        expect.extend_from_slice(b"priority");
        expect.push(100);
        expect.push(0xa5);
        expect.extend_from_slice(b"delay");
        expect.extend_from_slice(&[0xcd, 0x13, 0x88]);
        assert_eq!(packed, expect);
    }

    #[test]
    fn plain_keys() {
        assert!(LocalFiles::plain_key("1796561482790-a.txt"));
        assert!(!LocalFiles::plain_key(".."));
        assert!(!LocalFiles::plain_key("a/b"));
        assert!(!LocalFiles::plain_key("a b"));
    }
}
