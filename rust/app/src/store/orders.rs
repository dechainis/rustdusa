//! Orders as Medusa 2.23 answers them (`@medusajs/medusa/dist/api/store/orders`, and the order
//! read of `POST /store/carts/:id/complete`), and the reader the admin order routes share
//! ([`crate::admin::orders`]). See `rust/research/orders.md`.
//!
//! An order's answer has three parts:
//! - its own columns and its stored `summary`, written in the order of the request's fields;
//! - its totals, when a field asks for one (the order module's `shouldIncludeTotals`): the module
//!   then loads the order's version of its items, shipping methods and credit lines and runs
//!   `formatOrder` with `decorateCartTotals` ([`crate::order_totals`]); the summary's
//!   `pending_difference` is worked out again;
//! - its relations, here only the route's default ones in full (`*items` with `formatOrder`'s
//!   merge of each order item into its line item and the variant and product read from the
//!   product module, the addresses, the shipping methods, the credit lines, the payment
//!   collections).
//!
//! `GET /store/orders/:id` and the admin retrieve run `getOrderDetailWorkflow`, which adds `id`,
//! `status`, `version`, `payment_collections.*` and `fulfillments.*` to the fields and then sets
//! `payment_status` and `fulfillment_status`. The lists run `getOrdersListWorkflow`: the same
//! extras for the statuses, then the payment collections, fulfillments and items are deleted
//! from each row unless the request asked for them. The cart completion reads the order with a
//! plain `query.graph`: no extras.
//!
//! Answered when every part is one this reader has been checked against: the order not a draft
//! (store), no fulfillment, at most one payment collection with nothing captured or refunded,
//! the summary of its version in one row; with totals or relations, items and shipping methods
//! of the order's version with no tax line or adjustment, both addresses, live
//! variants, rows whose physical order is their id order. Anything else goes to Medusa.

use super::{answerable, plain_query, reply, take_fields};
use crate::{Shared, auth, fields::Node, graph::Graph, medusa_http, order_totals::format_order};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row, postgres::PgRow};
use std::collections::HashMap;

pub const RETRIEVE_CONFIG: &str = "store/orders#retrieveTransformQueryConfig";
pub const LIST_CONFIG: &str = "store/orders#listTransformQueryConfig";

type Obj = Map<String, Value>;

/// The order columns this reader writes, as Medusa answers them: plain values, dates as ISO
/// strings, `metadata` as stored. `version` is not a field a store request may ask for (the
/// route drops it), but the workflows add it; the admin asks for it.
const COLUMNS: [&str; 15] = [
    "id",
    "status",
    "display_id",
    "custom_display_id",
    "currency_code",
    "region_id",
    "email",
    "customer_id",
    "sales_channel_id",
    "metadata",
    "created_at",
    "updated_at",
    "version",
    "locale",
    "no_notification",
];

/// Allowed fields that are no column: the query leaves them out, and the workflows set them
/// after the read (`getLastPaymentStatus`, `getLastFulfillmentStatus`).
const COMPUTED: [&str; 2] = ["payment_status", "fulfillment_status"];

/// The fields that make the order module compute totals (`shouldIncludeTotals`, without `*`
/// and the two it lists that `decorateCartTotals` does not set).
const TRIGGERS: [&str; 24] = [
    "total",
    "subtotal",
    "tax_total",
    "discount_total",
    "discount_tax_total",
    "original_total",
    "original_tax_total",
    "item_total",
    "item_subtotal",
    "item_tax_total",
    "original_item_total",
    "original_item_subtotal",
    "original_item_tax_total",
    "shipping_total",
    "shipping_subtotal",
    "shipping_tax_total",
    "original_shipping_tax_total",
    "original_shipping_subtotal",
    "original_shipping_total",
    "original_subtotal",
    "credit_line_total",
    "credit_line_tax_total",
    "credit_line_subtotal",
    "discount_subtotal",
];

/// Totals `decorateCartTotals` sets on the order besides [`TRIGGERS`]: written when asked for
/// with one of those; alone, nothing computes them and Medusa leaves them out. The gift card
/// totals are allowed fields that nothing sets: always left out.
const OTHER_TOTALS: [&str; 10] = [
    "gift_card_total",
    "gift_card_tax_total",
    "item_discount_total",
    "shipping_discount_total",
    "fulfilled_total",
    "shipped_total",
    "return_requested_total",
    "return_received_total",
    "return_dismissed_total",
    "write_off_total",
];

/// What a request asks of an order.
pub struct Shape {
    /// The order's keys, in Medusa's order, without the computed statuses.
    fields: Vec<String>,
    totals: bool,
    /// The relations, in the order of the field list: only a route's default ones, in full.
    relations: Vec<(String, Node)>,
}

