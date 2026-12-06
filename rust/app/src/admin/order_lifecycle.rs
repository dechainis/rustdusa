//! The Admin API's order lifecycle (`@medusajs/medusa/dist/api/admin/orders/[id]`): an order's
//! line items, its update, and the archive and complete actions. See
//! `rust/research/order-lifecycle.md`.
//!
//! - `GET /admin/orders/:id/line-items`: `query.graph` of `order_items` filtered by the order
//!   (every version), with the route's fields plus `item_id` and `version`, then one row per
//!   line item, its highest version, with `history: { version: { from, to } }`. Answered with no
//!   query or `fields` only, for an order with at most one line item (the rows come with no ORDER
//!   BY, and the answer keeps the first line item seen first).
//! - `POST /admin/orders/:id`: `updateOrderWorkflow` for `email` (the order already has one) and
//!   `metadata`: the order updated, one confirmed `update_order` change per property (its one
//!   action `UPDATE_ORDER_PROPERTIES`, applied), `order.updated`. Addresses and `locale` go to
//!   Medusa, and so does an update that would write the stored value again. The body's zod 400s
//!   and the workflow's refusals (missing order, canceled order, a country that changes, an
//!   email with no `@`) are answered.
//! - archive and complete also answer a missing order (the module's 404), a status they refuse
//!   and complete's body 400s.
//! - `POST /admin/orders/:id/archive`: `archiveOrderWorkflow` on a completed, canceled or draft
//!   order (the module's check, whose message says the opposite); `order.archived`.
//! - `POST /admin/orders/:id/complete`: `completeOrderWorkflow` on a pending order;
//!   `order.completed`.
//!
//! The writes answer with the order read by a plain `remoteQuery` with the request's `fields`
//! ([`orders::read`] in [`Mode::Graph`]). That read is tried before writing: an order the
//! reader declines, a refused action (Medusa's 400s) and an unknown order go to Medusa.

use super::{
    drafts::{self, Validated},
    writes::{self, Published, object_body, prelude},
};
use crate::{
    Shared,
    auth_routes::with_body,
    fields::Node,
    graph::Graph,
    store::{
        cart_update::plain_email,
        is_id, or_forward,
        orders::{self, Mode, Shape},
        plain_query, reply, take_fields,
    },
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

pub const ITEMS_CONFIG: &str = "admin/orders#listOrderItemsQueryConfig";

/// The order module's own event on the order (`order.order.updated`).
const ORDER_EVENTS: (&str, &str) = ("order", "order");

/// The order answered by a write: a plain `remoteQuery` of the order with `node`.
async fn graph_order(state: &Shared, id: &str, node: &Node) -> Result<Option<Value>, sqlx::Error> {
    let Some(shape) = Shape::of(node, &orders::defaults(super::orders::RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    Ok(orders::read(&state.db, id, shape, Mode::Graph, true)
        .await?
        .map(Value::Object))
}

/// The answer once the write is done: `{ order }`, read again. Should the reader decline now
/// (it read the same order before the write), the write cannot go to Medusa again: a 500.
async fn answer_after_write(state: &Shared, id: &str, node: &Node) -> Response {
    match graph_order(state, id, node).await {
        Ok(Some(order)) => reply(StatusCode::OK, json!({ "order": order }))
            .unwrap_or_else(|| failed(id, "numbers")),
        Ok(None) => failed(id, "declined"),
        Err(err) => failed(id, &err.to_string()),
    }
}

fn failed(id: &str, why: &str) -> Response {
    eprintln!("rustdusa: order {id} written, but its answer could not be read: {why}");
    writes::error(500, "unknown_error", "An unknown error occurred.".to_owned())
}

/// The order's row as the lifecycle writes need it.
struct OrderRow {
    status: String,
    email: Option<String>,
    metadata: Option<Value>,
    version: i32,
}

async fn order_row(state: &Shared, id: &str) -> Result<Option<OrderRow>, sqlx::Error> {
    let row = sqlx::query(
        "select status::text as status, email, metadata, version from \"order\" \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.map(|r| OrderRow {
        status: r.get("status"),
        email: r.get("email"),
        metadata: r
            .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
            .map(|j| j.0),
        version: r.get("version"),
    }))
}

/// A body the archive, cancel and complete routes take: none, or an empty JSON object.
fn empty_body(parts: &Parts, body: &[u8]) -> bool {
    body.is_empty() || object_body(parts, body).is_some_and(|m| m.is_empty())
}

pub async fn archive(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin order archive", |s, p, b| async move {
        status_action(&s, &p, &b, &id, Action::Archive).await
    })
    .await
}

pub async fn complete(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin order complete", |s, p, b| async move {
        status_action(&s, &p, &b, &id, Action::Complete).await
    })
    .await
}

