//! The order change routes of `/admin/returns` past their refusals: requesting, receiving and
//! dismissing items, updating and removing those actions, updating a return, and canceling a
//! receive. See `rust/research/admin-return-writes.md`; the refusals themselves and the reads
//! are in [`super::returns`].
//!
//! Sources (under `node_modules/@medusajs/`): `core-flows/dist/order/workflows/return/`
//! (`request-item-return.js`, `receive-item-return-request.js`, `dismiss-item-return-request.js`,
//! `update-request-item-return.js`, `update-receive-item-return-request.js`,
//! `remove-item-return-action.js`, `remove-item-receive-return-action.js`, `update-return.js`,
//! `cancel-receive-return.js`, `refresh-shipping.js`), `order/utils/order-validation.js`,
//! `order/utils/validate-return-reason.js`, `order/steps/update-order-change-actions.js`,
//! `delete-order-change-actions.js`, `order/dist/utils/actions/return-item.js`,
//! `receive-return-item.js`, `receive-damaged-return-item.js`, and
//! `order/dist/services/order-module-service.js` (`previewOrderChange`, `addOrderAction_`).
//!
//! Every route answers `{ order_preview, return }` (but the receive's cancel, `{ id, object,
//! deleted }`): `order_preview` is `previewOrderChange` of the order, here built for an order whose
//! only active change is the return's (`return_request` or `return_receive`) holding only
//! `RETURN_ITEM`, `RECEIVE_RETURN_ITEM` and `RECEIVE_DAMAGED_RETURN_ITEM` actions, on an order the
//! order reader of [`crate::store::orders`] reads (no tax line, adjustment, promotion, credit
//! line or transaction). Each action's `validate` runs on the preview: Medusa runs it only after
//! the action was written (and its compensation deletes the row, but the `ordering` sequence is
//! spent), so a request whose actions would not validate goes to Medusa before anything is
//! written here. `return` is the return as `GET /admin/returns/:id` answers it.
//!
//! Left to Medusa: a change with a `SHIPPING_ADD` action (`refreshReturnShippingWorkflow` then
//! recomputes the return's shipping), other changes on the order, reasons with children, item
//! updates that set a reason or metadata, a return update with a `location_id` or metadata over
//! metadata already set, and every route still answering only its refusals in
//! [`super::returns`] (begin, begin receive, confirm request and receive, cancel, shipping).

use super::returns::{self, Checked, Guard, Schema};
use super::writes::{Published, error, now};
use crate::{
    Shared,
    auth_routes::with_body,
    decimal::Dec,
    medusa_http,
    order_changes::{self, Change},
    order_totals::format_order,
    store::{is_id, new_id, orders, reply},
};
use axum::{
    body::{Body, Bytes},
    extract::Request,
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::collections::HashSet;

type Obj = Map<String, Value>;
type Answer = Result<Option<Response>, sqlx::Error>;

/// Which items route: the action it writes.
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// `request-items`: `RETURN_ITEM`.
    Request,
    /// `receive-items`: `RECEIVE_RETURN_ITEM`.
    Receive,
    /// `dismiss-items`: `RECEIVE_DAMAGED_RETURN_ITEM`.
    Dismiss,
}

impl Kind {
    fn action(self) -> &'static str {
        match self {
            Kind::Request => "RETURN_ITEM",
            Kind::Receive => "RECEIVE_RETURN_ITEM",
            Kind::Dismiss => "RECEIVE_DAMAGED_RETURN_ITEM",
        }
    }

    fn schema(self) -> Schema {
        match self {
            Kind::Request => Schema::RequestItems,
            Kind::Receive | Kind::Dismiss => Schema::ReceiveItems,
        }
    }
}

/// `getActiveOrderChange_`'s select: the change a preview embeds (as in [`order_changes`]).
const ACTIVE_KEYS: [&str; 14] = [
    "id",
    "return_id",
    "claim_id",
    "exchange_id",
    "version",
    "change_type",
    "description",
    "status",
    "internal_note",
    "requested_by",
    "requested_at",
    "carry_over_promotions",
    "no_notification",
    "order_id",
];

/// Every column of `OrderChangeAction` in definition order, `amount` last.
const ACTION_KEYS: [&str; 19] = [
    "id",
    "order_id",
    "return_id",
    "claim_id",
    "exchange_id",
    "ordering",
    "version",
    "reference",
    "reference_id",
    "action",
    "details",
    "internal_note",
    "applied",
    "order_change_id",
    "raw_amount",
    "created_at",
    "updated_at",
    "deleted_at",
    "amount",
];

const DATES: [&str; 3] = ["created_at", "updated_at", "deleted_at"];

fn iso(v: &Value) -> Option<Value> {
    match v {
        Value::Null => Some(Value::Null),
        Value::String(s) => Some(Value::String(medusa_http::iso(
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()?
                .with_timezone(&chrono::Utc),
        ))),
        _ => None,
    }
}

