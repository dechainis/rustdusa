//! Order edits past their requests (batch 9): the confirmation of an order edit
//! (`confirmOrderEditRequestWorkflow`), the order preview of an order that holds payments
//! (`previewOrderChange` with transactions and credit lines, with or without a change in
//! progress), and the order detail of `GET /admin/orders/:id` at a given `version`. See
//! `rust/research/order-edit-confirm.md`.
//!
//! The order change core ([`crate::order_changes`]) builds the previews of orders with no
//! payment and no credit line; this module builds the same preview on the order the module
//! loads with its `transactions` and `credit_lines` relations (`previewOrderChange` selects
//! them), which [`crate::store::orders`] reads for the order detail. What stays Medusa's is
//! said on each function.

use crate::{
    Shared,
    admin::writes::error,
    decimal::Dec,
    order_changes::{self, ACTION_KEYS, ACTIVE_KEYS, Change, Group},
    order_totals::format_order,
    store::{is_id, new_id, orders, reply},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, Uri},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};

type Obj = Map<String, Value>;
type Answer = Result<Option<Response>, sqlx::Error>;

// ---------------------------------------------------------------------------------------------
// The preview with transactions and credit lines

/// `OrderTransaction` as the module serializes it inside an order it loaded (`transactions`
/// relation): the columns in definition order, the `return`, `exchange` and `claim` relations
/// (not loaded: `null`) after their keys, `amount` (a big number's getter) last.
const TRANSACTION_KEYS: [&str; 17] = [
    "id",
    "version",
    "currency_code",
    "reference",
    "reference_id",
    "order_id",
    "return_id",
    "return",
    "exchange_id",
    "exchange",
    "claim_id",
    "claim",
    "raw_amount",
    "created_at",
    "updated_at",
    "deleted_at",
    "amount",
];

/// The order's transactions as `retrieveOrder` loads them (every version, not deleted), in id
/// order once Postgres stores them in that order too (the joined query has no ORDER BY on them).
/// `None` otherwise, or for a transaction of a return, an exchange or a claim (its relation
/// would be a reference, not checked), or an amount whose getter and raw twin disagree.
async fn transactions(db: &PgPool, order_id: &str) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let (same, rows): (bool, Vec<Value>) = sqlx::query_as(
        "select coalesce(array_agg(t.id order by t.id) = array_agg(t.id order by t.ctid), true), \
           coalesce(jsonb_agg(to_jsonb(t) order by t.id), '[]'::jsonb) \
         from order_transaction t where t.order_id = $1 and t.deleted_at is null",
    )
    .bind(order_id)
    .fetch_one(db)
    .await
    .map(|(same, rows): (bool, sqlx::types::Json<Vec<Value>>)| (same, rows.0))?;
    if !same {
        return Ok(None);
    }
    let mut out = Vec::new();
    for row in &rows {
        let Some(obj) = row.as_object() else {
            return Ok(None);
        };
        let mut t = Map::new();
        for key in TRANSACTION_KEYS {
            let value = match key {
                "return" | "exchange" | "claim" => {
                    if !obj.get(&format!("{key}_id")).is_some_and(Value::is_null) {
                        return Ok(None);
                    }
                    Value::Null
                }
                "created_at" | "updated_at" | "deleted_at" => {
                    match obj.get(key).and_then(order_changes::iso) {
                        Some(v) => v,
                        None => return Ok(None),
                    }
                }
                "amount" => {
                    let (Some(own), Some(raw)) = (
                        obj.get("amount").and_then(|v| Dec::parse(&v.to_string())),
                        obj.get("raw_amount").and_then(order_changes::raw_value),
                    ) else {
                        return Ok(None);
                    };
                    if own.to_raw() != raw.to_raw() {
                        return Ok(None);
                    }
                    obj["amount"].clone()
                }
                _ => match obj.get(key) {
                    Some(v) => v.clone(),
                    None => return Ok(None),
                },
            };
            t.insert(key.to_owned(), value);
        }
        out.push(Value::Object(t));
    }
    Ok(Some(out))
}

