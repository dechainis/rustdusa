//! The Admin API's draft order writes (`@medusajs/medusa/dist/api/admin/draft-orders`): updating
//! and converting a draft and the `/edit` routes, on the shared order change core
//! ([`crate::order_changes`]). See `rust/research/draft-order-writes.md`.
//!
//! Every route runs a workflow of `core-flows/dist/draft-order` that locks the order
//! (`acquireLockStep`, `timeout: 2, ttl: 10`) and reads it with `useRemoteQueryStep`
//! (`throw_if_key_not_found`: `404 Order id not found: <id>`). Then:
//!
//! - begin, update and convert run `validateDraftOrderStep`: `400 Order <id> is not a draft
//!   order` when the order is neither `draft` nor `is_draft_order`;
//! - every other `/edit` route reads the active change (`pending` or `requested`) and runs
//!   `validateDraftOrderChangeStep`: `400 Order is not a draft` (same condition, other message),
//!   then `400 An active Order Change is required to proceed`.
//!
//! What rustdusa answers in full:
//!
//! - `POST /admin/draft-orders/:id/edit` (`beginDraftOrderEditWorkflow`): a new `edit` change and
//!   the preview, when the order has no active change and its preview is one the core builds;
//!   a second begin is the module's `400 Order (<id>) already has an existing active order change`.
//! - `POST /admin/draft-orders/:id/edit/items/item/:item_id` (`updateDraftOrderItemWorkflow`): an
//!   `ITEM_UPDATE` action that sets a whole quantity (and an optional `internal_note`), and the
//!   preview, when [`order_changes::previewable`] holds (no promotion, no shipping action: the
//!   shipping refresh and the adjustments do nothing).
//! - `POST /admin/draft-orders/:id/edit/request` (`requestDraftOrderEditWorkflow`): the change set
//!   to `requested` and the preview, when the order has no payment collection and its stored
//!   pending difference is not above zero (`createOrUpdateOrderPaymentCollectionWorkflow` then
//!   writes nothing).
//! - `DELETE /admin/draft-orders/:id/edit` (`cancelDraftOrderEditWorkflow`): the soft deletion of
//!   an active change with no action on an order with no promotion.
//!
//! Every other route (update, convert, confirm, items, item actions, promotions, shipping
//! methods) answers its refusals only, after the body validates; their success stays Medusa's
//! (pricing, tax lines, reservations, promotions, payment collections, `query.graph` answers).
//! `POST /admin/draft-orders` (`createOrderWorkflow`) stays Medusa's entirely: its first steps run
//! in parallel (a customer can be created before the region fails).
//!
//! Every route answers only the plain bearer token of a user ([`super::admin_user`]), with no
//! cookie and no query string.

