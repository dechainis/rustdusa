//! Money on orders with Medusa's own payment provider (`pp_system_default`); see
//! `rust/research/order-money.md`.
//!
//! - `POST /admin/orders/:id/credit-lines` (`createOrderCreditLinesWorkflow`): the summary's
//!   pending difference checked, then a `credit_line` order change of one `CREDIT_LINE_ADD`,
//!   confirmed at once: a new order version (items, shipping rows and credit lines copied, the
//!   new credit line with `metadata.created_in_version`, a summary worked out again from the
//!   transactions). Answered with the order (`query.graph`, the retrieve fields).
//! - `POST /admin/payments/:id/refund` (`refundPaymentWorkflow`): a `refund` row, the collection
//!   refreshed, an `order_transaction` of minus the amount on the order's summary, and, when the
//!   refund is more than the order still owes, a credit line version for the rest
//!   (`createOrderRefundCreditLinesWorkflow`). Answered with the payment (`refetchPayment`).
//! - `POST /admin/orders/:id/cancel` (`cancelOrderWorkflow`): the reservations of the order's
//!   line items deleted (the reserved stock given back), an uncaptured payment canceled or a
//!   captured one refunded (`refundCapturedPaymentsWorkflow`, whose transaction names the
//!   payment, not the refund), a credit line version for what was refunded (also for 0), the
//!   collection `canceled`, the order `canceled`. Answered with the order (`remoteQuery`).
//! - The refusals Medusa answers before writing on these routes and on the capture, the
//!   payment collections and `payment-sessions/authorize`: the body validators' 400s (strict
//!   zod objects), the unknown query keys, the 404s and the workflows' checks. Their successes
//!   stay with `admin::payment_writes` (capture, collections) or with Medusa (authorize: the
//!   system provider never leaves a session `pending_authorization`).
//!
//! Answered for an admin's bearer token, a JSON body, a query of at most `fields`, the system
//! provider, a currency of two decimals and amounts of at most two, an order with one payment
//! collection of at most one payment, items and shipping rows the version copy has been
//! checked against (no tax line, adjustment, return, claim or exchange), no active order
//! change. Each write is one database transaction; its events go on Medusa's bus after the
//! commit, the workflow's own first.

use super::{
    payment_writes::{
        self, SYSTEM_PROVIDER, add_transaction, amount, currency_ok, read_body, rebuild,
        refresh_collection,
    },
    writes::{self, Published, object_body},
};
use crate::{
    Shared,
    admin::payments::{PAYMENTS, keys_out_of_order},
    admin_customers,
    auth::AuthContext,
    decimal::Dec,
    events::Events,
    fields::Node,
    locking,
    store::{
        is_id, js_number, new_id, or_forward,
        orders::{self, Mode, Shape},
        reply,
    },
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

type Tx<'a> = Transaction<'a, Postgres>;
type Answer = Result<Option<Response>, sqlx::Error>;
type At = chrono::DateTime<chrono::Utc>;

const ORDER_CONFIG: &str = super::orders::RETRIEVE_CONFIG;

// =============================================================================================
// What every route checks first

/// An admin's request these routes may answer: Medusa's bus, no cookie, a bearer token of a
/// user.
async fn gate<'a>(state: &'a Shared, parts: &Parts) -> Option<(&'a Events, AuthContext)> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let user = super::admin_user(state, &parts.headers).await?;
    Some((events, user))
}

fn invalid(message: impl Into<String>) -> Option<Response> {
    Some(writes::error(400, "invalid_data", message.into()))
}

fn not_allowed(message: impl Into<String>) -> Option<Response> {
    Some(writes::error(400, "not_allowed", message.into()))
}

fn not_found(message: impl Into<String>) -> Option<Response> {
    Some(writes::error(404, "not_found", message.into()))
}

/// The zod validators of these routes, as `validateAndTransformBody` runs them (the object made
/// strict, at most three issues, `Invalid request: ` and the issues joined by `; `). Only the
/// kinds below are written; anything else is left to Medusa.
mod zod {
    use serde_json::{Map, Value};

    #[derive(Clone, Copy)]
    pub enum Kind {
        /// `z.number()`.
        Num,
        /// `z.number().positive()`.
        Positive,
        /// `z.string()`.
        Str,
        /// `z.record(z.string(), z.unknown())`: an object (`nullish`: or `null`).
        Record { nullable: bool },
    }

    pub struct Field(pub &'static str, pub Kind, pub bool);

    /// How a template literal prints a received value, for the values written here.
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
                (f.fract() != 0.0 && f.abs() >= 1e-6 && f.abs() < 1e21).then(|| f.to_string())
            }
            Value::Array(_) => None,
        }
    }

    /// The issue of one field: `Some(None)` none, `None` one not written here.
    fn issue(field: &Field, v: Option<&Value>) -> Option<Option<String>> {
        let Field(name, kind, required) = field;
        let Some(v) = v else {
            return Some(required.then(|| format!("Field '{name}' is required")));
        };
        let wrong = |expected: &str| {
            printed(v).map(|got| {
                Some(format!(
                    "Expected type: '{expected}' for field '{name}', got: '{got}'"
                ))
            })
        };
        match (kind, v) {
            (Kind::Num, Value::Number(_)) | (Kind::Str, Value::String(_)) => Some(None),
            (Kind::Positive, Value::Number(n)) => {
                let f = n.as_f64()?;
                Some(
                    (f <= 0.0).then(|| {
                        format!("Value for field '{name}' too small, expected at least: '0'")
                    }),
                )
            }
            (Kind::Num | Kind::Positive, _) => wrong("number"),
            (Kind::Str, _) => wrong("string"),
            (Kind::Record { .. }, Value::Object(_)) => Some(None),
            (Kind::Record { nullable: true }, Value::Null) => Some(None),
            (Kind::Record { .. }, _) => None,
        }
    }

    /// `Ok(())` when the body passes, `Err(Some(message))` for Medusa's 400, `Err(None)` for a
    /// body with an issue not written here.
    pub fn check(body: &Map<String, Value>, schema: &[Field]) -> Result<(), Option<String>> {
        let mut issues = Vec::new();
        for field in schema {
            match issue(field, body.get(field.0)) {
                None => return Err(None),
                Some(Some(m)) => issues.push(m),
                Some(None) => {}
            }
        }
        let unknown: Vec<&str> = body
            .keys()
            .map(String::as_str)
            .filter(|k| !schema.iter().any(|f| f.0 == *k))
            .collect();
        if !unknown.is_empty() {
            issues.push(format!("Unrecognized fields: '{}'", unknown.join(", ")));
        }
        if issues.is_empty() {
            return Ok(());
        }
        issues.truncate(3);
        Err(Some(format!("Invalid request: {}", issues.join("; "))))
    }
}

use zod::{Field, Kind};

/// The body checked against `schema`: `Ok(body)`, or the answer (`Some` a 400, `None` forward).
fn body(
    parts: &Parts,
    bytes: &[u8],
    schema: &[Field],
) -> Result<Map<String, Value>, Option<Response>> {
    let Some(body) = object_body(parts, bytes) else {
        return Err(None);
    };
    match zod::check(&body, schema) {
        Ok(()) => Ok(body),
        Err(message) => Err(message.and_then(invalid)),
    }
}

/// `createSelectParams` (strict, `fields` alone): the `fields` tree, or the answer (`Some` the
/// 400 of unknown keys, `None` forward). Keys are kept in the order they came.
fn select_query(parts: &Parts, config: &str) -> Result<Node, Option<Response>> {
    let raw = parts.uri.query().unwrap_or("");
    let mut fields = None;
    let mut unknown: Vec<String> = Vec::new();
    for (k, v) in form_urlencoded::parse(raw.as_bytes()) {
        if k.contains(['[', '\u{FFFD}']) || v.contains('\u{FFFD}') {
            return Err(None);
        }
        if k == "fields" {
            if fields.replace(v.into_owned()).is_some() {
                return Err(None);
            }
        } else if unknown.iter().any(|u| *u == k) {
            return Err(None);
        } else {
            unknown.push(k.into_owned());
        }
    }
    if !unknown.is_empty() {
        return Err(invalid(format!(
            "Invalid request: Unrecognized fields: '{}'",
            unknown.join(", ")
        )));
    }
    let mut q = std::collections::HashMap::new();
    if let Some(f) = fields {
        q.insert("fields".to_owned(), f);
    }
    Ok(crate::store::take_fields(&mut q, config))
}