/// The order as the module loads it for `previewOrderChange` (`id`, `version`, `email`,
/// `summary`, items, shipping methods, transactions, credit lines; `currency_code` for the
/// totals), and the currency's digits. `taxed` declines an order with tax lines (a change's
/// preview adds the tax lines of new items itself, not ported).
async fn loaded_order(
    db: &PgPool,
    order_id: &str,
    taxed: bool,
) -> Result<Option<(Obj, Option<u32>)>, sqlx::Error> {
    let Some(row) = orders::order_row(db, order_id).await? else {
        return Ok(None);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    if taxed {
        // `raw_order`'s refusal: an order change's preview adds the tax lines of new items and
        // methods itself (`includeTaxLinesAndAdjustmentsToPreview`), not ported.
        let has_tax_lines: bool = sqlx::query_scalar(
            "select exists (select 1 from order_line_item_tax_line t join order_item i \
               on i.item_id = t.item_id where i.order_id = $1 and t.deleted_at is null) \
             or exists (select 1 from order_shipping_method_tax_line t join order_shipping s \
               on s.shipping_method_id = t.shipping_method_id where s.order_id = $1 \
               and t.deleted_at is null)",
        )
        .bind(order_id)
        .fetch_one(db)
        .await?;
        if has_tax_lines {
            return Ok(None);
        }
    }
    let Some(mut raw) = orders::raw_order_with(db, &row, true).await? else {
        return Ok(None);
    };
    let Some(list) = transactions(db, order_id).await? else {
        return Ok(None);
    };
    if !raw.contains_key("transactions") {
        return Ok(None);
    }
    raw.insert("transactions".into(), Value::Array(list));
    Ok(Some((raw, digits)))
}

/// `previewOrderChange(order_id)` on an order with payments or credit lines, or whose earlier
/// changes were confirmed (the order is read at its version: confirmed changes play no part).
/// With no active change it is `retrieveOrder` with the totals; with one, the change's actions
/// applied as [`order_changes::preview_with`] applies them, and the summary of
/// `getSummaryFromOrder` with the transactions. `None` for several active changes, or anything
/// the core or the order reader declines (promotions, tax lines with a change, adjustments, an
/// action the core does not apply...).
pub async fn preview(db: &PgPool, order_id: &str) -> Result<Option<Obj>, sqlx::Error> {
    let mut active = order_changes::active_changes(db, order_id).await?;
    match active.len() {
        0 => {
            // The reader's preview of an order with no payment and no change at all; the same
            // order read here otherwise.
            if let Some(plain) = orders::preview(db, order_id).await? {
                return Ok(Some(plain));
            }
            let Some((raw, digits)) = loaded_order(db, order_id, false).await? else {
                return Ok(None);
            };
            let Some(mut formatted) = format_order(raw, true, digits) else {
                return Ok(None);
            };
            formatted.shift_remove("currency_code");
            Ok(Some(formatted))
        }
        1 => {
            let change = active.pop().expect("one change");
            let actions = order_changes::live_actions(db, &change.id).await?;
            preview_with(db, order_id, &change, &actions).await
        }
        _ => Ok(None),
    }
}

/// [`preview`] for the active change `change` with `actions` (in `ordering`), as
/// [`order_changes::preview_with`] takes them.
pub async fn preview_with(
    db: &PgPool,
    order_id: &str,
    change: &Change,
    actions: &[Value],
) -> Result<Option<Obj>, sqlx::Error> {
    if change.carry_over_promotions == Some(true)
        || !change
            .change_type
            .as_deref()
            .is_some_and(|t| PREVIEWED.contains(&t))
    {
        return Ok(None);
    }
    let promotions: i64 = sqlx::query_scalar(
        "select count(*) from order_promotion where order_id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_one(db)
    .await?;
    if promotions > 0 {
        return Ok(None);
    }
    let Some((raw, digits)) = loaded_order(db, order_id, true).await? else {
        return Ok(None);
    };
    Ok(build_preview(change, raw, actions, digits))
}

/// [`order_changes::previewable`] on [`preview_with`]: the order's one active change when it is
/// an `edit` this module previews, for the order edit routes to check before they write.
pub async fn previewable(db: &PgPool, order_id: &str) -> Result<Option<Change>, sqlx::Error> {
    let Some(change) = order_changes::active(db, order_id).await? else {
        return Ok(None);
    };
    if change.change_type.as_deref() != Some("edit") {
        return Ok(None);
    }
    let actions = order_changes::live_actions(db, &change.id).await?;
    let built = preview_with(db, order_id, &change, &actions).await?;
    Ok(built.map(|_| change))
}

/// The change types [`order_changes::preview_with`] previews.
const PREVIEWED: [&str; 5] = [
    "edit",
    "return_request",
    "return_receive",
    "claim",
    "exchange",
];

/// The core's `build_preview` (`order_changes.rs`), with the transactions and credit lines of
/// the loaded order: `calculateOrderChange` counts the transactions (`paid_total`,
/// `refunded_total`, `transaction_total`, `pending_difference`) and only the credit lines added
/// by the change (none here: `credit_line_total` is `0`, the order's own lines have an id).
fn build_preview(
    change: &Change,
    raw_order: Obj,
    actions: &[Value],
    digits: Option<u32>,
) -> Option<Obj> {
    let mut embedded = raw_order.clone();
    embedded.shift_remove("currency_code");
    for method in embedded.get("shipping_methods")?.as_array()? {
        for key in ["return_id", "exchange_id", "claim_id"] {
            if !method.get(key)?.is_null() {
                return None;
            }
        }
    }
    let original = format_order(raw_order.clone(), true, digits)?;
    let original_total = order_changes::raw_value(original.get("raw_total")?)?;
    // `decorateCartTotals` rewrites the shared summary object's `pending_difference`.
    let summary = original.get("summary")?;
    let pending = summary.get("pending_difference")?.clone();
    let raw_pending = summary.get("raw_pending_difference")?.clone();
    let totals = embedded
        .get_mut("summary")?
        .as_array_mut()?
        .first_mut()?
        .get_mut("totals")?
        .as_object_mut()?;
    totals.insert("pending_difference".into(), pending);
    if totals.contains_key("raw_pending_difference") {
        totals.insert("raw_pending_difference".into(), raw_pending);
    }
    let mut order_change = order_changes::pick(&change.row, &ACTIVE_KEYS)?;
    order_change.insert("order".into(), Value::Object(embedded));

    // The transactions as `OrderChangeProcessing` counts them.
    let (mut paid, mut refunded, mut transaction_total) = (Dec::zero(), Dec::zero(), Dec::zero());
    for t in raw_order.get("transactions")?.as_array()? {
        let amount = order_changes::raw_value(t.get("raw_amount")?)?;
        if amount.le(&Dec::zero()) && !amount.is_zero() {
            refunded = refunded.add(&amount.abs());
        } else {
            paid = paid.add(&amount);
        }
        transaction_total = transaction_total.add(&amount);
    }

    let mut calc = raw_order;
    let items = calc.get_mut("items")?.as_array_mut()?;
    let mut touched: Vec<Vec<Value>> = vec![Vec::new(); items.len()];
    for action in actions {
        let (index, amount) = apply(action, change.version, items)?;
        let mut serialized = order_changes::pick(action, &ACTION_KEYS)?;
        match amount {
            Amount::Big(amount) => {
                serialized.insert("raw_amount".into(), order_changes::raw(&amount)?);
                serialized.insert("amount".into(), amount.to_json()?);
            }
            Amount::Zero => {
                serialized.insert("amount".into(), json!(0));
            }
        }
        touched[index].push(Value::Object(serialized));
    }

    let mut out = format_order(calc, true, digits)?;
    out.shift_remove("currency_code");
    let total = order_changes::raw_value(out.get("raw_total")?)?;
    let zero = Dec::zero();
    let pending = total.sub(&transaction_total);
    let figures = [
        ("transaction_total", &transaction_total),
        ("original_order_total", &original_total),
        ("current_order_total", &total),
        ("pending_difference", &pending),
        ("paid_total", &paid),
        ("refunded_total", &refunded),
        ("credit_line_total", &zero),
        ("accounting_total", &total),
    ];
    let mut summary = Map::new();
    for (name, value) in figures {
        summary.insert(name.to_owned(), value.to_json()?);
    }
    for (name, value) in figures {
        summary.insert(format!("raw_{name}"), order_changes::raw(value)?);
    }
    if !out.contains_key("summary") {
        return None;
    }
    out.insert("summary".into(), Value::Object(summary));
    let at = out.keys().position(|k| k == "total")?;
    out.shift_insert(at, "order_change".into(), Value::Object(order_change));
    let items = out.get_mut("items")?.as_array_mut()?;
    for (item, list) in items.iter_mut().zip(touched) {
        if !list.is_empty() {
            item.as_object_mut()?
                .insert("actions".into(), Value::Array(list));
        }
    }
    Some(out)
}

/// What an action's `operation` returned (the core's `Amount`).
enum Amount {
    Big(Dec),
    Zero,
}

fn item_quantity(item: &Obj, field: &str) -> Option<Dec> {
    order_changes::raw_value(item.get(&format!("raw_{field}"))?)
}

fn set_quantity(item: &mut Obj, field: &str, value: &Dec) -> Option<()> {
    item.insert(field.to_owned(), value.to_json()?);
    item.insert(format!("raw_{field}"), order_changes::raw(value)?);
    Some(())
}

/// An `ITEM_UPDATE` action applied here: details exactly `reference_id`, `quantity` and
/// `quantity_diff` (the core's), and optionally `metadata` as an object (not `null`, which
/// would unset the formatted item's metadata where formatting again shows the line item's).
fn simple_update(details: &Obj) -> Option<(&str, i64, Option<&Obj>)> {
    let metadata = match details.get("metadata") {
        None => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return None,
    };
    if details.len() != 3 + usize::from(metadata.is_some())
        || !details.get("quantity_diff")?.is_i64()
    {
        return None;
    }
    Some((
        details.get("reference_id")?.as_str()?,
        order_changes::whole(details.get("quantity")?)?,
        metadata,
    ))
}

/// `mergeMetadata(base, update)`: the base's keys, then the update's (an empty string deletes
/// its key).
fn merge_metadata(base: &Obj, update: &Obj) -> Obj {
    let mut merged = base.clone();
    for (k, v) in update {
        if v.as_str() == Some("") {
            merged.shift_remove(k);
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}

/// The metadata `item-update.js` starts from: the order item's, else the line item's, else
/// `{}`. `None` for a stored value that is not an object.
fn base_metadata(own: Option<&Value>, line: Option<&Value>) -> Option<Obj> {
    match (own, line) {
        (Some(Value::Object(m)), _) => Some(m.clone()),
        (Some(Value::Null) | None, Some(Value::Object(m))) => Some(m.clone()),
        (Some(Value::Null) | None, Some(Value::Null) | None) => Some(Map::new()),
        _ => None,
    }
}

/// The core's `apply` (`order_changes.rs`): one action applied to the order item row it names,
/// after its `validate`. Same actions, same refusals.
fn apply(action: &Value, version: i32, items: &mut [Value]) -> Option<(usize, Amount)> {
    if action.get("applied")?.as_bool()?
        || !action.get("amount")?.is_null()
        || action.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let kind = action.get("action")?.as_str()?;
    let details = action.get("details")?.as_object()?;
    let (reference, q, metadata) = if kind == "ITEM_UPDATE" {
        simple_update(details)?
    } else {
        (
            details.get("reference_id")?.as_str()?,
            order_changes::whole(details.get("quantity")?)?,
            None,
        )
    };
    let q = Dec::from(q);
    let index = items
        .iter()
        .position(|i| i.get("item_id").and_then(Value::as_str) == Some(reference))?;
    let item = items.get_mut(index)?.as_object_mut()?;
    let line = item.get("item")?.as_object()?;
    let unit_price = match item.get("raw_unit_price")? {
        Value::Null => order_changes::raw_value(line.get("raw_unit_price")?)?,
        own => order_changes::raw_value(own)?,
    };
    let line_metadata = line.get("metadata").cloned();
    let requested = item_quantity(item, "return_requested_quantity")?;
    let amount = match kind {
        "ITEM_UPDATE" => {
            if !item_quantity(item, "fulfilled_quantity")?.le(&q) {
                return None;
            }
            let current = item_quantity(item, "quantity")?;
            set_quantity(item, "quantity", &q)?;
            // The order item's metadata merged; the formatted item's (its own, else the line
            // item's) is the same merge, which formatting again shows.
            if let Some(update) = metadata {
                let base = base_metadata(item.get("metadata"), line_metadata.as_ref())?;
                item.insert(
                    "metadata".into(),
                    Value::Object(merge_metadata(&base, update)),
                );
            }
            Amount::Big(unit_price.mul(&q.sub(&current)))
        }
        "RETURN_ITEM" => {
            let available = item_quantity(item, "fulfilled_quantity")?.sub(
                &requested
                    .add(&item_quantity(item, "return_received_quantity")?)
                    .add(&item_quantity(item, "return_dismissed_quantity")?),
            );
            if !q.le(&available) {
                return None;
            }
            set_quantity(item, "return_requested_quantity", &requested.add(&q))?;
            Amount::Big(unit_price.mul(&q))
        }
        "RECEIVE_RETURN_ITEM" => {
            if !q.le(&requested) {
                return None;
            }
            let received = item_quantity(item, "return_received_quantity")?;
            set_quantity(item, "return_received_quantity", &received.add(&q))?;
            set_quantity(item, "return_requested_quantity", &requested.sub(&q))?;
            Amount::Big(unit_price.mul(&q))
        }
        "RECEIVE_DAMAGED_RETURN_ITEM" => {
            if !q.le(&requested) {
                return None;
            }
            let dismissed = item_quantity(item, "return_dismissed_quantity")?;
            let written_off = item_quantity(item, "written_off_quantity")?;
            set_quantity(item, "return_dismissed_quantity", &dismissed.add(&q))?;
            set_quantity(item, "return_requested_quantity", &requested.sub(&q))?;
            set_quantity(item, "written_off_quantity", &written_off.add(&q))?;
            Amount::Big(unit_price.mul(&q))
        }
        "WRITE_OFF_ITEM" => {
            let written_off = item_quantity(item, "written_off_quantity")?;
            if !q.le(&item_quantity(item, "quantity")?.sub(&written_off)) {
                return None;
            }
            set_quantity(item, "written_off_quantity", &written_off.add(&q))?;
            Amount::Zero
        }
        _ => return None,
    };
    Some((index, amount))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/order-edits/:id/confirm

/// An item of the order's current version, as the new version copies it.
struct CurrentItem {
    line_item_id: String,
    quantity: i64,
    fulfilled: i64,
    shipped: i64,
    delivered: i64,
    return_requested: i64,
    return_received: i64,
    return_dismissed: i64,
    written_off: i64,
    unit_price: String,
    metadata: Option<Value>,
    variant_id: Option<String>,
    line_metadata: Option<Value>,
}

type Version = (Vec<CurrentItem>, Vec<sqlx::postgres::PgRow>);

/// The order's current version as `applyOrderChanges_` copies it: its items (in id order; the
/// formatted item's `unit_price`, no `compare_at_unit_price`) and shipping rows. `None` for
/// what the copy here was not checked against: credit lines (copied to the new version),
/// adjustments, another active change, several summaries, a price that is not plain, shipping
/// rows of a return, claim or exchange.
async fn current_version(
    db: &PgPool,
    order_id: &str,
    version: i32,
    confirming: &str,
) -> Result<Option<Version>, sqlx::Error> {
    let blockers: i64 = sqlx::query_scalar(
        "select (select count(*) from order_credit_line where order_id = $1 and deleted_at is null) \
           + (select count(*) from order_change where order_id = $1 and deleted_at is null \
                and status in ('pending', 'requested') and id <> $3) \
           + (select count(*) from order_line_item_adjustment a join order_item i \
                on i.item_id = a.item_id where i.order_id = $1 and a.deleted_at is null) \
           + (select count(*) from order_shipping_method_adjustment a join order_shipping s \
                on s.shipping_method_id = a.shipping_method_id \
                where s.order_id = $1 and a.deleted_at is null) \
           + (select count(*) - 1 from order_summary where order_id = $1 and version = $2 \
                and deleted_at is null)",
    )
    .bind(order_id)
    .bind(version)
    .bind(confirming)
    .fetch_one(db)
    .await?;
    if blockers != 0 {
        return Ok(None);
    }
    let rows = sqlx::query(
        "select oi.item_id, oi.quantity::text as q, oi.fulfilled_quantity::text as f, \
           oi.shipped_quantity::text as s, oi.delivered_quantity::text as d, \
           oi.return_requested_quantity::text as rr, oi.return_received_quantity::text as rc, \
           oi.return_dismissed_quantity::text as rd, oi.written_off_quantity::text as wo, \
           oi.metadata, coalesce(oi.unit_price, li.unit_price)::text as unit_price, \
           oi.compare_at_unit_price is null and li.compare_at_unit_price is null as no_compare, \
           li.variant_id, li.metadata as line_metadata \
         from order_item oi join order_line_item li on li.id = oi.item_id and li.deleted_at is null \
         where oi.order_id = $1 and oi.version = $2 and oi.deleted_at is null order by oi.id",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for r in &rows {
        let q = |c: &str| order_changes::quantity(&r.get::<String, _>(c));
        let (
            Some(quantity),
            Some(fulfilled),
            Some(shipped),
            Some(delivered),
            Some(rr),
            Some(rc),
            Some(rd),
            Some(wo),
        ) = (
            q("q"),
            q("f"),
            q("s"),
            q("d"),
            q("rr"),
            q("rc"),
            q("rd"),
            q("wo"),
        )
        else {
            return Ok(None);
        };
        let unit_price: Option<String> = r.get("unit_price");
        let Some(unit_price) = unit_price.filter(|p| order_changes::plain_price(p)) else {
            return Ok(None);
        };
        if quantity == 0 || !r.get::<bool, _>("no_compare") {
            return Ok(None);
        }
        items.push(CurrentItem {
            line_item_id: r.get("item_id"),
            quantity,
            fulfilled,
            shipped,
            delivered,
            return_requested: rr,
            return_received: rc,
            return_dismissed: rd,
            written_off: wo,
            unit_price,
            metadata: r
                .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
                .map(|j| j.0),
            variant_id: r.get("variant_id"),
            line_metadata: r
                .get::<Option<sqlx::types::Json<Value>>, _>("line_metadata")
                .map(|j| j.0),
        });
    }
    let shipping = sqlx::query(
        "select shipping_method_id, created_at, updated_at, return_id, claim_id, exchange_id \
         from order_shipping where order_id = $1 and version = $2 and deleted_at is null \
         order by id",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    if shipping.iter().any(|s| {
        s.get::<Option<String>, _>("return_id").is_some()
            || s.get::<Option<String>, _>("claim_id").is_some()
            || s.get::<Option<String>, _>("exchange_id").is_some()
    }) {
        return Ok(None);
    }
    Ok(Some((items, shipping)))
}

/// An `ITEM_UPDATE` action of the edit as the confirmation reads it.
struct EditAction {
    id: String,
    item_id: String,
    quantity: i64,
    metadata: Option<Obj>,
}

fn edit_action(row: &Value, version: i32) -> Option<EditAction> {
    if row.get("action")?.as_str()? != "ITEM_UPDATE"
        || row.get("applied")?.as_bool()?
        || !row.get("amount")?.is_null()
        || row.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let (item_id, quantity, metadata) = simple_update(row.get("details")?.as_object()?)?;
    Some(EditAction {
        id: row.get("id")?.as_str()?.to_owned(),
        item_id: item_id.to_owned(),
        quantity,
        metadata: metadata.cloned(),
    })
}

/// A reservation `deleteReservationsByLineItemsStep` soft deletes.
struct OldReservation {
    id: String,
    level: String,
    quantity: i64,
}

/// A reservation `reserveInventoryStep` creates.
struct NewReservation {
    line_item_id: String,
    inventory_item_id: String,
    location_id: String,
    level: String,
    quantity: i64,
}

/// What `createOrUpdateOrderPaymentCollectionWorkflow` does, decided before writing.
enum Collection {
    Nothing,
    /// `updatePaymentCollectionStep`: a `not_paid` or `awaiting` collection's amount.
    Update {
        id: String,
    },
    /// `createOrderPaymentCollectionWorkflow`, after `cancelPaymentCollectionWorkflow` on an
    /// `authorized` collection with nothing captured.
    Create {
        cancel: Option<String>,
    },
}

/// The branch of `createOrUpdateOrderPaymentCollectionWorkflow` for `pending`: the order's
/// collection in `not_paid`, `awaiting`, `authorized` or `partially_authorized` (`isList:
/// false`: with several, the first row Postgres returns, so declined). Ported: none; one
/// `authorized` with nothing captured (recreated, as `order_changes` does for returns); one
/// `not_paid` or `awaiting` (its amount updated, when it changes: an update to the same amount
/// was not checked). A `partially_authorized` one is declined.
async fn collection(
    db: &PgPool,
    order_id: &str,
    pending: &Dec,
) -> Result<Option<Collection>, sqlx::Error> {
    let rows: Vec<(String, String, bool, String)> = sqlx::query_as(
        "select c.id, c.status::text, coalesce(c.captured_amount, 0) = 0, c.amount::text \
         from order_payment_collection l \
         join payment_collection c on c.id = l.payment_collection_id and c.deleted_at is null \
         where l.order_id = $1 and l.deleted_at is null \
           and c.status in ('not_paid', 'awaiting', 'authorized', 'partially_authorized')",
    )
    .bind(order_id)
    .fetch_all(db)
    .await?;
    let positive = !pending.le(&Dec::zero());
    Ok(match rows.as_slice() {
        [] if positive => Some(Collection::Create { cancel: None }),
        [] => Some(Collection::Nothing),
        [(id, status, nothing_captured, _)] if status == "authorized" && *nothing_captured => {
            Some(if positive {
                Collection::Create {
                    cancel: Some(id.clone()),
                }
            } else {
                Collection::Nothing
            })
        }
        [(id, status, _, amount)] if status == "not_paid" || status == "awaiting" => {
            if !positive && !pending.is_zero() {
                Some(Collection::Nothing)
            } else if Dec::parse(amount).and_then(|a| a.to_raw()) == pending.to_raw() {
                None
            } else {
                Some(Collection::Update { id: id.clone() })
            }
        }
        _ => None,
    })
}

/// `confirmOrderEditRequestWorkflow` past its refusals (the caller found the order and its one
/// active change, `change`), for an `edit` change holding only `ITEM_UPDATE` actions that set a
/// quantity (at least one), on an order the preview of [`preview_with`] builds:
///
/// 1. `previewOrderChangeStep`: the answer, worked out before anything is written.
/// 2. `confirmOrderChange_`: the change `confirmed` (`confirmed_at`, `confirmed_by`), its actions
///    `applied`, the new version (`order_item` rows with the actions' quantities and the
///    formatted item's `unit_price`; the shipping rows copied with their dates; the summary of
///    the preview; the order's `version`).
/// 3. `deleteReservationsByLineItemsStep` on the updated items (soft deleted, the levels'
///    `reserved_quantity` lowered), then `reserveInventoryStep` for each updated item whose
///    variant manages inventory: the new quantity less the fulfilled one (times the inventory
///    item's required quantity) at the sales channel's one stock location.
/// 4. `createOrUpdateOrderPaymentCollectionWorkflow` ([`collection`]) for the new total less
///    the requested returns and the transactions.
/// 5. `reservation-item.deleted` and `reservation-item.created` (`{ id, order_id }` each) and
///    `order-edit.confirmed` (`{ order_id, actions, no_notification }`).
///
/// `None` (nothing written) for anything else: another change type, another action, credit
/// lines or adjustments, actions whose physical order is not their `ordering` (the event lists
/// them as Postgres returns them), a variant that allows backorders, several stock locations
/// or inventory items, stock that would not suffice, a payment collection branch not ported.
pub async fn confirm(
    state: &Shared,
    order_id: &str,
    change: &Change,
    confirmed_by: &str,
) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    let db = &state.db;
    if change.change_type.as_deref() != Some("edit") {
        return Ok(None);
    }
    let rows = order_changes::live_actions(db, &change.id).await?;
    let Some(actions) = rows
        .iter()
        .map(|r| edit_action(r, change.version))
        .collect::<Option<Vec<_>>>()
        .filter(|a| !a.is_empty())
    else {
        return Ok(None);
    };
    // The event's `actions`: the workflow's `order_change` query, as Postgres returns them.
    let Some(listed) = order_changes::actions(db, &change.id).await? else {
        return Ok(None);
    };
    let mut event_actions = Vec::new();
    for a in &listed {
        let mut out = Map::new();
        for key in [
            "id",
            "order_id",
            "return_id",
            "action",
            "details",
            "reference",
            "reference_id",
            "internal_note",
        ] {
            let Some(v) = a.get(key) else {
                return Ok(None);
            };
            out.insert(key.to_owned(), v.clone());
        }
        event_actions.push(Value::Object(out));
    }
    let no_notification = change
        .row
        .get("no_notification")
        .cloned()
        .unwrap_or(Value::Null);
    let Some(order) = order_changes::order_state(db, order_id).await? else {
        return Ok(None);
    };
    if change.version != order.version + 1 {
        return Ok(None);
    }
    let Some(preview) = preview_with(db, order_id, change, &rows).await? else {
        return Ok(None);
    };
    let Some((current, shipping)) =
        current_version(db, order_id, order.version, &change.id).await?
    else {
        return Ok(None);
    };
    let Some(totals) = preview.get("summary").and_then(Value::as_object).cloned() else {
        return Ok(None);
    };
    // Every action names an item of the version; the last one for an item sets its quantity.
    if actions
        .iter()
        .any(|a| !current.iter().any(|i| i.line_item_id == a.item_id))
    {
        return Ok(None);
    }
    let new_quantity = |item: &CurrentItem| {
        actions
            .iter()
            .rev()
            .find(|a| a.item_id == item.line_item_id)
            .map(|a| a.quantity)
    };

    // The new version's metadata: the actions' merges in order (`item-update.js`).
    let mut metadata: Vec<Option<Value>> = Vec::new();
    for item in &current {
        let mut value = item.metadata.clone();
        for a in actions.iter().filter(|a| a.item_id == item.line_item_id) {
            let Some(update) = &a.metadata else {
                continue;
            };
            let Some(base) = base_metadata(value.as_ref(), item.line_metadata.as_ref()) else {
                return Ok(None);
            };
            value = Some(Value::Object(merge_metadata(&base, update)));
        }
        metadata.push(value);
    }

    // `getOrderPendingAmountStep`: the query's summary, rewritten by `decorateCartTotals` (the
    // new total less the requested returns less the transactions).
    let Some(total) = preview.get("raw_total").and_then(order_changes::raw_value) else {
        return Ok(None);
    };
    let Some(transaction_total) = totals
        .get("raw_transaction_total")
        .and_then(order_changes::raw_value)
    else {
        return Ok(None);
    };
    let mut pending = total.sub(&transaction_total);
    for item in preview
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(requested) = item
            .get("raw_return_requested_total")
            .and_then(order_changes::raw_value)
        else {
            return Ok(None);
        };
        pending = pending.sub(&requested);
    }
    // A difference within the currency's epsilon would be `0`: only whole amounts are taken.
    let Some(pending_text) = pending.to_raw().filter(|t| !t.contains('.')) else {
        return Ok(None);
    };
    let Some(plan) = collection(db, order_id, &pending).await? else {
        return Ok(None);
    };
    let (currency, channel): (String, Option<String>) =
        sqlx::query_as("select currency_code, sales_channel_id from \"order\" where id = $1")
            .bind(order_id)
            .fetch_one(db)
            .await?;
    let currency = currency.to_lowercase();
    if matches!(plan, Collection::Create { .. })
        && !crate::admin::payment_writes::currency_ok(&currency)
    {
        return Ok(None);
    }

    let updated: Vec<&CurrentItem> = current
        .iter()
        .filter(|i| actions.iter().any(|a| a.item_id == i.line_item_id))
        .collect();
    let Some((old, new, levels, after_deletion)) =
        reservations(db, &updated, channel.as_deref(), &new_quantity).await?
    else {
        return Ok(None);
    };

    let at = crate::admin::writes::now();
    let version = order.version + 1;
    let raw_text = |t: &str| json!({ "value": t, "precision": 20 });
    let mut tx = db.begin().await?;
    sqlx::query(
        "update order_change set status = 'confirmed', confirmed_at = $2, confirmed_by = $3, \
           updated_at = $2 where id = $1",
    )
    .bind(&change.id)
    .bind(at)
    .bind(confirmed_by)
    .execute(&mut *tx)
    .await?;
    let action_ids: Vec<String> = actions.iter().map(|a| a.id.clone()).collect();
    sqlx::query(
        "update order_change_action set applied = true, updated_at = $2 where id = any($1)",
    )
    .bind(&action_ids)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let mut item_ids = Vec::new();
    for (i, item) in current.iter().enumerate() {
        let id = new_id("orditem");
        let n = |v: i64| v.to_string();
        let quantity = new_quantity(item).unwrap_or(item.quantity);
        sqlx::query(
            "insert into order_item (id, order_id, version, item_id, quantity, raw_quantity, \
               fulfilled_quantity, raw_fulfilled_quantity, shipped_quantity, raw_shipped_quantity, \
               return_requested_quantity, raw_return_requested_quantity, \
               return_received_quantity, raw_return_received_quantity, \
               return_dismissed_quantity, raw_return_dismissed_quantity, \
               written_off_quantity, raw_written_off_quantity, metadata, created_at, updated_at, \
               delivered_quantity, raw_delivered_quantity, unit_price, raw_unit_price) \
             values ($1, $2, $3, $4, $5::numeric, $6, $7::numeric, $8, $9::numeric, $10, \
               $11::numeric, $12, $13::numeric, $14, $15::numeric, $16, $17::numeric, $18, $19, \
               $20, $20, $21::numeric, $22, $23::numeric, $24)",
        )
        .bind(&id)
        .bind(order_id)
        .bind(version)
        .bind(&item.line_item_id)
        .bind(n(quantity))
        .bind(raw_text(&n(quantity)))
        .bind(n(item.fulfilled))
        .bind(raw_text(&n(item.fulfilled)))
        .bind(n(item.shipped))
        .bind(raw_text(&n(item.shipped)))
        .bind(n(item.return_requested))
        .bind(raw_text(&n(item.return_requested)))
        .bind(n(item.return_received))
        .bind(raw_text(&n(item.return_received)))
        .bind(n(item.return_dismissed))
        .bind(raw_text(&n(item.return_dismissed)))
        .bind(n(item.written_off))
        .bind(raw_text(&n(item.written_off)))
        .bind(&metadata[i])
        .bind(at)
        .bind(n(item.delivered))
        .bind(raw_text(&n(item.delivered)))
        .bind(&item.unit_price)
        .bind(raw_text(&item.unit_price))
        .execute(&mut *tx)
        .await?;
        item_ids.push(id);
    }
    let mut shipping_ids = Vec::new();
    for s in &shipping {
        let id = new_id("ordspmv");
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&id)
        .bind(order_id)
        .bind(version)
        .bind(s.get::<String, _>("shipping_method_id"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("created_at"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("updated_at"))
        .execute(&mut *tx)
        .await?;
        shipping_ids.push(id);
    }
    // The summary's numbers as JavaScript writes them (`40`, not `40.0`).
    let totals: Obj = totals
        .iter()
        .map(|(k, v)| {
            let v = match v.as_f64() {
                Some(f) if !v.is_i64() && f.fract() == 0.0 && f.abs() < 1e15 => json!(f as i64),
                _ => v.clone(),
            };
            (k.clone(), v)
        })
        .collect();
    let summary_id = new_id("ordsum");
    sqlx::query(
        "insert into order_summary (id, order_id, version, totals, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&summary_id)
    .bind(order_id)
    .bind(version)
    .bind(Value::Object(totals))
    .bind(at)
    .execute(&mut *tx)
    .await?;
    sqlx::query("update \"order\" set version = $2, updated_at = $3 where id = $1")
        .bind(order_id)
        .bind(version)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    // The reservations and their levels.
    for r in &old {
        sqlx::query("update reservation_item set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(&r.id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
    }
    let old_levels: Vec<String> = old.iter().map(|r| r.level.clone()).collect();
    for id in &old_levels {
        let i = level_of(&levels, id);
        set_level(&mut tx, id, after_deletion[i], at).await?;
    }
    let mut reservation_ids = Vec::new();
    for r in &new {
        let id = new_id("resitem");
        let q = r.quantity.to_string();
        sqlx::query(
            "insert into reservation_item (id, created_at, updated_at, line_item_id, location_id, \
               quantity, inventory_item_id, allow_backorder, raw_quantity) \
             values ($1, $2, $2, $3, $4, $5::numeric, $6, false, $7)",
        )
        .bind(&id)
        .bind(at)
        .bind(&r.line_item_id)
        .bind(&r.location_id)
        .bind(&q)
        .bind(&r.inventory_item_id)
        .bind(raw_text(&q))
        .execute(&mut *tx)
        .await?;
        reservation_ids.push(id);
    }
    let new_levels: Vec<String> = new.iter().map(|r| r.level.clone()).collect();
    for id in &new_levels {
        let i = level_of(&levels, id);
        set_level(&mut tx, id, levels[i].2, at).await?;
    }
    // The payment collection.
    let mut created_collection = None;
    let mut canceled_payments: Vec<String> = Vec::new();
    match &plan {
        Collection::Nothing => {}
        Collection::Update { id } => {
            sqlx::query(
                "update payment_collection set amount = $2::numeric, raw_amount = $3, \
                   updated_at = $4 where id = $1",
            )
            .bind(id)
            .bind(&pending_text)
            .bind(raw_text(&pending_text))
            .bind(at)
            .execute(&mut *tx)
            .await?;
        }
        Collection::Create { cancel } => {
            if let Some(old) = cancel {
                sqlx::query(
                    "update payment_collection set status = 'canceled', updated_at = $2 \
                     where id = $1",
                )
                .bind(old)
                .bind(at)
                .execute(&mut *tx)
                .await?;
                // `cancelPaymentStep` on the payments not captured (the system provider's
                // `cancelPayment` hands its data back unchanged).
                canceled_payments = sqlx::query_scalar(
                    "update payment set canceled_at = $2, updated_at = $2 \
                     where payment_collection_id = $1 and captured_at is null \
                       and canceled_at is null and deleted_at is null returning id",
                )
                .bind(old)
                .bind(at)
                .fetch_all(&mut *tx)
                .await?;
            }
            let id = new_id("pay_col");
            let link = new_id(crate::admin::payment_writes::ORDER_PAYMENT_COLLECTION.prefix);
            sqlx::query(
                "insert into payment_collection (id, currency_code, amount, raw_amount, status, \
                   created_at, updated_at) values ($1, $2, $3::numeric, $4, 'not_paid', $5, $5)",
            )
            .bind(&id)
            .bind(&currency)
            .bind(&pending_text)
            .bind(raw_text(&pending_text))
            .bind(at)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "insert into order_payment_collection (id, order_id, payment_collection_id) \
                 values ($1, $2, $3)",
            )
            .bind(&link)
            .bind(order_id)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            created_collection = Some((id, link));
        }
    }
    tx.commit().await?;

    let mut group = Group::default();
    group.module(
        "order.order-change.updated",
        order_changes::CHANGE_EVENT,
        "updated",
        &change.id,
    );
    for id in &action_ids {
        group.module(
            "order.order-change-action.updated",
            order_changes::ACTION_EVENT,
            "updated",
            id,
        );
    }
    for id in &item_ids {
        group.module(
            "order.order-item.created",
            ("order", "order_item"),
            "created",
            id,
        );
    }
    for id in &shipping_ids {
        group.module(
            "order.order-shipping.created",
            ("order", "order_shipping"),
            "created",
            id,
        );
    }
    group.module(
        "order.order-summary.created",
        ("order", "order_summary"),
        "created",
        &summary_id,
    );
    group.module(
        "order.order.updated",
        ("order", "order"),
        "updated",
        order_id,
    );
    for id in &old_levels {
        group.module(
            "inventory.inventory-level.updated",
            INVENTORY_LEVEL,
            "updated",
            id,
        );
    }
    for r in &old {
        group.module(
            "inventory.reservation-item.deleted",
            RESERVATION,
            "deleted",
            &r.id,
        );
    }
    for id in &reservation_ids {
        group.module(
            "inventory.reservation-item.created",
            RESERVATION,
            "created",
            id,
        );
    }
    for id in &new_levels {
        group.module(
            "inventory.inventory-level.updated",
            INVENTORY_LEVEL,
            "updated",
            id,
        );
    }
    match &plan {
        Collection::Nothing => {}
        Collection::Update { id } => {
            group.module(
                "payment.payment-collection.updated",
                COLLECTION,
                "updated",
                id,
            );
        }
        Collection::Create { cancel } => {
            if let Some((id, link)) = &created_collection {
                group.module(
                    "payment.payment-collection.created",
                    COLLECTION,
                    "created",
                    id,
                );
                group.link(
                    &crate::admin::payment_writes::ORDER_PAYMENT_COLLECTION,
                    link,
                );
            }
            if let Some(old) = cancel {
                group.module(
                    "payment.payment-collection.updated",
                    COLLECTION,
                    "updated",
                    old,
                );
            }
            for id in &canceled_payments {
                group.module(
                    "payment.payment.updated",
                    ("payment", "payment"),
                    "updated",
                    id,
                );
            }
        }
    }
    for r in &old {
        group.workflow(
            "reservation-item.deleted",
            json!({ "id": r.id, "order_id": order_id }),
        );
    }
    for id in &reservation_ids {
        group.workflow(
            "reservation-item.created",
            json!({ "id": id, "order_id": order_id }),
        );
    }
    group.workflow(
        "order-edit.confirmed",
        json!({
            "order_id": order_id,
            "actions": event_actions,
            "no_notification": no_notification,
        }),
    );
    if let Err(e) = events.emit(group.events).await {
        eprintln!(
            "rustdusa: order edit of {order_id} confirmed, but its events were not published: {e}"
        );
    }
    Ok(reply(StatusCode::OK, json!({ "order_preview": preview })))
}

const INVENTORY_LEVEL: (&str, &str) = ("inventory", "inventory_level");
const RESERVATION: (&str, &str) = ("inventory", "reservation_item");
const COLLECTION: (&str, &str) = ("payment", "payment_collection");

/// An inventory level: id, stocked and reserved quantities.
type Level = (String, i64, i64);

fn level_of(levels: &[Level], id: &str) -> usize {
    levels
        .iter()
        .position(|(l, _, _)| l == id)
        .expect("every level was read")
}

async fn set_level(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    reserved: i64,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), sqlx::Error> {
    let text = reserved.to_string();
    sqlx::query(
        "update inventory_level set reserved_quantity = $2::numeric, \
           raw_reserved_quantity = $3, updated_at = $4 where id = $1",
    )
    .bind(id)
    .bind(&text)
    .bind(json!({ "value": text, "precision": 20 }))
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

type Reservations = (
    Vec<OldReservation>,
    Vec<NewReservation>,
    Vec<Level>,
    Vec<i64>,
);

/// `deleteReservationsByLineItemsStep` and `reserveInventoryStep` of the confirmation, planned:
/// the updated items' reservations, the new ones (`prepareConfirmInventoryInput` with the sales
/// channel's one stock location), the levels (as read, then their reserved quantities after
/// the deletions in the vector beside). `None` for what is not ported: a level missing or
/// several per side, a variant that allows backorders, several stock locations or inventory
/// items, quantities that are not whole, stock that would not suffice.
async fn reservations(
    db: &PgPool,
    updated: &[&CurrentItem],
    channel: Option<&str>,
    new_quantity: &(dyn Fn(&CurrentItem) -> Option<i64> + Sync),
) -> Result<Option<Reservations>, sqlx::Error> {
    let updated_ids: Vec<String> = updated.iter().map(|i| i.line_item_id.clone()).collect();
    let old_rows = sqlx::query(
        "select r.id, r.quantity::text as q, \
           (select lv.id from inventory_level lv where lv.inventory_item_id = r.inventory_item_id \
              and lv.location_id = r.location_id and lv.deleted_at is null) as level \
         from reservation_item r where r.line_item_id = any($1) and r.deleted_at is null \
         order by r.id",
    )
    .bind(&updated_ids)
    .fetch_all(db)
    .await?;
    let mut old = Vec::new();
    for r in &old_rows {
        let (Some(level), Some(quantity)) = (
            r.get::<Option<String>, _>("level"),
            order_changes::quantity(&r.get::<String, _>("q")),
        ) else {
            return Ok(None);
        };
        old.push(OldReservation {
            id: r.get("id"),
            level,
            quantity,
        });
    }
    let mut variants = Vec::new();
    for item in updated {
        let Some(variant_id) = &item.variant_id else {
            return Ok(None);
        };
        let row: Option<(bool, bool)> = sqlx::query_as(
            "select manage_inventory, allow_backorder from product_variant \
             where id = $1 and deleted_at is null",
        )
        .bind(variant_id)
        .fetch_optional(db)
        .await?;
        let Some((managed, backorder)) = row else {
            return Ok(None);
        };
        if managed {
            if backorder {
                return Ok(None);
            }
            variants.push((*item, variant_id.clone()));
        }
    }
    let mut new = Vec::new();
    if !variants.is_empty() {
        let Some(channel) = channel else {
            return Ok(None);
        };
        let locations = sqlx::query_scalar::<_, String>(
            "select l.stock_location_id from sales_channel_stock_location l \
             join stock_location s on s.id = l.stock_location_id and s.deleted_at is null \
             where l.sales_channel_id = $1 and l.deleted_at is null",
        )
        .bind(channel)
        .fetch_all(db)
        .await?;
        let [location] = locations.as_slice() else {
            return Ok(None);
        };
        for (item, variant_id) in &variants {
            let links = sqlx::query(
                "select l.inventory_item_id, l.required_quantity::text as required, \
                   (select lv.id from inventory_level lv where lv.inventory_item_id = i.id \
                      and lv.location_id = $2 and lv.deleted_at is null) as level \
                 from product_variant_inventory_item l \
                 join inventory_item i on i.id = l.inventory_item_id and i.deleted_at is null \
                 where l.variant_id = $1 and l.deleted_at is null",
            )
            .bind(variant_id)
            .bind(location)
            .fetch_all(db)
            .await?;
            let [link] = links.as_slice() else {
                return Ok(None);
            };
            let (Some(level), Some(required), Some(quantity)) = (
                link.get::<Option<String>, _>("level"),
                order_changes::quantity(&link.get::<String, _>("required")),
                new_quantity(item),
            ) else {
                return Ok(None);
            };
            let reserve = (quantity - item.fulfilled) * required;
            if reserve <= 0 {
                return Ok(None);
            }
            new.push(NewReservation {
                line_item_id: item.line_item_id.clone(),
                inventory_item_id: link.get("inventory_item_id"),
                location_id: location.clone(),
                level,
                quantity: reserve,
            });
        }
    }
    // One reservation per level on each side (the module sums them per level; not checked).
    let distinct = |levels: Vec<&str>| {
        let mut sorted = levels.clone();
        sorted.sort_unstable();
        sorted.dedup();
        sorted.len() == levels.len()
    };
    if !distinct(old.iter().map(|r| r.level.as_str()).collect())
        || !distinct(new.iter().map(|r| r.level.as_str()).collect())
    {
        return Ok(None);
    }
    let mut levels: Vec<Level> = Vec::new();
    for id in old
        .iter()
        .map(|r| &r.level)
        .chain(new.iter().map(|r| &r.level))
    {
        if levels.iter().any(|(l, _, _)| l == id) {
            continue;
        }
        let (stocked, reserved, raw): (String, String, Option<String>) = sqlx::query_as(
            "select stocked_quantity::text, reserved_quantity::text, \
               raw_reserved_quantity->>'value' from inventory_level where id = $1",
        )
        .bind(id)
        .fetch_one(db)
        .await?;
        let (Some(stocked), Some(reserved)) = (
            order_changes::quantity(&stocked),
            order_changes::quantity(&reserved),
        ) else {
            return Ok(None);
        };
        if raw.as_deref() != Some(reserved.to_string().as_str()) {
            return Ok(None);
        }
        levels.push((id.clone(), stocked, reserved));
    }
    for r in &old {
        let i = level_of(&levels, &r.level);
        levels[i].2 -= r.quantity;
        if levels[i].2 < 0 {
            return Ok(None);
        }
    }
    let after_deletion: Vec<i64> = levels.iter().map(|(_, _, r)| *r).collect();
    for r in &new {
        let i = level_of(&levels, &r.level);
        // `ensureInventoryLevels` with `validateQuantityAtLocation`.
        if levels[i].1 - levels[i].2 < r.quantity {
            return Ok(None);
        }
        levels[i].2 += r.quantity;
    }
    Ok(Some((old, new, levels, after_deletion)))
}

// ---------------------------------------------------------------------------------------------
// `version` on GET /admin/orders/:id, its preview, and POST /admin/orders/:id

/// The query without its `version` (`AdminGetOrdersOrderParams`: `z.preprocess` of `parseInt`
/// into `z.number().optional()`), and the version, when the query names it exactly once with
/// plain digits. `None` otherwise (no `version`, or one the validator may refuse).
fn strip_version(query: Option<&str>) -> Option<(Option<String>, i64)> {
    let query = query?;
    let mut version = None;
    let mut rest = Vec::new();
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("version", v)) => {
                if version.is_some()
                    || v.is_empty()
                    || v.len() > 9
                    || !v.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                version = v.parse::<i64>().ok();
            }
            None if pair == "version" => return None,
            _ => rest.push(pair),
        }
    }
    let version = version?;
    let rest = rest.join("&");
    Some(((!rest.is_empty()).then_some(rest), version))
}

/// The request with its query replaced by `query`.
fn with_query(mut req: Request<Body>, query: Option<&str>) -> Option<Request<Body>> {
    let path = req.uri().path().to_owned();
    let uri: Uri = match query {
        Some(q) => format!("{path}?{q}"),
        None => path,
    }
    .parse()
    .ok()?;
    *req.uri_mut() = uri;
    Some(req)
}

fn unknown_error() -> Response {
    error(500, "unknown_error", "An unknown error occurred.".into())
}

/// `GET /admin/orders/:id`: [`super::orders::retrieve`], with a `version` too when it is the
/// order's current one (the query then reads what it reads without it) or the order does not
/// exist (`getOrderDetailWorkflow`'s 404 whatever the version). An older version (the items,
/// shipping methods, summary and credit lines of that version, the order's own `version`
/// unchanged: seen on Medusa 2.23.1) goes to Medusa.
pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((query, version)) = strip_version(req.uri().query()) else {
        return super::orders::retrieve(State(state), Path(id), req).await;
    };
    if !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    let current: Result<Option<i32>, sqlx::Error> =
        sqlx::query_scalar("select version from \"order\" where id = $1 and deleted_at is null")
            .bind(&id)
            .fetch_optional(&state.db)
            .await;
    match current {
        Ok(Some(v)) if i64::from(v) != version => state.upstream.forward(req).await,
        Ok(_) => match with_query(req, query.as_deref()) {
            Some(req) => super::orders::retrieve(State(state), Path(id), req).await,
            None => unknown_error(),
        },
        Err(e) => {
            eprintln!("rustdusa: admin order {id}: {e}");
            state.upstream.forward(req).await
        }
    }
}

/// `GET /admin/orders/:id/preview`: [`super::orders::preview`]; the route validates `version`
/// and never reads it (`previewOrderChange(id)`), so a valid one is left out.
pub async fn order_preview(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let req = match strip_version(req.uri().query()) {
        Some((query, _)) => match with_query(req, query.as_deref()) {
            Some(req) => req,
            None => return unknown_error(),
        },
        None => req,
    };
    super::orders::preview(State(state), Path(id), req).await
}

/// `POST /admin/orders/:id`: [`super::order_lifecycle::update`]; the route validates `version`
/// (`AdminGetOrdersOrderParams`) and its `query.graph` reads only `fields`, so a valid one is
/// left out.
pub async fn update(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let req = match strip_version(req.uri().query()) {
        Some((query, _)) => match with_query(req, query.as_deref()) {
            Some(req) => req,
            None => return unknown_error(),
        },
        None => req,
    };
    super::order_lifecycle::update(State(state), Path(id), req).await
}