fn pick(row: &Value, keys: &[&str], dates: &[&str]) -> Option<Obj> {
    let row = row.as_object()?;
    let mut out = Map::new();
    for key in keys {
        let v = row.get(*key)?;
        let v = if dates.contains(key) { iso(v)? } else { v.clone() };
        out.insert((*key).to_owned(), v);
    }
    Some(out)
}

fn raw(value: &Dec) -> Option<Value> {
    Some(json!({ "value": value.to_raw()?, "precision": 20 }))
}

fn raw_value(v: &Value) -> Option<Dec> {
    match v.get("value")? {
        Value::String(s) => Dec::parse(s),
        Value::Number(n) => Dec::parse(&n.to_string()),
        _ => None,
    }
}

/// A quantity the routes ported take: a whole number from 1 up.
fn whole(v: &Value) -> Option<i64> {
    v.as_i64().filter(|q| (1..=1_000_000_000).contains(q))
}

/// Medusa's answer to a plain `Error` a workflow step throws.
fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "code": "unknown_error", "type": "unknown_error", "message": "An unknown error occurred." }),
    )
}

// ---------------------------------------------------------------------------------------------
// The preview

/// `previewOrderChange(order_id)` for an order whose active change is `change` (a return's),
/// with `extra` actions (rows not written yet) after its own. `None` for anything this port does
/// not preview, or actions whose `validate` would throw.
async fn preview(
    db: &PgPool,
    order_id: &str,
    change: &Change,
    extra: &[Value],
) -> Result<Option<Obj>, sqlx::Error> {
    if !preview_ok(db, order_id).await? {
        return Ok(None);
    }
    let Some(row) = orders::order_row(db, order_id).await? else {
        return Ok(None);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    let Some(raw_order) = orders::raw_order(db, &row).await? else {
        return Ok(None);
    };
    let mut actions = live_actions(db, &change.id).await?;
    actions.extend(extra.iter().cloned());
    Ok(build(change, raw_order, &actions, digits))
}

/// [`preview`] with the change's actions given (an update or a removal not written yet).
async fn preview_with(
    db: &PgPool,
    order_id: &str,
    change: &Change,
    actions: &[Value],
) -> Result<Option<Obj>, sqlx::Error> {
    if !preview_ok(db, order_id).await? {
        return Ok(None);
    }
    let Some(row) = orders::order_row(db, order_id).await? else {
        return Ok(None);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    let Some(raw_order) = orders::raw_order(db, &row).await? else {
        return Ok(None);
    };
    Ok(build(change, raw_order, actions, digits))
}

/// The change's live actions in `ordering`: `previewOrderChange` sorts what
/// `retrieveOrderChange` loads (in no order) by `ordering`, and the workflows look an action up
/// by id, so the physical order does not matter here.
async fn live_actions(db: &PgPool, change_id: &str) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "select to_jsonb(a) from order_change_action a where order_change_id = $1 \
         and deleted_at is null order by ordering",
    )
    .bind(change_id)
    .fetch_all(db)
    .await
}

/// The quantity fields of an order item a return action moves.
fn quantity(item: &Obj, field: &str) -> Option<Dec> {
    raw_value(item.get(&format!("raw_{field}"))?)
}

fn set_quantity(item: &mut Obj, field: &str, value: &Dec) -> Option<()> {
    item.insert(field.to_owned(), value.to_json()?);
    item.insert(format!("raw_{field}"), raw(value)?);
    Some(())
}

/// One return action applied to the order item it names (`operation`), after its `validate`;
/// returns the action's amount. `None` when `validate` would throw or the action is not one of
/// the three.
fn apply(action: &Value, version: i32, items: &mut [Value]) -> Option<(usize, Dec)> {
    if action.get("applied")?.as_bool()?
        || !action.get("amount")?.is_null()
        || action.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let kind = action.get("action")?.as_str()?;
    let details = action.get("details")?.as_object()?;
    let reference = details.get("reference_id")?.as_str()?;
    let q = Dec::from(whole(details.get("quantity")?)?);
    let index = items
        .iter()
        .position(|i| i.get("item_id").and_then(Value::as_str) == Some(reference))?;
    let item = items.get_mut(index)?.as_object_mut()?;
    let requested = quantity(item, "return_requested_quantity")?;
    match kind {
        "RETURN_ITEM" => {
            let available = quantity(item, "fulfilled_quantity")?.sub(
                &requested
                    .add(&quantity(item, "return_received_quantity")?)
                    .add(&quantity(item, "return_dismissed_quantity")?),
            );
            if !q.le(&available) {
                return None;
            }
            set_quantity(item, "return_requested_quantity", &requested.add(&q))?;
        }
        "RECEIVE_RETURN_ITEM" => {
            if !q.le(&requested) {
                return None;
            }
            let received = quantity(item, "return_received_quantity")?;
            set_quantity(item, "return_received_quantity", &received.add(&q))?;
            set_quantity(item, "return_requested_quantity", &requested.sub(&q))?;
        }
        "RECEIVE_DAMAGED_RETURN_ITEM" => {
            if !q.le(&requested) {
                return None;
            }
            let dismissed = quantity(item, "return_dismissed_quantity")?;
            let written_off = quantity(item, "written_off_quantity")?;
            set_quantity(item, "return_dismissed_quantity", &dismissed.add(&q))?;
            set_quantity(item, "return_requested_quantity", &requested.sub(&q))?;
            set_quantity(item, "written_off_quantity", &written_off.add(&q))?;
        }
        _ => return None,
    }
    // `existing.unit_price`: the formatted item's price (the order item's own, else the line
    // item's).
    let line = item.get("item")?.as_object()?;
    let unit_price = match item.get("raw_unit_price")? {
        Value::Null => raw_value(line.get("raw_unit_price")?)?,
        own => raw_value(own)?,
    };
    Some((index, unit_price.mul(&q)))
}

