//! Admin API writes of prices and marketing, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/{promotions,campaigns,price-lists}`, the workflows of
//! `@medusajs/core-flows/{promotion,price-list}` and the promotion and pricing modules). Notes:
//! `rust/research/admin-pricing.md`.
//!
//! - [`campaigns`]: `POST /admin/campaigns`, `POST` and `DELETE /admin/campaigns/:id`;
//! - [`promotions`]: `POST /admin/promotions`, `POST` and `DELETE /admin/promotions/:id`;
//! - [`price_lists`]: `POST /admin/price-lists`, `POST` and `DELETE /admin/price-lists/:id`;
//! - [`rule_options`]: `GET /admin/promotions/rule-attribute-options/:rule_type`.
//!
//! Who may write: the same check as the admin reads ([`crate::admin_customers::admin_actor`]: a
//! plain bearer token of a `user`, no cookie, no header only Medusa handles, no RBAC module).
//! Every write is one database transaction; its events are published after it commits
//! ([`crate::events`]). The answer is the row read again with the request's `fields`, as the
//! routes' `refetch*` helpers do, by the readers of the admin GET routes.
//!
//! Left to Medusa, on every route: a query other than `fields`, `additional_data` (hooks), a body
//! with a key or a value these routes do not take as is, and every error the validators or the
//! workflows raise (Medusa writes its own 400s and 404s). The batch routes (promotion rules,
//! campaign promotions, price list prices and products) and the rule value options are forwarded
//! as they come.

pub mod campaigns;
pub mod price_list_prices;
pub mod price_lists;
pub mod pricing_batches;
pub mod pricing_depth;
pub mod promotion_rules;
pub mod promotions;
pub mod rule_options;

use crate::{
    Shared, auth_routes,
    events::{Event, Events},
};
use axum::http::{HeaderMap, header, request::Parts};
use serde_json::{Map, Value, json};

/// Whether an admin route may be answered here (see the module's doc).
fn admin(state: &Shared, headers: &HeaderMap) -> bool {
    !headers.contains_key(header::COOKIE)
        && crate::admin_customers::admin_actor(state, headers).is_some()
}

/// What every write needs before it reads the body: the admin check and Medusa's event bus.
fn writable<'a>(state: &'a Shared, parts: &Parts) -> Option<&'a Events> {
    admin(state, &parts.headers).then_some(())?;
    state.events.as_ref()
}

/// A JSON object body, when the request says it is JSON.
fn object_body(headers: &HeaderMap, body: &[u8]) -> Option<Map<String, Value>> {
    if !auth_routes::is_json(headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// Medusa's timestamps: JavaScript dates, whole milliseconds.
fn now() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

/// A text value as Postgres stores it from JavaScript: a string without NUL.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.contains('\0') => Some(s.clone()),
        _ => None,
    }
}

/// A text value or `null` (zod's `nullish`).
fn nullable_text(v: &Value) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        v => text(v).map(Some),
    }
}

/// A whole number JavaScript and Postgres hold the same way (what zod's `number()` passes and an
/// `integer` or `numeric` column stores as written). Fractions and huge numbers are left to
/// Medusa.
fn whole(v: &Value) -> Option<i64> {
    let n = v.as_i64()?;
    (n.unsigned_abs() < 1 << 31).then_some(n)
}

/// A date as `z.coerce.date()` (or a date column given a string) reads it, when it is written
/// exactly as `Date.toISOString()` writes it: anything else (other formats, offsets, out of range
/// years) goes to Medusa rather than trust two date parsers to agree.
fn iso_date(v: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let s = v.as_str()?;
    let parsed = chrono::DateTime::parse_from_rfc3339(s)
        .ok()?
        .with_timezone(&chrono::Utc);
    (crate::medusa_http::iso(parsed) == s).then_some(parsed)
}

/// A date or `null`.
fn nullable_date(v: &Value) -> Option<Option<chrono::DateTime<chrono::Utc>>> {
    match v {
        Value::Null => Some(None),
        v => iso_date(v).map(Some),
    }
}

/// A metadata object as `JSON.parse`, zod's `record` and `JSON.stringify` leave it: no
/// `__proto__` key, no NUL, numbers JavaScript writes the same way.
fn metadata(v: &Value) -> Option<Map<String, Value>> {
    fn clean(v: &Value) -> bool {
        match v {
            Value::String(s) => !s.contains('\0'),
            Value::Array(a) => a.iter().all(clean),
            Value::Object(m) => m
                .iter()
                .all(|(k, v)| k != "__proto__" && !k.contains('\0') && clean(v)),
            Value::Number(n) => {
                n.is_i64() && n.as_i64().is_some_and(|i| i.unsigned_abs() < 1 << 53)
            }
            _ => true,
        }
    }
    let Value::Object(m) = v else { return None };
    clean(v).then(|| m.clone())
}

/// A big number column's `raw_` value for a whole number: `{ value, precision: 20 }`.
fn raw(n: i64) -> Value {
    json!({ "value": n.to_string(), "precision": 20 })
}

/// The events of one workflow run: they share its group id.
struct Published {
    group: String,
    events: Vec<Event>,
}

impl Published {
    fn new() -> Published {
        Published {
            group: ulid::Ulid::new().to_string(),
            events: Vec::new(),
        }
    }

    /// A module's own event (`promotion.promotion.created`), from `source`.
    fn module(&mut self, name: &'static str, source: &str, object: &str, action: &str, id: &str) {
        let metadata = [
            ("source", source),
            ("object", object),
            ("action", action),
            ("eventGroupId", self.group.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect();
        self.events.push(Event {
            name,
            data: json!({ "id": id }),
            metadata,
            internal: true,
        });
    }

    /// A workflow's event (`promotion.created`), with its data.
    fn workflow(&mut self, name: &'static str, data: Value) {
        self.events.push(Event {
            name,
            data,
            metadata: [("eventGroupId".to_owned(), self.group.as_str().into())]
                .into_iter()
                .collect(),
            internal: false,
        });
    }

    async fn emit(self, events: &Events, what: &str) {
        if let Err(err) = events.emit(self.events).await {
            eprintln!("rustdusa: {what}, but its events were not published: {err}");
        }
    }
}

/// `GET <path>` with the request's query and credentials, answered by Medusa: the answer of a
/// write already done here when the reader declines its row.
async fn medusa_read(state: &Shared, parts: &Parts, path: &str) -> axum::response::Response {
    let uri = match parts.uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_owned(),
    };
    let mut read = axum::extract::Request::new(axum::body::Body::empty());
    if let Ok(uri) = uri.parse() {
        *read.uri_mut() = uri;
    }
    if let Some(v) = parts.headers.get(header::AUTHORIZATION) {
        read.headers_mut().insert(header::AUTHORIZATION, v.clone());
    }
    state.upstream.forward(read).await
}