use super::admin_user;
use crate::{
    Shared,
    admin::writes::{deleted, error, now},
    auth_routes::{is_json, with_body},
    decimal::Dec,
    locking,
    order_changes::{self, Change, Group, NewAction, NewChange},
    order_totals::format_order,
    store::{is_id, orders, reply},
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

/// What a write needs before its body: Medusa's bus, no cookie, no query string, and the bearer
/// token of an admin user (its actor id).
async fn prelude(state: &Shared, parts: &Parts) -> Option<String> {
    state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) || parts.uri.query().is_some() {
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

/// The kinds of zod fields the draft order schemas use.
#[derive(Clone, Copy)]
enum Kind {
    Str,
    StrNullish,
    Num,
    NumNullish,
    Bool,
    Record,
    RecordNullish,
    StrArray,
}

fn valid(v: &Value, kind: Kind) -> bool {
    let string = |v: &Value| v.as_str().is_some_and(|s| !s.contains('\0'));
    match (kind, v) {
        (Kind::StrNullish | Kind::NumNullish | Kind::RecordNullish, Value::Null) => true,
        (Kind::Str | Kind::StrNullish, v) => string(v),
        (Kind::Num | Kind::NumNullish, Value::Number(_)) => true,
        (Kind::Bool, Value::Bool(_)) => true,
        (Kind::Record | Kind::RecordNullish, v) => {
            crate::store::customer_writes::metadata(v).is_some()
        }
        (Kind::StrArray, Value::Array(a)) => a.iter().all(string),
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

/// The order columns the draft workflows check.
struct Draft {
    status: String,
    is_draft_order: bool,
}

impl Draft {
    /// `validateDraftOrderStep` and `throwIfNotDraftOrder`: neither status `draft` nor
    /// `is_draft_order` (a draft whose flag alone is set passes).
    fn refused(&self) -> bool {
        self.status != "draft" && !self.is_draft_order
    }
}

async fn draft_row(db: &sqlx::PgPool, id: &str) -> Result<Option<Draft>, sqlx::Error> {
    let row = sqlx::query(
        "select status::text as status, is_draft_order from \"order\" \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| Draft {
        status: r.get("status"),
        is_draft_order: r.get("is_draft_order"),
    }))
}

fn not_found_order(id: &str) -> Option<Response> {
    Some(error(404, "not_found", format!("Order id not found: {id}")))
}

/// What a guard gives: the go-ahead, or an answer (`None` declines).
type Guarded<T> = Result<Result<T, Option<Response>>, sqlx::Error>;

/// The refusals of the workflows that run `validateDraftOrderStep` (begin, update, convert).
async fn draft_guard(state: &Shared, order_id: &str) -> Guarded<Draft> {
    if !is_id(order_id) {
        return Ok(Err(None));
    }
    let Some(draft) = draft_row(&state.db, order_id).await? else {
        return Ok(Err(not_found_order(order_id)));
    };
    if draft.refused() {
        return Ok(Err(Some(error(
            400,
            "invalid_data",
            format!("Order {order_id} is not a draft order"),
        ))));
    }
    Ok(Ok(draft))
}

/// The refusals of the workflows that run `validateDraftOrderChangeStep`: a missing order (404),
/// an order that is not a draft, no active change (400). With several active changes the
/// workflow takes the first of an unordered list: declined.
async fn change_guard(state: &Shared, order_id: &str) -> Guarded<(Draft, Change)> {
    if !is_id(order_id) {
        return Ok(Err(None));
    }
    let Some(draft) = draft_row(&state.db, order_id).await? else {
        return Ok(Err(not_found_order(order_id)));
    };
    if draft.refused() {
        return Ok(Err(Some(error(
            400,
            "invalid_data",
            "Order is not a draft".into(),
        ))));
    }
    let mut changes = order_changes::active_changes(&state.db, order_id).await?;
    let change = match changes.len() {
        0 => {
            return Ok(Err(Some(error(
                400,
                "invalid_data",
                "An active Order Change is required to proceed".into(),
            ))));
        }
        1 => changes.pop().expect("one change"),
        _ => return Ok(Err(None)),
    };
    // `throwIfOrderChangeIsNotActive`'s second refusal (a canceled, confirmed or declined change
    // still `pending`): not checked against Medusa.
    let row = &change.row;
    if ["canceled_at", "confirmed_at", "declined_at"]
        .iter()
        .any(|k| !row.get(*k).is_none_or(Value::is_null))
    {
        return Ok(Err(None));
    }
    Ok(Ok((draft, change)))
}

/// Whether `previewOrderChange` of the order with a new change and no action is one the core
/// builds: what [`order_changes::preview`] needs besides the change (no promotion, an order the
/// order reader reads and formats, shipping methods of the order itself). Checked before begin
/// writes, as the preview can only be read once the change is committed.
async fn previews_with_empty_change(db: &sqlx::PgPool, order_id: &str) -> Result<bool, sqlx::Error> {
    let promotions: i64 = sqlx::query_scalar(
        "select count(*) from order_promotion where order_id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_one(db)
    .await?;
    if promotions > 0 {
        return Ok(false);
    }
    let Some(row) = orders::order_row(db, order_id).await? else {
        return Ok(false);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    let Some(raw) = orders::raw_order(db, &row).await? else {
        return Ok(false);
    };
    let own_methods = raw
        .get("shipping_methods")
        .and_then(Value::as_array)
        .is_some_and(|methods| {
            methods.iter().all(|m| {
                ["return_id", "exchange_id", "claim_id"]
                    .iter()
                    .all(|k| m.get(*k).is_some_and(Value::is_null))
            })
        });
    Ok(own_methods
        && format_order(raw, true, digits).is_some_and(|o| {
            o.contains_key("summary") && o.contains_key("total") && o.contains_key("raw_total")
        }))
}

/// The preview a write answers with (`draft_order_preview`), read after its transaction
/// committed. The write cannot go to Medusa any more: should the preview decline now (it was
/// checked before writing), the answer is Medusa's generic 500.
async fn preview_answer(state: &Shared, order_id: &str) -> Answer {
    Ok(Some(
        match order_changes::preview(&state.db, order_id)
            .await?
            .and_then(|p| reply(StatusCode::OK, json!({ "draft_order_preview": p })))
        {
            Some(res) => res,
            None => {
                eprintln!("rustdusa: draft order {order_id} changed, but its preview declined");
                error(500, "unknown_error", "An unknown error occurred.".into())
            }
        },
    ))
}

async fn emit(state: &Shared, group: Group, what: &str) {
    let events = state.events.as_ref().expect("checked by the prelude");
    if let Err(e) = events.emit(group.events).await {
        eprintln!("rustdusa: {what}, but its events were not published: {e}");
    }
}

// ---------------------------------------------------------------------------------------------
// POST /admin/draft-orders/:id (`AdminUpdateDraftOrder`): the refusals only

/// `POST /admin/draft-orders/:id`, called by [`super::draft_orders::draft_order`].
pub async fn update(state: Shared, id: String, req: Request<Body>) -> Response {
    with_body(state, req, "admin draft order update", |s, p, b| async move {
        // The addresses (`AddressPayload`) are not validated here: such bodies go to Medusa.
        let valid = body_object(&p, &b).is_some_and(|b| {
            strict(
                &b,
                &[
                    ("email", Kind::Str, false),
                    ("customer_id", Kind::Str, false),
                    ("sales_channel_id", Kind::Str, false),
                    ("metadata", Kind::RecordNullish, false),
                    ("locale", Kind::Str, false),
                ],
            )
        });
        if !valid || prelude(&s, &p).await.is_none() {
            return Ok(None);
        }
        Ok(draft_guard(&s, &id).await?.err().flatten())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// POST /admin/draft-orders/:id/convert-to-order: the refusals only

pub async fn convert(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin draft order convert", |s, p, b| async move {
        if !b.is_empty() || prelude(&s, &p).await.is_none() {
            return Ok(None);
        }
        Ok(draft_guard(&s, &id).await?.err().flatten())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// POST and DELETE /admin/draft-orders/:id/edit

pub async fn edit(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    match *req.method() {
        Method::POST => {
            with_body(state, req, "begin draft order edit", |s, p, b| async move {
                begin(&s, &p, &b, &id).await
            })
            .await
        }
        Method::DELETE => {
            with_body(state, req, "cancel draft order edit", |s, p, b| async move {
                cancel(&s, &p, &b, &id).await
            })
            .await
        }
        _ => state.upstream.forward(req).await,
    }
}

/// `beginDraftOrderEditWorkflow`: `validateDraftOrderStep`, `createOrderChangeStep({ change_type:
/// "edit", order_id })` (the route passes no `created_by`, description or note), the preview.
async fn begin(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    if !body.is_empty() || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    locking::hold(&state.locking, order_id, locking::CART, async {
        let draft = match draft_guard(state, order_id).await? {
            Ok(draft) => draft,
            Err(answer) => return Ok(answer),
        };
        if draft.status != "draft" {
            return Ok(None);
        }
        let mut tx = state.db.begin().await?;
        // `createOrderChange_` lists the active changes before it writes.
        let active: i64 = sqlx::query_scalar(
            "select count(*) from order_change where order_id = $1 and deleted_at is null \
             and status in ('pending', 'requested')",
        )
        .bind(order_id)
        .fetch_one(&mut *tx)
        .await?;
        if active > 0 {
            return Ok(Some(error(
                400,
                "invalid_data",
                format!("Order ({order_id}) already has an existing active order change"),
            )));
        }
        if !previews_with_empty_change(&state.db, order_id).await? {
            return Ok(None);
        }
        let new = NewChange {
            order_id,
            change_type: "edit",
            description: None,
            internal_note: None,
            created_by: None,
        };
        let Some(change) = order_changes::create(&mut tx, &new, now()).await? else {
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
        emit(state, group, &format!("order change {} created", change.id)).await;
        preview_answer(state, order_id).await
    })
    .await
}

/// `cancelDraftOrderEditWorkflow` on a change with no action and an order with no promotion:
/// `updateDraftOrderPromotionsStep` (`REPLACE` with no code and no link: nothing), the change's
/// soft deletion, no shipping method to delete or restore.
async fn cancel(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    if !body.is_empty() || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    locking::hold(&state.locking, order_id, locking::CART, async {
        let (_, change) = match change_guard(state, order_id).await? {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        let Some(actions) = order_changes::actions(&state.db, &change.id).await? else {
            return Ok(None);
        };
        let links: i64 = sqlx::query_scalar(
            "select count(*) from order_promotion where order_id = $1 and deleted_at is null",
        )
        .bind(order_id)
        .fetch_one(&state.db)
        .await?;
        if !actions.is_empty() || links > 0 {
            return Ok(None);
        }
        let mut tx = state.db.begin().await?;
        order_changes::soft_delete(&mut tx, &change.id, now()).await?;
        tx.commit().await?;
        let mut group = Group::default();
        group.module(
            "order.order-change.deleted",
            order_changes::CHANGE_EVENT,
            "deleted",
            &change.id,
        );
        emit(state, group, &format!("draft order edit of {order_id} canceled")).await;
        Ok(Some(deleted(order_id, "draft-order-edit")))
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// POST /admin/draft-orders/:id/edit/request

/// `requestDraftOrderEditWorkflow`: the change set `requested` (`requested_at`, `requested_by`),
/// `createOrUpdateOrderPaymentCollectionWorkflow` (nothing to write without a collection and with
/// no pending amount), the preview.
pub async fn request(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "request draft order edit", |s, p, b| async move {
        request_edit(&s, &p, &b, &id).await
    })
    .await
}

async fn request_edit(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    if !body.is_empty() {
        return Ok(None);
    }
    let Some(actor) = prelude(state, parts).await else {
        return Ok(None);
    };
    locking::hold(&state.locking, order_id, locking::CART, async {
        let (_, change) = match change_guard(state, order_id).await? {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        if order_changes::previewable(&state.db, order_id).await?.is_none() {
            return Ok(None);
        }
        let collections: i64 = sqlx::query_scalar(
            "select count(*) from order_payment_collection where order_id = $1 \
             and deleted_at is null",
        )
        .bind(order_id)
        .fetch_one(&state.db)
        .await?;
        if collections > 0 {
            return Ok(None);
        }
        // `getOrderPendingAmountStep`: the stored summary's pending difference.
        let pending: Vec<Value> = sqlx::query_scalar(
            "select coalesce(totals->'raw_pending_difference'->'value', totals->'pending_difference') \
             from order_summary where order_id = $1 and deleted_at is null",
        )
        .bind(order_id)
        .fetch_all(&state.db)
        .await?;
        let pending = match pending.as_slice() {
            [Value::String(s)] => Dec::parse(s),
            [Value::Number(n)] => Dec::parse(&n.to_string()),
            _ => None,
        };
        if !pending.is_some_and(|p| p.le(&Dec::zero())) {
            return Ok(None);
        }
        let at = now();
        let mut tx = state.db.begin().await?;
        sqlx::query(
            "update order_change set status = 'requested', requested_at = $2, requested_by = $3, \
             updated_at = $2 where id = $1",
        )
        .bind(&change.id)
        .bind(at)
        .bind(&actor)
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
        emit(state, group, &format!("draft order edit of {order_id} requested")).await;
        preview_answer(state, order_id).await
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// POST /admin/draft-orders/:id/edit/items/item/:item_id

const UPDATE_ITEM: &[(&str, Kind, bool)] = &[
    ("quantity", Kind::Num, true),
    ("unit_price", Kind::NumNullish, false),
    ("compare_at_unit_price", Kind::NumNullish, false),
    ("internal_note", Kind::Str, false),
    ("metadata", Kind::RecordNullish, false),
];

/// `updateDraftOrderItemWorkflow`: one `ITEM_UPDATE` action (`quantity_diff` against the order's
/// version), the pending shipping refresh and the adjustments (nothing without shipping actions
/// and promotions), the preview.
pub async fn update_item(
    State(state): State<Shared>,
    Path((id, item_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "draft order edit item", |s, p, b| async move {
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
    let Some(body) = body_object(parts, body).filter(|b| strict(b, UPDATE_ITEM)) else {
        return Ok(None);
    };
    if prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    // Only a whole quantity and a note are written here: prices and metadata change what the
    // preview computes. Any other valid body gets the refusals only.
    let quantity = body["quantity"]
        .as_i64()
        .filter(|q| (1..=1_000_000_000).contains(q));
    let simple = quantity.is_some()
        && body
            .keys()
            .all(|k| k == "quantity" || k == "internal_note")
        && is_id(item_id);
    let internal_note = body
        .get("internal_note")
        .and_then(Value::as_str)
        .map(str::to_owned);
    locking::hold(&state.locking, order_id, locking::CART, async {
        let (_, change) = match change_guard(state, order_id).await? {
            Ok(found) => found,
            Err(answer) => return Ok(answer),
        };
        let Some(quantity) = quantity.filter(|_| simple) else {
            return Ok(None);
        };
        if order_changes::previewable(&state.db, order_id).await?.is_none() {
            return Ok(None);
        }
        // The item of the order's version (`items.*`); a missing one makes the workflow's
        // transform throw (500): Medusa's.
        let existing: Option<String> = sqlx::query_scalar(
            "select i.quantity::text from order_item i \
             join \"order\" o on o.id = i.order_id and o.version = i.version \
             join order_line_item l on l.id = i.item_id and l.deleted_at is null \
             where i.order_id = $1 and i.item_id = $2 and i.deleted_at is null",
        )
        .bind(order_id)
        .bind(item_id)
        .fetch_optional(&state.db)
        .await?;
        let Some(existing) = existing.and_then(|q| q.parse::<i64>().ok()) else {
            return Ok(None);
        };
        let details = json!({
            "reference_id": item_id,
            "quantity": quantity,
            "quantity_diff": quantity - existing,
        });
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
        emit(state, group, &format!("order change action {action_id} created")).await;
        preview_answer(state, order_id).await
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// The routes answered only when they refuse

/// The body a refusing route validates first.
#[derive(Clone, Copy)]
enum Schema {
    /// No `validateAndTransformBody` (confirm, the deletions): only an empty body is taken.
    None,
    /// `AdminAddDraftOrderItems` ([`add_items_body`]).
    AddItems,
    Strict(&'static [(&'static str, Kind, bool)]),
}

const ACTION_ITEM: &[(&str, Kind, bool)] = &[
    ("quantity", Kind::Num, true),
    ("unit_price", Kind::NumNullish, false),
    ("compare_at_unit_price", Kind::NumNullish, false),
    ("internal_note", Kind::Str, false),
];

const PROMO_CODES: &[(&str, Kind, bool)] = &[("promo_codes", Kind::StrArray, true)];

const ADD_SHIPPING: &[(&str, Kind, bool)] = &[
    ("shipping_option_id", Kind::Str, true),
    ("custom_amount", Kind::Num, false),
    ("description", Kind::Str, false),
    ("internal_note", Kind::Str, false),
    ("metadata", Kind::Record, false),
];

const ACTION_SHIPPING: &[(&str, Kind, bool)] = &[
    ("shipping_option_id", Kind::Str, true),
    ("custom_amount", Kind::NumNullish, false),
    ("description", Kind::StrNullish, false),
    ("internal_note", Kind::StrNullish, false),
    ("metadata", Kind::RecordNullish, false),
];

const UPDATE_SHIPPING: &[(&str, Kind, bool)] = &[
    ("shipping_option_id", Kind::Str, false),
    ("custom_amount", Kind::Num, false),
    ("internal_note", Kind::StrNullish, false),
];

/// `{ items: [{ variant_id?, title?, quantity, ... }] }` with a variant or a title on every item
/// (each item checked strictly: zod would strip unknown keys, which is not ported).
fn add_items_body(body: &Map<String, Value>) -> bool {
    body.len() == 1
        && body.get("items").and_then(Value::as_array).is_some_and(|items| {
            items.iter().all(|i| {
                i.as_object().is_some_and(|i| {
                    strict(
                        i,
                        &[
                            ("variant_id", Kind::Str, false),
                            ("title", Kind::Str, false),
                            ("quantity", Kind::Num, true),
                            ("unit_price", Kind::NumNullish, false),
                            ("compare_at_unit_price", Kind::NumNullish, false),
                            ("internal_note", Kind::StrNullish, false),
                            ("allow_backorder", Kind::Bool, false),
                            ("metadata", Kind::Record, false),
                        ],
                    ) && ["variant_id", "title"]
                        .iter()
                        .any(|k| i.get(*k).and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
                })
            })
        })
}

/// The shared refusals of a route whose success stays Medusa's, once its body validates.
async fn refuse(state: &Shared, parts: &Parts, body: &Bytes, order_id: &str, schema: Schema) -> Answer {
    let ok = match schema {
        Schema::None => body.is_empty(),
        Schema::AddItems => body_object(parts, body).is_some_and(|o| add_items_body(&o)),
        Schema::Strict(s) => body_object(parts, body).is_some_and(|o| strict(&o, s)),
    };
    if !ok || prelude(state, parts).await.is_none() {
        return Ok(None);
    }
    Ok(change_guard(state, order_id).await?.err().flatten())
}

async fn refusing(state: Shared, req: Request<Body>, id: String, what: &'static str, schema: Schema) -> Response {
    with_body(state, req, what, |s, p, b| async move {
        refuse(&s, &p, &b, &id, schema).await
    })
    .await
}

/// `POST /admin/draft-orders/:id/edit/confirm` (`confirmDraftOrderEditWorkflow`).
pub async fn confirm(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    refusing(state, req, id, "confirm draft order edit", Schema::None).await
}

/// `POST /admin/draft-orders/:id/edit/items` (`addDraftOrderItemsWorkflow`).
pub async fn add_items(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    refusing(state, req, id, "draft order add items", Schema::AddItems).await
}

/// `POST` (`updateDraftOrderActionItemWorkflow`) and `DELETE`
/// (`removeDraftOrderActionItemWorkflow`) `/admin/draft-orders/:id/edit/items/:action_id`.
pub async fn item_action(
    State(state): State<Shared>,
    Path((id, _action)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    match *req.method() {
        Method::POST => {
            refusing(state, req, id, "draft order item action", Schema::Strict(ACTION_ITEM)).await
        }
        Method::DELETE => refusing(state, req, id, "draft order item action", Schema::None).await,
        _ => state.upstream.forward(req).await,
    }
}

/// `POST` (`addDraftOrderPromotionWorkflow`) and `DELETE` (`removeDraftOrderPromotionsWorkflow`)
/// `/admin/draft-orders/:id/edit/promotions`.
pub async fn promotions(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    match *req.method() {
        Method::POST | Method::DELETE => {
            refusing(state, req, id, "draft order promotions", Schema::Strict(PROMO_CODES)).await
        }
        _ => state.upstream.forward(req).await,
    }
}

/// `POST /admin/draft-orders/:id/edit/shipping-methods` (`addDraftOrderShippingMethodsWorkflow`).
pub async fn add_shipping_method(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    refusing(state, req, id, "draft order add shipping method", Schema::Strict(ADD_SHIPPING)).await
}

/// `POST` (`updateDraftOrderActionShippingMethodWorkflow`) and `DELETE`
/// (`removeDraftOrderActionShippingMethodWorkflow`)
/// `/admin/draft-orders/:id/edit/shipping-methods/:action_id`.
pub async fn shipping_action(
    State(state): State<Shared>,
    Path((id, _action)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let what = "draft order shipping action";
    match *req.method() {
        Method::POST => refusing(state, req, id, what, Schema::Strict(ACTION_SHIPPING)).await,
        Method::DELETE => refusing(state, req, id, what, Schema::None).await,
        _ => state.upstream.forward(req).await,
    }
}

/// `POST` (`updateDraftOrderShippingMethodWorkflow`) and `DELETE`
/// (`removeDraftOrderShippingMethodWorkflow`)
/// `/admin/draft-orders/:id/edit/shipping-methods/method/:method_id`.
pub async fn shipping_method(
    State(state): State<Shared>,
    Path((id, _method)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let what = "draft order shipping method";
    match *req.method() {
        Method::POST => refusing(state, req, id, what, Schema::Strict(UPDATE_SHIPPING)).await,
        Method::DELETE => refusing(state, req, id, what, Schema::None).await,
        _ => state.upstream.forward(req).await,
    }
}