fn build(change: &Change, raw_order: Obj, actions: &[Value], digits: Option<u32>) -> Option<Obj> {
    if change.carry_over_promotions == Some(true)
        || !matches!(
            change.change_type.as_deref(),
            Some("return_request" | "return_receive")
        )
    {
        return None;
    }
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
    let original_total = raw_value(original.get("raw_total")?)?;
    // `formatOrder` sets the order's `summary` to the summary row's `totals` object itself, and
    // `decorateCartTotals` then rewrites its `pending_difference` (total minus the requested
    // returns minus the transactions): the embedded entity shares that object, so it shows the
    // value worked out again, not the stored one (seen on Medusa 2.23.1 once a return was
    // requested).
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
    let mut order_change = pick(&change.row, &ACTIVE_KEYS, &["requested_at"])?;
    order_change.insert("order".into(), Value::Object(embedded));

    let mut calc = raw_order;
    let items = calc.get_mut("items")?.as_array_mut()?;
    let mut touched: Vec<Vec<Value>> = vec![Vec::new(); items.len()];
    for action in actions {
        let (index, amount) = apply(action, change.version, items)?;
        let mut serialized = pick(action, &ACTION_KEYS, &DATES)?;
        serialized.insert("raw_amount".into(), raw(&amount)?);
        serialized.insert("amount".into(), amount.to_json()?);
        touched[index].push(Value::Object(serialized));
    }

    let mut out = format_order(calc, true, digits)?;
    out.shift_remove("currency_code");
    let total = raw_value(out.get("raw_total")?)?;
    // `getSummaryFromOrder` with no transaction and no credit line.
    let zero = Dec::zero();
    let figures = [
        ("transaction_total", &zero),
        ("original_order_total", &original_total),
        ("current_order_total", &total),
        ("pending_difference", &total),
        ("paid_total", &zero),
        ("refunded_total", &zero),
        ("credit_line_total", &zero),
        ("accounting_total", &total),
    ];
    let mut summary = Map::new();
    for (name, value) in figures {
        summary.insert(name.to_owned(), value.to_json()?);
    }
    for (name, value) in figures {
        summary.insert(format!("raw_{name}"), raw(value)?);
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

// ---------------------------------------------------------------------------------------------
// The checks every route makes

/// What [`ready`] found.
enum Ready {
    Refused(Response),
    Decline,
    /// The workflow goes on: the return's order and its active change, the order's only one.
    Go(String, Change),
}

/// The return's 404 and the order change guard (`throwIfIsCancelled` on the order and the
/// return, `throwIfOrderChangeIsNotActive`), then the change this port works on: the return's
/// one active change, not confirmed, declined or canceled, which is also the order's only active
/// change (the preview reads the order's), holding no `SHIPPING_ADD` action (and, when `strict`, no
/// soft-deleted one).
async fn ready(
    db: &PgPool,
    return_id: &str,
    guard: Guard,
    strict: bool,
) -> Result<Ready, sqlx::Error> {
    let order_id = match returns::checked(db, return_id, guard).await? {
        Checked::Refused(res) => return Ok(Ready::Refused(res)),
        Checked::Active(order_id) if !order_id.is_empty() => order_id,
        Checked::Active(_) => return Ok(Ready::Decline),
    };
    let changes = returns::active_changes(db, &order_id, return_id).await?;
    let [(id, false)] = changes.as_slice() else {
        return Ok(Ready::Decline);
    };
    let Some(change) = order_changes::active(db, &order_id).await? else {
        return Ok(Ready::Decline);
    };
    let plain: bool = sqlx::query_scalar(
        "select not exists (select 1 from order_change_action where order_change_id = $1 \
           and (action = 'SHIPPING_ADD' or ($2 and deleted_at is not null)))",
    )
    .bind(id)
    .bind(strict)
    .fetch_one(db)
    .await?;
    Ok(if change.id == *id && plain {
        Ready::Go(order_id, change)
    } else {
        Ready::Decline
    })
}

/// What a write needs before its body: Medusa's bus, and the request a plain admin one.
async fn prelude(state: &Shared, parts: &Parts, id: &str) -> bool {
    state.events.is_some() && is_id(id) && returns::servable(state, parts).await
}

/// The answer: the preview and the return as `GET /admin/returns/:id` reads it with its default
/// fields.
async fn answer(
    db: &PgPool,
    return_id: &str,
    order_id: &str,
    change: &Change,
) -> Result<Option<(Obj, Value)>, sqlx::Error> {
    let Some(preview) = preview(db, order_id, change, &[]).await? else {
        return Ok(None);
    };
    let node = orders::defaults(returns::RETRIEVE_CONFIG);
    let Some(ret) = returns::fetch_return(db, return_id, order_id, &node).await? else {
        return Ok(None);
    };
    Ok(Some((preview, ret)))
}

fn respond(found: Option<(Obj, Value)>, what: &str) -> Option<Response> {
    match found {
        Some((preview, ret)) => reply(
            StatusCode::OK,
            json!({ "order_preview": preview, "return": ret }),
        ),
        // Written, but the preview read again does not build: should not happen (it was built
        // with the same rows before writing).
        None => {
            eprintln!("rustdusa: {what} written, but its preview could not be read again");
            Some(unknown_error())
        }
    }
}

/// An action row as the preview reads one, for an action not written yet.
fn pending_action(change: &Change, return_id: &str, action: &str, details: Value) -> Value {
    json!({
        "id": "", "order_id": change.order_id, "return_id": return_id, "claim_id": null,
        "exchange_id": null, "ordering": 0, "version": change.version, "reference": "return",
        "reference_id": return_id, "action": action, "details": details, "internal_note": null,
        "applied": false, "order_change_id": change.id, "raw_amount": null,
        "created_at": null, "updated_at": null, "deleted_at": null, "amount": null,
    })
}

// ---------------------------------------------------------------------------------------------
// Adding items

/// `POST /admin/returns/:id/request-items` (`requestItemReturnWorkflow`), `receive-items`
/// (`receiveItemReturnRequestWorkflow`) and `dismiss-items` (`dismissItemReturnRequestWorkflow`):
/// one action per item (`addOrderAction`: `ordering` from its sequence, `order_id` and `version`
/// from the change), `order.order-change-action.created` for each, then the preview.
pub async fn add_items(state: Shared, req: Request<Body>, id: String, kind: Kind) -> Response {
    with_body(state, req, "admin return items", move |s, p, b| async move {
        match add(&s, &p, &b, &id, kind).await? {
            Some(res) => Ok(Some(res)),
            None => returns::refuse(&s, &p, &b, &id, kind.schema(), Guard::Change).await,
        }
    })
    .await
}

/// One item of the body: its line item id, quantity and what goes to its action.
struct Item {
    id: String,
    quantity: i64,
    reason_id: Option<String>,
    internal_note: Option<String>,
    metadata: Option<Value>,
}

fn items_of(body: &Obj) -> Option<Vec<Item>> {
    let mut out = Vec::new();
    for item in body.get("items")?.as_array()? {
        let item = item.as_object()?;
        out.push(Item {
            id: item.get("id")?.as_str()?.to_owned(),
            quantity: whole(item.get("quantity")?)?,
            reason_id: match item.get("reason_id") {
                None => None,
                // An empty reason is stored but not checked: Medusa's.
                Some(v) => Some(v.as_str().filter(|r| !r.is_empty())?.to_owned()),
            },
            internal_note: item
                .get("internal_note")
                .and_then(Value::as_str)
                .map(str::to_owned),
            metadata: item.get("metadata").cloned(),
        });
    }
    (!out.is_empty()).then_some(out)
}

/// `[...new Set(a)].filter(x => !b.has(x))`.
fn difference<'a>(a: impl Iterator<Item = &'a str>, b: &HashSet<String>) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    a.filter(|x| seen.insert(*x) && !b.contains(*x)).collect()
}