/// A body amount (a JSON number) as a plain decimal of at most two decimals.
fn decimal(v: &Value) -> Option<Dec> {
    let Value::Number(n) = v else {
        return None;
    };
    let text = js_number(&n.to_string())?.to_string();
    amount(&text)
}

fn raw(d: &Dec) -> Option<Value> {
    Some(json!({ "value": d.to_raw()?, "precision": 20 }))
}

/// A decimal as a JavaScript number in a jsonb document.
fn number(d: &Dec) -> Option<Value> {
    js_number(&d.to_raw()?)
}

fn negative(d: &Dec) -> bool {
    !d.is_zero() && d.le(&Dec::zero())
}

/// The epsilon of a currency of two decimals (`getEpsilonFromDecimalPrecision(2)`).
fn epsilon() -> Dec {
    Dec::unit(2)
}

fn parse_raw(text: Option<String>) -> Option<Dec> {
    text.as_deref().and_then(amount)
}

// =============================================================================================
// The order as a credit line version is made from

/// An order item of the current version, copied as it is to the new one.
struct ItemCopy {
    line_item_id: String,
    /// `quantity`, `fulfilled`, `shipped`, `return_requested`, `return_received`,
    /// `return_dismissed`, `written_off`, `delivered`, as the insert takes them.
    quantities: [String; 8],
    unit_price: String,
    metadata: Option<Value>,
}

/// A credit line of the current version, copied to the new one.
struct LineCopy {
    reference: Option<String>,
    reference_id: Option<String>,
    amount: Dec,
    metadata: Option<Value>,
}

/// What `applyOrderChanges_` reads of the order (`items.detail`, `summary`, `total`, the
/// transactions and credit lines), when it holds nothing the copy here was not checked against.
struct Current {
    id: String,
    version: i32,
    items: Vec<ItemCopy>,
    shipping: Vec<(String, At, At)>,
    lines: Vec<LineCopy>,
    /// The module's total of the version (credit lines taken off).
    total: Dec,
}

/// A whole quantity as Postgres prints a `numeric` Medusa wrote from a JavaScript number.
fn quantity(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with("00")
}

/// A price as Medusa writes it (no trailing zeros).
fn plain_price(text: &str) -> bool {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && (int == "0" || !int.starts_with('0'))
        && (frac.is_empty() && !text.contains('.')
            || !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && !frac.ends_with('0'))
}

/// Rows of `table` of the order's version in id order, when Postgres stores them in that order
/// too (Medusa reads them with no ORDER BY).
async fn same_order(
    tx: &mut Tx<'_>,
    table: &str,
    id: &str,
    version: i32,
) -> Result<bool, sqlx::Error> {
    let sql = format!(
        "select coalesce(array_agg(id order by id), '{{}}') = coalesce(array_agg(id order by ctid), '{{}}') \
         from \"{table}\" where order_id = $1 and version = $2 and deleted_at is null"
    );
    sqlx::query_scalar(&sql)
        .bind(id)
        .bind(version)
        .fetch_one(&mut **tx)
        .await
}

/// The order's total as the module computes it (`query.graph` of `total`).
async fn order_total(state: &Shared, id: &str) -> Result<Option<Dec>, sqlx::Error> {
    let node = Node {
        fields: vec!["total".to_owned()],
        children: Vec::new(),
    };
    let Some(shape) = Shape::of(&node, &orders::defaults(ORDER_CONFIG)) else {
        return Ok(None);
    };
    let Some(order) = orders::read(&state.db, id, shape, Mode::Graph, true).await? else {
        return Ok(None);
    };
    Ok(order
        .get("total")
        .and_then(|t| match t {
            Value::Number(n) => js_number(&n.to_string()),
            _ => None,
        })
        .and_then(|t| Dec::parse(&t.to_string())))
}