impl Shape {
    /// `node` against the route's default tree: own fields of the kinds above, and either no
    /// relation or exactly the default relations. `None` for anything else.
    pub fn of(node: &Node, defaults: &Node) -> Option<Shape> {
        if !node.children.is_empty() && node.children != defaults.children {
            return None;
        }
        let totals = node.fields.iter().any(|f| TRIGGERS.contains(&f.as_str()));
        let mut fields = Vec::new();
        for f in &node.fields {
            let f = f.as_str();
            if COMPUTED.contains(&f) {
                continue;
            }
            let known = COLUMNS.contains(&f)
                || f == "summary"
                || TRIGGERS.contains(&f)
                || OTHER_TOTALS.contains(&f);
            if !known {
                return None;
            }
            if !fields.iter().any(|x| x == f) {
                fields.push(f.to_owned());
            }
        }
        // Relations are only read with the totals the default fields carry.
        if !node.children.is_empty() && !totals {
            return None;
        }
        Some(Shape {
            fields,
            totals,
            relations: node.children.clone(),
        })
    }

    /// Only the order's own columns and summary: what the cart completion answered before the
    /// totals were ported.
    pub fn plain(&self) -> bool {
        !self.totals && self.relations.is_empty()
    }

    /// The workflows' `id`, `status` and `version`, after the request's fields.
    fn with_workflow_fields(mut self) -> Shape {
        for extra in ["id", "status", "version"] {
            if !self.fields.iter().any(|f| f == extra) {
                self.fields.push(extra.to_owned());
            }
        }
        self
    }
}

/// How the order is read: a plain `query.graph` (the cart completion), the detail workflow
/// (`/store/orders/:id`, `/admin/orders/:id`), or one row of the list workflow.
#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Graph,
    Detail,
    List,
}