/// The validation step past the guard: the items in the order (`request-items`) or in the return
/// (the others), then the return reasons. `Ok(Err(()))` for what is not judged here.
async fn validate(
    db: &PgPool,
    kind: Kind,
    order_id: &str,
    return_id: &str,
    items: &[Item],
) -> Result<Result<Option<Response>, ()>, sqlx::Error> {
    let ids = || items.iter().map(|i| i.id.as_str());
    if kind == Kind::Request {
        // `throwIfItemsDoesNotExistsInOrder`: the line items of the order's current version.
        let rows: Vec<(String, bool)> = sqlx::query_as(
            "select oi.item_id, \
                    oi.version = o.version and oi.deleted_at is null \
                      and exists (select 1 from order_line_item li \
                                  where li.id = oi.item_id and li.deleted_at is null) \
             from order_item oi join \"order\" o on o.id = oi.order_id where oi.order_id = $1",
        )
        .bind(order_id)
        .fetch_all(db)
        .await?;
        let current: HashSet<String> = rows
            .iter()
            .filter(|(_, live)| *live)
            .map(|(id, _)| id.clone())
            .collect();
        if ids().any(|id| rows.iter().any(|(r, _)| r == id) && !current.contains(id)) {
            return Ok(Err(()));
        }
        let missing = difference(ids(), &current);
        if !missing.is_empty() {
            return Ok(Ok(Some(error(
                400,
                "invalid_data",
                format!(
                    "Items with ids {} does not exist in order with id {order_id}.",
                    missing.join(", ")
                ),
            ))));
        }
        return reasons(db, items).await;
    }
    // `throwIfItemsDoesNotExistsInReturn`: the return's items (`items.*`, live rows).
    let in_return: Vec<String> = sqlx::query_scalar(
        "select item_id from return_item where return_id = $1 and deleted_at is null",
    )
    .bind(return_id)
    .fetch_all(db)
    .await?;
    let in_return: HashSet<String> = in_return.into_iter().collect();
    let missing = difference(ids(), &in_return);
    Ok(Ok((!missing.is_empty()).then(|| {
        error(
            400,
            "invalid_data",
            format!(
                "Items with ids {} does not exist in Return with id {return_id}.",
                missing.join(", ")
            ),
        )
    })))
}