/// The order read for a new version, inside `tx` (its row locked). `None` for anything not
/// checked: a draft, an active change, tax lines or adjustments, shipping rows of a return,
/// claim or exchange, prices with a compare-at price, rows not in id order.
async fn current(
    state: &Shared,
    tx: &mut Tx<'_>,
    id: &str,
) -> Result<Option<Current>, sqlx::Error> {
    let Some(order) = sqlx::query(
        "select version, currency_code, is_draft_order from \"order\" \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    let version: i32 = order.get("version");
    let currency: String = order.get("currency_code");
    if order.get::<bool, _>("is_draft_order") || !currency_ok(&currency) {
        return Ok(None);
    }
    let blockers: i64 = sqlx::query_scalar(
        "select (select count(*) from order_change where order_id = $1 and deleted_at is null \
                and status in ('pending', 'requested')) \
           + (select count(*) from order_line_item_adjustment a join order_item i \
                on i.item_id = a.item_id where i.order_id = $1 and a.deleted_at is null) \
           + (select count(*) from order_shipping_method_adjustment a join order_shipping s \
                on s.shipping_method_id = a.shipping_method_id \
                where s.order_id = $1 and a.deleted_at is null) \
           + (select count(*) from order_line_item_tax_line t join order_item i \
                on i.item_id = t.item_id where i.order_id = $1 and t.deleted_at is null) \
           + (select count(*) from order_shipping_method_tax_line t join order_shipping s \
                on s.shipping_method_id = t.shipping_method_id \
                where s.order_id = $1 and t.deleted_at is null) \
           + (select count(*) - 1 from order_summary where order_id = $1 and version = $2 \
                and deleted_at is null)",
    )
    .bind(id)
    .bind(version)
    .fetch_one(&mut **tx)
    .await?;
    if blockers != 0 {
        return Ok(None);
    }
    for table in ["order_item", "order_shipping", "order_credit_line"] {
        if !same_order(tx, table, id, version).await? {
            return Ok(None);
        }
    }
    let rows = sqlx::query(
        "select oi.item_id, oi.quantity::text as q0, oi.fulfilled_quantity::text as q1, \
           oi.shipped_quantity::text as q2, oi.return_requested_quantity::text as q3, \
           oi.return_received_quantity::text as q4, oi.return_dismissed_quantity::text as q5, \
           oi.written_off_quantity::text as q6, oi.delivered_quantity::text as q7, oi.metadata, \
           coalesce(oi.unit_price, li.unit_price)::text as unit_price, \
           oi.compare_at_unit_price is null and li.compare_at_unit_price is null as no_compare \
         from order_item oi join order_line_item li on li.id = oi.item_id and li.deleted_at is null \
         where oi.order_id = $1 and oi.version = $2 and oi.deleted_at is null order by oi.id",
    )
    .bind(id)
    .bind(version)
    .fetch_all(&mut **tx)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for r in &rows {
        let quantities: [String; 8] =
            std::array::from_fn(|i| r.get::<String, _>(format!("q{i}").as_str()));
        let unit_price: Option<String> = r.get("unit_price");
        let (Some(unit_price), true, true) = (
            unit_price.filter(|p| plain_price(p)),
            quantities.iter().all(|q| quantity(q)) && quantities[0] != "0",
            r.get::<bool, _>("no_compare"),
        ) else {
            return Ok(None);
        };
        items.push(ItemCopy {
            line_item_id: r.get("item_id"),
            quantities,
            unit_price,
            metadata: r
                .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
                .map(|j| j.0),
        });
    }
    let shipping_rows = sqlx::query(
        "select shipping_method_id, created_at, updated_at, \
           return_id is null and claim_id is null and exchange_id is null as plain \
         from order_shipping where order_id = $1 and version = $2 and deleted_at is null \
         order by id",
    )
    .bind(id)
    .bind(version)
    .fetch_all(&mut **tx)
    .await?;
    let mut shipping = Vec::new();
    for s in &shipping_rows {
        if !s.get::<bool, _>("plain") {
            return Ok(None);
        }
        shipping.push((
            s.get("shipping_method_id"),
            s.get("created_at"),
            s.get("updated_at"),
        ));
    }
    let line_rows = sqlx::query(
        "select reference, reference_id, raw_amount->>'value' as amount, metadata \
         from order_credit_line where order_id = $1 and version = $2 and deleted_at is null \
         order by id",
    )
    .bind(id)
    .bind(version)
    .fetch_all(&mut **tx)
    .await?;
    let mut lines = Vec::new();
    for l in &line_rows {
        let Some(amount) = parse_raw(l.get("amount")) else {
            return Ok(None);
        };
        lines.push(LineCopy {
            reference: l.get("reference"),
            reference_id: l.get("reference_id"),
            amount,
            metadata: l
                .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
                .map(|j| j.0),
        });
    }
    let Some(total) = order_total(state, id).await? else {
        return Ok(None);
    };
    Ok(Some(Current {
        id: id.to_owned(),
        version,
        items,
        shipping,
        lines,
        total,
    }))
}

/// `calculateCreditLinesTotal`'s sum: within the epsilon it counts as 0.
fn effective(sum: &Dec) -> Dec {
    if sum.abs().le(&epsilon()) {
        Dec::zero()
    } else {
        sum.clone()
    }
}

/// The transactions of the order (every version): paid, refunded and their sum.
async fn transactions(tx: &mut Tx<'_>, id: &str) -> Result<Option<(Dec, Dec, Dec)>, sqlx::Error> {
    let amounts: Vec<Option<String>> = sqlx::query_scalar(
        "select raw_amount->>'value' from order_transaction \
         where order_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    let (mut paid, mut refunded, mut total) = (Dec::zero(), Dec::zero(), Dec::zero());
    for a in amounts {
        let Some(a) = a.as_deref().and_then(|t| {
            let d = Dec::parse(t)?;
            amount(&d.abs().to_raw()?)?;
            Some(d)
        }) else {
            return Ok(None);
        };
        if negative(&a) {
            refunded = refunded.add(&a.abs());
        } else {
            paid = paid.add(&a);
        }
        total = total.add(&a);
    }
    Ok(Some((paid, refunded, total)))
}

/// `createOrderChange` + `addOrderAction` + `confirmOrderChange` of one `CREDIT_LINE_ADD`
/// (`applyChangesToOrder` with `includeTaxLinesAndAdjustmentsToPreview`): the confirmed change
/// (no `created_by`, no `confirmed_by`: the workflows pass none), its action (`details: {}`),
/// the version's items and shipping rows copied, its credit lines copied with new rows and the
/// new one after them, the summary worked out again, the order's version. Events as the module
/// emits them. `None` (drop the transaction) when a number is not one written here.
async fn credit_line_version(
    tx: &mut Tx<'_>,
    cur: &Current,
    (reference, reference_id): (Option<&str>, Option<&str>),
    value: &Dec,
    at: At,
    published: &mut Published,
) -> Result<Option<()>, sqlx::Error> {
    let version = cur.version + 1;
    let Some((paid, refunded, transaction_total)) = transactions(tx, &cur.id).await? else {
        return Ok(None);
    };
    let old_sum = cur
        .lines
        .iter()
        .fold(Dec::zero(), |acc, l| acc.add(&l.amount));
    let new_sum = old_sum.add(value);
    // The decorated total again, with the new line: the items and shipping (the old total with
    // the old lines put back) minus every line.
    let base = cur.total.add(&effective(&old_sum));
    let total = base.sub(&effective(&new_sum));
    let pending = total.sub(&transaction_total);
    let mut totals = Map::new();
    for (key, d) in [
        ("transaction_total", &transaction_total),
        ("original_order_total", &cur.total),
        ("current_order_total", &total),
        ("pending_difference", &pending),
        ("paid_total", &paid),
        ("refunded_total", &refunded),
        ("credit_line_total", value),
        ("accounting_total", &total),
    ] {
        let (Some(n), Some(r)) = (number(d), raw(d)) else {
            return Ok(None);
        };
        totals.insert(key.to_owned(), n);
        totals.insert(format!("raw_{key}"), r);
    }
    let Some(value_raw) = raw(value) else {
        return Ok(None);
    };
    let mut ids = ulid::Generator::new();
    let mut next = |prefix: &str| -> String {
        match ids.generate() {
            Ok(u) => format!("{prefix}_{u}"),
            Err(_) => new_id(prefix),
        }
    };

    let change_id = new_id("ordch");
    sqlx::query(
        "insert into order_change (id, order_id, version, change_type, status, confirmed_at, \
           created_at, updated_at) values ($1, $2, $3, 'credit_line', 'confirmed', $4, $4, $4)",
    )
    .bind(&change_id)
    .bind(&cur.id)
    .bind(version)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    let action_id = new_id("ordchact");
    sqlx::query(
        "insert into order_change_action (id, order_id, version, order_change_id, reference, \
           reference_id, action, details, amount, raw_amount, applied, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, 'CREDIT_LINE_ADD', '{}'::jsonb, $7::numeric, $8, true, \
           $9, $9)",
    )
    .bind(&action_id)
    .bind(&cur.id)
    .bind(version)
    .bind(&change_id)
    .bind(reference)
    .bind(reference_id)
    .bind(value.to_raw())
    .bind(&value_raw)
    .bind(at)
    .execute(&mut **tx)
    .await?;

    // Credit lines: the copies (with new ids), then the new line.
    let mut line_ids = Vec::new();
    for l in &cur.lines {
        let (Some(n), Some(r)) = (l.amount.to_raw(), raw(&l.amount)) else {
            return Ok(None);
        };
        let id = next("ordcl");
        sqlx::query(
            "insert into order_credit_line (id, order_id, version, reference, reference_id, \
               amount, raw_amount, metadata, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6::numeric, $7, $8, $9, $9)",
        )
        .bind(&id)
        .bind(&cur.id)
        .bind(version)
        .bind(&l.reference)
        .bind(&l.reference_id)
        .bind(n)
        .bind(r)
        .bind(&l.metadata)
        .bind(at)
        .execute(&mut **tx)
        .await?;
        line_ids.push(id);
    }
    let new_line = next("ordcl");
    sqlx::query(
        "insert into order_credit_line (id, order_id, version, reference, reference_id, amount, \
           raw_amount, metadata, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6::numeric, $7, $8, $9, $9)",
    )
    .bind(&new_line)
    .bind(&cur.id)
    .bind(version)
    .bind(reference)
    .bind(reference_id)
    .bind(value.to_raw())
    .bind(&value_raw)
    .bind(json!({ "created_in_version": version }))
    .bind(at)
    .execute(&mut **tx)
    .await?;
    line_ids.push(new_line);

    // Shipping rows: `{ ...detail, version }`, their own dates kept.
    let mut shipping_ids = Vec::new();
    for (method, created, updated) in &cur.shipping {
        let id = next("ordspmv");
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&id)
        .bind(&cur.id)
        .bind(version)
        .bind(method)
        .bind(created)
        .bind(updated)
        .execute(&mut **tx)
        .await?;
        shipping_ids.push(id);
    }

    let summary_id = new_id("ordsum");
    sqlx::query(
        "insert into order_summary (id, order_id, version, totals, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&summary_id)
    .bind(&cur.id)
    .bind(version)
    .bind(Value::Object(totals))
    .bind(at)
    .execute(&mut **tx)
    .await?;

    let mut item_ids = Vec::new();
    for item in &cur.items {
        let id = next("orditem");
        let q = &item.quantities;
        let r = |i: usize| json!({ "value": q[i], "precision": 20 });
        sqlx::query(
            "insert into order_item (id, order_id, version, item_id, quantity, raw_quantity, \
               fulfilled_quantity, raw_fulfilled_quantity, shipped_quantity, raw_shipped_quantity, \
               return_requested_quantity, raw_return_requested_quantity, \
               return_received_quantity, raw_return_received_quantity, \
               return_dismissed_quantity, raw_return_dismissed_quantity, \
               written_off_quantity, raw_written_off_quantity, delivered_quantity, \
               raw_delivered_quantity, metadata, unit_price, raw_unit_price, created_at, \
               updated_at) \
             values ($1, $2, $3, $4, $5::numeric, $6, $7::numeric, $8, $9::numeric, $10, \
               $11::numeric, $12, $13::numeric, $14, $15::numeric, $16, $17::numeric, $18, \
               $19::numeric, $20, $21, $22::numeric, $23, $24, $24)",
        )
        .bind(&id)
        .bind(&cur.id)
        .bind(version)
        .bind(&item.line_item_id)
        .bind(&q[0])
        .bind(r(0))
        .bind(&q[1])
        .bind(r(1))
        .bind(&q[2])
        .bind(r(2))
        .bind(&q[3])
        .bind(r(3))
        .bind(&q[4])
        .bind(r(4))
        .bind(&q[5])
        .bind(r(5))
        .bind(&q[6])
        .bind(r(6))
        .bind(&q[7])
        .bind(r(7))
        .bind(&item.metadata)
        .bind(&item.unit_price)
        .bind(json!({ "value": item.unit_price, "precision": 20 }))
        .bind(at)
        .execute(&mut **tx)
        .await?;
        item_ids.push(id);
    }
    sqlx::query("update \"order\" set version = $2, updated_at = $3 where id = $1")
        .bind(&cur.id)
        .bind(version)
        .bind(at)
        .execute(&mut **tx)
        .await?;

    let module = |p: &mut Published, name: &'static str, object: &str, action: &str, id: &str| {
        p.module(name, ("order", object, action), id);
    };
    module(
        published,
        "order.order-change.created",
        "order_change",
        "created",
        &change_id,
    );
    module(
        published,
        "order.order-change-action.created",
        "order_change_action",
        "created",
        &action_id,
    );
    for id in &line_ids {
        module(
            published,
            "order.order-credit-line.created",
            "order_credit_line",
            "created",
            id,
        );
    }
    for id in &shipping_ids {
        module(
            published,
            "order.order-shipping.created",
            "order_shipping",
            "created",
            id,
        );
    }
    module(
        published,
        "order.order-summary.created",
        "order_summary",
        "created",
        &summary_id,
    );
    for id in &item_ids {
        module(
            published,
            "order.order-item.created",
            "order_item",
            "created",
            id,
        );
    }
    module(
        published,
        "order.order-change.updated",
        "order_change",
        "updated",
        &change_id,
    );
    module(
        published,
        "order.order.updated",
        "order",
        "updated",
        &cur.id,
    );
    module(
        published,
        "order.order-change-action.updated",
        "order_change_action",
        "updated",
        &action_id,
    );
    Ok(Some(()))
}

/// The order answered by the admin routes: a plain `query.graph` of the order with `node`.
async fn graph_order(state: &Shared, id: &str, node: &Node) -> Result<Option<Value>, sqlx::Error> {
    let Some(shape) = Shape::of(node, &orders::defaults(ORDER_CONFIG)) else {
        return Ok(None);
    };
    Ok(orders::read(&state.db, id, shape, Mode::Graph, true)
        .await?
        .map(Value::Object))
}

/// `{ order }` once the write is done (the same read was taken before writing).
async fn order_answer(state: &Shared, id: &str, node: &Node) -> Response {
    match graph_order(state, id, node).await {
        Ok(Some(order)) => {
            if let Some(res) = reply(StatusCode::OK, json!({ "order": order })) {
                return res;
            }
            eprintln!("rustdusa: order {id} written, but its answer has numbers not ported");
        }
        Ok(None) => eprintln!("rustdusa: order {id} written, but its answer was declined"),
        Err(err) => eprintln!("rustdusa: order {id} written, but its answer failed: {err}"),
    }
    writes::error(
        500,
        "unknown_error",
        "An unknown error occurred.".to_owned(),
    )
}

/// The order's row as the workflows' first reads see it.
struct OrderRow {
    status: String,
    draft: bool,
    version: i32,
}

async fn order_row(state: &Shared, id: &str) -> Result<Option<OrderRow>, sqlx::Error> {
    let row = sqlx::query(
        "select status::text as status, is_draft_order, version from \"order\" \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.map(|r| OrderRow {
        status: r.get("status"),
        draft: r.get("is_draft_order"),
        version: r.get("version"),
    }))
}

