//! Order edits (`@medusajs/medusa/dist/api/admin/order-edits`) and `POST /admin/order-changes/:id`,
//! on the shared order change core ([`crate::order_changes`]). See
//! `rust/research/order-edits.md`.
//!
//! Every route runs a workflow of `core-flows/dist/order/workflows/order-edit` that locks the
//! order (`acquireLockStep`, `timeout: 2, ttl: 10`), reads it (`fieldsToRefreshOrderEdit`, a
//! missing order is `404 Order id not found: <id>`), reads its active change and validates
//! (`throwIfIsCancelled`, `throwIfOrderChangeIsNotActive`: `400 An active Order Change is
//! required to proceed`). What rustdusa answers:
//!
//! - `POST /admin/order-edits` (`beginOrderEditOrderWorkflow`): the new `edit` change, or the
//!   refusals (missing order, an order that already has an active change).
//! - `POST /admin/order-edits/:id/items/item/:item_id` (`orderEditUpdateItemQuantityWorkflow`):
//!   an `ITEM_UPDATE` action that sets a whole quantity (with an optional `internal_note` and
//!   metadata to merge), and the preview, when the change and the order are ones
//!   [`super::order_edit_confirm::previewable`] takes (batch 9: orders with payments too).
//! - `POST /admin/order-edits/:id/request` (`requestOrderEditRequestWorkflow`): the change set to
//!   `requested`, `order-edit.requested`, and the preview, on the same condition.
//! - `DELETE /admin/order-edits/:id` (`cancelBeginOrderEditWorkflow`): the soft deletion of an
//!   active change and its `ITEM_UPDATE` actions, and `order-edit.canceled`.
//! - `POST /admin/order-edits/:id/confirm` (`confirmOrderEditRequestWorkflow`): the refusals, then
//!   [`super::order_edit_confirm::confirm`] (the new version, the reservations, the payment
//!   collection).
//! - `POST /admin/order-edits/:id/items`, `POST` and `DELETE /admin/order-edits/:id/items/:action_id`:
//!   the refusals only (missing order, no active change); adding items creates line items:
//!   Medusa's.
//! - `POST /admin/order-changes/:id` (`updateOrderChangeWorkflow`): an `internal_note` update and
//!   the change read again with the route's default fields; a missing change is a 404.
//!
//! Left to Medusa: a canceled order, an order with several active changes, any other body
//! (prices, `metadata: null`, `carry_over_promotions`), any query string, and every preview this
//! module does not build (other actions, promotions, tax lines, fulfillments...).