/// `validateReturnReasons`, for items that all name a reason or none does; reasons with
/// children (live or deleted) are left to Medusa.
async fn reasons(db: &PgPool, items: &[Item]) -> Result<Result<Option<Response>, ()>, sqlx::Error> {
    let given: Vec<&str> = items.iter().filter_map(|i| i.reason_id.as_deref()).collect();
    if given.is_empty() {
        return Ok(Ok(None));
    }
    if given.len() != items.len() {
        return Ok(Err(()));
    }
    let found: Vec<(String, i64)> = sqlx::query_as(
        "select r.id, (select count(*) from return_reason c where c.parent_return_reason_id = r.id) \
         from return_reason r where r.id = any($1) and r.deleted_at is null",
    )
    .bind(&given)
    .fetch_all(db)
    .await?;
    if found.iter().any(|(_, children)| *children > 0) {
        return Ok(Err(()));
    }
    let ids: HashSet<String> = found.into_iter().map(|(id, _)| id).collect();
    let missing = difference(given.iter().copied(), &ids);
    Ok(Ok((!missing.is_empty()).then(|| {
        error(
            400,
            "invalid_data",
            format!("Return reason with id {} does not exists.", missing.join(", ")),
        )
    })))
}

/// The details an items route writes: `{ reference_id, reason_id, quantity, metadata }` for a
/// request (undefined keys left out), `{ reference_id, quantity }` otherwise.
fn details(kind: Kind, item: &Item) -> Value {
    let mut d = Map::new();
    d.insert("reference_id".into(), json!(item.id));
    if kind == Kind::Request
        && let Some(reason) = &item.reason_id
    {
        d.insert("reason_id".into(), json!(reason));
    }
    d.insert("quantity".into(), json!(item.quantity));
    if kind == Kind::Request
        && let Some(metadata) = &item.metadata
    {
        d.insert("metadata".into(), metadata.clone());
    }
    Value::Object(d)
}

