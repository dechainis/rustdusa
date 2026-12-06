//! What Medusa 2.23.1 does after (or besides) answering a request, for the routes of
//! `admin/files_exports.rs`: the local file provider's disk, an event added to the bus with a
//! delay, and the customer export workflow that runs in the background. Notes:
//! `rust/research/files-background.md`.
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
//! - **Customer export** (`exportCustomersWorkflow`): the customers' ids, then the file
//!   (`private-<ms>-<ms>-customer-exports.{json,csv}`), then a `feed` notification to the admin
//!   user that asked, with its two module events. The reads are done before answering (so a case
//!   this port does not cover is forwarded before anything is written); the file, the
//!   notification and the events are written in the background, after the `202`, as Medusa's
//!   asynchronous step does.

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
/// default fields, deduplicated: only `deleted_at` is new), without the `orders.*` fields: this
/// port only exports customers without orders, whose `orders` is `[]`.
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

pub struct CustomerExport {
    /// `req.auth_context.actor_id`, the notification's `to`.
    pub to: String,
    pub csv: bool,
    /// The body's `batch_size`, already `parseInt`-ed.
    pub batch_size: Option<usize>,
    /// The `email` filter of the query string.
    pub email: Option<String>,
}

/// The file's content and the notification, when this port covers the export: every customer
/// the filter finds has no order, the reader can write each of them, and the `feed` channel has
/// exactly one enabled provider. `Ok(None)`: Medusa runs it.
pub async fn plan_customer_export(
    state: &Shared,
    export: &CustomerExport,
) -> Result<Option<PlannedExport>, sqlx::Error> {
    let db = &state.db;
    let provider: Vec<String> = sqlx::query_scalar(
        "select id from notification_provider where is_enabled and 'feed' = any(channels) \
         and deleted_at is null",
    )
    .fetch_all(db)
    .await?;
    let [provider] = provider.as_slice() else {
        return Ok(None);
    };
    // `collectCustomerIdsToExportStep`: pages of `batch_size` (200 by default), no ORDER BY.
    let page = export.batch_size.unwrap_or(200) as i64;
    let mut ids: Vec<String> = Vec::new();
    loop {
        let found: Vec<String> = sqlx::query_scalar(
            "select id from customer where deleted_at is null \
             and ($1::text is null or email = $1) limit $2 offset $3",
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
    let with_orders: bool = sqlx::query_scalar(
        "select exists (select 1 from \"order\" where deleted_at is null and customer_id = any($1))",
    )
    .bind(&ids)
    .fetch_one(db)
    .await?;
    if with_orders {
        return Ok(None);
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
            m.insert("orders".into(), json!([]));
        }
        if records.is_empty() {
            continue;
        }
        if export.csv {
            let Some(csv) = json2csv(&records, !written) else {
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
    Ok(Some(PlannedExport {
        content,
        csv: export.csv,
        to: export.to.clone(),
        provider: provider.clone(),
    }))
}

pub struct PlannedExport {
    content: String,
    csv: bool,
    to: String,
    provider: String,
}

/// The export's writes, in the background: the file through the provider's upload stream
/// (`private-<Date.now()>-<filename>`), then `sendNotificationsStep` (the row created
/// `pending`, the local provider "sends" it, the row updated to `success`) and the notification
/// module's two events, released when the workflow ends.
pub fn finish_customer_export(state: Shared, planned: PlannedExport, files: &'static LocalFiles) {
    tokio::spawn(async move {
        if let Err(err) = write_export(&state, planned, files).await {
            eprintln!("rustdusa: customer export failed in the background: {err}");
        }
    });
}

async fn write_export(
    state: &Shared,
    planned: PlannedExport,
    files: &'static LocalFiles,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (extension, mime) = if planned.csv {
        ("csv", "text/csv")
    } else {
        ("json", "application/json")
    };
    let filename = format!("{}-customer-exports.{extension}", now_ms());
    let key = format!("private-{}-{filename}", now_ms());
    files.write(&key, planned.content.as_bytes()).await?;
    let url = files.url(&key);
    let id = format!("noti_{}", ulid::Ulid::new());
    let data = json!({
        "title": "Customer export",
        "description": "Customer export completed successfully!",
        "file": { "filename": filename, "url": url, "mimeType": mime },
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
// json-2-csv 5.6.0, with the options `exportCustomersStep` passes

/// `json2csv(records, { prependHeader, arrayIndexesAsKeys: true, expandNestedObjects: true,
/// expandArrayObjects: true, unwindArrays: false, preventCsvInjection: true,
/// emptyFieldValue: "" })`. `None` for values this port has not checked (keys with dots or
/// backslashes, numbers that are not plain integers, arrays of arrays).
pub fn json2csv(records: &[Value], prepend_header: bool) -> Option<String> {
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
/// numbers and booleans by `toString`, an empty object as `{}`.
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
        Some(Value::Number(n)) => {
            let i = n.as_i64()?;
            if i.unsigned_abs() > (1 << 53) {
                return None;
            }
            i.to_string()
        }
        Some(Value::Array(a)) if a.is_empty() => String::new(),
        Some(Value::Object(m)) if m.is_empty() => "{}".into(),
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
        let csv = json2csv(&records, true).unwrap();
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
