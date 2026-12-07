//! The Admin API's order lifecycle (`@medusajs/medusa/dist/api/admin/orders/[id]`): an order's
//! line items, its update, and the archive and complete actions. See
//! `rust/research/order-lifecycle.md`.
//!
//! - `GET /admin/orders/:id/line-items`: `query.graph` of `order_items` filtered by the order
//!   (every version), with the route's fields plus `item_id` and `version`, then one row per
//!   line item, its highest version, with `history: { version: { from, to } }`. The module lists
//!   the rows ordered by `id` (`applyDefaultOrdering`), so line items come in the order of their
//!   first row. Answered with `fields` and the `id`, `item_id` and `version` filters.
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
    graph::Graph, query_filters,
    store::{
        cart_update::plain_email,
        is_id, or_forward,
        orders::{self, Mode, Shape},
        reply,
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
        Action::Complete => match drafts::validate(parts, body, &crate::validation::schemas::ORDER_COMPLETE) {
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
    let input = match drafts::validate(parts, body, &crate::validation::schemas::ORDER_UPDATE) {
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

    // Medusa registers several property changes at once with an action `ordering` that is not the
    // same on every run (rust/research/drafts.md): an update of email and metadata together is
    // left to it.
    if changes.len() > 1 {
        return Ok(None);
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
    let parsed = items_query(req.uri().query());
    let answer = match parsed {
        Some((mut node, filters)) if is_id(&id) && super::admin_user(&state, req.headers()).await.is_some() => {
            // The route adds `item_id` and `version` (deduplicated, first place kept).
            for extra in ["item_id", "version"] {
                if !node.fields.iter().any(|f| f == extra) {
                    node.fields.push(extra.to_owned());
                }
            }
            items_of(&state, &id, &node, &filters).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin order line items", answer).await
}

/// The query of the line items route (`AdminGetOrdersOrderItemsParams`): `fields`, `id` and
/// `item_id` (a string or an array), `version` (a number: plain digits here). The filters as SQL
/// on `order_item`, after `$1` (the order).
fn items_query(raw: Option<&str>) -> Option<(Node, query_filters::Where)> {
    const SPEC: query_filters::Spec = query_filters::Spec {
        filters: &[
            query_filters::Filter {
                key: "id",
                column: "id",
                shape: query_filters::Shape::TextOrList,
            },
            query_filters::Filter {
                key: "item_id",
                column: "item_id",
                shape: query_filters::Shape::TextOrList,
            },
        ],
        q: false,
        ignores_with_deleted: false,
    };
    let mut q = query_filters::parse(raw)?;
    let node = query_filters::take_fields(&mut q, ITEMS_CONFIG)?;
    let version = query_filters::take_text(&mut q, "version").ok()?;
    let mut filters = query_filters::filters(&mut q, &SPEC, "order", "OrderItem", None, 2)?;
    if let Some(v) = version {
        // `parseInt` of plain digits; anything else is left to Medusa.
        let n = crate::store::digits(&v)?;
        filters.values.push(n.to_string());
        filters
            .sql
            .push(format!("version = ${}::integer", filters.values.len() + 1));
    }
    q.is_empty().then_some((node, filters))
}

/// The route's answer: `query.graph` lists the order's items ordered by `id` (the module's
/// default order), then keeps one row per `item_id`, in the order each is first seen: the first
/// row of its highest version, with the range of versions seen.
async fn items_of(
    state: &Shared,
    order_id: &str,
    node: &Node,
    filters: &query_filters::Where,
) -> Answer {
    let sql = match filters.joined() {
        Some(f) => format!(
            "select id, item_id, version from order_item \
             where order_id = $1 and deleted_at is null and {f} order by id asc"
        ),
        None => "select id, item_id, version from order_item \
                 where order_id = $1 and deleted_at is null order by id asc"
            .to_owned(),
    };
    let mut query = sqlx::query(&sql).bind(order_id);
    for v in &filters.values {
        query = query.bind(v);
    }
    let rows = query.fetch_all(&state.db).await?;
    // Per item: the winning row's id and the versions seen, in first-seen order.
    let mut items: Vec<(String, String, i32, i32, i32)> = Vec::new();
    for r in &rows {
        let (id, item_id, version): (String, String, i32) =
            (r.get("id"), r.get("item_id"), r.get("version"));
        match items.iter_mut().find(|i| i.0 == item_id) {
            None => items.push((item_id, id, version, version, version)),
            Some(i) => {
                i.3 = i.3.min(version);
                i.4 = i.4.max(version);
                if version > i.2 {
                    i.1 = id;
                    i.2 = version;
                }
            }
        }
    }
    let ids: Vec<String> = items.iter().map(|i| i.1.clone()).collect();
    let Some(found) = Graph::new(&state.db, "order")
        .fetch("OrderItem", &ids, node)
        .await?
    else {
        return Ok(None);
    };
    if found.len() != items.len() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(items.len());
    for (row, (_, _, _, from, to)) in found.into_iter().zip(&items) {
        let Value::Object(mut item) = row else {
            return Ok(None);
        };
        item.insert(
            "history".into(),
            json!({ "version": { "from": from, "to": to } }),
        );
        out.push(Value::Object(item));
    }
    Ok(reply(StatusCode::OK, json!({ "order_items": out })))
}