async fn add(state: &Shared, parts: &Parts, body: &Bytes, id: &str, kind: Kind) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    let Some(body) = kind.schema().body(parts, body) else {
        return Ok(None);
    };
    let Some(items) = items_of(&body) else {
        return Ok(None);
    };
    if !prelude(state, parts, id).await {
        return Ok(None);
    }
    let db = &state.db;
    let (order_id, change) = match ready(db, id, Guard::Change, false).await? {
        Ready::Refused(res) => return Ok(Some(res)),
        Ready::Decline => return Ok(None),
        Ready::Go(order_id, change) => (order_id, change),
    };
    match validate(db, kind, &order_id, id, &items).await? {
        Ok(Some(res)) => return Ok(Some(res)),
        Ok(None) => {}
        Err(()) => return Ok(None),
    }
    // A request-items' receive change, or the reverse, is Medusa's (the preview would apply it
    // all the same; the workflows do not check the change's type).
    let wanted = if kind == Kind::Request {
        "return_request"
    } else {
        "return_receive"
    };
    if change.change_type.as_deref() != Some(wanted) {
        return Ok(None);
    }
    let pending: Vec<Value> = items
        .iter()
        .map(|i| pending_action(&change, id, kind.action(), details(kind, i)))
        .collect();
    if preview(db, &order_id, &change, &pending).await?.is_none() {
        return Ok(None);
    }
    let node = orders::defaults(returns::RETRIEVE_CONFIG);
    if returns::fetch_return(db, id, &order_id, &node).await?.is_none() {
        return Ok(None);
    }
    let at = now();
    let mut tx = db.begin().await?;
    let mut ids = Vec::new();
    for item in &items {
        let action_id = new_id("ordchact");
        sqlx::query(
            "insert into order_change_action (id, order_id, return_id, version, order_change_id, \
               reference, reference_id, action, details, internal_note, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, 'return', $3, $6, $7, $8, $9, $9)",
        )
        .bind(&action_id)
        .bind(&change.order_id)
        .bind(id)
        .bind(change.version)
        .bind(&change.id)
        .bind(kind.action())
        .bind(details(kind, item))
        .bind(item.internal_note.as_deref())
        .bind(at)
        .execute(&mut *tx)
        .await?;
        ids.push(action_id);
    }
    tx.commit().await?;
    let mut published = Published::new();
    for action_id in &ids {
        published.module(
            "order.order-change-action.created",
            ("order", "order_change_action", "created"),
            action_id,
        );
    }
    published
        .publish(events, &format!("return {id} actions created"))
        .await;
    Ok(respond(
        answer(db, id, &order_id, &change).await?,
        "return items",
    ))
}

// ---------------------------------------------------------------------------------------------
// One action: update and remove

/// `POST` and `DELETE` on `/admin/returns/:id/{request-items,receive-items,dismiss-items}/
/// :action_id`. The route, from the path: `request-items` runs `updateRequestItemReturnWorkflow`
/// and `removeItemReturnActionWorkflow` (a `RETURN_ITEM` action); `receive-items` and the POST of
/// `dismiss-items` run `updateReceiveItemReturnRequestWorkflow`, the DELETE of `receive-items`
/// `removeItemReceiveReturnActionWorkflow` (a receive or dismiss action), and the DELETE of
/// `dismiss-items` `removeItemReturnActionWorkflow` (a `RETURN_ITEM` action, as Medusa routes it).
pub async fn item_action(
    state: Shared,
    req: Request<Body>,
    id: String,
    action_id: String,
) -> Response {
    let delete = req.method() == Method::DELETE;
    let path = req.uri().path().to_owned();
    let receiving = path.contains("/receive-items/") || (path.contains("/dismiss-items/") && !delete);
    with_body(state, req, "admin return item action", move |s, p, b| async move {
        let schema = if delete {
            Schema::Empty
        } else {
            Schema::ItemAction
        };
        match one_action(&s, &p, &b, &id, &action_id, delete, receiving).await? {
            Some(res) => Ok(Some(res)),
            None => returns::refuse(&s, &p, &b, &id, schema, Guard::None).await,
        }
    })
    .await
}

/// The update an item action POST makes: an `internal_note` (required here) and maybe a whole
/// quantity. Reasons and metadata are Medusa's.
fn action_update(body: &Obj) -> Option<(Option<i64>, String)> {
    if body.keys().any(|k| k != "quantity" && k != "internal_note") {
        return None;
    }
    let note = body.get("internal_note")?.as_str()?.to_owned();
    let quantity = match body.get("quantity") {
        None => None,
        Some(v) => Some(whole(v)?),
    };
    Some((quantity, note))
}