use super::admin_user;
use crate::{
    Shared,
    admin::writes::{deleted, error, now},
    auth_routes::{is_json, with_body},
    locking,
    order_changes::{self, Change, Group, NewAction, NewChange},
    store::{is_id, reply},
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

/// What a write needs before its body: Medusa's bus, no cookie, and the bearer token of an admin
/// user (its actor id). The order edit routes have no `validateAndTransformQuery` and read no
/// query: a query string changes nothing there.
async fn prelude(state: &Shared, parts: &Parts) -> Option<String> {
    state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    admin_user(state, &parts.headers).await.map(|u| u.actor_id)
}

/// The body as `validateAndTransformBody` sees it: an empty body is `{}`, else a JSON object
/// sent as JSON.
fn body_object(parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
    if body.is_empty() {
        return Some(Map::new());
    }
    if !is_json(&parts.headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// The kinds of zod fields the order edit schemas use.
#[derive(Clone, Copy)]
enum Kind {
    Str,
    StrNullish,
    Num,
    NumNullish,
    Bool,
    BoolNullish,
    Record,
    RecordNullish,
}

fn valid(v: &Value, kind: Kind) -> bool {
    match (kind, v) {
        (
            Kind::StrNullish | Kind::NumNullish | Kind::BoolNullish | Kind::RecordNullish,
            Value::Null,
        ) => true,
        (Kind::Str | Kind::StrNullish, Value::String(s)) => !s.contains('\0'),
        (Kind::Num | Kind::NumNullish, Value::Number(_)) => true,
        (Kind::Bool | Kind::BoolNullish, Value::Bool(_)) => true,
        (Kind::Record | Kind::RecordNullish, v) => {
            crate::store::customer_writes::metadata(v).is_some()
        }
        _ => false,
    }
}

/// A strict `z.object`: every key known and of its kind, the required ones present.
fn strict(body: &Map<String, Value>, spec: &[(&str, Kind, bool)]) -> bool {
    body.iter().all(|(k, v)| {
        spec.iter()
            .any(|(name, kind, _)| name == k && valid(v, *kind))
    }) && spec
        .iter()
        .all(|(name, _, required)| !required || body.contains_key(*name))
}

fn not_found_order(id: &str) -> Option<Response> {
    Some(error(404, "not_found", format!("Order id not found: {id}")))
}

/// The refusals every order edit workflow shares, in their order: a missing order (404), then
/// no active change (400). `Err(None)` declines (a canceled order, several active changes);
/// `Ok(change)` is the order's one active change.
async fn guard(state: &Shared, order_id: &str) -> Result<Result<Change, Option<Response>>, sqlx::Error> {
    if !is_id(order_id) {
        return Ok(Err(None));
    }
    let Some(order) = order_changes::order_state(&state.db, order_id).await? else {
        return Ok(Err(not_found_order(order_id)));
    };
    if order.canceled || order.status == "canceled" {
        return Ok(Err(None));
    }
    let mut changes = order_changes::active_changes(&state.db, order_id).await?;
    Ok(match changes.len() {
        0 => Err(Some(error(
            400,
            "invalid_data",
            "An active Order Change is required to proceed".into(),
        ))),
        1 => Ok(changes.pop().expect("one change")),
        _ => Err(None),
    })
}

/// The preview a write answers with, read after its transaction committed. The write cannot go
/// to Medusa any more: should the preview decline now (it was checked before writing), the
/// answer is Medusa's generic 500.
async fn preview_answer(state: &Shared, order_id: &str) -> Answer {
    Ok(Some(
        match super::order_edit_confirm::preview(&state.db, order_id)
            .await?
            .and_then(|p| reply(StatusCode::OK, json!({ "order_preview": p })))
        {
            Some(res) => res,
            None => {
                eprintln!("rustdusa: order {order_id} changed, but its preview declined");
                error(500, "unknown_error", "An unknown error occurred.".into())
            }
        },
    ))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/order-edits

pub async fn begin(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "begin order edit", |s, p, b| async move {
        begin_edit(&s, &p, &b).await
    })
    .await
}

async fn begin_edit(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some(body) = body_object(parts, body).filter(|b| {
        strict(
            b,
            &[
                ("order_id", Kind::Str, true),
                ("description", Kind::Str, false),
                ("internal_note", Kind::Str, false),
                ("metadata", Kind::RecordNullish, false),
            ],
        )
    }) else {
        return Ok(None);
    };
    let order_id = body["order_id"].as_str().unwrap_or_default().to_owned();
    if !is_id(&order_id) || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    let events = state.events.as_ref().expect("checked by the prelude");
    locking::hold(&state.locking, &order_id, locking::CART, async {
        let Some(order) = order_changes::order_state(&state.db, &order_id).await? else {
            return Ok(not_found_order(&order_id));
        };
        if order.status == "canceled" {
            return Ok(None);
        }
        let mut tx = state.db.begin().await?;
        // `createOrderChange_` lists the active changes before it writes.
        let active: i64 = sqlx::query_scalar(
            "select count(*) from order_change where order_id = $1 and deleted_at is null \
             and status in ('pending', 'requested')",
        )
        .bind(&order_id)
        .fetch_one(&mut *tx)
        .await?;
        if active > 0 {
            return Ok(Some(error(
                400,
                "invalid_data",
                format!("Order ({order_id}) already has an existing active order change"),
            )));
        }
        let new = NewChange {
            order_id: &order_id,
            change_type: "edit",
            description: body.get("description").and_then(Value::as_str),
            internal_note: body.get("internal_note").and_then(Value::as_str),
            // The route passes the body: `created_by` is never set.
            created_by: None,
        };
        let Some(change) = order_changes::create(&mut tx, &new, now()).await? else {
            return Ok(None);
        };
        if change.version != order.version + 1 {
            return Ok(None);
        }
        let Some(answer) = order_changes::serialize_full(&change, &[]) else {
            return Ok(None);
        };
        tx.commit().await?;
        let mut group = Group::default();
        group.module(
            "order.order-change.created",
            order_changes::CHANGE_EVENT,
            "created",
            &change.id,
        );
        if let Err(e) = events.emit(group.events).await {
            eprintln!("rustdusa: order change {} created, but its events were not published: {e}", change.id);
        }
        Ok(reply(StatusCode::OK, json!({ "order_change": answer })))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// DELETE /admin/order-edits/:id

pub async fn cancel(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "cancel order edit", |s, p, b| async move {
        cancel_edit(&s, &p, &b, &id).await
    })
    .await
}

async fn cancel_edit(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    if !body.is_empty() || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    let events = state.events.as_ref().expect("checked by the prelude");
    locking::hold(&state.locking, order_id, locking::CART, async {
        let change = match guard(state, order_id).await? {
            Ok(change) => change,
            Err(answer) => return Ok(answer),
        };
        let Some(actions) = order_changes::actions(&state.db, &change.id).await? else {
            return Ok(None);
        };
        // The shipping methods of `SHIPPING_ADD` (deleted with the change) stay Medusa's; the
        // other actions go with the change (`softDeleteOrderChanges` cascades to them).
        if actions
            .iter()
            .any(|a| a.get("action").and_then(Value::as_str) != Some("ITEM_UPDATE"))
        {
            return Ok(None);
        }
        let Some(event_actions) = order_changes::actions_for_event(&actions) else {
            return Ok(None);
        };
        let at = now();
        let mut tx = state.db.begin().await?;
        order_changes::soft_delete(&mut tx, &change.id, at).await?;
        let action_ids: Vec<String> = sqlx::query_scalar(
            "update order_change_action set deleted_at = $2, updated_at = $2 \
             where order_change_id = $1 and deleted_at is null returning id",
        )
        .bind(&change.id)
        .bind(at)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut group = Group::default();
        group.workflow(
            "order-edit.canceled",
            json!({ "order_id": order_id, "actions": event_actions }),
        );
        group.module(
            "order.order-change.deleted",
            order_changes::CHANGE_EVENT,
            "deleted",
            &change.id,
        );
        for id in &action_ids {
            group.module(
                "order.order-change-action.deleted",
                order_changes::ACTION_EVENT,
                "deleted",
                id,
            );
        }
        if let Err(e) = events.emit(group.events).await {
            eprintln!("rustdusa: order edit of {order_id} canceled, but its events were not published: {e}");
        }
        Ok(Some(deleted(order_id, "order-edit")))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// POST /admin/order-edits/:id/request

pub async fn request(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "request order edit", |s, p, b| async move {
        request_edit(&s, &p, &b, &id).await
    })
    .await
}

async fn request_edit(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    let Some(body) = body_object(parts, body)
        .filter(|b| strict(b, &[("no_notification", Kind::Bool, false)]))
    else {
        return Ok(None);
    };
    let Some(actor) = prelude(state, parts).await else {
        return Ok(None);
    };
    let events = state.events.as_ref().expect("checked by the prelude");
    let no_notification = body.get("no_notification").and_then(Value::as_bool);
    locking::hold(&state.locking, order_id, locking::CART, async {
        let change = match guard(state, order_id).await? {
            Ok(change) => change,
            Err(answer) => return Ok(answer),
        };
        if super::order_edit_confirm::previewable(&state.db, order_id).await?.is_none() {
            return Ok(None);
        }
        let Some(actions) = order_changes::actions(&state.db, &change.id).await? else {
            return Ok(None);
        };
        let Some(event_actions) = order_changes::actions_for_event(&actions) else {
            return Ok(None);
        };
        let at = now();
        let mut tx = state.db.begin().await?;
        sqlx::query(
            "update order_change set status = 'requested', requested_at = $2, requested_by = $3, \
             no_notification = coalesce($4, no_notification), updated_at = $2 where id = $1",
        )
        .bind(&change.id)
        .bind(at)
        .bind(&actor)
        .bind(no_notification)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut group = Group::default();
        group.module(
            "order.order-change.updated",
            order_changes::CHANGE_EVENT,
            "updated",
            &change.id,
        );
        let mut data = json!({ "order_id": order_id, "actions": event_actions });
        if let Some(n) = no_notification {
            data["no_notification"] = Value::Bool(n);
        }
        group.workflow("order-edit.requested", data);
        if let Err(e) = events.emit(group.events).await {
            eprintln!("rustdusa: order edit of {order_id} requested, but its events were not published: {e}");
        }
        preview_answer(state, order_id).await
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// POST /admin/order-edits/:id/items/item/:item_id

pub async fn update_item(
    State(state): State<Shared>,
    Path((id, item_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "order edit item quantity", |s, p, b| async move {
        update_item_quantity(&s, &p, &b, &id, &item_id).await
    })
    .await
}

async fn update_item_quantity(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    order_id: &str,
    item_id: &str,
) -> Answer {
    // A whole quantity, a note and metadata to merge (an object): prices change what the
    // preview computes, and `metadata: null` unsets it where formatting again would show the
    // line item's.
    let Some(body) = body_object(parts, body).filter(|b| {
        strict(
            b,
            &[
                ("quantity", Kind::Num, true),
                ("internal_note", Kind::StrNullish, false),
                ("metadata", Kind::Record, false),
            ],
        ) && b.get("metadata").is_none_or(Value::is_object)
    }) else {
        return Ok(None);
    };
    let metadata = body.get("metadata").cloned();
    let Some(quantity) = body["quantity"]
        .as_i64()
        .filter(|q| (1..=1_000_000_000).contains(q))
    else {
        return Ok(None);
    };
    if !is_id(item_id) || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    let events = state.events.as_ref().expect("checked by the prelude");
    let internal_note = body
        .get("internal_note")
        .and_then(Value::as_str)
        .map(str::to_owned);
    locking::hold(&state.locking, order_id, locking::CART, async {
        let change = match guard(state, order_id).await? {
            Ok(change) => change,
            Err(answer) => return Ok(answer),
        };
        if super::order_edit_confirm::previewable(&state.db, order_id).await?.is_none() {
            return Ok(None);
        }
        // The item of the order's version (`items.*` of `fieldsToRefreshOrderEdit`); a missing
        // one makes the workflow's transform throw (500): Medusa's.
        let existing: Option<String> = sqlx::query_scalar(
            "select i.quantity::text from order_item i \
             join \"order\" o on o.id = i.order_id and o.version = i.version \
             join order_line_item l on l.id = i.item_id and l.deleted_at is null \
             where i.order_id = $1 and i.item_id = $2 and i.deleted_at is null \
               and coalesce(jsonb_typeof(i.metadata), 'object') = 'object' \
               and coalesce(jsonb_typeof(l.metadata), 'object') = 'object'",
        )
        .bind(order_id)
        .bind(item_id)
        .fetch_optional(&state.db)
        .await?;
        let Some(existing) = existing.and_then(|q| q.parse::<i64>().ok()) else {
            return Ok(None);
        };
        let mut details = json!({
            "reference_id": item_id,
            "quantity": quantity,
            "quantity_diff": quantity - existing,
        });
        // The metadata to merge (`item-update.js` merges it from the stored metadata, objects
        // here by the query above).
        if let Some(m) = &metadata {
            details["metadata"] = m.clone();
        }
        let mut tx = state.db.begin().await?;
        let action = NewAction {
            change: &change,
            action: "ITEM_UPDATE",
            details,
            internal_note: internal_note.as_deref(),
        };
        let action_id = order_changes::add_action(&mut tx, &action, now()).await?;
        tx.commit().await?;
        let mut group = Group::default();
        group.module(
            "order.order-change-action.created",
            order_changes::ACTION_EVENT,
            "created",
            &action_id,
        );
        if let Err(e) = events.emit(group.events).await {
            eprintln!("rustdusa: order change action {action_id} created, but its events were not published: {e}");
        }
        preview_answer(state, order_id).await
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The routes answered only when they refuse

/// `POST /admin/order-edits/:id/confirm` (no body schema).
pub async fn confirm(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "confirm order edit", |s, p, b| async move {
        confirm_edit(&s, &p, &b, &id).await
    })
    .await
}

/// The refusals, then the confirmation of [`super::order_edit_confirm::confirm`] under the
/// order's lock.
async fn confirm_edit(state: &Shared, parts: &Parts, body: &Bytes, order_id: &str) -> Answer {
    if body_object(parts, body).is_none() {
        return Ok(None);
    }
    let Some(actor) = prelude(state, parts).await else {
        return Ok(None);
    };
    locking::hold(&state.locking, order_id, locking::CART, async {
        let change = match guard(state, order_id).await? {
            Ok(change) => change,
            Err(answer) => return Ok(answer),
        };
        super::order_edit_confirm::confirm(state, order_id, &change, &actor).await
    })
    .await
}

/// The body a refusing route validates first.
enum Schema {
    /// No `validateAndTransformBody` (confirm, the deletions).
    None,
    /// `AdminPostOrderEditsAddItemsReqSchema` ([`add_items_body`]).
    AddItems,
    Strict(&'static [(&'static str, Kind, bool)]),
}

const ITEM_ACTION: &[(&str, Kind, bool)] = &[
    ("quantity", Kind::Num, false),
    ("unit_price", Kind::NumNullish, false),
    ("compare_at_unit_price", Kind::NumNullish, false),
    ("internal_note", Kind::StrNullish, false),
];

/// `POST /admin/order-edits/:id/items` (`AdminPostOrderEditsAddItemsReqSchema`).
pub async fn add_items(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "order edit add items", |s, p, b| async move {
        refuse(&s, &p, &b, &id, Schema::AddItems).await
    })
    .await
}

/// `POST` and `DELETE /admin/order-edits/:id/items/:action_id`.
pub async fn item_action(
    State(state): State<Shared>,
    Path((id, _action)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method != axum::http::Method::POST && method != axum::http::Method::DELETE {
        return state.upstream.forward(req).await;
    }
    with_body(state, req, "order edit item action", |s, p, b| async move {
        if method == axum::http::Method::POST {
            refuse(&s, &p, &b, &id, Schema::Strict(ITEM_ACTION)).await
        } else if b.is_empty() {
            refuse(&s, &p, &b, &id, Schema::None).await
        } else {
            Ok(None)
        }
    })
    .await
}

/// The shared refusals of a route whose success stays Medusa's, once its body validates.
async fn refuse(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
    order_id: &str,
    schema: Schema,
) -> Answer {
    let Some(object) = body_object(parts, body) else {
        return Ok(None);
    };
    let ok = match schema {
        Schema::None => true,
        Schema::AddItems => add_items_body(&object),
        Schema::Strict(s) => strict(&object, s),
    };
    if !ok || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    match guard(state, order_id).await? {
        Ok(_) => Ok(None),
        Err(answer) => Ok(answer),
    }
}

/// `{ items: [{ variant_id, quantity, unit_price?, compare_at_unit_price?, internal_note?,
/// allow_backorder?, metadata? }] }`, every level strict.
fn add_items_body(body: &Map<String, Value>) -> bool {
    body.len() == 1
        && body.get("items").and_then(Value::as_array).is_some_and(|items| {
            items.iter().all(|i| {
                i.as_object().is_some_and(|i| {
                    strict(
                        i,
                        &[
                            ("variant_id", Kind::Str, true),
                            ("quantity", Kind::Num, true),
                            ("unit_price", Kind::NumNullish, false),
                            ("compare_at_unit_price", Kind::NumNullish, false),
                            ("internal_note", Kind::StrNullish, false),
                            ("allow_backorder", Kind::Bool, false),
                            ("metadata", Kind::Record, false),
                        ],
                    )
                })
            })
        })
}

// ---------------------------------------------------------------------------------------------
// POST /admin/order-changes/:id

pub async fn update_change(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "update order change", |s, p, b| async move {
        update_order_change(&s, &p, &b, &id).await
    })
    .await
}

async fn update_order_change(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(body) = body_object(parts, body).filter(|b| {
        strict(
            b,
            &[
                ("internal_note", Kind::StrNullish, false),
                ("carry_over_promotions", Kind::BoolNullish, false),
            ],
        )
    }) else {
        return Ok(None);
    };
    // This route validates its query (`AdminOrderChangeParams`) and answers with its fields.
    if !is_id(id) || parts.uri.query().is_some() || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    let events = state.events.as_ref().expect("checked by the prelude");
    // `updateOrderChangesStep` runs first: a missing change is its 404 whatever the body.
    let Some(change) = order_changes::find(&state.db, id).await? else {
        return Ok(Some(error(
            404,
            "not_found",
            format!("OrderChange with id \"{id}\" not found"),
        )));
    };
    // `carry_over_promotions` runs `onCarryPromotionsFlagSet` (or, as `null`, clears the flag):
    // Medusa's.
    if body.len() != 1 || !body.contains_key("internal_note") {
        return Ok(None);
    }
    let note = body["internal_note"].as_str().map(str::to_owned);
    // An update that changes nothing: whether the ORM writes and publishes is not checked.
    if change.row.get("internal_note").and_then(Value::as_str) == note.as_deref() {
        return Ok(None);
    }
    let Some(actions) = order_changes::actions(&state.db, id).await? else {
        return Ok(None);
    };
    if order_changes::serialize_graph(&change, &actions).is_none() {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "update order_change set internal_note = $2, updated_at = $3 where id = $1 \
         returning to_jsonb(order_change)",
    )
    .bind(id)
    .bind(&note)
    .bind(now())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut updated = change.clone();
    updated.row = row;
    tx.commit().await?;
    let mut group = Group::default();
    group.module(
        "order.order-change.updated",
        order_changes::CHANGE_EVENT,
        "updated",
        id,
    );
    if let Err(e) = events.emit(group.events).await {
        eprintln!("rustdusa: order change {id} updated, but its events were not published: {e}");
    }
    match order_changes::serialize_graph(&updated, &actions) {
        Some(answer) => Ok(reply(StatusCode::OK, json!({ "order_change": answer }))),
        None => {
            eprintln!("rustdusa: order change {id} updated, but its answer declined");
            Ok(Some(error(500, "unknown_error", "An unknown error occurred.".into())))
        }
    }
}
