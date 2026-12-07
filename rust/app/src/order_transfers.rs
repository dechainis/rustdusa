//! Order transfers (`@medusajs/core-flows` `order/workflows/transfer`), the part that does not
//! apply an order change; see `rust/research/payment-writes.md`.
//!
//! - `POST /admin/orders/:id/transfer` and `POST /store/orders/:id/transfer/request`
//!   (`requestOrderTransferWorkflow`): an order change of type `transfer`, `requested`, at the
//!   order's next version, with one `TRANSFER_CUSTOMER` action whose `details` carry a random
//!   token, the order's email and, with `update_order_email`, the customer's; then
//!   `order.transfer_requested`. Nothing on the order itself changes.
//! - `POST /admin/orders/:id/transfer/cancel` and `POST /store/orders/:id/transfer/cancel`
//!   (`cancelOrderTransferRequestWorkflow`): the active change soft deleted with its action. A
//!   customer may cancel only a transfer to themselves.
//! - `POST /store/orders/:id/transfer/decline` (`declineOrderTransferRequestWorkflow`): with the
//!   action's token, the change `declined`.
//!
//! The admin routes answer the order read with `remoteQuery` (the admin retrieve fields); the
//! store routes with `getOrderDetailWorkflow` (the store retrieve fields, drafts included: these
//! routes do not filter them). The order's rows do not change, so the answer is read **before**
//! the write: a request whose answer the order reader ([`crate::store::orders`]) does not take
//! is forwarded before anything is written.
//!
//! Left to Medusa: `POST /store/orders/:id/transfer/accept` and
//! `POST /admin/orders/:id/transfer/guest`, which confirm an order change (`confirmOrderChanges`:
//! the order's version moves on, its items, shipping methods and summary copied; the order
//! changes unit), every error, a session cookie, `version` in the query, unknown body keys
//! (Medusa's validators strip them), and an active change of another type.

use crate::{
    Shared, admin, auth, auth_reset,
    admin::writes::{self, Published},
    events::Event,
    fields::Node,
    store::{
        self, answerable, is_id, new_id, or_forward, plain_query,
        orders::{self, Mode, Shape},
        take_fields,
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

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

/// Who asks: an admin user (whose cancel is not checked against the action) or a customer.
enum Actor {
    User(String),
    Customer(String),
}

impl Actor {
    fn id(&self) -> &str {
        match self {
            Actor::User(id) | Actor::Customer(id) => id,
        }
    }
}

/// What every route needs before its body: the actor, the answer's field tree and the bus.
struct Prelude<'a> {
    actor: Actor,
    node: Node,
    events: &'a crate::events::Events,
    admin: bool,
}

/// An admin route: [`writes::prelude`] with the admin order retrieve fields (no `version`).
async fn admin_prelude<'a>(state: &'a Shared, parts: &Parts) -> Option<Prelude<'a>> {
    let pre = writes::prelude(state, parts, admin::orders::RETRIEVE_CONFIG).await?;
    Some(Prelude {
        actor: Actor::User(pre.actor),
        node: pre.node,
        events: pre.events,
        admin: true,
    })
}

/// A store route: a valid publishable key, no session cookie, a query of only `fields` and,
/// when `customer` is asked for, a plain bearer token of a customer.
async fn store_prelude<'a>(
    state: &'a Shared,
    parts: &Parts,
    customer: bool,
) -> Option<Prelude<'a>> {
    let events = state.events.as_ref()?;
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, orders::RETRIEVE_CONFIG);
    if !q.is_empty() || !answerable(state, &parts.headers).await {
        return None;
    }
    let actor = if customer {
        Actor::Customer(auth::bearer(&parts.headers, state.jwt_secret.as_deref(), "customer")?.actor_id)
    } else {
        Actor::Customer(String::new())
    };
    Some(Prelude {
        actor,
        node,
        events,
        admin: false,
    })
}

/// The order as the route answers it, read before the write (see the module notes).
async fn answer(
    state: &Shared,
    pre: &Prelude<'_>,
    id: &str,
) -> Result<Option<Map<String, Value>>, sqlx::Error> {
    let (defaults, mode) = if pre.admin {
        (orders::defaults(admin::orders::RETRIEVE_CONFIG), Mode::Graph)
    } else {
        (orders::defaults(orders::RETRIEVE_CONFIG), Mode::Detail)
    };
    let Some(shape) = Shape::of(&pre.node, &defaults) else {
        return Ok(None);
    };
    orders::read(&state.db, id, shape, mode, true).await
}