#[allow(clippy::too_many_arguments)]
async fn one_action(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
    id: &str,
    action_id: &str,
    delete: bool,
    receiving: bool,
) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    let update = if delete {
        if Schema::Empty.body(parts, body).is_none() {
            return Ok(None);
        }
        None
    } else {
        let Some(body) = Schema::ItemAction.body(parts, body) else {
            return Ok(None);
        };
        let Some(update) = action_update(&body) else {
            return Ok(None);
        };
        Some(update)
    };
    if !prelude(state, parts, id).await {
        return Ok(None);
    }
    let db = &state.db;
    let (order_id, change) = match ready(db, id, Guard::Change, false).await? {
        Ready::Refused(res) => return Ok(Some(res)),
        Ready::Decline => return Ok(None),
        Ready::Go(order_id, change) => (order_id, change),
    };
    let mut actions = live_actions(db, &change.id).await?;
    let Some(index) = actions
        .iter()
        .position(|a| a.get("id").and_then(Value::as_str) == Some(action_id))
    else {
        // `No request return found for return <id> in order change <id>`: a plain `Error`.
        return Ok(Some(unknown_error()));
    };
    let kind = actions[index]
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let fits = if receiving {
        kind == "RECEIVE_RETURN_ITEM" || kind == "RECEIVE_DAMAGED_RETURN_ITEM"
    } else {
        kind == "RETURN_ITEM"
    };
    if !fits {
        // `Action <id> is not ...`: a plain `Error`.
        return Ok(Some(unknown_error()));
    }
    // What the change's actions will be, checked by the preview before writing.
    let new_details = match &update {
        None => {
            actions.remove(index);
            None
        }
        Some((quantity, note)) => {
            let action = actions[index].as_object_mut();
            let Some(action) = action else {
                return Ok(None);
            };
            let Some(Value::Object(mut details)) = action.get("details").cloned() else {
                return Ok(None);
            };
            if let Some(q) = quantity {
                details.insert("quantity".into(), json!(q));
            }
            // The details are merged by the module's update: what was there stays.
            action.insert("details".into(), Value::Object(details.clone()));
            action.insert("internal_note".into(), json!(note));
            Some(Value::Object(details))
        }
    };
    // The removal of a request's last item with a shipping method is Medusa's; `ready` already
    // declined changes with one.
    if preview_with(db, &order_id, &change, &actions).await?.is_none() {
        return Ok(None);
    }
    let node = orders::defaults(returns::RETRIEVE_CONFIG);
    if returns::fetch_return(db, id, &order_id, &node).await?.is_none() {
        return Ok(None);
    }
    let at = now();
    let mut tx = db.begin().await?;
    let written = match (&update, &new_details) {
        (Some((_, note)), Some(details)) => sqlx::query(
            "update order_change_action set details = $2, internal_note = $3, updated_at = $4 \
             where id = $1 and deleted_at is null",
        )
        .bind(action_id)
        .bind(details)
        .bind(note)
        .bind(at)
        .execute(&mut *tx)
        .await?,
        // `softDeleteOrderChangeActions`: seen on Medusa 2.23.1, the row also loses its
        // `return_id`.
        _ => sqlx::query(
            "update order_change_action set deleted_at = $2, updated_at = $2, return_id = null \
             where id = $1 and deleted_at is null",
        )
        .bind(action_id)
        .bind(at)
        .execute(&mut *tx)
        .await?,
    };
    if written.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(None);
    }
    tx.commit().await?;
    let mut published = Published::new();
    if update.is_some() {
        published.module(
            "order.order-change-action.updated",
            ("order", "order_change_action", "updated"),
            action_id,
        );
    } else {
        published.module(
            "order.order-change-action.deleted",
            ("order", "order_change_action", "deleted"),
            action_id,
        );
    }
    published
        .publish(events, &format!("return {id} action {action_id} changed"))
        .await;
    Ok(respond(
        answer(db, id, &order_id, &change).await?,
        "return item action",
    ))
}