#[derive(Clone, Copy)]
enum Action {
    Archive,
    Complete,
}

/// `archive_` and `completeOrder_` of the order module: a status check, then `status` set on the
/// order (`updated_at` with it), and the workflow's event beside the module's own.
async fn status_action(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
    action: Action,
) -> Answer {
    if !is_id(id) {
        return Ok(None);
    }
    // The archive route validates no body; complete's is `AdminCompleteOrder`, whose 400s are
    // answered (after the token, before the query).
    let refusal = match action {
        Action::Archive if !empty_body(parts, body) => return Ok(None),
        Action::Archive => None,
        Action::Complete => match drafts::validate(parts, body, drafts::zod::COMPLETE_ORDER) {
            Validated::Body(b) if b.is_empty() => None,
            Validated::Body(_) | Validated::Decline => return Ok(None),
            Validated::Answer(r) => Some(r),
        },
    };
    if let Some(refusal) = refusal {
        let admin = state.events.is_some()
            && !parts.headers.contains_key(axum::http::header::COOKIE)
            && super::admin_user(state, &parts.headers).await.is_some();
        return Ok(admin.then_some(refusal));
    }
    let Some(p) = prelude(state, parts, super::orders::RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    // The module lists the order (none when missing) and then updates it by id: the update
    // of a missing one is its 404.
    let Some(order) = order_row(state, id).await? else {
        return Ok(Some(writes::error(
            404,
            "not_found",
            format!("Order with id \"{id}\" not found"),
        )));
    };
    let (allowed, status, event): (&[&str], &str, &'static str) = match action {
        Action::Archive => (
            &["completed", "canceled", "draft"],
            "archived",
            "order.archived",
        ),
        Action::Complete => (&["pending"], "completed", "order.completed"),
    };
    match action {
        // `archive_` refuses every other status, with the opposite message (Medusa's).
        Action::Archive if !allowed.contains(&order.status.as_str()) => {
            return Ok(Some(writes::error(
                400,
                "invalid_data",
                format!(
                    "Orders {id} are completed, canceled, or in draft and cannot be archived"
                ),
            )));
        }
        // `completeOrder_` refuses a canceled order only.
        Action::Complete if order.status == "canceled" => {
            return Ok(Some(writes::error(
                400,
                "invalid_data",
                format!("Orders {id} are canceled and cannot be completed"),
            )));
        }
        _ => {}
    }
    if !allowed.contains(&order.status.as_str()) || graph_order(state, id, &p.node).await?.is_none()
    {
        return Ok(None);
    }
    let at = writes::now();
    let mut tx = state.db.begin().await?;
    let updated = sqlx::query(
        "update \"order\" set status = $2::order_status_enum, updated_at = $3 \
         where id = $1 and deleted_at is null and status::text = $4",
    )
    .bind(id)
    .bind(status)
    .bind(at)
    .bind(&order.status)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Ok(None);
    }
    tx.commit().await?;

    let mut events = Published::new();
    events.workflow(event, id);
    events.module(
        "order.order.updated",
        (ORDER_EVENTS.0, ORDER_EVENTS.1, "updated"),
        id,
    );
    events
        .publish(p.events, &format!("order {id} {status}"))
        .await;
    Ok(Some(answer_after_write(state, id, &p.node).await))
}

/// `POST /admin/orders/:id`, the update. Dispatched from the order's route with its GET.
pub async fn update(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin order update", |s, p, b| async move {
        update_order(&s, &p, &b, &id).await
    })
    .await
}

/// One property `updateOrderWorkflow` (or `updateDraftOrderWorkflow`) records as an order change.
pub(crate) struct PropertyChange {
    pub kind: &'static str,
    pub old: Value,
    pub new: Value,
}

/// `registerOrderChangesStep` with `update_order` changes (`registerOrderChange_`): per change,
/// one confirmed change at the order's version (`created_by` and `confirmed_by` the user,
/// `confirmed_at` now) and its one applied `UPDATE_ORDER_PROPERTIES` action with
/// `details: { type, old, new }`. Gives the (change, action) ids in order.
pub(crate) async fn register_changes(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    version: i32,
    actor: &str,
    at: chrono::DateTime<chrono::Utc>,
    changes: &[PropertyChange],
) -> Result<Vec<(String, String)>, sqlx::Error> {
    let mut ids = Vec::new();
    for change in changes {
        let change_id = crate::store::new_id("ordch");
        let action_id = crate::store::new_id("ordchact");
        sqlx::query(
            "insert into order_change (id, order_id, version, status, created_by, \
               confirmed_by, confirmed_at, change_type, created_at, updated_at) \
             values ($1, $2, $3, 'confirmed', $4, $4, $5, 'update_order', $5, $5)",
        )
        .bind(&change_id)
        .bind(id)
        .bind(version)
        .bind(actor)
        .bind(at)
        .execute(&mut **tx)
        .await?;
        sqlx::query(
            "insert into order_change_action (id, order_id, version, order_change_id, \
               action, details, applied, created_at, updated_at) \
             values ($1, $2, $3, $4, 'UPDATE_ORDER_PROPERTIES', $5, true, $6, $6)",
        )
        .bind(&action_id)
        .bind(id)
        .bind(version)
        .bind(&change_id)
        .bind(json!({ "type": change.kind, "old": change.old, "new": change.new }))
        .bind(at)
        .execute(&mut **tx)
        .await?;
        ids.push((change_id, action_id));
    }
    Ok(ids)
}

