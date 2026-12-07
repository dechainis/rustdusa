//! Receiving a return past its refusals: `POST /admin/returns/:id/receive`
//! (`beginReceiveReturnWorkflow`) and `POST /admin/returns/:id/receive/confirm`
//! (`confirmReturnReceiveWorkflow`). See `rust/research/exchanges-returns-receive.md`; checked by
//! `scenarios/admin-exchange-confirm.json` and the recorded cases `zzzzzzzzzzz-exchanges`.
//!
//! Sources (under `node_modules/@medusajs/`): `core-flows/dist/order/workflows/return/
//! begin-receive-return.js`, `confirm-receive-return-request.js`,
//! `order/workflows/create-or-update-order-payment-collection.js`,
//! `inventory/steps/adjust-inventory-levels.js`, `order/dist/services/order-module-service.js`
//! (`createOrderChange_`, `applyOrderChanges_`, `previewOrderChange`),
//! `order/dist/utils/apply-order-changes.js`, `inventory/dist/services/inventory-module.js`
//! (`adjustInventory_`), `medusa/dist/api/admin/returns/[id]/receive/**/route.js`.
//!
//! The rest of the return routes (the refusals, the items routes) are in [`super::returns`] and
//! [`super::return_writes`]; the shared order change core in [`crate::order_changes`] is used as
//! it is (this module keeps its own copy of the version writer, which there is private).