fn order_not_found(id: &str) -> Option<Response> {
    not_found(format!("Order id not found: {id}"))
}

// =============================================================================================
// POST /admin/orders/:id/credit-lines

const CREDIT_LINE: [Field; 4] = [
    Field("amount", Kind::Num, true),
    Field("reference", Kind::Str, true),
    Field("reference_id", Kind::Str, true),
    Field("metadata", Kind::Record { nullable: true }, false),
];

pub async fn credit_lines(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = credit_line(&state, &parts, &bytes, &id).await;
    or_forward(
        &state,
        rebuild(parts, bytes),
        "admin order credit lines",
        answer,
    )
    .await
}

async fn credit_line(state: &Shared, parts: &Parts, bytes: &[u8], id: &str) -> Answer {
    if !is_id(id) {
        return Ok(None);
    }
    let Some((events, _)) = gate(state, parts).await else {
        return Ok(None);
    };
    let input = match body(parts, bytes, &CREDIT_LINE) {
        Ok(b) => b,
        Err(answer) => return Ok(answer),
    };
    let node = match select_query(parts, ORDER_CONFIG) {
        Ok(n) => n,
        Err(answer) => return Ok(answer),
    };
    // A number JavaScript and this port read alike (`MathBN.convert`).
    let Some(value) = input.get("amount").and_then(|v| {
        let Value::Number(n) = v else { return None };
        let text = js_number(&n.to_string())?.to_string();
        let d = Dec::parse(&text)?;
        amount(&d.abs().to_raw()?)?;
        Some(d)
    }) else {
        return Ok(None);
    };
    let (Some(reference), Some(reference_id)) = (
        input.get("reference").and_then(writes::string),
        input.get("reference_id").and_then(writes::string),
    ) else {
        return Ok(None);
    };
    let Some(order) = order_row(state, id).await? else {
        return Ok(order_not_found(id));
    };
    if order.draft {
        return Ok(None);
    }
    // `validateOrderCreditLinesStep` against the stored summary's pending difference.
    let pending: Vec<Option<String>> = sqlx::query_scalar(
        "select totals->'raw_pending_difference'->>'value' from order_summary \
         where order_id = $1 and version = $2 and deleted_at is null",
    )
    .bind(id)
    .bind(order.version)
    .fetch_all(&state.db)
    .await?;
    let [Some(pending)] = pending.as_slice() else {
        return Ok(None);
    };
    let Some(pd) = Dec::parse(pending) else {
        return Ok(None);
    };
    let message = if pd.is_zero() {
        Some(
            "Can only create credit lines if the order has a positive or negative pending difference",
        )
    } else if !negative(&pd) && negative(&value) {
        Some("Can only create positive credit lines if the order has a positive pending difference")
    } else if negative(&pd) && !negative(&value) && !value.is_zero() {
        Some("Can only create negative credit lines if the order has a negative pending difference")
    } else if negative(&pd) && !value.abs().le(&pd.abs()) {
        Some(
            "Cannot create more negative credit lines with amount more than the pending difference",
        )
    } else if !negative(&pd) && !value.le(&pd) {
        Some(
            "Cannot create more positive credit lines with amount more than the pending difference",
        )
    } else {
        None
    };
    if let Some(message) = message {
        return Ok(invalid(message));
    }
    // A negative credit line raises the total: not checked here.
    if negative(&value) || graph_order(state, id, &node).await?.is_none() {
        return Ok(None);
    }
    let at = writes::now();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    let Some(cur) = current(state, &mut tx, id).await? else {
        return Ok(None);
    };
    if cur.version != order.version
        || credit_line_version(
            &mut tx,
            &cur,
            (Some(&reference), Some(&reference_id)),
            &value,
            at,
            &mut published,
        )
        .await?
        .is_none()
    {
        return Ok(None);
    }
    tx.commit().await?;
    published
        .publish(events, &format!("credit line on order {id}"))
        .await;
    Ok(Some(order_answer(state, id, &node).await))
}