/// The refusals of `updateOrderWorkflow` once the body validated: the order read with
/// `useQueryGraphStep` (`throwIfKeyNotFound`: `404 Order id not found`), then
/// `updateOrderValidationStep`: a canceled order, an address whose `country_code` (when given
/// and not empty) differs from the stored one (or there is none), an email `validateEmail`
/// refuses (written for one with no `@`; another doubtful one declines). `Some(None)` declines.
async fn update_refusal(
    state: &Shared,
    parts: &Parts,
    input: &Map<String, Value>,
    id: &str,
) -> Result<Option<Option<Response>>, sqlx::Error> {
    if prelude(state, parts, super::orders::RETRIEVE_CONFIG)
        .await
        .is_none()
    {
        return Ok(Some(None));
    }
    let row = sqlx::query(
        "select o.status::text as status, s.country_code as shipping, b.country_code as billing, \
           o.shipping_address_id is not null as has_shipping, \
           o.billing_address_id is not null as has_billing \
         from \"order\" o \
         left join order_address s on s.id = o.shipping_address_id and s.deleted_at is null \
         left join order_address b on b.id = o.billing_address_id and b.deleted_at is null \
         where o.id = $1 and o.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    let Some(row) = row else {
        return Ok(Some(Some(writes::error(
            404,
            "not_found",
            format!("Order id not found: {id}"),
        ))));
    };
    let invalid = |m: String| Ok(Some(Some(writes::error(400, "invalid_data", m))));
    if row.get::<String, _>("status") == "canceled" {
        return invalid(format!("Order with id {id} has been canceled."));
    }
    for (key, column, present) in [
        ("shipping_address", "shipping", "has_shipping"),
        ("billing_address", "billing", "has_billing"),
    ] {
        let given = input
            .get(key)
            .and_then(|a| a.get("country_code"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty());
        let Some(given) = given else { continue };
        // An address id whose row is gone would read as no address: not checked.
        let stored: Option<String> = row.get(column);
        if row.get::<bool, _>(present) && stored.is_none() {
            return Ok(Some(None));
        }
        if stored.as_deref() != Some(given) {
            return invalid("Country code cannot be changed".into());
        }
    }
    if let Some(email) = input.get("email").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        // `EMAIL_REGEX` needs an `@` and, after the last one (the domain holds none), either a
        // bracketed address or a dot.
        let domain = email.rsplit_once('@').map(|(_, d)| d);
        if domain.is_none_or(|d| !d.contains('.') && !d.starts_with('[')) {
            return invalid("The email is not valid".into());
        }
        if plain_email(email).is_none() {
            return Ok(Some(None));
        }
    }
    Ok(None)
}