/// The order row, when it exists and is not deleted.
pub(crate) async fn order_row(db: &PgPool, id: &str) -> Result<Option<PgRow>, sqlx::Error> {
    sqlx::query(
        "select id, status::text as status, display_id, custom_display_id, currency_code, \
           region_id, email, customer_id, sales_channel_id, metadata, created_at, updated_at, \
           version, locale, no_notification, is_draft_order, shipping_address_id, \
           billing_address_id, \
           (select decimal_digits from currency c where c.code = lower(o.currency_code) \
              and c.deleted_at is null) as digits \
         from \"order\" o where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

fn column(row: &PgRow, f: &str) -> Value {
    match f {
        "display_id" => json!(row.get::<Option<i32>, _>("display_id")),
        "version" => json!(row.get::<i32, _>("version")),
        "no_notification" => json!(row.get::<Option<bool>, _>("no_notification")),
        "metadata" => row
            .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
            .map_or(Value::Null, |j| j.0),
        "created_at" | "updated_at" => Value::String(medusa_http::iso(
            row.get::<chrono::DateTime<chrono::Utc>, _>(f),
        )),
        other => json!(row.get::<Option<String>, _>(other)),
    }
}

/// The stored totals of the order's version, as the module reads them (`summary[0].totals`).
/// `None` unless there is exactly one row.
async fn stored_summary(db: &PgPool, id: &str, version: i32) -> Result<Option<Value>, sqlx::Error> {
    let found = sqlx::query_scalar::<_, sqlx::types::Json<Value>>(
        "select totals from order_summary \
         where order_id = $1 and version = $2 and deleted_at is null",
    )
    .bind(id)
    .bind(version)
    .fetch_all(db)
    .await?;
    Ok(match found.as_slice() {
        [one] => Some(one.0.clone()),
        _ => None,
    })
}

/// The order `id` answered for `shape` (see [`Mode`]). `None` when it is missing, deleted, a
/// draft where the route filters them out, or holds anything this reader has not been checked
/// against.
pub async fn read(
    db: &PgPool,
    id: &str,
    shape: Shape,
    mode: Mode,
    drafts: bool,
) -> Result<Option<Obj>, sqlx::Error> {
    let Some(row) = order_row(db, id).await? else {
        return Ok(None);
    };
    if !drafts && row.get::<bool, _>("is_draft_order") {
        return Ok(None);
    }
    let shape = if mode == Mode::Graph {
        shape
    } else {
        shape.with_workflow_fields()
    };
    let version: i32 = row.get("version");
    let formatted = if shape.plain() {
        None
    } else {
        let digits = row
            .get::<Option<i32>, _>("digits")
            .and_then(|d| u32::try_from(d).ok());
        match load(db, &row, shape.totals, digits, true).await? {
            Some(f) => Some(f),
            None => return Ok(None),
        }
    };
    let mut out = Map::new();
    for f in &shape.fields {
        let value = if f == "summary" {
            match &formatted {
                Some(order) => match order.get("summary") {
                    Some(s) => s.clone(),
                    None => return Ok(None),
                },
                None => match stored_summary(db, id, version).await? {
                    Some(s) => s,
                    None => return Ok(None),
                },
            }
        } else if COLUMNS.contains(&f.as_str()) {
            column(&row, f)
        } else {
            // A total: set by `decorateCartTotals`, or left out when it is not one of its.
            match formatted.as_ref().and_then(|o| o.get(f)) {
                Some(v) => v.clone(),
                None => continue,
            }
        };
        out.insert(f.clone(), value);
    }

    let mut collections_node = None;
    for (name, child) in &shape.relations {
        let Some(order) = formatted.as_ref() else {
            return Ok(None);
        };
        let value = match name.as_str() {
            "credit_lines" | "shipping_methods" => match order.get(name.as_str()) {
                Some(v) => v.clone(),
                None => return Ok(None),
            },
            "items" => match items_with_variants(db, order, child).await? {
                Some(v) => v,
                None => return Ok(None),
            },
            "shipping_address" | "billing_address" => {
                let column = format!("{name}_id");
                let Some(address_id) = row.get::<Option<String>, _>(column.as_str()) else {
                    // No address: `*shipping_address` without its key selected (no `_id` column
                    // is a field here) leaves the relation out, as Medusa does for a draft order
                    // with no address (`rust/research/draft-orders.md`).
                    continue;
                };
                match address(db, Some(address_id)).await? {
                    Some(v) => v,
                    None => return Ok(None),
                }
            }
            "payment_collections" => {
                collections_node = Some(child.clone());
                // Written below, once read; its place is kept.
                Value::Null
            }
            _ => return Ok(None),
        };
        out.insert(name.clone(), value);
    }

    if mode == Mode::Graph {
        if let Some(node) = collections_node {
            let Some(collections) = payment_collections(db, id, &node).await? else {
                return Ok(None);
            };
            out.insert("payment_collections".into(), Value::Array(collections));
        }
        return Ok(Some(out));
    }

    // The workflows: `payment_collections.*` and `fulfillments.*`, then the statuses.
    let fulfillments: i64 = sqlx::query_scalar(
        "select count(*) from order_fulfillment where order_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    if fulfillments > 0 {
        return Ok(None);
    }
    let node = collections_node.clone().unwrap_or_else(star);
    let Some(collections) = payment_collections(db, id, &node).await? else {
        return Ok(None);
    };
    let Some(status) = payment_status(&collections) else {
        return Ok(None);
    };
    if mode == Mode::Detail {
        out.insert("payment_collections".into(), Value::Array(collections));
        out.insert("fulfillments".into(), Value::Array(Vec::new()));
    } else if collections_node.is_some() {
        // A list row keeps its collections only when the request asked for them: not ported.
        return Ok(None);
    }
    out.insert("payment_status".into(), status.into());
    out.insert("fulfillment_status".into(), "not_fulfilled".into());
    Ok(Some(out))
}

fn star() -> Node {
    Node {
        fields: vec!["*".to_owned()],
        children: Vec::new(),
    }
}

/// The order's payment collections read by the payment module for `node`. `None` for several
/// (the link rows come with no ORDER BY).
async fn payment_collections(
    db: &PgPool,
    id: &str,
    node: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let links = sqlx::query_scalar::<_, String>(
        "select l.payment_collection_id from order_payment_collection l \
         join payment_collection p on p.id = l.payment_collection_id and p.deleted_at is null \
         where l.order_id = $1 and l.deleted_at is null",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    let mut found = match links.as_slice() {
        [] => return Ok(Some(Vec::new())),
        [one] => match Graph::new(db, "payment")
            .fetch("PaymentCollection", std::slice::from_ref(one), node)
            .await?
        {
            Some(found) if found.len() == 1 => found,
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    // A payment in full (the admin's `*payment_collections.payments`) carries
    // `payment_session_id`, a key not stored itself beside its owned `payment_session`, after
    // its own columns, where the generic reader writes it at its definition. Seen on Medusa
    // 2.23.1 (`GET /admin/orders/:id`); the order item's `item_id` sits there too.
    for collection in &mut found {
        let Some(Value::Array(payments)) = collection.get_mut("payments") else {
            continue;
        };
        for payment in payments {
            let Some(p) = payment.as_object_mut() else {
                continue;
            };
            if p.contains_key("deleted_at")
                && let Some(session) = p.shift_remove("payment_session_id")
            {
                let mut moved = Map::new();
                for (k, v) in std::mem::take(p) {
                    let after = k == "deleted_at";
                    moved.insert(k, v);
                    if after {
                        moved.insert("payment_session_id".into(), session.clone());
                    }
                }
                *p = moved;
            }
        }
    }
    Ok(Some(found))
}

/// `getLastPaymentStatus` for collections with nothing captured or refunded and an amount
/// above zero: then only the collections' own statuses count. `None` otherwise (the captured
/// and refunded branches compare amounts with the currency's epsilon; left to Medusa).
fn payment_status(collections: &[Value]) -> Option<&'static str> {
    let positive = |v: &Value| v.as_f64().is_some_and(|n| n > 0.0);
    let zero = |v: &Value| v.as_f64() == Some(0.0);
    let mut count = HashMap::<&str, usize>::new();
    for c in collections {
        if !(zero(&c["captured_amount"]) && zero(&c["refunded_amount"]) && positive(&c["amount"])) {
            return None;
        }
        // A status outside the function's own list (`completed`) counts as `NaN` there.
        let status = c["status"].as_str().filter(|s| {
            [
                "not_paid",
                "awaiting",
                "authorized",
                "partially_authorized",
                "canceled",
                "requires_action",
            ]
            .contains(s)
        })?;
        *count.entry(status).or_default() += 1;
    }
    let of = |s: &str| count.get(s).copied().unwrap_or(0);
    let except_canceled = collections.len() - of("canceled");
    Some(if of("requires_action") > 0 {
        "requires_action"
    } else if of("authorized") > 0 {
        if of("authorized") == except_canceled {
            "authorized"
        } else {
            "partially_authorized"
        }
    } else if of("canceled") > 0 && of("canceled") == collections.len() {
        "canceled"
    } else if of("awaiting") > 0 {
        "awaiting"
    } else {
        "not_paid"
    })
}

/// How a column of a row read with `to_jsonb` is written.
#[derive(Clone, Copy)]
enum Kind {
    /// As stored (text, boolean, integer, jsonb).
    Plain,
    /// A date, as `Date.toISOString()`.
    Date,
    /// A big number's getter: `null` when its raw twin is, else replaced by the raw value's
    /// big number when the totals are computed. Written as stored.
    Getter,
    /// An empty list (relations this reader requires empty).
    Empty,
}

use Kind::{Date, Empty, Getter, Plain};

/// The keys of an order line item as the module serializes it.
const LINE_ITEM: [(&str, Kind); 32] = [
    ("id", Plain),
    ("title", Plain),
    ("subtitle", Plain),
    ("thumbnail", Plain),
    ("variant_id", Plain),
    ("product_id", Plain),
    ("product_title", Plain),
    ("product_description", Plain),
    ("product_subtitle", Plain),
    ("product_type", Plain),
    ("product_type_id", Plain),
    ("product_collection", Plain),
    ("product_handle", Plain),
    ("variant_sku", Plain),
    ("variant_barcode", Plain),
    ("variant_title", Plain),
    ("variant_option_values", Plain),
    ("requires_shipping", Plain),
    ("is_giftcard", Plain),
    ("is_discountable", Plain),
    ("is_tax_inclusive", Plain),
    ("is_custom_price", Plain),
    ("metadata", Plain),
    ("raw_compare_at_unit_price", Plain),
    ("raw_unit_price", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
    ("tax_lines", Empty),
    ("adjustments", Empty),
    ("compare_at_unit_price", Getter),
    ("unit_price", Getter),
];

/// The keys of an order item (the version's quantities), `item` left out (`formatOrder`
/// deletes it).
const ORDER_ITEM: [(&str, Kind); 28] = [
    ("id", Plain),
    ("version", Plain),
    ("metadata", Plain),
    ("order_id", Plain),
    ("raw_unit_price", Plain),
    ("raw_compare_at_unit_price", Plain),
    ("raw_quantity", Plain),
    ("raw_fulfilled_quantity", Plain),
    ("raw_delivered_quantity", Plain),
    ("raw_shipped_quantity", Plain),
    ("raw_return_requested_quantity", Plain),
    ("raw_return_received_quantity", Plain),
    ("raw_return_dismissed_quantity", Plain),
    ("raw_written_off_quantity", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
    ("item_id", Plain),
    ("unit_price", Getter),
    ("compare_at_unit_price", Getter),
    ("quantity", Getter),
    ("fulfilled_quantity", Getter),
    ("delivered_quantity", Getter),
    ("shipped_quantity", Getter),
    ("return_requested_quantity", Getter),
    ("return_received_quantity", Getter),
    ("return_dismissed_quantity", Getter),
    ("written_off_quantity", Getter),
];

const SHIPPING_METHOD: [(&str, Kind); 15] = [
    ("id", Plain),
    ("name", Plain),
    ("description", Plain),
    ("is_tax_inclusive", Plain),
    ("is_custom_amount", Plain),
    ("shipping_option_id", Plain),
    ("data", Plain),
    ("metadata", Plain),
    ("raw_amount", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
    ("tax_lines", Empty),
    ("adjustments", Empty),
    ("amount", Getter),
];

/// The keys of an order line item tax line as the module serializes it (`item` not populated).
const ITEM_TAX_LINE: [(&str, Kind); 13] = [
    ("id", Plain),
    ("description", Plain),
    ("tax_rate_id", Plain),
    ("code", Plain),
    ("provider_id", Plain),
    ("metadata", Plain),
    ("data", Plain),
    ("item_id", Plain),
    ("raw_rate", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
    ("rate", Getter),
];

/// The keys of an order shipping method tax line (`shipping_method` not populated).
const SHIPPING_TAX_LINE: [(&str, Kind); 13] = [
    ("id", Plain),
    ("description", Plain),
    ("tax_rate_id", Plain),
    ("code", Plain),
    ("provider_id", Plain),
    ("metadata", Plain),
    ("data", Plain),
    ("shipping_method_id", Plain),
    ("raw_rate", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
    ("rate", Getter),
];

/// The tax lines of `owners` (line items or shipping methods), by owner, as the module
/// populates them (`items.item.tax_lines`, `shipping_methods.shipping_method.tax_lines`): no
/// ORDER BY, so `None` unless Postgres stores each owner's lines in id order, and `None` for a
/// `rate` JavaScript would print otherwise than its raw decimal.
async fn tax_lines(
    db: &PgPool,
    table: &str,
    owner: &str,
    owners: &[String],
    spec: &[(&str, Kind)],
) -> Result<Option<HashMap<String, Vec<Value>>>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "select {owner} as owner, id, to_jsonb(t) as line from {table} t \
         where {owner} = any($1) and deleted_at is null order by ctid"
    ))
    .bind(owners)
    .fetch_all(db)
    .await?;
    let mut out: HashMap<String, Vec<Value>> = HashMap::new();
    let mut last: HashMap<String, String> = HashMap::new();
    for r in &rows {
        let (key, id): (String, String) = (r.get("owner"), r.get("id"));
        if last.get(&key).is_some_and(|before| *before >= id) {
            return Ok(None);
        }
        last.insert(key.clone(), id);
        let Some(line) = shaped(&r.get::<Value, _>("line"), spec) else {
            return Ok(None);
        };
        let printed = line.get("rate").map(Value::to_string);
        let raw = line.get("raw_rate").and_then(|r| r.get("value")).and_then(Value::as_str);
        if printed.as_deref() != raw {
            return Ok(None);
        }
        out.entry(key).or_default().push(Value::Object(line));
    }
    Ok(Some(out))
}

/// The keys of an order's shipping version row, `shipping_method` left out (`formatOrder`
/// moves it out).
const ORDER_SHIPPING: [(&str, Kind); 10] = [
    ("id", Plain),
    ("version", Plain),
    ("order_id", Plain),
    ("return_id", Plain),
    ("exchange_id", Plain),
    ("claim_id", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
    ("shipping_method_id", Plain),
];

const ADDRESS: [(&str, Kind); 16] = [
    ("id", Plain),
    ("customer_id", Plain),
    ("company", Plain),
    ("first_name", Plain),
    ("last_name", Plain),
    ("address_1", Plain),
    ("address_2", Plain),
    ("city", Plain),
    ("country_code", Plain),
    ("province", Plain),
    ("postal_code", Plain),
    ("phone", Plain),
    ("metadata", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
];

/// The keys of an order credit line as the module serializes it (the getter last). Seen on
/// Medusa 2.23.1 (`*credit_lines` after `POST /admin/orders/:id/credit-lines`).
const CREDIT_LINE: [(&str, Kind); 11] = [
    ("id", Plain),
    ("version", Plain),
    ("reference", Plain),
    ("reference_id", Plain),
    ("raw_amount", Plain),
    ("metadata", Plain),
    ("order_id", Plain),
    ("created_at", Date),
    ("updated_at", Date),
    ("deleted_at", Date),
    ("amount", Getter),
];

/// The credit lines of the order's version (the repository filters them by version), in id
/// order once [`version_rows`] has checked that Postgres stores them in that order too (Medusa
/// reads them with no ORDER BY). `None` otherwise.
async fn credit_line_rows(
    db: &PgPool,
    order_id: &str,
    version: i32,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let Some(ids) = version_rows(db, "order_credit_line", order_id, version).await? else {
        return Ok(None);
    };
    let rows: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(c) from order_credit_line c where c.id = any($1) order by c.id",
    )
    .bind(&ids)
    .fetch_all(db)
    .await?;
    Ok(rows
        .iter()
        .map(|r| shaped(r, &CREDIT_LINE).map(Value::Object))
        .collect())
}

/// An `order_item` row read as `to_jsonb`, as `formatOrder` writes it under `detail` (the admin
/// return's items carry it too, `admin::returns`).
pub(crate) fn order_item_detail(row: &Value) -> Option<Obj> {
    shaped(row, &ORDER_ITEM)
}

/// A row read as `to_jsonb`, written with `spec`'s keys in order. `None` when a column is
/// missing, a date does not parse, or a getter and its raw twin disagree on being null.
fn shaped(row: &Value, spec: &[(&str, Kind)]) -> Option<Obj> {
    let row = row.as_object()?;
    let mut out = Map::new();
    for (name, kind) in spec {
        let value = match kind {
            Empty => Value::Array(Vec::new()),
            Plain => row.get(*name)?.clone(),
            Date => match row.get(*name)? {
                Value::Null => Value::Null,
                Value::String(s) => Value::String(medusa_http::iso(
                    chrono::DateTime::parse_from_rfc3339(s)
                        .ok()?
                        .with_timezone(&chrono::Utc),
                )),
                _ => return None,
            },
            Getter => {
                let own = row.get(*name)?;
                let raw = row.get(&format!("raw_{name}"))?;
                if own.is_null() != raw.is_null() {
                    return None;
                }
                own.clone()
            }
        };
        out.insert((*name).to_owned(), value);
    }
    Some(out)
}

/// Rows of `table` for the order's version, in id order, after checking that Postgres stores
/// them in that order too: Medusa's joined query has no ORDER BY on them, so only then does
/// either reading give the same list.
async fn version_rows(
    db: &PgPool,
    table: &str,
    order_id: &str,
    version: i32,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    let sql = format!(
        "select coalesce(array_agg(id order by id), '{{}}') = coalesce(array_agg(id order by ctid), '{{}}'), \
           coalesce(array_agg(id order by id), '{{}}') \
         from \"{table}\" where order_id = $1 and version = $2 and deleted_at is null"
    );
    let (same, ids): (bool, Vec<String>) = sqlx::query_as(&sql)
        .bind(order_id)
        .bind(version)
        .fetch_one(db)
        .await?;
    Ok(same.then_some(ids))
}

/// The order as the module's repository reads it for its totals (items, shipping methods,
/// credit lines and summary of its version), through [`format_order`]. Laid out as
/// `previewOrderChange` serializes it: `id`, `version`, `email`, `summary`, `items`,
/// `shipping_methods`, `transactions`, `credit_lines`.
async fn load(
    db: &PgPool,
    row: &PgRow,
    totals: bool,
    digits: Option<u32>,
    money: bool,
) -> Result<Option<Obj>, sqlx::Error> {
    let Some(order) = raw_order_with(db, row, money).await? else {
        return Ok(None);
    };
    let Some(mut formatted) = format_order(order, totals, digits) else {
        return Ok(None);
    };
    // Read for the totals only: `previewOrderChange` does not select it.
    formatted.shift_remove("currency_code");
    Ok(Some(formatted))
}

/// The order of [`load`] before [`format_order`], as the module's repository serializes the
/// entity (what an order change embeds as its `order`, see [`crate::order_changes`]): `summary`
/// as its rows (`id`, `totals`), `items` as `order_item` rows with the line item under `item`
/// after `order_id`, `shipping_methods` as `order_shipping` rows with `return`, `exchange` and
/// `claim` (`null`) after their keys and the method under `shipping_method`, then
/// `currency_code` (read for the totals, not part of the entity's answer).
///
/// An order with tax lines is declined here: an order change's preview adds the tax lines of
/// new items and methods itself (`includeTaxLinesAndAdjustmentsToPreview`), not ported.
pub(crate) async fn raw_order(db: &PgPool, row: &PgRow) -> Result<Option<Obj>, sqlx::Error> {
    let id: String = row.get("id");
    let taxed: bool = sqlx::query_scalar(
        "select exists (select 1 from order_line_item_tax_line t join order_item i \
           on i.item_id = t.item_id where i.order_id = $1 and t.deleted_at is null) \
         or exists (select 1 from order_shipping_method_tax_line t join order_shipping s \
           on s.shipping_method_id = t.shipping_method_id where s.order_id = $1 \
           and t.deleted_at is null)",
    )
    .bind(&id)
    .fetch_one(db)
    .await?;
    if taxed {
        return Ok(None);
    }
    raw_order_with(db, row, false).await
}

/// [`raw_order`], and with `money` an order with transactions and credit lines too: the credit
/// lines of its version ([`credit_line_rows`]). `transactions` stays
/// empty: only the reader's answers, which never write it, take this.
pub(crate) async fn raw_order_with(
    db: &PgPool,
    row: &PgRow,
    money: bool,
) -> Result<Option<Obj>, sqlx::Error> {
    let id: String = row.get("id");
    let version: i32 = row.get("version");
    let Some(item_ids) = version_rows(db, "order_item", &id, version).await? else {
        return Ok(None);
    };
    let Some(shipping_ids) = version_rows(db, "order_shipping", &id, version).await? else {
        return Ok(None);
    };
    // Adjustments (of any version), credit lines and transactions are not ported; tax lines are
    // read below.
    let blockers: i64 = sqlx::query_scalar(
        "select \
           (select count(*) from order_line_item_adjustment a join order_item i on i.item_id = a.item_id \
             where i.order_id = $1 and a.deleted_at is null) \
         + (select count(*) from order_shipping_method_adjustment a \
             join order_shipping s on s.shipping_method_id = a.shipping_method_id \
             where s.order_id = $1 and a.deleted_at is null) \
         + (select count(*) from order_credit_line where order_id = $1 and deleted_at is null \
             and not $3) \
         + (select count(*) from order_transaction where order_id = $1 and deleted_at is null \
             and not $3)",
    )
    .bind(&id)
    .bind(version)
    .bind(money)
    .fetch_one(db)
    .await?;
    if blockers > 0 {
        return Ok(None);
    }
    let credit_lines = if money {
        match credit_line_rows(db, &id, version).await? {
            Some(lines) => lines,
            None => return Ok(None),
        }
    } else {
        Vec::new()
    };
    let items = sqlx::query(
        "select to_jsonb(i) as detail, to_jsonb(l) as line \
         from order_item i join order_line_item l on l.id = i.item_id and l.deleted_at is null \
         where i.id = any($1) order by i.id",
    )
    .bind(&item_ids)
    .fetch_all(db)
    .await?;
    let methods = sqlx::query(
        "select to_jsonb(s) as detail, to_jsonb(m) as method \
         from order_shipping s \
         join order_shipping_method m on m.id = s.shipping_method_id and m.deleted_at is null \
         where s.id = any($1) order by s.id",
    )
    .bind(&shipping_ids)
    .fetch_all(db)
    .await?;
    if items.len() != item_ids.len() || methods.len() != shipping_ids.len() {
        return Ok(None);
    }
    let line_ids: Vec<String> = items
        .iter()
        .filter_map(|r| r.get::<Value, _>("line")["id"].as_str().map(str::to_owned))
        .collect();
    let method_ids: Vec<String> = methods
        .iter()
        .filter_map(|r| r.get::<Value, _>("method")["id"].as_str().map(str::to_owned))
        .collect();
    let Some(mut item_taxes) =
        tax_lines(db, "order_line_item_tax_line", "item_id", &line_ids, &ITEM_TAX_LINE).await?
    else {
        return Ok(None);
    };
    let Some(mut method_taxes) = tax_lines(
        db,
        "order_shipping_method_tax_line",
        "shipping_method_id",
        &method_ids,
        &SHIPPING_TAX_LINE,
    )
    .await?
    else {
        return Ok(None);
    };
    let mut item_values = Vec::new();
    for r in &items {
        let Some(mut line) = shaped(&r.get::<Value, _>("line"), &LINE_ITEM) else {
            return Ok(None);
        };
        if let Some(taxes) = line["id"].as_str().and_then(|id| item_taxes.remove(id)) {
            line.insert("tax_lines".into(), Value::Array(taxes));
        }
        let Some(detail) = shaped(&r.get::<Value, _>("detail"), &ORDER_ITEM) else {
            return Ok(None);
        };
        let mut with_item = Map::new();
        for (k, v) in detail {
            let after = k == "order_id";
            with_item.insert(k, v);
            if after {
                with_item.insert("item".into(), Value::Object(line.clone()));
            }
        }
        item_values.push(Value::Object(with_item));
    }
    let mut method_values = Vec::new();
    for r in &methods {
        let (Some(mut method), Some(detail)) = (
            shaped(&r.get::<Value, _>("method"), &SHIPPING_METHOD),
            shaped(&r.get::<Value, _>("detail"), &ORDER_SHIPPING),
        ) else {
            return Ok(None);
        };
        if let Some(taxes) = method["id"].as_str().and_then(|id| method_taxes.remove(id)) {
            method.insert("tax_lines".into(), Value::Array(taxes));
        }
        let mut row = Map::new();
        for (k, v) in detail {
            let relation = match k.as_str() {
                "return_id" => Some("return"),
                "exchange_id" => Some("exchange"),
                "claim_id" => Some("claim"),
                _ => None,
            };
            if k == "created_at" {
                row.insert("shipping_method".into(), Value::Object(method.clone()));
            }
            // `formatOrder` drops the relation; an order change's embedded order with one set
            // is declined by its reader.
            row.insert(k, v);
            if let Some(name) = relation {
                row.insert(name.into(), Value::Null);
            }
        }
        method_values.push(Value::Object(row));
    }
    let summary_rows = sqlx::query_as::<_, (String, sqlx::types::Json<Value>)>(
        "select id, totals from order_summary \
         where order_id = $1 and version = $2 and deleted_at is null",
    )
    .bind(&id)
    .bind(version)
    .fetch_all(db)
    .await?;
    let [(summary_id, summary)] = summary_rows.as_slice() else {
        return Ok(None);
    };
    let mut order = Map::new();
    order.insert("id".into(), Value::String(id.clone()));
    order.insert("version".into(), json!(version));
    order.insert("email".into(), json!(row.get::<Option<String>, _>("email")));
    order.insert(
        "summary".into(),
        json!([{ "id": summary_id, "totals": summary.0 }]),
    );
    order.insert("items".into(), Value::Array(item_values));
    order.insert("shipping_methods".into(), Value::Array(method_values));
    order.insert("transactions".into(), Value::Array(Vec::new()));
    order.insert("credit_lines".into(), Value::Array(credit_lines));
    order.insert(
        "currency_code".into(),
        json!(row.get::<String, _>("currency_code")),
    );
    Ok(Some(order))
}

/// `previewOrderChange` of an order with no change: `retrieveOrder` with `id`, `version`,
/// `email`, `summary`, the transactions, credit lines, items and shipping methods, and its
/// totals; no query field filter. `None` when the order has any change (applied in the
/// preview, not ported), or anything [`load`] declines. An order with an active change is
/// [`crate::order_changes::preview`]'s.
pub async fn preview(db: &PgPool, id: &str) -> Result<Option<Obj>, sqlx::Error> {
    if !crate::order_changes::active_changes(db, id).await?.is_empty() {
        return crate::order_changes::preview(db, id).await;
    }
    let changes: i64 = sqlx::query_scalar(
        "select count(*) from order_change where order_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    if changes > 0 {
        return Ok(None);
    }
    let Some(row) = order_row(db, id).await? else {
        return Ok(None);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    load(db, &row, true, digits, false).await
}

/// An order address in full (`*shipping_address`). `None` without one.
async fn address(db: &PgPool, id: Option<String>) -> Result<Option<Value>, sqlx::Error> {
    let Some(id) = id else {
        return Ok(None);
    };
    let row = sqlx::query_scalar::<_, Value>(
        "select to_jsonb(a) from order_address a where id = $1 and deleted_at is null",
    )
    .bind(&id)
    .fetch_optional(db)
    .await?;
    Ok(row.and_then(|r| shaped(&r, &ADDRESS)).map(Value::Object))
}

/// The formatted items with their variant (`*items.variant`, `*items.variant.product`), read
/// from the product module through the link and appended to each item, as Medusa's query does
/// after the order module answers.
async fn items_with_variants(
    db: &PgPool,
    order: &Obj,
    items_node: &Node,
) -> Result<Option<Value>, sqlx::Error> {
    let Some(Value::Array(items)) = order.get("items") else {
        return Ok(None);
    };
    let Some(variant_node) = items_node.child("variant") else {
        // `*items` alone (the draft order list's default): the formatted items as they are.
        let plain = items_node.children.is_empty() && items_node.fields == ["*"];
        return Ok(plain.then(|| Value::Array(items.clone())));
    };
    let mut ids: Vec<String> = Vec::new();
    for item in items {
        let Some(id) = item.get("variant_id").and_then(Value::as_str) else {
            return Ok(None);
        };
        if !ids.iter().any(|x| x == id) {
            ids.push(id.to_owned());
        }
    }
    let Some(variants) = Graph::new(db, "product")
        .fetch("ProductVariant", &ids, variant_node)
        .await?
    else {
        return Ok(None);
    };
    let by_id: HashMap<&str, &Value> = variants
        .iter()
        .filter_map(|v| Some((v.get("id")?.as_str()?, v)))
        .collect();
    let mut out = Vec::new();
    for item in items {
        let mut item = item.clone();
        let id = item["variant_id"].as_str().unwrap_or_default().to_owned();
        let Some(variant) = by_id.get(id.as_str()) else {
            return Ok(None);
        };
        item.as_object_mut()
            .map(|m| m.insert("variant".into(), (*variant).clone()));
        out.push(item);
    }
    Ok(Some(Value::Array(out)))
}

/// The request's field tree for `config`, when the query holds nothing but `fields`.
fn fields_only(query: Option<&str>, config: &str) -> Option<Node> {
    plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, config);
        q.is_empty().then_some(node)
    })
}

/// The default field tree of a route.
pub fn defaults(config: &str) -> Node {
    take_fields(&mut HashMap::new(), config)
}

/// `GET /store/orders/:id`: `getOrderDetailWorkflow`, filtered `is_draft_order: false`.
/// Answered for an anonymous request (the id is the secret) with only `fields` that [`Shape`]
/// takes; an unknown id (404) and the rest go to Medusa.
pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    // The route reads no actor: a customer's token answers as an anonymous request does.
    let anonymous = super::cart_actor::actor(req.headers(), state.jwt_secret.as_deref()).is_some();
    let shape = fields_only(req.uri().query(), RETRIEVE_CONFIG)
        .and_then(|node| Shape::of(&node, &defaults(RETRIEVE_CONFIG)));
    let answer = match shape {
        Some(shape)
            if anonymous && super::is_id(&id) && answerable(&state, req.headers()).await =>
        {
            read(&state.db, &id, shape, Mode::Detail, false)
                .await
                .map(|found| {
                    found.and_then(|order| reply(StatusCode::OK, json!({ "order": order })))
                })
        }
        _ => Ok(None),
    };
    let route = super::store_depth::Read::Order(&id);
    super::store_depth::or_refuse(&state, route, req, "order", answer).await
}

/// One page of orders for the list workflow: the rows of `ids`, each read for `shape`.
pub async fn page(
    db: &PgPool,
    ids: &[String],
    node: &Node,
    defaults: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let mut rows = Vec::new();
    for id in ids {
        let Some(shape) = Shape::of(node, defaults).filter(|s| s.relations.is_empty()) else {
            return Ok(None);
        };
        match read(db, id, shape, Mode::List, true).await? {
            Some(order) => rows.push(Value::Object(order)),
            None => return Ok(None),
        }
    }
    Ok(Some(rows))
}

/// `GET /store/orders`: `getOrdersListWorkflow` over the customer's orders (`customer_id` the
/// token's actor, `is_draft_order` false, not deleted), ordered by id, `limit` 50 by default.
/// Answered for a bearer token of a customer (see [`crate::auth`]) with only `fields`, `limit`
/// and `offset`, when every row is one [`read`] answers with the order's own fields and totals.
/// Filters (`id`, `status`, `$and`...), `order` and other credentials go to Medusa.
pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let customer = auth::bearer(req.headers(), state.jwt_secret.as_deref(), "customer");
    // Filters and `order` as `crate::query_filters` takes them for this route, after `$1`
    // (the customer).
    let parsed = crate::query_filters::parse(req.uri().query()).and_then(|mut q| {
        let spec = crate::query_filters::spec(LIST_CONFIG)?;
        let list =
            crate::query_filters::list_query(&mut q, spec, LIST_CONFIG, ("order", "Order"), 50, 2)?;
        q.is_empty().then_some(list)
    });
    let answer = match (customer, parsed) {
        (Some(who), Some((page_, order, node, filters)))
            if answerable(&state, req.headers()).await =>
        async {
            let Some((ids, count)) = crate::query_filters::page_ids(
                &state.db,
                "order",
                "t.deleted_at is null and t.is_draft_order = false and t.customer_id = $1",
                std::slice::from_ref(&who.actor_id),
                &filters,
                order.as_ref(),
                &page_,
            )
            .await?
            else {
                return Ok(None);
            };
            let Some(rows) = page(&state.db, &ids, &node, &defaults(LIST_CONFIG)).await? else {
                return Ok(None);
            };
            Ok(reply(
                StatusCode::OK,
                json!({ "orders": rows, "count": count, "offset": page_.offset, "limit": page_.limit }),
            ))
        }
        .await,
        _ => Ok(None),
    };
    super::store_depth::or_refuse(
        &state,
        super::store_depth::Read::Orders,
        req,
        "orders",
        answer,
    )
    .await
}