// =============================================================================================
// POST /admin/payments/:id/refund

const REFUND: [Field; 3] = [
    Field("amount", Kind::Positive, false),
    Field("refund_reason_id", Kind::Str, false),
    Field("note", Kind::Str, false),
];

pub async fn refund_payment(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = refund(&state, &parts, &bytes, &id).await;
    match answer {
        Ok(Some(Refunded::Answer(res))) => res,
        Ok(Some(Refunded::Written)) => {
            payment_writes::medusa_get(&state, &parts, format!("/admin/payments/{id}")).await
        }
        Ok(None) => state.upstream.forward(rebuild(parts, bytes)).await,
        Err(err) => {
            eprintln!("rustdusa: refund payment {id}: {err}");
            state.upstream.forward(rebuild(parts, bytes)).await
        }
    }
}

enum Refunded {
    Answer(Response),
    /// The write is done; its answer is read elsewhere.
    Written,
}

/// The payment as the refund reads it, with its captures and refunds summed.
struct PaymentRow {
    amount: Dec,
    captured: Dec,
    refunded: Dec,
    collection: String,
    currency: String,
    plain: bool,
}

async fn payment_row(
    db: &sqlx::PgPool,
    id: &str,
) -> Result<Option<Option<PaymentRow>>, sqlx::Error> {
    let Some(row) = sqlx::query(
        "select raw_amount->>'value' as amount, currency_code, payment_collection_id, \
           provider_id = $2 and data = '{}'::jsonb and canceled_at is null as plain, \
           (select coalesce(array_agg(raw_amount->>'value'), '{}') from capture c \
              where c.payment_id = p.id and c.deleted_at is null) as captures, \
           (select coalesce(array_agg(raw_amount->>'value'), '{}') from refund r \
              where r.payment_id = p.id and r.deleted_at is null) as refunds \
         from payment p where p.id = $1 and p.deleted_at is null",
    )
    .bind(id)
    .bind(SYSTEM_PROVIDER)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    let sum = |col: &str| -> Option<Dec> {
        row.get::<Vec<Option<String>>, _>(col)
            .into_iter()
            .try_fold(Dec::zero(), |acc, v| Some(acc.add(&amount(v.as_deref()?)?)))
    };
    let currency: String = row.get("currency_code");
    Ok(Some(
        match (
            parse_raw(row.get("amount")),
            sum("captures"),
            sum("refunds"),
        ) {
            (Some(amount), Some(captured), Some(refunded)) if currency_ok(&currency) => {
                Some(PaymentRow {
                    amount,
                    captured,
                    refunded,
                    collection: row.get("payment_collection_id"),
                    currency,
                    plain: row.get("plain"),
                })
            }
            _ => None,
        },
    ))
}

/// The order of a payment collection (`order_payment_collection`), with the order's one
/// collection: `(order, collection of the order)`. `None` for anything else.
async fn collection_order(
    db: &sqlx::PgPool,
    collection: &str,
) -> Result<Option<String>, sqlx::Error> {
    let orders: Vec<String> = sqlx::query_scalar(
        "select l.order_id from order_payment_collection l \
         join \"order\" o on o.id = l.order_id and o.deleted_at is null \
         where l.payment_collection_id = $1 and l.deleted_at is null",
    )
    .bind(collection)
    .fetch_all(db)
    .await?;
    let [order] = orders.as_slice() else {
        return Ok(None);
    };
    Ok((order_collection(db, order).await?.as_deref() == Some(collection)).then(|| order.clone()))
}

/// The order's one live payment collection (`order.payment_collections[0]`, read with no ORDER
/// BY: only answered for one).
async fn order_collection(db: &sqlx::PgPool, order: &str) -> Result<Option<String>, sqlx::Error> {
    let found: Vec<String> = sqlx::query_scalar(
        "select l.payment_collection_id from order_payment_collection l \
         join payment_collection c on c.id = l.payment_collection_id and c.deleted_at is null \
         where l.order_id = $1 and l.deleted_at is null",
    )
    .bind(order)
    .fetch_all(db)
    .await?;
    Ok(match found.as_slice() {
        [one] => Some(one.clone()),
        _ => None,
    })
}

/// `refundPayment` with the system provider: a `refund` row (`pending`, then `succeeded` once
/// the provider answers `{ data: {} }`, which leaves the payment as it is), the collection
/// refreshed. Returns the refund's id.
#[allow(clippy::too_many_arguments)]
async fn refund_row(
    tx: &mut Tx<'_>,
    payment_id: &str,
    collection: &str,
    value: &Dec,
    actor: &str,
    (note, reason): (Option<&str>, Option<&str>),
    at: At,
    published: &mut Published,
) -> Result<Option<String>, sqlx::Error> {
    let Some(value_raw) = raw(value) else {
        return Ok(None);
    };
    let id = new_id("ref");
    sqlx::query(
        "insert into refund (id, amount, raw_amount, payment_id, created_by, note, \
           refund_reason_id, status, created_at, updated_at) \
         values ($1, $2::numeric, $3, $4, $5, $6, $7, 'succeeded', $8, $8)",
    )
    .bind(&id)
    .bind(value.to_raw())
    .bind(value_raw)
    .bind(payment_id)
    .bind(actor)
    .bind(note)
    .bind(reason)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    published.module(
        "payment.refund.created",
        ("payment", "refund", "created"),
        &id,
    );
    published.module(
        "payment.refund.updated",
        ("payment", "refund", "updated"),
        &id,
    );
    if refresh_collection(tx, collection, at, published)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    Ok(Some(id))
}