async fn update_order(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if !is_id(id) || body.is_empty() {
        return Ok(None);
    }
    // `validateAndTransformBody(AdminUpdateOrder)` runs after the token and before the query.
    let input = match drafts::validate(parts, body, drafts::zod::UPDATE_ORDER) {
        Validated::Body(b) => b,
        Validated::Decline => return Ok(None),
        Validated::Answer(refusal) => {
            let admin = state.events.is_some()
                && !parts.headers.contains_key(axum::http::header::COOKIE)
                && super::admin_user(state, &parts.headers).await.is_some();
            return Ok(admin.then_some(refusal));
        }
    };
    if let Some(refusal) = update_refusal(state, parts, &input, id).await? {
        return Ok(refusal);
    }
    let mut email = None;
    let mut metadata = None;
    for (k, v) in &input {
        match k.as_str() {
            "email" => email = Some(writes::string(v).filter(|e| plain_email(e).is_some())),
            "metadata" => metadata = Some(writes::nullable_metadata(v)),
            _ => return Ok(None),
        }
    }
    let email = match email {
        Some(Some(e)) => Some(e),
        Some(None) => return Ok(None),
        None => None,
    };
    let metadata = match metadata {
        Some(Some(m)) => Some(m),
        Some(None) => return Ok(None),
        None => None,
    };
    let Some(p) = prelude(state, parts, super::orders::RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    let Some(order) = order_row(state, id).await? else {
        return Ok(None);
    };
    if order.status == "canceled" || graph_order(state, id, &p.node).await?.is_none() {
        return Ok(None);
    }

    // The workflow's change list, in its order: email, then metadata.
    let mut changes = Vec::new();
    let mut new_email = None;
    if let Some(e) = &email {
        // An order without an email would get a customer found or created for it.
        let Some(old) = order.email.as_deref() else {
            return Ok(None);
        };
        if old == e {
            return Ok(None);
        }
        new_email = Some(e.clone());
        changes.push(PropertyChange {
            kind: "email",
            old: Value::String(old.to_owned()),
            new: Value::String(e.clone()),
        });
    }
    let mut new_metadata = None;
    if let Some(m) = &metadata {
        // `null` replaces, an object is merged; `{}` is not checked (`updated_metadata`).
        let Some(written) = writes::updated_metadata(order.metadata.clone(), m) else {
            return Ok(None);
        };
        let stored = order.metadata.clone().filter(|v| !v.is_null());
        if written == stored {
            return Ok(None);
        }
        new_metadata = Some(written);
        changes.push(PropertyChange {
            kind: "metadata",
            old: order.metadata.clone().unwrap_or(Value::Null),
            new: m.clone().map_or(Value::Null, Value::Object),
        });
    }

    let at = writes::now();
    let mut ids = Vec::new();
    if !changes.is_empty() {
        let mut tx = state.db.begin().await?;
        let updated = sqlx::query(
            "update \"order\" set email = case when $2 then $3 else email end, \
               metadata = case when $4 then $5 else metadata end, updated_at = $6 \
             where id = $1 and deleted_at is null and version = $7",
        )
        .bind(id)
        .bind(new_email.is_some())
        .bind(&new_email)
        .bind(new_metadata.is_some())
        .bind(new_metadata.clone().flatten())
        .bind(at)
        .bind(order.version)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Ok(None);
        }
        ids = register_changes(&mut tx, id, order.version, &p.actor, at, &changes).await?;
        tx.commit().await?;
    }

    let mut events = Published::new();
    if !changes.is_empty() {
        events.module(
            "order.order.updated",
            (ORDER_EVENTS.0, ORDER_EVENTS.1, "updated"),
            id,
        );
    }
    for (change_id, action_id) in &ids {
        events.module(
            "order.order-change.created",
            ("order", "order_change", "created"),
            change_id,
        );
        events.module(
            "order.order-change-action.created",
            ("order", "order_change_action", "created"),
            action_id,
        );
    }
    events.workflow("order.updated", id);
    events
        .publish(p.events, &format!("order {id} updated"))
        .await;
    Ok(Some(answer_after_write(state, id, &p.node).await))
}

/// `GET /admin/orders/:id/line-items`.
pub async fn line_items(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, ITEMS_CONFIG);
        q.is_empty().then_some(node)
    });
    let answer = match node {
        Some(mut node) if is_id(&id) && super::admin_user(&state, req.headers()).await.is_some() => {
            // The route adds `item_id` and `version` (deduplicated, first place kept).
            for extra in ["item_id", "version"] {
                if !node.fields.iter().any(|f| f == extra) {
                    node.fields.push(extra.to_owned());
                }
            }
            items_of(&state, &id, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin order line items", answer).await
}

async fn items_of(state: &Shared, order_id: &str, node: &Node) -> Answer {
    let rows = sqlx::query(
        "select id, item_id, version from order_item where order_id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_all(&state.db)
    .await?;
    if rows.is_empty() {
        return Ok(reply(StatusCode::OK, json!({ "order_items": [] })));
    }
    let item_id: String = rows[0].get("item_id");
    if rows.iter().any(|r| r.get::<String, _>("item_id") != item_id) {
        return Ok(None);
    }
    let versions: Vec<i32> = rows.iter().map(|r| r.get("version")).collect();
    let (from, to) = (
        *versions.iter().min().expect("rows"),
        *versions.iter().max().expect("rows"),
    );
    let latest: Vec<String> = rows
        .iter()
        .filter(|r| r.get::<i32, _>("version") == to)
        .map(|r| r.get("id"))
        .collect();
    if latest.len() != 1 {
        return Ok(None);
    }
    let Some(found) = Graph::new(&state.db, "order")
        .fetch("OrderItem", &latest, node)
        .await?
    else {
        return Ok(None);
    };
    let [Value::Object(item)] = found.as_slice() else {
        return Ok(None);
    };
    let mut item: Map<String, Value> = item.clone();
    item.insert(
        "history".into(),
        json!({ "version": { "from": from, "to": to } }),
    );
    Ok(reply(StatusCode::OK, json!({ "order_items": [item] })))
}