/// The preview's own conditions on the order (no promotion), as [`preview`] checks them.
async fn preview_ok(db: &PgPool, order_id: &str) -> Result<bool, sqlx::Error> {
    let promotions: i64 = sqlx::query_scalar(
        "select count(*) from order_promotion where order_id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_one(db)
    .await?;
    Ok(promotions == 0)
}

// ---------------------------------------------------------------------------------------------
// The return itself

/// `POST /admin/returns/:id` (`updateReturnWorkflow`): the return checked (`throwIfIsCancelled`,
/// then an active change), updated (`no_notification`, `metadata` on a return without metadata),
/// `order.return.updated`, then the preview.
pub async fn update(state: Shared, req: Request<Body>, id: String) -> Response {
    with_body(state, req, "admin return update", move |s, p, b| async move {
        match update_return(&s, &p, &b, &id).await? {
            Some(res) => Ok(Some(res)),
            None => returns::refuse(&s, &p, &b, &id, Schema::Update, Guard::None).await,
        }
    })
    .await
}

async fn update_return(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    let Some(body) = Schema::Update.body(parts, body) else {
        return Ok(None);
    };
    let no_notification = body.get("no_notification").and_then(Value::as_bool);
    let metadata = match body.get("metadata") {
        None => None,
        Some(Value::Object(m)) => Some(Value::Object(m.clone())),
        Some(_) => return Ok(None),
    };
    if body.contains_key("location_id") || (no_notification.is_none() && metadata.is_none()) {
        return Ok(None);
    }
    if !prelude(state, parts, id).await {
        return Ok(None);
    }
    let db = &state.db;
    // The workflow checks only the return (canceled) and its change; a canceled order is left
    // to Medusa.
    let (order_id, change) = match ready(db, id, Guard::Change, false).await? {
        Ready::Refused(res) => {
            let order_refusal: bool = sqlx::query_scalar(
                "select exists (select 1 from \"return\" r join \"order\" o on o.id = r.order_id \
                   where r.id = $1 and o.canceled_at is not null)",
            )
            .bind(id)
            .fetch_one(db)
            .await?;
            return Ok((!order_refusal).then_some(res));
        }
        Ready::Decline => return Ok(None),
        Ready::Go(order_id, change) => (order_id, change),
    };
    let current: Option<Value> = sqlx::query_scalar(
        "select metadata from \"return\" where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .flatten();
    if metadata.is_some() && current.as_ref().is_some_and(|m| !m.is_null()) {
        return Ok(None);
    }
    if preview(db, &order_id, &change, &[]).await?.is_none() {
        return Ok(None);
    }
    let node = orders::defaults(returns::RETRIEVE_CONFIG);
    if returns::fetch_return(db, id, &order_id, &node).await?.is_none() {
        return Ok(None);
    }
    let at = now();
    let written = sqlx::query(
        "update \"return\" set no_notification = coalesce($2, no_notification), \
           metadata = coalesce($3, metadata), updated_at = $4 \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .bind(no_notification)
    .bind(metadata)
    .bind(at)
    .execute(db)
    .await?;
    if written.rows_affected() != 1 {
        return Ok(None);
    }
    let mut published = Published::new();
    published.module("order.return.updated", ("order", "return", "updated"), id);
    published
        .publish(events, &format!("return {id} updated"))
        .await;
    Ok(respond(answer(db, id, &order_id, &change).await?, "return update"))
}

/// `DELETE /admin/returns/:id/receive` (`cancelReturnReceiveWorkflow`): the guard, then
/// `deleteOrderChangesStep` (the change and, by cascade, its actions soft-deleted) and
/// `{ id, object: "return", deleted: true }`. Ported for a `return_receive` change without
/// soft-deleted actions (Medusa's cascade sets `deleted_at` again on those, and publishes them as
/// updated).
pub async fn cancel_receive(state: Shared, req: Request<Body>, id: String) -> Response {
    with_body(state, req, "admin cancel return receive", move |s, p, b| async move {
        match cancel(&s, &p, &b, &id).await? {
            Some(res) => Ok(Some(res)),
            None => returns::refuse(&s, &p, &b, &id, Schema::Empty, Guard::None).await,
        }
    })
    .await
}

async fn cancel(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if Schema::Empty.body(parts, body).is_none() || !prelude(state, parts, id).await {
        return Ok(None);
    }
    let db = &state.db;
    let change = match ready(db, id, Guard::Change, true).await? {
        Ready::Refused(res) => return Ok(Some(res)),
        Ready::Decline => return Ok(None),
        Ready::Go(_, change) => change,
    };
    if change.change_type.as_deref() != Some("return_receive") {
        return Ok(None);
    }
    // An action updated before loses its `return_id` in Medusa's cascade (seen on 2.23.1, cause
    // not understood): Medusa's.
    let updated: bool = sqlx::query_scalar(
        "select exists (select 1 from order_change_action where order_change_id = $1 \
           and updated_at <> created_at)",
    )
    .bind(&change.id)
    .fetch_one(db)
    .await?;
    if updated {
        return Ok(None);
    }
    let at = now();
    let mut tx = db.begin().await?;
    let deleted = sqlx::query(
        "update order_change set deleted_at = $2, updated_at = $2 where id = $1 and deleted_at is null",
    )
    .bind(&change.id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(None);
    }
    let actions: Vec<String> = sqlx::query_scalar(
        "update order_change_action set deleted_at = $2, updated_at = $2 \
         where order_change_id = $1 and deleted_at is null returning id",
    )
    .bind(&change.id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "order.order-change.deleted",
        ("order", "order_change", "deleted"),
        &change.id,
    );
    for action in &actions {
        published.module(
            "order.order-change-action.deleted",
            ("order", "order_change_action", "deleted"),
            action,
        );
    }
    published
        .publish(events, &format!("return {id} receive canceled"))
        .await;
    Ok(Some(super::writes::deleted(id, "return")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_action_updates_take_a_note() {
        let ok = |v: Value| action_update(v.as_object().unwrap());
        assert_eq!(ok(json!({"internal_note": "x"})), Some((None, "x".into())));
        assert_eq!(
            ok(json!({"internal_note": "x", "quantity": 2})),
            Some((Some(2), "x".into()))
        );
        assert_eq!(ok(json!({"quantity": 2})), None);
        assert_eq!(ok(json!({"internal_note": "x", "reason_id": "r"})), None);
        assert_eq!(ok(json!({"internal_note": "x", "quantity": 0})), None);
    }

    #[test]
    fn request_details_leave_out_undefined_keys() {
        let item = Item {
            id: "li".into(),
            quantity: 2,
            reason_id: None,
            internal_note: None,
            metadata: None,
        };
        assert_eq!(
            details(Kind::Request, &item),
            json!({"reference_id": "li", "quantity": 2})
        );
    }
}