async fn refund(
    state: &Shared,
    parts: &Parts,
    bytes: &[u8],
    id: &str,
) -> Result<Option<Refunded>, sqlx::Error> {
    let answer = |r: Option<Response>| Ok(r.map(Refunded::Answer));
    if !is_id(id) || keys_out_of_order(parts.uri.query(), PAYMENTS.one_config) {
        return Ok(None);
    }
    let Some((events, user)) = gate(state, parts).await else {
        return Ok(None);
    };
    let input = match body(parts, bytes, &REFUND) {
        Ok(b) => b,
        // `idempotency_key` is a field of the validator this port does not take.
        Err(_) if object_body(parts, bytes).is_some_and(|b| b.contains_key("idempotency_key")) => {
            return Ok(None);
        }
        Err(a) => return answer(a),
    };
    if let Err(a) = select_query(parts, PAYMENTS.one_config) {
        return answer(a);
    }
    let Some(node) = admin_customers::retrieve_node(parts.uri.query(), &PAYMENTS) else {
        return Ok(None);
    };
    let requested = match input.get("amount") {
        None => None,
        Some(v) => match decimal(v) {
            Some(d) => Some(d),
            None => return Ok(None),
        },
    };
    let note = input.get("note").and_then(writes::string);
    let reason = input.get("refund_reason_id").and_then(writes::string);
    let Some(payment) = payment_row(&state.db, id).await? else {
        return answer(not_found(format!("Payment id not found: {id}")));
    };
    let Some(payment) = payment else {
        return Ok(None);
    };
    // `validateRefundPaymentExceedsCapturedAmountStep`, for an amount.
    let left = |value: &Dec| payment.captured.sub(&payment.refunded.add(value));
    if let Some(value) = &requested {
        let left = left(value);
        if negative(&left.add(&epsilon())) {
            return answer(invalid(
                "You are not allowed to refund more than the captured amount",
            ));
        }
        // Within the epsilon the step passes and the refund goes past the captures.
        if negative(&left) {
            return Ok(None);
        }
    }
    if !payment.plain {
        return Ok(None);
    }
    let Some(order_id) = collection_order(&state.db, &payment.collection).await? else {
        return Ok(None);
    };
    let Some(order) = order_row(state, &order_id).await? else {
        return Ok(None);
    };
    // The credit line workflow refuses a canceled order after the refund was written.
    if order.draft || order.status == "canceled" {
        return Ok(None);
    }
    let reason_row = match &reason {
        None => None,
        Some(r) => {
            let Some(row) = sqlx::query(
                "select label, code from refund_reason where id = $1 and deleted_at is null",
            )
            .bind(r)
            .fetch_optional(&state.db)
            .await?
            else {
                return Ok(None);
            };
            Some((row.get::<String, _>("label"), row.get::<String, _>("code")))
        }
    };
    // No amount: the payment's, refused by the module past what was captured.
    let value = requested.clone().unwrap_or_else(|| payment.amount.clone());
    if requested.is_none() {
        let left = left(&value);
        if negative(&left.add(&epsilon())) {
            return answer(invalid(
                "You cannot refund more than what is captured on the payment.",
            ));
        }
        if negative(&left) {
            return Ok(None);
        }
    }
    if admin_customers::retrieve_by_id(&state.db, &PAYMENTS, id, &node)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    // The credit line: the amount, less what the order owed back when the summary was read.
    let pending: Vec<Option<String>> = sqlx::query_scalar(
        "select totals->'raw_pending_difference'->>'value' from order_summary \
         where order_id = $1 and version = $2 and deleted_at is null",
    )
    .bind(&order_id)
    .bind(order.version)
    .fetch_all(&state.db)
    .await?;
    let [Some(pending)] = pending.as_slice() else {
        return Ok(None);
    };
    let Some(pd) = Dec::parse(pending) else {
        return Ok(None);
    };
    let credit = if negative(&pd) {
        let owed = pd.abs();
        if owed.le(&value) && !owed.sub(&value).is_zero() {
            value.sub(&owed)
        } else {
            Dec::zero()
        }
    } else {
        value.clone()
    };

    let at = writes::now();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    sqlx::query("select 1 from payment where id = $1 for update")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let Some(refund_id) = refund_row(
        &mut tx,
        id,
        &payment.collection,
        &value,
        &user.actor_id,
        (note.as_deref(), reason.as_deref()),
        at,
        &mut published,
    )
    .await?
    else {
        return Ok(None);
    };
    let minus = Dec::zero().sub(&value);
    if add_transaction(
        &mut tx,
        (&order_id, order.version),
        (&minus, &payment.currency, "refund", &refund_id),
        at,
        &mut published,
    )
    .await?
    .is_none()
    {
        return Ok(None);
    }
    if !credit.is_zero() && !negative(&credit) {
        let Some(cur) = current(state, &mut tx, &order_id).await? else {
            return Ok(None);
        };
        let (reference, reference_id) = match &reason_row {
            Some((label, code)) => (label.clone(), code.clone()),
            None => ("payment_collection".to_owned(), payment.collection.clone()),
        };
        if cur.version != order.version
            || credit_line_version(
                &mut tx,
                &cur,
                (Some(&reference), Some(&reference_id)),
                &credit,
                at,
                &mut published,
            )
            .await?
            .is_none()
        {
            return Ok(None);
        }
    }
    tx.commit().await?;
    published.events.insert(
        0,
        payment_writes::workflow_event(&published, "payment.refunded", json!({ "id": id })),
    );
    published
        .publish(events, &format!("payment {id} refunded"))
        .await;
    Ok(Some(
        match admin_customers::retrieve_by_id(&state.db, &PAYMENTS, id, &node).await {
            Ok(Some(res)) => Refunded::Answer(res),
            _ => Refunded::Written,
        },
    ))
}

// =============================================================================================
// POST /admin/orders/:id/cancel

pub async fn cancel_order(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer = cancel(&state, &parts, &bytes, &id).await;
    or_forward(&state, rebuild(parts, bytes), "admin order cancel", answer).await
}

/// A reservation of a line item of the order, with its inventory level.
struct Reservation {
    id: String,
    quantity: String,
    level: String,
    reserved: String,
}