/// A JSON object body, or an empty one; `None` for anything else.
fn body_or_empty(parts: &Parts, bytes: &[u8]) -> Option<Map<String, Value>> {
    if bytes.is_empty() {
        return Some(Map::new());
    }
    writes::object_body(parts, bytes)
}

fn optional_string(body: &Map<String, Value>, key: &str) -> Option<Option<String>> {
    match body.get(key) {
        None => Some(None),
        Some(v) => writes::string(v).map(Some),
    }
}

async fn split(req: Request<Body>) -> Option<(Parts, axum::body::Bytes)> {
    let (parts, body) = req.into_parts();
    let bytes = axum::body::to_bytes(body, 2 << 20).await.ok()?;
    Some((parts, bytes))
}

fn unreadable() -> Response {
    writes::error(400, "invalid_data", "request body could not be read".into())
}

fn module(published: &mut Published, name: &'static str, object: &str, action: &str, id: &str) {
    published.module(name, ("order", object, action), id);
}

// ---------------------------------------------------------------------------------------------
// Request

/// `POST /admin/orders/:id/transfer` (`{ customer_id, description?, internal_note?,
/// update_order_email? }`).
pub async fn admin_request(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = split(req).await else {
        return unreadable();
    };
    let work = async {
        if let Some(answer) = admin::order_refusals::transfer(&state, &parts, &bytes, &id).await? {
            return Ok(Some(answer));
        }
        let Some(pre) = admin_prelude(&state, &parts).await else {
            return Ok(None);
        };
        let Some(body) = writes::object_body(&parts, &bytes) else {
            return Ok(None);
        };
        let allowed = ["customer_id", "description", "internal_note", "update_order_email"];
        let Some(customer) = body.get("customer_id").and_then(writes::string) else {
            return Ok(None);
        };
        if body.keys().any(|k| !allowed.contains(&k.as_str())) {
            return Ok(None);
        }
        request(&state, &pre, &id, &customer, &body).await
    };
    let answer = work.await;
    or_forward(&state, Request::from_parts(parts, Body::from(bytes)), "transfer order", answer).await
}

/// `POST /store/orders/:id/transfer/request` (`{ description?, update_order_email? }`), for the
/// logged-in customer.
pub async fn store_request(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = split(req).await else {
        return unreadable();
    };
    let work = async {
        let Some(pre) = store_prelude(&state, &parts, true).await else {
            return Ok(None);
        };
        let Some(body) = writes::object_body(&parts, &bytes) else {
            return Ok(None);
        };
        if body
            .keys()
            .any(|k| k != "description" && k != "update_order_email")
        {
            return Ok(None);
        }
        let customer = pre.actor.id().to_owned();
        request(&state, &pre, &id, &customer, &body).await
    };
    let answer = work.await;
    or_forward(
        &state,
        Request::from_parts(parts, Body::from(bytes)),
        "request order transfer",
        answer,
    )
    .await
}