use super::admin_user;
use super::returns::{Checked, Guard, RETRIEVE_CONFIG, Schema, checked, fetch_return, servable};
use crate::{
    Shared,
    decimal::Dec,
    order_changes::{self, ACTION_EVENT, CHANGE_EVENT, Group, Owner, Versioned},
    order_totals::format_order,
    store::{is_id, new_id, orders, reply},
};
use axum::{
    body::Bytes,
    http::{StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};

type Answer = Result<Option<Response>, sqlx::Error>;
type Obj = Map<String, Value>;

fn raw(text: &str) -> Value {
    json!({ "value": text, "precision": 20 })
}

/// The order as `previewOrderChange` answers it once it has no active change: `retrieveOrder`
/// with `id`, `version`, `email`, `summary`, items, shipping methods, transactions and credit
/// lines, formatted with its totals (the summary's `pending_difference` worked out again by
/// `decorateCartTotals`). `None` for an order the reader declines.
async fn plain_preview(db: &PgPool, order_id: &str) -> Result<Option<Obj>, sqlx::Error> {
    let Some(row) = orders::order_row(db, order_id).await? else {
        return Ok(None);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    let Some(raw_order) = orders::raw_order(db, &row).await? else {
        return Ok(None);
    };
    Ok(format_order(raw_order, true, digits).map(|mut o| {
        o.shift_remove("currency_code");
        o
    }))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/returns/:id/receive

/// `beginReceiveReturnWorkflow` past its refusals: the return (404), its order, both not
/// canceled, then `createOrderChangeStep`: a `return_receive` change at the order's version plus
/// one, `pending`, with the return's id, the body's `description` and `internal_note` (the route
/// passes no `created_by`: `null`; the body's `metadata` is validated and not used). An order
/// with an active change is refused by `createOrderChange_` before it writes: `400 Order (<id>)
/// already has an existing active order change`. Event `order.order-change.created`. The answer
/// is `{ order: retrieveOrder(order_id), return }`, the return read with the route's defaults.
///
/// Answered with no query string, for a return [`fetch_return`] reads and an order
/// [`order_changes::retrieve_order`] reads (both checked before writing). The refusals before
/// (`None`) are [`super::returns::refuse`]'s.
pub async fn begin(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if !is_id(id) || !servable(state, parts).await {
        return Ok(None);
    }
    let Some(body) = Schema::Receive.body(parts, body) else {
        return Ok(None);
    };
    let db = &state.db;
    let order_id = match checked(db, id, Guard::Canceled).await? {
        Checked::Active(order_id) if !order_id.is_empty() => order_id,
        _ => return Ok(None),
    };
    if !order_changes::active_changes(db, &order_id).await?.is_empty() {
        return Ok(Some(super::writes::error(
            400,
            "invalid_data",
            format!("Order ({order_id}) already has an existing active order change"),
        )));
    }
    let node = orders::defaults(RETRIEVE_CONFIG);
    if fetch_return(db, id, &order_id, &node).await?.is_none()
        || !order_readable(db, &order_id).await?
    {
        return Ok(None);
    }
    let text = |k: &str| body.get(k).and_then(Value::as_str);
    let at = super::writes::now();
    let change_id = new_id("ordch");
    let inserted = sqlx::query(
        "insert into order_change (id, order_id, return_id, version, change_type, description, \
           internal_note, created_at, updated_at) \
         select $1, o.id, $3, o.version + 1, 'return_receive', $4, $5, $6, $6 from \"order\" o \
           where o.id = $2 and o.deleted_at is null",
    )
    .bind(&change_id)
    .bind(&order_id)
    .bind(id)
    .bind(text("description"))
    .bind(text("internal_note"))
    .bind(at)
    .execute(db)
    .await?;
    if inserted.rows_affected() != 1 {
        return Ok(None);
    }
    let mut group = Group::default();
    group.module("order.order-change.created", CHANGE_EVENT, "created", &change_id);
    if let Err(e) = events.emit(group.events).await {
        eprintln!("rustdusa: receive of return {id} begun, but its events were not published: {e}");
    }
    let order = order_changes::retrieve_order(db, &order_id).await?;
    let ret = fetch_return(db, id, &order_id, &node).await?;
    Ok(Some(order_changes::begun_answer(order, ret, "return", id)))
}

/// Whether [`order_changes::retrieve_order`] will read the order once it has its change: the
/// order reader takes it and both addresses are set.
async fn order_readable(db: &PgPool, order_id: &str) -> Result<bool, sqlx::Error> {
    let addresses: Option<bool> = sqlx::query_scalar(
        "select shipping_address_id is not null and billing_address_id is not null \
         from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?;
    Ok(addresses == Some(true) && plain_preview(db, order_id).await?.is_some())
}

// ---------------------------------------------------------------------------------------------
// POST /admin/returns/:id/receive/confirm

/// A receive action of the change: `RECEIVE_RETURN_ITEM` or `RECEIVE_DAMAGED_RETURN_ITEM` with
/// details `reference_id` (the line item) and a whole `quantity`.
struct Received {
    id: String,
    item_id: String,
    quantity: i64,
    damaged: bool,
}

fn received(row: &Value, return_id: &str, version: i32) -> Option<Received> {
    let damaged = match row.get("action")?.as_str()? {
        "RECEIVE_RETURN_ITEM" => false,
        "RECEIVE_DAMAGED_RETURN_ITEM" => true,
        _ => return None,
    };
    if row.get("return_id")?.as_str()? != return_id
        || row.get("applied")?.as_bool()?
        || !row.get("amount")?.is_null()
        || row.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let details = row.get("details")?.as_object()?;
    if details
        .keys()
        .any(|k| !matches!(k.as_str(), "reference_id" | "quantity"))
    {
        return None;
    }
    Some(Received {
        id: row.get("id")?.as_str()?.to_owned(),
        item_id: details.get("reference_id")?.as_str()?.to_owned(),
        quantity: order_changes::whole(details.get("quantity")?)?,
        damaged,
    })
}

/// A live return item as the confirmation reads it.
struct ReturnItem {
    id: String,
    item_id: String,
    quantity: i64,
    received: i64,
    damaged: i64,
    variant_id: Option<String>,
}

/// One inventory level the confirmation adjusts (`adjustInventoryLevelsStep`).
struct Level {
    id: String,
    variant_id: String,
    required: i64,
    stocked: i64,
}

/// What `createOrUpdateOrderPaymentCollectionWorkflow` does here: only the branches that write
/// nothing are ported (no collection with nothing pending; a `not_paid` or `awaiting` collection
/// whose amount is already the pending one, or with a negative pending amount; an authorized one
/// with nothing pending).
async fn collection_unchanged(
    db: &PgPool,
    order_id: &str,
    pending: &Dec,
) -> Result<bool, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "select c.status::text, c.amount::text from order_payment_collection l \
         join payment_collection c on c.id = l.payment_collection_id and c.deleted_at is null \
         where l.order_id = $1 and l.deleted_at is null \
           and c.status in ('not_paid', 'awaiting', 'authorized', 'partially_authorized')",
    )
    .bind(order_id)
    .fetch_all(db)
    .await?;
    let positive = !pending.le(&Dec::zero());
    let negative = !Dec::zero().le(pending);
    Ok(match rows.as_slice() {
        [] => !positive,
        [(status, amount)] if status == "not_paid" || status == "awaiting" => {
            negative || Dec::parse(amount).and_then(|a| a.to_raw()) == pending.to_raw()
        }
        [(status, _)] if status == "authorized" || status == "partially_authorized" => !positive,
        _ => false,
    })
}

/// `confirmReturnReceiveWorkflow` past its refusals, for a return whose order has exactly one
/// active change, the return's `return_receive` holding only receive actions (at least one):
///
/// 1. the return items: each received item's `received_quantity` **set** to what this change
///    received or dismissed and `damaged_quantity` to what it dismissed (Medusa's `itemUpdates`
///    start from the action, not from the stored quantities: a second receive overwrites the
///    first's figures), `order.return-item.updated`;
/// 2. the return `received` (with `received_at`) when every item's received quantity (this
///    change's, else the stored one) equals its quantity, else `partially_received`; a status the
///    return already has is not written and publishes nothing;
/// 3. `confirmOrderChanges`: the change confirmed, its actions applied, the order's new version
///    (items with the actions' quantities, shipping rows copied, the summary of
///    `getSummaryFromOrder`, the order's `version`); the module also flushes the summary of the
///    version it loaded, whose `pending_difference` `decorateCartTotals` rewrote in memory (total
///    less requested returns less transactions): written back with `order.order-summary.updated`
///    when it differs from the stored one (seen on Medusa 2.23.1);
/// 4. `adjustInventoryLevelsStep`: the stock of the received (not dismissed) items goes back to
///    the return's location, `inventory.inventory-level.updated` and the workflow's
///    `inventory-level.updated` (`{ id, order_id }`) per level;
/// 5. `createOrUpdateOrderPaymentCollectionWorkflow` ([`collection_unchanged`]) and
///    `order.return_received`.
///
/// The answer is `{ order_preview, return }`: the preview read after the change was confirmed (the
/// plain order, [`plain_preview`]) and the return with the route's defaults.
///
/// `None` (nothing written) for anything not checked: a query string, a preview or version the
/// core does not build, a return without a location, items whose variant is not
/// managed with one inventory item stocked at that location, duplicated return items, a
/// collection that would be created, updated or recreated.
pub async fn confirm(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if !is_id(id) || Schema::NoNotification.body(parts, body).is_none() || !servable(state, parts).await
    {
        return Ok(None);
    }
    let Some(user) = admin_user(state, &parts.headers).await else {
        return Ok(None);
    };
    let db = &state.db;
    let order_id = match checked(db, id, Guard::Change).await? {
        Checked::Active(order_id) if !order_id.is_empty() => order_id,
        _ => return Ok(None),
    };
    let ret: Option<(Option<String>, String)> = sqlx::query_as(
        "select location_id, status::text from \"return\" where id = $1 and deleted_at is null \
           and refund_amount is null and claim_id is null and exchange_id is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some((Some(location_id), status)) = ret else {
        return Ok(None);
    };
    let owned = order_changes::owned_active_changes(db, &order_id, Owner::Return, id).await?;
    let all = order_changes::active_changes(db, &order_id).await?;
    let ([own], [change]) = (owned.as_slice(), all.as_slice()) else {
        return Ok(None);
    };
    if own.closed
        || own.id != change.id
        || change.change_type.as_deref() != Some("return_receive")
    {
        return Ok(None);
    }
    let deleted: i64 = sqlx::query_scalar(
        "select count(*) from order_change_action where order_change_id = $1 \
           and deleted_at is not null",
    )
    .bind(&change.id)
    .fetch_one(db)
    .await?;
    if deleted > 0 {
        return Ok(None);
    }
    let rows = order_changes::live_actions(db, &change.id).await?;
    let Some(actions) = rows
        .iter()
        .map(|r| received(r, id, change.version))
        .collect::<Option<Vec<_>>>()
        .filter(|a| !a.is_empty())
    else {
        return Ok(None);
    };
    let Some(order) = order_changes::order_state(db, &order_id).await? else {
        return Ok(None);
    };
    if change.version != order.version + 1 {
        return Ok(None);
    }
    // The preview validates the actions and gives the new summary.
    let Some(preview) = order_changes::preview_with(db, &order_id, change, &rows).await? else {
        return Ok(None);
    };
    let Some(current) =
        order_changes::versioned_with(state, &order_id, order.version, Some(&change.id)).await?
    else {
        return Ok(None);
    };
    let Some(totals) = preview.get("summary").and_then(Value::as_object).cloned() else {
        return Ok(None);
    };
    // The order before: its summary row as stored, and as `decorateCartTotals` rewrites it.
    let Some(before) = plain_preview(db, &order_id).await? else {
        return Ok(None);
    };
    let Some(old_pending) = before
        .get("summary")
        .and_then(|s| s.get("raw_pending_difference"))
        .and_then(order_changes::raw_value)
    else {
        return Ok(None);
    };
    let old_summary: Option<(String, sqlx::types::Json<Value>)> = sqlx::query_as(
        "select id, totals from order_summary where order_id = $1 and version = $2 \
           and deleted_at is null",
    )
    .bind(&order_id)
    .bind(order.version)
    .fetch_optional(db)
    .await?;
    let Some((old_summary_id, old_totals)) = old_summary else {
        return Ok(None);
    };
    let Some(stored_pending) = old_totals
        .0
        .get("raw_pending_difference")
        .and_then(order_changes::raw_value)
    else {
        return Ok(None);
    };
    let Some(old_pending_text) = old_pending.to_raw() else {
        return Ok(None);
    };
    let rewrite_old = stored_pending.to_raw().as_deref() != Some(old_pending_text.as_str());
    if rewrite_old && old_pending_text.contains('.') {
        return Ok(None);
    }

    // The pending amount the payment collection workflow reads after the confirmation: the new
    // total less the requested return totals (no transactions here).
    let Some(total) = preview.get("raw_total").and_then(order_changes::raw_value) else {
        return Ok(None);
    };
    let mut pending = total;
    for item in preview.get("items").and_then(Value::as_array).into_iter().flatten() {
        let Some(requested) = item
            .get("raw_return_requested_total")
            .and_then(order_changes::raw_value)
        else {
            return Ok(None);
        };
        pending = pending.sub(&requested);
    }
    if !collection_unchanged(db, &order_id, &pending).await? {
        return Ok(None);
    }

    // The return items, and what this change does to them.
    let items: Vec<ReturnItem> = {
        let rows = sqlx::query(
            "select r.id, r.item_id, r.quantity::text as q, r.received_quantity::text as rq, \
               r.damaged_quantity::text as dq, li.variant_id \
             from return_item r left join order_line_item li on li.id = r.item_id \
             where r.return_id = $1 and r.deleted_at is null order by r.id",
        )
        .bind(id)
        .fetch_all(db)
        .await?;
        let mut out = Vec::new();
        for r in rows {
            let q = |c: &str| order_changes::quantity(&r.get::<String, _>(c));
            let (Some(quantity), Some(received), Some(damaged)) = (q("q"), q("rq"), q("dq")) else {
                return Ok(None);
            };
            out.push(ReturnItem {
                id: r.get("id"),
                item_id: r.get("item_id"),
                quantity,
                received,
                damaged,
                variant_id: r.get("variant_id"),
            });
        }
        out
    };
    if items.is_empty()
        || items
            .iter()
            .enumerate()
            .any(|(i, a)| items[..i].iter().any(|b| b.item_id == a.item_id))
        || actions
            .iter()
            .any(|a| !items.iter().any(|i| i.item_id == a.item_id))
    {
        return Ok(None);
    }
    // `itemUpdates`: per received item, this change's received and damaged quantities.
    let mut updates: Vec<(&ReturnItem, i64, i64)> = Vec::new();
    for a in &actions {
        let damaged = if a.damaged { a.quantity } else { 0 };
        match updates.iter_mut().find(|(i, _, _)| i.item_id == a.item_id) {
            Some((_, r, d)) => {
                *r += a.quantity;
                *d += damaged;
            }
            None => {
                let Some(item) = items.iter().find(|i| i.item_id == a.item_id) else {
                    return Ok(None);
                };
                updates.push((item, a.quantity, damaged));
            }
        }
    }
    // Figures that would not change: what Medusa publishes then was not checked.
    if updates
        .iter()
        .any(|(item, r, d)| *r == item.received && *d == item.damaged)
    {
        return Ok(None);
    }
    let all_received = items.iter().all(|item| {
        let received = updates
            .iter()
            .find(|(i, _, _)| i.item_id == item.item_id)
            .map_or(item.received, |(_, r, _)| *r);
        received == item.quantity
    });
    let new_status = if all_received {
        "received"
    } else {
        "partially_received"
    };
    let write_return = all_received || status != new_status;

    // The inventory: every return item's variant managed, with one inventory item stocked at
    // the return's location (`prepareInventoryUpdate` throws when a managed variant has no level
    // there).
    let Some(levels) = inventory_levels(db, &items, &location_id).await? else {
        return Ok(None);
    };
    let mut adjustments: Vec<(&Level, i64)> = Vec::new();
    for level in &levels {
        let returned: i64 = actions
            .iter()
            .filter(|a| !a.damaged)
            .filter(|a| {
                items.iter().any(|i| {
                    i.item_id == a.item_id && i.variant_id.as_deref() == Some(&level.variant_id)
                })
            })
            .map(|a| a.quantity)
            .sum();
        if returned > 0 {
            adjustments.push((level, returned * level.required));
        }
    }

    // The new version's items: the actions' quantities on the current ones.
    let mut new_items = Vec::new();
    for item in &current.items {
        let mut n = NewItem::of(item);
        for a in actions.iter().filter(|a| a.item_id == item.line_item_id) {
            n.return_requested -= a.quantity;
            if a.damaged {
                n.return_dismissed += a.quantity;
                n.written_off += a.quantity;
            } else {
                n.return_received += a.quantity;
            }
        }
        if n.return_requested < 0 {
            return Ok(None);
        }
        new_items.push(n);
    }
    if actions
        .iter()
        .any(|a| !current.items.iter().any(|i| i.line_item_id == a.item_id))
    {
        return Ok(None);
    }
    let node = orders::defaults(RETRIEVE_CONFIG);

    let at = super::writes::now();
    let mut tx = db.begin().await?;
    let mut updated_items = Vec::new();
    for (item, r, d) in &updates {
        let (r, d) = (r.to_string(), d.to_string());
        sqlx::query(
            "update return_item set received_quantity = $2::numeric, raw_received_quantity = $3, \
               damaged_quantity = $4::numeric, raw_damaged_quantity = $5, updated_at = $6 \
             where id = $1",
        )
        .bind(&item.id)
        .bind(&r)
        .bind(raw(&r))
        .bind(&d)
        .bind(raw(&d))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        updated_items.push(item.id.clone());
    }
    if write_return {
        sqlx::query(
            "update \"return\" set status = $2::return_status_enum, \
               received_at = case when $3 then $4 else received_at end, updated_at = $4 \
             where id = $1",
        )
        .bind(id)
        .bind(new_status)
        .bind(all_received)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "update order_change set status = 'confirmed', confirmed_at = $2, confirmed_by = $3, \
           updated_at = $2 where id = $1",
    )
    .bind(&change.id)
    .bind(at)
    .bind(&user.actor_id)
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
    if rewrite_old {
        sqlx::query(
            "update order_summary set totals = totals || jsonb_build_object('pending_difference', \
               $2::numeric, 'raw_pending_difference', $3::jsonb), updated_at = $4 where id = $1",
        )
        .bind(&old_summary_id)
        .bind(&old_pending_text)
        .bind(raw(&old_pending_text))
        .bind(at)
        .execute(&mut *tx)
        .await?;
    }
    let (item_ids, shipping_ids, summary_id) =
        write_version(&mut tx, &order_id, &current, &new_items, &totals, at).await?;
    for (level, adjustment) in &adjustments {
        let stocked = (level.stocked + adjustment).to_string();
        sqlx::query(
            "update inventory_level set stocked_quantity = $2::numeric, raw_stocked_quantity = $3, \
               updated_at = $4 where id = $1",
        )
        .bind(&level.id)
        .bind(&stocked)
        .bind(raw(&stocked))
        .bind(at)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    let mut group = Group::default();
    group.workflow(
        "order.return_received",
        json!({ "order_id": order_id, "return_id": id }),
    );
    for (level, _) in &adjustments {
        group.workflow(
            "inventory-level.updated",
            json!({ "id": level.id, "order_id": order_id }),
        );
    }
    for item in &updated_items {
        group.module("order.return-item.updated", ("order", "return_item"), "updated", item);
    }
    for (level, _) in &adjustments {
        group.module(
            "inventory.inventory-level.updated",
            ("inventory", "inventory_level"),
            "updated",
            &level.id,
        );
    }
    if write_return {
        group.module("order.return.updated", ("order", "return"), "updated", id);
    }
    for s in &shipping_ids {
        group.module("order.order-shipping.created", ("order", "order_shipping"), "created", s);
    }
    group.module("order.order-summary.created", ("order", "order_summary"), "created", &summary_id);
    for i in &item_ids {
        group.module("order.order-item.created", ("order", "order_item"), "created", i);
    }
    if rewrite_old {
        group.module(
            "order.order-summary.updated",
            ("order", "order_summary"),
            "updated",
            &old_summary_id,
        );
    }
    group.module("order.order-change.updated", CHANGE_EVENT, "updated", &change.id);
    group.module("order.order.updated", ("order", "order"), "updated", &order_id);
    for a in &action_ids {
        group.module("order.order-change-action.updated", ACTION_EVENT, "updated", a);
    }
    if let Err(e) = events.emit(group.events).await {
        eprintln!("rustdusa: return {id} received, but its events were not published: {e}");
    }

    let preview = plain_preview(db, &order_id).await?;
    let ret = fetch_return(db, id, &order_id, &node).await?;
    Ok(Some(
        preview
            .zip(ret)
            .and_then(|(p, r)| reply(StatusCode::OK, json!({ "order_preview": p, "return": r })))
            .unwrap_or_else(|| {
                eprintln!("rustdusa: return {id} received, but its answer was declined");
                super::writes::error(500, "unknown_error", "An unknown error occurred.".into())
            }),
    ))
}

/// The inventory levels the confirmation may adjust, one per return item's variant: every
/// variant managed, with exactly one inventory item (a whole `required_quantity`) that has a
/// live level at `location_id` with whole quantities. `None` otherwise (a variant not managed,
/// none at all, several inventory items or levels, an inventory item shared by two variants).
async fn inventory_levels(
    db: &PgPool,
    items: &[ReturnItem],
    location_id: &str,
) -> Result<Option<Vec<Level>>, sqlx::Error> {
    let mut levels: Vec<Level> = Vec::new();
    for item in items {
        let Some(variant_id) = &item.variant_id else {
            return Ok(None);
        };
        if levels.iter().any(|l| &l.variant_id == variant_id) {
            continue;
        }
        let managed: Option<bool> = sqlx::query_scalar(
            "select manage_inventory from product_variant where id = $1 and deleted_at is null",
        )
        .bind(variant_id)
        .fetch_optional(db)
        .await?;
        if managed != Some(true) {
            return Ok(None);
        }
        let links = sqlx::query(
            "select inventory_item_id, required_quantity::text as required_quantity \
             from product_variant_inventory_item \
             where variant_id = $1 and deleted_at is null",
        )
        .bind(variant_id)
        .fetch_all(db)
        .await?;
        let [link] = links.as_slice() else {
            return Ok(None);
        };
        let inventory_item_id: String = link.get("inventory_item_id");
        let Some(required) = order_changes::quantity(&link.get::<String, _>("required_quantity"))
        else {
            return Ok(None);
        };
        let shared: i64 = sqlx::query_scalar(
            "select count(*) from product_variant_inventory_item where inventory_item_id = $1 \
               and deleted_at is null",
        )
        .bind(&inventory_item_id)
        .fetch_one(db)
        .await?;
        let found = sqlx::query(
            "select id, stocked_quantity::text as s, raw_stocked_quantity->>'value' as raw_s \
             from inventory_level where inventory_item_id = $1 and location_id = $2 \
               and deleted_at is null",
        )
        .bind(&inventory_item_id)
        .bind(location_id)
        .fetch_all(db)
        .await?;
        let [level] = found.as_slice() else {
            return Ok(None);
        };
        let s: String = level.get("s");
        let Some(stocked) = order_changes::quantity(&s) else {
            return Ok(None);
        };
        if shared != 1
            || required < 1
            || level.get::<Option<String>, _>("raw_s").as_deref() != Some(s.as_str())
        {
            return Ok(None);
        }
        levels.push(Level {
            id: level.get("id"),
            variant_id: variant_id.clone(),
            required,
            stocked,
        });
    }
    Ok(Some(levels))
}

/// An item of the order's new version: the current row's figures with the change's quantities.
struct NewItem<'a> {
    item: &'a order_changes::Item,
    return_requested: i64,
    return_received: i64,
    return_dismissed: i64,
    written_off: i64,
}

impl<'a> NewItem<'a> {
    fn of(item: &'a order_changes::Item) -> Self {
        NewItem {
            item,
            return_requested: item.return_requested,
            return_received: item.return_received,
            return_dismissed: item.return_dismissed,
            written_off: item.written_off,
        }
    }
}

/// The rows `applyOrderChanges_` upserts for a new version `current.version + 1` (as the core's
/// private writer of the return request's confirmation): one `order_item` per item, the shipping
/// rows copied with their own dates, the summary `totals` (numbers as JavaScript writes them),
/// and the order's `version`.
async fn write_version(
    tx: &mut Transaction<'_, Postgres>,
    order_id: &str,
    current: &Versioned,
    items: &[NewItem<'_>],
    totals: &Obj,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(Vec<String>, Vec<String>, String), sqlx::Error> {
    let version = current.version + 1;
    let n = |v: i64| v.to_string();
    let mut item_ids = Vec::new();
    let mut shipping_ids = Vec::new();
    for new in items {
        let item = new.item;
        let item_id = new_id("orditem");
        item_ids.push(item_id.clone());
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
        .bind(&item_id)
        .bind(order_id)
        .bind(version)
        .bind(&item.line_item_id)
        .bind(n(item.quantity))
        .bind(raw(&n(item.quantity)))
        .bind(n(item.fulfilled))
        .bind(raw(&n(item.fulfilled)))
        .bind(n(item.shipped))
        .bind(raw(&n(item.shipped)))
        .bind(n(new.return_requested))
        .bind(raw(&n(new.return_requested)))
        .bind(n(new.return_received))
        .bind(raw(&n(new.return_received)))
        .bind(n(new.return_dismissed))
        .bind(raw(&n(new.return_dismissed)))
        .bind(n(new.written_off))
        .bind(raw(&n(new.written_off)))
        .bind(item.metadata.clone())
        .bind(at)
        .bind(n(item.delivered))
        .bind(raw(&n(item.delivered)))
        .bind(&item.unit_price)
        .bind(raw(&item.unit_price))
        .execute(&mut **tx)
        .await?;
    }
    for s in &current.shipping {
        let shipping_id = new_id("ordspmv");
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&shipping_id)
        .bind(order_id)
        .bind(version)
        .bind(s.get::<String, _>("shipping_method_id"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("created_at"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("updated_at"))
        .execute(&mut **tx)
        .await?;
        shipping_ids.push(shipping_id);
    }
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
    .execute(&mut **tx)
    .await?;
    sqlx::query("update \"order\" set version = $2, updated_at = $3 where id = $1")
        .bind(order_id)
        .bind(version)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok((item_ids, shipping_ids, summary_id))
}