async fn cancel(state: &Shared, parts: &Parts, bytes: &[u8], id: &str) -> Answer {
    // The route has no body validator: any JSON object (or none) is ignored.
    if !is_id(id) || !(bytes.is_empty() || object_body(parts, bytes).is_some()) {
        return Ok(None);
    }
    let Some(pre) = writes::prelude(state, parts, ORDER_CONFIG).await else {
        return Ok(None);
    };
    let (events, actor, node) = (pre.events, pre.actor, pre.node);
    let Some(order) = order_row(state, id).await? else {
        return Ok(order_not_found(id));
    };
    if order.draft {
        return Ok(None);
    }
    if order.status == "canceled" {
        return Ok(invalid(format!("Order with id {id} has been canceled.")));
    }
    if order.status == "completed" {
        return Ok(not_allowed(
            "Cannot cancel a completed order. Please use the return process to handle refunds \
             or exchanges.",
        ));
    }
    let open: i64 = sqlx::query_scalar(
        "select count(*) from order_fulfillment l join fulfillment f on f.id = l.fulfillment_id \
           and f.deleted_at is null and f.canceled_at is null \
         where l.order_id = $1 and l.deleted_at is null",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if open > 0 {
        return Ok(not_allowed(
            "All fulfillments must be canceled before canceling an order",
        ));
    }
    // What is written: the reservations (under Medusa's in-memory inventory locks), one
    // collection of at most one payment.
    let fulfillments: i64 = sqlx::query_scalar(
        "select count(*) from order_fulfillment where order_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if fulfillments > 0 || !matches!(state.locking, locking::Locking::Memory) {
        return Ok(None);
    }
    let Some(collection) = order_collection(&state.db, id).await? else {
        return Ok(None);
    };
    let payments: Vec<String> = sqlx::query_scalar(
        "select id from payment where payment_collection_id = $1 and deleted_at is null",
    )
    .bind(&collection)
    .fetch_all(&state.db)
    .await?;
    let payment = match payments.as_slice() {
        [] => None,
        [p] => match payment_row(&state.db, p).await? {
            Some(Some(row)) if row.plain => Some((p.clone(), row)),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    if graph_order(state, id, &node).await?.is_none() {
        return Ok(None);
    }

    let at = writes::now();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    let Some(cur) = current(state, &mut tx, id).await? else {
        return Ok(None);
    };
    if cur.version != order.version {
        return Ok(None);
    }
    // `deleteReservationsByLineItemsStep`: the reservations of the version's line items.
    let line_items: Vec<String> = cur.items.iter().map(|i| i.line_item_id.clone()).collect();
    let rows = sqlx::query(
        "select r.id, r.quantity::text as q, r.inventory_item_id, r.location_id, \
           l.id as level, l.reserved_quantity::text as reserved \
         from reservation_item r \
         left join inventory_level l on l.inventory_item_id = r.inventory_item_id \
           and l.location_id = r.location_id and l.deleted_at is null \
         where r.line_item_id = any($1) and r.deleted_at is null order by r.id for update of r",
    )
    .bind(&line_items)
    .fetch_all(&mut *tx)
    .await?;
    let mut reservations = Vec::new();
    for r in &rows {
        let (Some(level), Some(reserved)) = (
            r.get::<Option<String>, _>("level"),
            r.get::<Option<String>, _>("reserved"),
        ) else {
            return Ok(None);
        };
        let q: String = r.get("q");
        if !quantity(&q) || !quantity(&reserved) {
            return Ok(None);
        }
        reservations.push(Reservation {
            id: r.get("id"),
            quantity: q,
            level,
            reserved,
        });
    }
    // One reservation per inventory level (the module sums them per level).
    let mut levels: Vec<&str> = reservations.iter().map(|r| r.level.as_str()).collect();
    levels.sort_unstable();
    levels.dedup();
    if levels.len() != reservations.len() || reservations.len() > 1 {
        // Several rows: the order of their events is Medusa's, not checked here.
        return Ok(None);
    }
    let mut workflow_events = vec![("order.canceled", json!({ "id": id }))];
    for r in &reservations {
        workflow_events.push((
            "reservation-item.deleted",
            json!({ "id": r.id, "order_id": id }),
        ));
    }
    for r in &reservations {
        let (Ok(q), Ok(reserved)) = (r.quantity.parse::<i64>(), r.reserved.parse::<i64>()) else {
            return Ok(None);
        };
        let left = (reserved - q).to_string();
        sqlx::query("update reservation_item set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(&r.id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "update inventory_level set reserved_quantity = $2::numeric, \
               raw_reserved_quantity = $3, updated_at = $4 where id = $1",
        )
        .bind(&r.level)
        .bind(&left)
        .bind(json!({ "value": left, "precision": 20 }))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "inventory.inventory-level.updated",
            ("inventory", "inventory_level", "updated"),
            &r.level,
        );
        published.module(
            "inventory.reservation-item.deleted",
            ("inventory", "reservation_item", "deleted"),
            &r.id,
        );
    }
    // The payment: canceled when nothing was captured, otherwise what is left refunded.
    let mut credit = Dec::zero();
    if let Some((payment_id, row)) = &payment {
        if row.captured.is_zero() {
            sqlx::query(
                "update payment set canceled_at = $2, data = '{}'::jsonb, updated_at = $2 \
                 where id = $1",
            )
            .bind(payment_id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            published.module(
                "payment.payment.updated",
                ("payment", "payment", "updated"),
                payment_id,
            );
        } else {
            let left = row.captured.sub(&row.refunded);
            if negative(&left) {
                return Ok(None);
            }
            if !left.is_zero() {
                let Some(_) = refund_row(
                    &mut tx,
                    payment_id,
                    &collection,
                    &left,
                    &actor,
                    (None, None),
                    at,
                    &mut published,
                )
                .await?
                else {
                    return Ok(None);
                };
                // `refundPaymentsWorkflow` names the payment, not the refund.
                let minus = Dec::zero().sub(&left);
                if add_transaction(
                    &mut tx,
                    (id, cur.version),
                    (&minus, &row.currency, "refund", payment_id),
                    at,
                    &mut published,
                )
                .await?
                .is_none()
                {
                    return Ok(None);
                }
                credit = left;
            }
        }
    }
    if credit_line_version(
        &mut tx,
        &cur,
        (Some("payment_collection"), Some(&collection)),
        &credit,
        at,
        &mut published,
    )
    .await?
    .is_none()
    {
        return Ok(None);
    }
    sqlx::query("update payment_collection set status = 'canceled', updated_at = $2 where id = $1")
        .bind(&collection)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    published.module(
        "payment.payment-collection.updated",
        ("payment", "payment_collection", "updated"),
        &collection,
    );
    sqlx::query(
        "update \"order\" set status = 'canceled', canceled_at = $2, updated_at = $2 where id = $1",
    )
    .bind(id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    published.module("order.order.updated", ("order", "order", "updated"), id);
    tx.commit().await?;
    for (i, (name, data)) in workflow_events.into_iter().enumerate() {
        let event = payment_writes::workflow_event(&published, name, data);
        published.events.insert(i, event);
    }
    published
        .publish(events, &format!("order {id} canceled"))
        .await;
    Ok(Some(order_answer(state, id, &node).await))
}

// =============================================================================================
// Refusals of the capture, the payment collections and the authorization

const CAPTURE: [Field; 1] = [Field("amount", Kind::Positive, false)];

/// `POST /admin/payments/:id/capture`: the validators' 400s, a missing or canceled payment, an
/// amount past what is left to capture; the capture itself is `payment_writes::capture`'s.
pub async fn capture(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    match capture_refusal(&state, &parts, &bytes, &id).await {
        Ok(Some(res)) => res,
        Ok(None) => payment_writes::capture(State(state), Path(id), rebuild(parts, bytes)).await,
        Err(err) => {
            eprintln!("rustdusa: capture payment {id}: {err}");
            state.upstream.forward(rebuild(parts, bytes)).await
        }
    }
}

async fn capture_refusal(state: &Shared, parts: &Parts, bytes: &[u8], id: &str) -> Answer {
    if !is_id(id) || gate(state, parts).await.is_none() {
        return Ok(None);
    }
    let input = match body(parts, bytes, &CAPTURE) {
        Ok(b) => b,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = select_query(parts, PAYMENTS.one_config) {
        return Ok(answer);
    }
    let requested = match input.get("amount") {
        None => None,
        Some(v) => match decimal(v) {
            Some(d) => Some(d),
            None => return Ok(None),
        },
    };
    let Some(row) = sqlx::query(
        "select raw_amount->>'value' as amount, currency_code, canceled_at is not null as canceled, \
           captured_at is not null as captured, \
           (select coalesce(array_agg(raw_amount->>'value'), '{}') from capture c \
              where c.payment_id = p.id and c.deleted_at is null) as captures \
         from payment p where p.id = $1 and p.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    else {
        return Ok(not_found(format!("Payment with id: {id} was not found")));
    };
    if row.get::<bool, _>("canceled") {
        return Ok(invalid(format!("The payment: {id} has been canceled.")));
    }
    if row.get::<bool, _>("captured") || !currency_ok(&row.get::<String, _>("currency_code")) {
        return Ok(None);
    }
    let captured = row
        .get::<Vec<Option<String>>, _>("captures")
        .into_iter()
        .try_fold(Dec::zero(), |acc, v| Some(acc.add(&amount(v.as_deref()?)?)));
    let (Some(authorized), Some(captured)) = (parse_raw(row.get("amount")), captured) else {
        return Ok(None);
    };
    let value = requested.unwrap_or_else(|| authorized.clone());
    Ok((!value.le(&authorized.sub(&captured)))
        .then(|| {
            invalid(
                "You cannot capture more than the authorized amount substracted by what is \
                 already captured.",
            )
        })
        .flatten())
}

const CREATE_COLLECTION: [Field; 2] = [
    Field("order_id", Kind::Str, true),
    Field("amount", Kind::Num, true),
];

/// The common head of the collection routes: the validators' answers before the route.
async fn collection_head(
    state: &Shared,
    parts: &Parts,
    bytes: &[u8],
    schema: &[Field],
) -> Result<Result<Map<String, Value>, Option<Response>>, sqlx::Error> {
    if gate(state, parts).await.is_none() {
        return Ok(Err(None));
    }
    let input = match body(parts, bytes, schema) {
        Ok(b) => b,
        Err(answer) => return Ok(Err(answer)),
    };
    if let Err(answer) = select_query(parts, payment_writes::COLLECTION_CONFIG) {
        return Ok(Err(answer));
    }
    Ok(Ok(input))
}

/// `POST /admin/payment-collections`: the validators' 400s and a missing order's 404; the
/// collection itself is `payment_writes::create`'s.
pub async fn create_collection(State(state): State<Shared>, req: Request<Body>) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let refusal: Answer = async {
        let input = match collection_head(&state, &parts, &bytes, &CREATE_COLLECTION).await? {
            Ok(b) => b,
            Err(answer) => return Ok(answer),
        };
        let Some(order_id) = input.get("order_id").and_then(writes::string) else {
            return Ok(None);
        };
        if !is_id(&order_id) {
            return Ok(None);
        }
        Ok(order_row(&state, &order_id)
            .await?
            .is_none()
            .then(|| order_not_found(&order_id))
            .flatten())
    }
    .await;
    match refusal {
        Ok(Some(res)) => res,
        Ok(None) => payment_writes::create(State(state), rebuild(parts, bytes)).await,
        Err(err) => {
            eprintln!("rustdusa: create payment collection: {err}");
            state.upstream.forward(rebuild(parts, bytes)).await
        }
    }
}

fn collection_not_found(id: &str) -> Option<Response> {
    not_found(format!("PaymentCollection id not found: {id}"))
}

/// `DELETE /admin/payment-collections/:id`: a missing collection (404) or one not `not_paid`
/// (400); the deletion is `payment_writes::delete`'s.
pub async fn delete_collection(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let refusal: Answer = async {
        if !is_id(&id)
            || writes::delete_prelude(&state, &parts, &bytes)
                .await
                .is_none()
        {
            return Ok(None);
        }
        let status: Option<String> = sqlx::query_scalar(
            "select status::text from payment_collection where id = $1 and deleted_at is null",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await?;
        Ok(match status.as_deref() {
            None => collection_not_found(&id),
            Some("not_paid") => None,
            Some(_) => not_allowed("Can only delete payment collections where status is not_paid"),
        })
    }
    .await;
    match refusal {
        Ok(Some(res)) => res,
        Ok(None) => payment_writes::delete(State(state), Path(id), rebuild(parts, bytes)).await,
        Err(err) => {
            eprintln!("rustdusa: delete payment collection {id}: {err}");
            state.upstream.forward(rebuild(parts, bytes)).await
        }
    }
}

const SESSION: [Field; 2] = [
    Field("provider_id", Kind::Str, true),
    Field("data", Kind::Record { nullable: false }, false),
];

/// `POST /admin/payment-collections/:id/payment-sessions`: the validators' 400s and
/// `validatePaymentSessionsDeletableStep` on the collection's one session; the new session is
/// `payment_writes::create_session`'s.
pub async fn create_session(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let refusal: Answer = async {
        if !is_id(&id) {
            return Ok(None);
        }
        if let Err(answer) = collection_head(&state, &parts, &bytes, &SESSION).await? {
            return Ok(answer);
        }
        // `validatePaymentProviderInRegionStep` runs first and is skipped for a collection with
        // no cart or a completed one.
        let Some(found) = sqlx::query(
            "select not exists(select 1 from cart_payment_collection l \
                 join cart k on k.id = l.cart_id and k.completed_at is null \
                 where l.payment_collection_id = c.id and l.deleted_at is null) as skipped \
             from payment_collection c where c.id = $1 and c.deleted_at is null",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await?
        else {
            return Ok(None);
        };
        if !found.get::<bool, _>("skipped") {
            return Ok(None);
        }
        let sessions = sqlx::query(
            "select s.id, s.status::text as status, p.id is not null as has_payment, \
               p.canceled_at is null as live, p.captured_at is not null as captured, \
               p.raw_amount->>'value' as amount, \
               (select coalesce(array_agg(raw_amount->>'value'), '{}') from refund r \
                  where r.payment_id = p.id and r.deleted_at is null) as refunds \
             from payment_session s \
             left join payment p on p.payment_session_id = s.id and p.deleted_at is null \
             where s.payment_collection_id = $1 and s.deleted_at is null",
        )
        .bind(&id)
        .fetch_all(&state.db)
        .await?;
        let [s] = sessions.as_slice() else {
            return Ok(None);
        };
        let session_id: String = s.get("id");
        let status: String = s.get("status");
        if status == "pending_authorization" {
            return Ok(not_allowed(format!(
                "Payment session with id: {session_id} can't be replaced because its status is \
                 {status}"
            )));
        }
        if !(status == "authorized" || status == "captured") {
            return Ok(None);
        }
        if s.get::<bool, _>("has_payment") && !s.get::<bool, _>("live") {
            return Ok(None);
        }
        let refunded = s
            .get::<Vec<Option<String>>, _>("refunds")
            .into_iter()
            .try_fold(Dec::zero(), |acc, v| Some(acc.add(&amount(v.as_deref()?)?)));
        let blocked = !s.get::<bool, _>("has_payment") || !s.get::<bool, _>("captured") || {
            match (refunded, parse_raw(s.get("amount"))) {
                (Some(r), Some(a)) => !a.le(&r),
                _ => return Ok(None),
            }
        };
        Ok(blocked
            .then(|| {
                not_allowed(format!(
                    "Payment session with id: {session_id} can't be replaced because it has an \
                     authorized or captured payment"
                ))
            })
            .flatten())
    }
    .await;
    match refusal {
        Ok(Some(res)) => res,
        Ok(None) => {
            payment_writes::create_session(State(state), Path(id), rebuild(parts, bytes)).await
        }
        Err(err) => {
            eprintln!("rustdusa: create payment session for {id}: {err}");
            state.upstream.forward(rebuild(parts, bytes)).await
        }
    }
}

const MARK_PAID: [Field; 2] = [
    Field("order_id", Kind::Str, true),
    Field("provider_id", Kind::Str, false),
];

/// `POST /admin/payment-collections/:id/mark-as-paid`: the validators' 400s, a missing
/// collection (404) or one not `not_paid` (400); marking it is `payment_writes::mark_as_paid`'s.
pub async fn mark_as_paid(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let refusal: Answer = async {
        if !is_id(&id) {
            return Ok(None);
        }
        if let Err(answer) = collection_head(&state, &parts, &bytes, &MARK_PAID).await? {
            return Ok(answer);
        }
        let status: Option<String> = sqlx::query_scalar(
            "select status::text from payment_collection where id = $1 and deleted_at is null",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await?;
        Ok(match status.as_deref() {
            None => collection_not_found(&id),
            Some("not_paid") => None,
            Some(_) => not_allowed("Can only mark 'not_paid' payment collection as paid"),
        })
    }
    .await;
    match refusal {
        Ok(Some(res)) => res,
        Ok(None) => {
            payment_writes::mark_as_paid(State(state), Path(id), rebuild(parts, bytes)).await
        }
        Err(err) => {
            eprintln!("rustdusa: mark payment collection {id} as paid: {err}");
            state.upstream.forward(rebuild(parts, bytes)).await
        }
    }
}

const AUTHORIZE: [Field; 1] = [Field("payment_session_id", Kind::Str, true)];

/// `POST /admin/orders/:id/payment-sessions/authorize`
/// (`authorizePaymentSessionForOrderWorkflow`): the validators' 400s, a missing session (404,
/// whatever the order) and a session not `pending_authorization` (400: every session of the
/// system provider). The order in the path is read only for the answer.
pub async fn authorize_session(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = read_body(req).await else {
        return writes::error(400, "invalid_data", "request body could not be read".into());
    };
    let answer: Answer = async {
        if !is_id(&id) || gate(&state, &parts).await.is_none() {
            return Ok(None);
        }
        let input = match body(&parts, &bytes, &AUTHORIZE) {
            Ok(b) => b,
            Err(answer) => return Ok(answer),
        };
        if let Err(answer) = select_query(&parts, ORDER_CONFIG) {
            return Ok(answer);
        }
        let Some(session_id) = input.get("payment_session_id").and_then(writes::string) else {
            return Ok(None);
        };
        let status: Option<String> = sqlx::query_scalar(
            "select status::text from payment_session where id = $1 and deleted_at is null",
        )
        .bind(&session_id)
        .fetch_optional(&state.db)
        .await?;
        Ok(match status.as_deref() {
            None => not_found(format!("PaymentSession id not found: {session_id}")),
            Some("pending_authorization") => None,
            Some(_) => not_allowed(format!(
                "Payment session {session_id} is not in pending_authorization status"
            )),
        })
    }
    .await;
    or_forward(
        &state,
        rebuild(parts, bytes),
        "admin order authorize session",
        answer,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(body: Value, schema: &[Field]) -> Result<(), Option<String>> {
        let Value::Object(body) = body else { panic!() };
        zod::check(&body, schema)
    }

    #[test]
    fn issues_as_recorded() {
        assert_eq!(
            message(json!({ "amount": 0 }), &CAPTURE),
            Err(Some(
                "Invalid request: Value for field 'amount' too small, expected at least: '0'"
                    .into()
            ))
        );
        assert_eq!(
            message(json!({ "amount": "5" }), &CAPTURE),
            Err(Some(
                "Invalid request: Expected type: 'number' for field 'amount', got: '5'".into()
            ))
        );
        assert_eq!(
            message(json!({ "amount": 5, "note": "x" }), &CAPTURE),
            Err(Some("Invalid request: Unrecognized fields: 'note'".into()))
        );
        assert_eq!(
            message(json!({ "amount": 1 }), &CREDIT_LINE),
            Err(Some(
                "Invalid request: Field 'reference' is required; Field 'reference_id' is required"
                    .into()
            ))
        );
        assert_eq!(message(json!({ "amount": 2.5 }), &CAPTURE), Ok(()));
        assert_eq!(
            message(
                json!({ "metadata": [] , "amount": 1, "reference": "r", "reference_id": "x"}),
                &CREDIT_LINE
            ),
            Err(None)
        );
    }

    #[test]
    fn credit_line_sums_within_the_epsilon_count_as_zero() {
        assert!(effective(&Dec::parse("0.01").unwrap()).is_zero());
        assert_eq!(
            effective(&Dec::parse("0.02").unwrap()).to_raw().unwrap(),
            "0.02"
        );
    }
}