async fn request(
    state: &Shared,
    pre: &Prelude<'_>,
    id: &str,
    customer_id: &str,
    body: &Map<String, Value>,
) -> Result<Option<Response>, sqlx::Error> {
    let (Some(description), Some(internal_note)) = (
        optional_string(body, "description"),
        optional_string(body, "internal_note"),
    ) else {
        return Ok(None);
    };
    let update_email = match body.get("update_order_email") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Ok(None),
    };
    if !is_id(id) || !is_id(customer_id) {
        return Ok(None);
    }
    let Some(order) = answer(state, pre, id).await? else {
        return Ok(None);
    };
    let Some(token) = auth_reset::uuid_v4() else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let found = sqlx::query(
        "select email, status::text = 'canceled' as canceled, customer_id, version \
         from \"order\" where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(found) = found.filter(|o| !o.get::<bool, _>("canceled")) else {
        return Ok(None);
    };
    let customer = sqlx::query(
        "select email, has_account from customer where id = $1 and deleted_at is null",
    )
    .bind(customer_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(customer) = customer.filter(|c| c.get::<bool, _>("has_account")) else {
        return Ok(None);
    };
    if found.get::<Option<String>, _>("customer_id").as_deref() == Some(customer_id)
        || active_changes(&mut tx, id).await? != 0
    {
        return Ok(None);
    }
    let version = found.get::<i32, _>("version") + 1;
    let mut details = Map::new();
    details.insert("token".into(), token.into());
    details.insert(
        "original_email".into(),
        json!(found.get::<Option<String>, _>("email")),
    );
    if update_email {
        details.insert(
            "new_email".into(),
            json!(customer.get::<Option<String>, _>("email")),
        );
    }
    let at = writes::now();
    let change_id = new_id("ordch");
    let action_id = new_id("ordchact");
    let actor = pre.actor.id();
    sqlx::query(
        "insert into order_change (id, order_id, version, description, status, internal_note, \
           created_by, requested_by, requested_at, change_type, created_at, updated_at) \
         values ($1, $2, $3, $4, 'requested', $5, $6, $6, $7, 'transfer', $7, $7)",
    )
    .bind(&change_id)
    .bind(id)
    .bind(version)
    .bind(&description)
    .bind(&internal_note)
    .bind(actor)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "insert into order_change_action (id, order_id, version, order_change_id, reference, \
           reference_id, action, details, created_at, updated_at) \
         values ($1, $2, $3, $4, 'customer', $5, 'TRANSFER_CUSTOMER', $6, $7, $7)",
    )
    .bind(&action_id)
    .bind(id)
    .bind(version)
    .bind(&change_id)
    .bind(customer_id)
    .bind(Value::Object(details))
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut published = Published::new();
    module(&mut published, "order.order-change.created", "order_change", "created", &change_id);
    module(
        &mut published,
        "order.order-change-action.created",
        "order_change_action",
        "created",
        &action_id,
    );
    module(&mut published, "order.order-change.updated", "order_change", "updated", &change_id);
    let event: Event = admin::payment_writes::workflow_event(
        &published,
        "order.transfer_requested",
        json!({ "id": id, "order_change_id": change_id }),
    );
    published.events.insert(0, event);
    published
        .publish(pre.events, &format!("transfer of order {id} requested"))
        .await;
    Ok(store::reply(StatusCode::OK, json!({ "order": order })))
}

/// The order's live changes in `pending` or `requested`.
async fn active_changes(tx: &mut Tx<'_>, order_id: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from order_change where order_id = $1 and deleted_at is null \
           and status in ('pending', 'requested')",
    )
    .bind(order_id)
    .fetch_one(&mut **tx)
    .await
}

/// The order's one active change, of type `transfer`, with its one live action (a
/// `TRANSFER_CUSTOMER`): `(change id, action id, reference_id, token)`. `None` otherwise.
async fn active_transfer(
    tx: &mut Tx<'_>,
    order_id: &str,
) -> Result<Option<(String, String, Option<String>, Option<String>)>, sqlx::Error> {
    let changes = sqlx::query(
        "select id, change_type = 'transfer' and canceled_at is null and confirmed_at is null \
           and declined_at is null as plain \
         from order_change where order_id = $1 and deleted_at is null \
           and status in ('pending', 'requested') for update",
    )
    .bind(order_id)
    .fetch_all(&mut **tx)
    .await?;
    let [change] = changes.as_slice() else {
        return Ok(None);
    };
    if !change.get::<bool, _>("plain") {
        return Ok(None);
    }
    let change_id: String = change.get("id");
    let actions = sqlx::query(
        "select id, action, reference_id, details->>'token' as token, \
           jsonb_typeof(details->'token') as kind \
         from order_change_action where order_change_id = $1 and deleted_at is null",
    )
    .bind(&change_id)
    .fetch_all(&mut **tx)
    .await?;
    let [action] = actions.as_slice() else {
        return Ok(None);
    };
    if action.get::<Option<String>, _>("action").as_deref() != Some("TRANSFER_CUSTOMER")
        || action.get::<Option<String>, _>("kind").as_deref() != Some("string")
    {
        return Ok(None);
    }
    Ok(Some((
        change_id,
        action.get("id"),
        action.get("reference_id"),
        action.get("token"),
    )))
}

// ---------------------------------------------------------------------------------------------
// Cancel

/// `POST /admin/orders/:id/transfer/cancel`.
pub async fn admin_cancel(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = split(req).await else {
        return unreadable();
    };
    let work = async {
        match (admin_prelude(&state, &parts).await, body_or_empty(&parts, &bytes)) {
            (Some(pre), Some(_)) => cancel(&state, &pre, &id).await,
            _ => Ok(None),
        }
    };
    let answer = work.await;
    or_forward(
        &state,
        Request::from_parts(parts, Body::from(bytes)),
        "cancel order transfer",
        answer,
    )
    .await
}

/// `POST /store/orders/:id/transfer/cancel`, for the customer the order is being transferred to.
pub async fn store_cancel(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = split(req).await else {
        return unreadable();
    };
    let work = async {
        match (store_prelude(&state, &parts, true).await, body_or_empty(&parts, &bytes)) {
            (Some(pre), Some(_)) => cancel(&state, &pre, &id).await,
            _ => Ok(None),
        }
    };
    let answer = work.await;
    or_forward(
        &state,
        Request::from_parts(parts, Body::from(bytes)),
        "cancel order transfer",
        answer,
    )
    .await
}

async fn cancel(
    state: &Shared,
    pre: &Prelude<'_>,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(order) = answer(state, pre, id).await? else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let canceled = sqlx::query_scalar::<_, bool>(
        "select canceled_at is not null from \"order\" where id = $1 and deleted_at is null \
         for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if canceled != Some(false) {
        return Ok(None);
    }
    let Some((change_id, action_id, reference, _)) = active_transfer(&mut tx, id).await? else {
        return Ok(None);
    };
    if let Actor::Customer(customer) = &pre.actor
        && reference.as_deref() != Some(customer.as_str())
    {
        return Ok(None);
    }
    let at = writes::now();
    sqlx::query("update order_change set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(&change_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update order_change_action set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(&action_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut published = Published::new();
    module(&mut published, "order.order-change.deleted", "order_change", "deleted", &change_id);
    module(
        &mut published,
        "order.order-change-action.deleted",
        "order_change_action",
        "deleted",
        &action_id,
    );
    published
        .publish(pre.events, &format!("transfer of order {id} canceled"))
        .await;
    Ok(store::reply(StatusCode::OK, json!({ "order": order })))
}

// ---------------------------------------------------------------------------------------------
// Decline

/// `POST /store/orders/:id/transfer/decline` (`{ token }`): no customer needed, the token is the
/// secret.
pub async fn store_decline(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let Some((parts, bytes)) = split(req).await else {
        return unreadable();
    };
    let work = async {
        let Some(pre) = store_prelude(&state, &parts, false).await else {
            return Ok(None);
        };
        let Some(body) = writes::object_body(&parts, &bytes) else {
            return Ok(None);
        };
        let token = body.get("token").and_then(Value::as_str).unwrap_or_default();
        if body.len() != 1 || token.is_empty() {
            return Ok(None);
        }
        decline(&state, &pre, &id, token).await
    };
    let answer = work.await;
    or_forward(
        &state,
        Request::from_parts(parts, Body::from(bytes)),
        "decline order transfer",
        answer,
    )
    .await
}

async fn decline(
    state: &Shared,
    pre: &Prelude<'_>,
    id: &str,
    token: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(order) = answer(state, pre, id).await? else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    // The workflow reads `declined_at`, not `canceled_at`: a canceled order is not refused.
    let exists = sqlx::query_scalar::<_, i32>(
        "select 1 from \"order\" where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if exists.is_none() {
        return Ok(None);
    }
    let Some((change_id, _, _, Some(expected))) = active_transfer(&mut tx, id).await? else {
        return Ok(None);
    };
    if expected != token {
        return Ok(None);
    }
    let at = writes::now();
    sqlx::query(
        "update order_change set declined_at = $2, status = 'declined', updated_at = $2 \
         where id = $1",
    )
    .bind(&change_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    module(&mut published, "order.order-change.updated", "order_change", "updated", &change_id);
    published
        .publish(pre.events, &format!("transfer of order {id} declined"))
        .await;
    Ok(store::reply(StatusCode::OK, json!({ "order": order })))
}
