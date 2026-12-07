//! The Admin API's exchanges (`@medusajs/medusa/dist/api/admin/exchanges`); see
//! `rust/research/admin-exchanges.md`.
//!
//! Reads, through the generic reader ([`crate::graph`]) on the order module's `OrderExchange`:
//! - `GET /admin/exchanges`: `remoteQuery` of `order_exchanges`, live rows ordered by id (the order
//!   module's `find` adds `orderBy: { id: "ASC" }`), `limit` 15 by default (the validator's
//!   `createFindParams`, not the config's 20), `offset`, and `fields` with the exchange's own
//!   columns and `*additional_items`. Filters, `order`, `*` go to Medusa.
//! - `GET /admin/exchanges/:id`: `refetchEntity` of `order_exchange`, `404 Exchange with id: <id>
//!   was not found` when there is none. As for returns, the order module's `find` loads the
//!   exchange's order with the items of its current version and `formatExchange` gives each
//!   additional item the `detail` of that order item, kept in the answer.
//!
//! Writes: every `:id` route reads the exchange first with `throw_if_key_not_found`
//! (`404 OrderExchange id not found: <id>`), in its workflow or in the route itself (the inbound
//! routes), and `POST /admin/exchanges` reads the order (`404 Order id not found: <id>`, then
//! `400 Order with id <id> has been canceled.`). Past that, where the source was read and the lab
//! saw it, the checks each workflow makes before it writes: `throwIfIsCancelled` on the order, the
//! exchange (and the return for inbound items), `throwIfOrderChangeIsNotActive`, and the lookup of
//! the `:action_id` among the change's actions (a 400 for an outbound item update, a plain `Error`,
//! Medusa's `500 unknown_error`, for the removals and the outbound shipping update).
//! `DELETE /admin/exchanges/:id/request` (`cancelBeginOrderExchangeWorkflow`) is ported in full for
//! an exchange just begun (no return, no action). Everything else (the order previews of the order
//! change engine, the `order` answer with totals of `POST /admin/exchanges`, confirming,
//! canceling) goes to Medusa.

use super::admin_user;
use super::writes::{Published, error, object_body};
use crate::{
    Shared,
    fields::Node,
    graph::Graph,
    medusa_http,
    order_changes::{self, Begin, Begun, Owner},
    store::{is_id, or_forward, orders, plain_query, reply, take_fields, take_page},
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

type Answer = Result<Option<Response>, sqlx::Error>;

pub const LIST_CONFIG: &str = "admin/exchanges#listTransformQueryConfig";
pub const RETRIEVE_CONFIG: &str = "admin/exchanges#retrieveTransformQueryConfig";

/// The exchange's columns the reads answer: `defaultAdminExchangeFields` and three plain columns
/// seen in the lab. `return_id` is the key of a one-to-one relation (`persist: false`): left out
/// when null, as Medusa's serializer does (the generic reader's rule). `difference_due` (a big
/// number with its raw twin) is not among them.
const COLUMNS: [&str; 12] = [
    "id",
    "order_id",
    "return_id",
    "display_id",
    "order_version",
    "created_by",
    "created_at",
    "updated_at",
    "canceled_at",
    "metadata",
    "no_notification",
    "allow_backorder",
];

/// A field tree the reads answer: some of [`COLUMNS`] (no `*`: `fields=*` gives Medusa's
/// defaults, not every column), and `additional_items` only as `*additional_items`.
fn readable(node: &Node) -> bool {
    !node.star()
        && node.fields.iter().all(|f| COLUMNS.contains(&f.as_str()))
        && node.children.iter().all(|(name, child)| {
            name == "additional_items" && child.fields == ["*"] && child.children.is_empty()
        })
}

/// Exchanges among `ids` with more than one live additional item: the order module reads them
/// with no `ORDER BY`, so their order in the answer is Postgres' physical order (not ported).
const UNORDERED: &str = "select exists (select 1 from order_exchange_item where exchange_id = any($1) \
     and deleted_at is null group by exchange_id having count(*) > 1)";

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 15)?;
        let raw_fields = q.get("fields").cloned();
        let node = take_fields(&mut q, LIST_CONFIG);
        // `order_exchange` has no `status` column: that filter stays Medusa's.
        let filters = super::change_lists::take_filters(&mut q, &["id", "order_id"])?;
        let plain = super::change_lists::plain_fields(
            raw_fields.as_deref(),
            &["additional_items", "order"],
        );
        (q.is_empty() && (readable(&node) || plain))
            .then_some((page, readable(&node).then_some(node), filters))
    });
    let answer = match parsed {
        Some((page, node, filters)) if admin_user(&state, req.headers()).await.is_some() => async {
            let db = &state.db;
            let filter = super::change_lists::where_clause(&filters);
            let sql = format!("select count(*) from order_exchange where {filter}");
            let mut count_query = sqlx::query_scalar::<_, i64>(&sql);
            for (_, v) in &filters {
                count_query = count_query.bind(v);
            }
            let count = count_query.fetch_one(db).await?;
            // Nothing matches: the answer reads no field (`fields` the reader does not take).
            if count == 0 {
                return Ok(reply(
                    StatusCode::OK,
                    json!({ "exchanges": [], "count": 0, "offset": page.offset, "limit": page.limit }),
                ));
            }
            let Some(node) = node else {
                return Ok(None);
            };
            let n = filters.len();
            let sql = format!(
                "select id from order_exchange where {filter} order by id limit ${} offset ${}",
                n + 1,
                n + 2
            );
            let mut ids_query = sqlx::query_scalar::<_, String>(&sql);
            for (_, v) in &filters {
                ids_query = ids_query.bind(v);
            }
            let ids: Vec<String> = ids_query
                .bind(page.limit)
                .bind(page.offset)
                .fetch_all(db)
                .await?;
            if sqlx::query_scalar::<_, bool>(UNORDERED)
                .bind(&ids)
                .fetch_one(db)
                .await?
            {
                return Ok(None);
            }
            // The list (`findAndCount`, select-in) loads the order without its items: the
            // additional items get no `detail`.
            let Some(mut rows) = Graph::new(db, "order")
                .fetch("OrderExchange", &ids, &node)
                .await?
            else {
                return Ok(None);
            };
            rows.iter_mut().for_each(place_item_reference);
            Ok(reply(
                StatusCode::OK,
                json!({ "exchanges": rows, "count": count, "offset": page.offset, "limit": page.limit }),
            ))
        }
        .await,
        _ => Ok(None),
    };
    or_forward(&state, req, "admin exchanges", answer).await
}

/// `GET /admin/exchanges/:id` (the path has no other method).
pub async fn one(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let raw_fields = q.get("fields").cloned();
        let node = take_fields(&mut q, RETRIEVE_CONFIG);
        let plain = super::change_lists::plain_fields(
            raw_fields.as_deref(),
            &["additional_items", "order"],
        );
        (q.is_empty() && (readable(&node) || plain)).then_some(readable(&node).then_some(node))
    });
    let answer = match node {
        Some(Some(node)) if is_id(&id) && admin_user(&state, req.headers()).await.is_some() => {
            retrieve(&state.db, &id, &node).await
        }
        // Fields the reader does not take: only a missing exchange's 404, which reads none.
        Some(None) if is_id(&id) && admin_user(&state, req.headers()).await.is_some() => {
            sqlx::query_scalar::<_, String>(
                "select id from order_exchange where id = $1 and deleted_at is null",
            )
            .bind(&id)
            .fetch_optional(&state.db)
            .await
            .map(|found| {
                found.is_none().then(|| {
                    medusa_http::not_found(format!("Exchange with id: {id} was not found"))
                })
            })
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin exchange", answer).await
}

async fn retrieve(db: &sqlx::PgPool, id: &str, node: &Node) -> Answer {
    let found: Option<String> = sqlx::query_scalar(
        "select order_id from order_exchange where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some(order_id) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Exchange with id: {id} was not found"
        ))));
    };
    Ok(fetch_exchange(db, id, &order_id, node)
        .await?
        .and_then(|row| reply(StatusCode::OK, json!({ "exchange": row }))))
}

/// The exchange as the reads answer it with `node`, for an exchange known to exist; `None` for
/// one this port declines. `POST /admin/exchanges` answers with it too.
async fn fetch_exchange(
    db: &sqlx::PgPool,
    id: &str,
    order_id: &str,
    node: &Node,
) -> Result<Option<Value>, sqlx::Error> {
    if sqlx::query_scalar::<_, bool>(UNORDERED)
        .bind([id])
        .fetch_one(db)
        .await?
    {
        return Ok(None);
    }
    let Some(mut rows) = Graph::new(db, "order")
        .fetch("OrderExchange", &[id.to_owned()], node)
        .await?
    else {
        return Ok(None);
    };
    let Some(mut row) = rows.pop() else {
        return Ok(None);
    };
    place_item_reference(&mut row);
    if let Some(Value::Array(items)) = row.get_mut("additional_items")
        && !items.is_empty()
        && !with_details(db, order_id, items).await?
    {
        return Ok(None);
    }
    Ok(Some(row))
}

/// Where Medusa writes an additional item's line item reference (`*additional_items`): `item`
/// right after `deleted_at`, before the `quantity` getter (the order module's `OrderExchangeItem`
/// is hydrated with its columns first), as for return items. Seen on Medusa 2.23.1
/// (`scenarios/admin-exchanges.json`).
fn place_item_reference(row: &mut Value) {
    let Some(Value::Array(items)) = row.get_mut("additional_items") else {
        return;
    };
    for item in items {
        let Value::Object(map) = item else { continue };
        let Some(reference) = map.shift_remove("item") else {
            continue;
        };
        let mut out = Map::new();
        for (k, v) in std::mem::take(map) {
            let last = k == "deleted_at";
            out.insert(k, v);
            if last {
                out.insert("item".into(), reference.clone());
            }
        }
        *map = out;
    }
}

/// Appends to each additional item the `detail` `formatExchange` gives it: the order item of the
/// order's current version for the same line item, as `formatOrder` writes it. False (the route
/// declines) when an item has none or several, or its line item is gone.
async fn with_details(
    db: &sqlx::PgPool,
    order_id: &str,
    items: &mut [Value],
) -> Result<bool, sqlx::Error> {
    let mut wanted: Vec<String> = Vec::new();
    for item in items.iter() {
        let Some(line) = item.get("item_id").and_then(Value::as_str) else {
            return Ok(false);
        };
        wanted.push(line.to_owned());
    }
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "select i.item_id, to_jsonb(i) from order_item i \
         join \"order\" o on o.id = i.order_id and o.version = i.version \
         join order_line_item l on l.id = i.item_id and l.deleted_at is null \
         where i.order_id = $1 and i.deleted_at is null and i.item_id = any($2)",
    )
    .bind(order_id)
    .bind(&wanted)
    .fetch_all(db)
    .await?;
    let mut details: HashMap<String, Value> = HashMap::new();
    for (line, row) in rows {
        let Some(detail) = orders::order_item_detail(&row) else {
            return Ok(false);
        };
        if details.insert(line, Value::Object(detail)).is_some() {
            return Ok(false);
        }
    }
    for (item, line) in items.iter_mut().zip(&wanted) {
        let (Some(detail), Value::Object(item)) = (details.get(line), item) else {
            return Ok(false);
        };
        item.insert("detail".into(), detail.clone());
    }
    Ok(true)
}

fn invalid(message: String) -> Response {
    error(400, "invalid_data", message)
}

/// What a plain `throw new Error(...)` in a workflow step becomes: Medusa's error handler answers
/// `500 unknown_error` whatever the message.
fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "code": "unknown_error", "type": "unknown_error",
                 "message": "An unknown error occurred." }),
    )
}

// ---------------------------------------------------------------------------------------------
// Bodies, as the routes' zod validators take them

/// The type of one key of a body (`validators.js`).
#[derive(Clone, Copy)]
enum Ty {
    /// `z.string()`.
    Str,
    /// `z.string().nullish()`.
    StrOrNull,
    /// `z.boolean()`.
    Bool,
    /// `z.number()`.
    Num,
    /// `z.number().nullish()`.
    NumOrNull,
    /// `z.record(z.string(), z.unknown())`.
    Record,
    /// The same, `.nullish()`.
    RecordOrNull,
    /// `z.array(<object>)` of `AdminPostExchangesReturnRequestItemsReqSchema`'s items.
    InboundItems,
    /// `z.array(<object>)` of `AdminPostExchangesAddItemsReqSchema`'s items.
    OutboundItems,
}

const INBOUND_ITEM: &[(&str, Ty, bool)] = &[
    ("id", Ty::Str, true),
    ("quantity", Ty::Num, true),
    ("description", Ty::Str, false),
    ("internal_note", Ty::Str, false),
    ("reason_id", Ty::Str, false),
    ("metadata", Ty::Record, false),
];

const OUTBOUND_ITEM: &[(&str, Ty, bool)] = &[
    ("variant_id", Ty::Str, true),
    ("quantity", Ty::Num, true),
    ("unit_price", Ty::Num, false),
    ("internal_note", Ty::Str, false),
    ("allow_backorder", Ty::Bool, false),
    ("metadata", Ty::Record, false),
];

/// Whether `body` matches `spec` (key, type, required): every key known and of its type, every
/// required key there. The top level is strict in Medusa (an unknown key is a 400); nested
/// objects would drop unknown keys, which this port does not follow: it declines them too.
fn matches(body: &Map<String, Value>, spec: &[(&str, Ty, bool)]) -> bool {
    let known = body
        .iter()
        .all(|(k, v)| spec.iter().any(|(name, ty, _)| name == k && fits(v, *ty)));
    let complete = spec
        .iter()
        .all(|(name, _, required)| !required || body.contains_key(*name));
    known && complete
}

fn fits(v: &Value, ty: Ty) -> bool {
    let string = |v: &Value| v.as_str().is_some_and(|s| !s.contains('\0'));
    let items = |v: &Value, spec| {
        v.as_array().is_some_and(|a| {
            a.iter()
                .all(|i| i.as_object().is_some_and(|i| matches(i, spec)))
        })
    };
    match ty {
        Ty::Str => string(v),
        Ty::StrOrNull => v.is_null() || string(v),
        Ty::Bool => v.is_boolean(),
        Ty::Num => v.is_number(),
        Ty::NumOrNull => v.is_null() || v.is_number(),
        Ty::Record => v.is_object(),
        Ty::RecordOrNull => v.is_null() || v.is_object(),
        Ty::InboundItems => items(v, INBOUND_ITEM),
        Ty::OutboundItems => items(v, OUTBOUND_ITEM),
    }
}

/// The body a write route validates.
#[derive(Clone, Copy, PartialEq)]
enum Schema {
    /// `AdminPostOrderExchangesReqSchema` (`POST /admin/exchanges`).
    Begin,
    /// `AdminPostExchangesReturnRequestItemsReqSchema` (`POST /:id/inbound/items`).
    InboundItems,
    /// `AdminPostExchangesRequestItemsReturnActionReqSchema` (`POST /:id/inbound/items/:action_id`).
    InboundItemAction,
    /// `AdminPostExchangesShippingReqSchema` (both `shipping-method` routes).
    Shipping,
    /// `AdminPostExchangesShippingActionReqSchema` (both `shipping-method/:action_id` routes).
    ShippingAction,
    /// `AdminPostExchangesAddItemsReqSchema` (`POST /:id/outbound/items`).
    OutboundItems,
    /// `AdminPostExchangesItemsActionReqSchema` (`POST /:id/outbound/items/:action_id`).
    OutboundItemAction,
    /// `AdminPostCancelExchangeReqSchema`: `{ no_notification? }`.
    Cancel,
    /// `POST /:id/request` has no body validator: Medusa ignores whatever object it gets.
    Ignored,
    /// A DELETE route: no body.
    Empty,
}

impl Schema {
    fn spec(self) -> &'static [(&'static str, Ty, bool)] {
        match self {
            Schema::Begin => &[
                ("order_id", Ty::Str, true),
                ("description", Ty::Str, false),
                ("internal_note", Ty::Str, false),
                ("metadata", Ty::RecordOrNull, false),
            ],
            Schema::InboundItems => &[
                ("location_id", Ty::Str, false),
                ("items", Ty::InboundItems, true),
            ],
            Schema::InboundItemAction => &[
                ("quantity", Ty::Num, false),
                ("internal_note", Ty::StrOrNull, false),
                ("reason_id", Ty::StrOrNull, false),
                ("metadata", Ty::RecordOrNull, false),
            ],
            Schema::Shipping => &[
                ("shipping_option_id", Ty::Str, true),
                ("custom_amount", Ty::Num, false),
                ("description", Ty::Str, false),
                ("internal_note", Ty::Str, false),
                ("metadata", Ty::Record, false),
            ],
            Schema::ShippingAction => &[
                ("custom_amount", Ty::NumOrNull, false),
                ("internal_note", Ty::StrOrNull, false),
                ("metadata", Ty::RecordOrNull, false),
            ],
            Schema::OutboundItems => &[("items", Ty::OutboundItems, true)],
            Schema::OutboundItemAction => &[
                ("quantity", Ty::Num, false),
                ("internal_note", Ty::StrOrNull, false),
            ],
            Schema::Cancel => &[("no_notification", Ty::Bool, false)],
            Schema::Ignored | Schema::Empty => &[],
        }
    }

    /// The body when the validator surely takes it: a JSON object for a POST, nothing for a
    /// DELETE (and nothing or any JSON object for the request's confirmation).
    fn body(self, parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
        match self {
            Schema::Empty => body.is_empty().then(Map::new),
            Schema::Ignored if body.is_empty() => Some(Map::new()),
            Schema::Ignored => object_body(parts, body),
            _ => {
                let body = object_body(parts, body)?;
                matches(&body, self.spec()).then_some(body)
            }
        }
    }
}

/// What a write route checks before it writes, past the exchange's 404, as far as ported.
#[derive(Clone, Copy, PartialEq)]
enum Guard {
    /// Nothing more (the rest is left to Medusa).
    None,
    /// `cancelOrderExchangeWorkflow`: `throwIfIsCancelled(exchange)` (after reading its return:
    /// answered only for an exchange with one).
    ExchangeCanceled,
    /// The outbound and request workflows: the order canceled, the exchange canceled, no active
    /// order change for the exchange.
    Change,
    /// `orderExchangeRequestItemReturnWorkflow` on an exchange with a return (one without has
    /// its return created before the checks): the order, the exchange, the return canceled, no
    /// active change.
    Inbound,
    /// The outbound shipping method workflows (update and remove): the exchange canceled, no
    /// active change; the order is not read.
    Shipping,
}

/// The `:action_id` lookup after the guard, and what Medusa answers when it fails.
#[derive(Clone, Copy, PartialEq)]
enum ActionCheck {
    None,
    /// `updateExchangeAddItemWorkflow`: `400 No request to add item for exchange <id> in order
    /// change <change>` / `400 Action <id> is not adding an item`.
    UpdateItem,
    /// `removeItemExchangeActionWorkflow`: a plain `Error` when the action is missing or adds no
    /// item.
    RemoveItem,
    /// The outbound shipping method update and removal: a plain `Error` when the action is
    /// missing or adds no shipping method.
    Shipping,
}

/// Whether a write may be answered here: a plain bearer token of an admin user, no cookie, no
/// query string (the routes validate `fields` and filters there, not checked here).
async fn servable(state: &Shared, parts: &Parts) -> bool {
    !parts.headers.contains_key(header::COOKIE)
        && parts.uri.query().is_none_or(str::is_empty)
        && admin_user(state, &parts.headers).await.is_some()
}

/// [`servable`] for the refusals only: a query string the route's query schema accepts and
/// that does not change them ([`order_changes::refusal_query`]) is allowed.
async fn servable_refusals(state: &Shared, parts: &Parts) -> bool {
    !parts.headers.contains_key(header::COOKIE)
        && order_changes::refusal_query(
            parts.uri.query(),
            &crate::validation::schemas::Q_EXCHANGE,
        )
        && admin_user(state, &parts.headers).await.is_some()
}

/// The exchange as the workflows read it.
struct Exchange {
    order_id: String,
    return_id: Option<String>,
    canceled: bool,
}

async fn exchange(db: &sqlx::PgPool, id: &str) -> Result<Option<Exchange>, sqlx::Error> {
    let found: Option<(String, Option<String>, bool)> = sqlx::query_as(
        "select order_id, return_id, canceled_at is not null from order_exchange \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(found.map(|(order_id, return_id, canceled)| Exchange {
        order_id,
        return_id,
        canceled,
    }))
}

/// The exchange's order changes the workflows read as its active one (`status` pending or
/// requested), with whether each has been confirmed, declined or canceled.
async fn active_changes(
    db: &sqlx::PgPool,
    order_id: &str,
    exchange_id: &str,
) -> Result<Vec<(String, bool)>, sqlx::Error> {
    sqlx::query_as(
        "select id, (confirmed_at is not null or declined_at is not null or canceled_at is not null) \
         from order_change where order_id = $1 and exchange_id = $2 and deleted_at is null \
         and status in ('pending', 'requested') order by id",
    )
    .bind(order_id)
    .bind(exchange_id)
    .fetch_all(db)
    .await
}

/// What [`checked`] found.
enum Checked {
    /// The answer of a refusal.
    Refused(Response),
    /// The workflow goes on: the exchange and its one active change (`None` past the guards that
    /// do not read it).
    Passed(Exchange, Option<String>),
    /// Data this port has not been checked against: Medusa answers.
    Unknown,
}

/// The exchange's 404 and the checks of `guard`, in the order the workflow makes them.
async fn checked(db: &sqlx::PgPool, id: &str, guard: Guard) -> Result<Checked, sqlx::Error> {
    let Some(found) = exchange(db, id).await? else {
        return Ok(Checked::Refused(medusa_http::not_found(format!(
            "OrderExchange id not found: {id}"
        ))));
    };
    let exchange_refusal = || invalid(format!("Exchange with id {id} has been canceled."));
    match guard {
        Guard::None => return Ok(Checked::Passed(found, None)),
        Guard::ExchangeCanceled => {
            return Ok(match (found.canceled, found.return_id.is_some()) {
                (true, true) => Checked::Refused(exchange_refusal()),
                (true, false) => Checked::Unknown,
                (false, _) => Checked::Passed(found, None),
            });
        }
        Guard::Change | Guard::Inbound | Guard::Shipping => {}
    }
    if guard == Guard::Inbound && found.return_id.is_none() {
        // The return is created before the checks run.
        return Ok(Checked::Unknown);
    }
    if guard != Guard::Shipping {
        let order_canceled: Option<bool> = sqlx::query_scalar(
            "select canceled_at is not null from \"order\" where id = $1 and deleted_at is null",
        )
        .bind(&found.order_id)
        .fetch_optional(db)
        .await?;
        // An exchange whose order is gone: Medusa's 404 on the order, not ported.
        let Some(order_canceled) = order_canceled else {
            return Ok(Checked::Unknown);
        };
        if order_canceled {
            return Ok(Checked::Refused(invalid(format!(
                "Order with id {} has been canceled.",
                found.order_id
            ))));
        }
    }
    if found.canceled {
        return Ok(Checked::Refused(exchange_refusal()));
    }
    if guard == Guard::Inbound {
        let return_id = found.return_id.as_deref().unwrap_or_default();
        let canceled: Option<bool> = sqlx::query_scalar(
            "select canceled_at is not null from \"return\" where id = $1 and deleted_at is null",
        )
        .bind(return_id)
        .fetch_optional(db)
        .await?;
        match canceled {
            // A return that is gone: Medusa's 404 on the return, not ported.
            None => return Ok(Checked::Unknown),
            Some(true) => {
                return Ok(Checked::Refused(invalid(format!(
                    "Return with id {return_id} has been canceled."
                ))));
            }
            Some(false) => {}
        }
    }
    let changes = active_changes(db, &found.order_id, id).await?;
    match changes.as_slice() {
        [] => Ok(Checked::Refused(invalid(
            "An active Order Change is required to proceed".into(),
        ))),
        [(change, false)] => {
            let change = change.clone();
            Ok(Checked::Passed(found, Some(change)))
        }
        // Several (the workflow takes the first one Postgres returns), or one already confirmed,
        // declined or canceled (`Order change <id> is not active to be modified`, not seen).
        _ => Ok(Checked::Unknown),
    }
}

/// The `:action_id` lookup of `check` among the change's live actions; `Ok(None)` when the
/// workflow would go on (to Medusa, which writes).
async fn action_refusal(
    db: &sqlx::PgPool,
    exchange_id: &str,
    change: &str,
    action_id: &str,
    check: ActionCheck,
) -> Answer {
    let found: Option<(String, bool)> = sqlx::query_as(
        "select action, deleted_at is not null from order_change_action \
         where id = $1 and order_change_id = $2",
    )
    .bind(action_id)
    .bind(change)
    .fetch_optional(db)
    .await?;
    let wanted = match check {
        ActionCheck::None => return Ok(None),
        ActionCheck::UpdateItem | ActionCheck::RemoveItem => "ITEM_ADD",
        ActionCheck::Shipping => "SHIPPING_ADD",
    };
    Ok(match found {
        // A soft-deleted action: not checked.
        Some((_, true)) => None,
        Some((action, false)) if action == wanted => None,
        Some(_) if check == ActionCheck::UpdateItem => Some(invalid(format!(
            "Action {action_id} is not adding an item"
        ))),
        None if check == ActionCheck::UpdateItem => Some(invalid(format!(
            "No request to add item for exchange {exchange_id} in order change {change}"
        ))),
        _ => Some(unknown_error()),
    })
}

/// One write route: what it validates and checks before it writes.
#[derive(Clone, Copy)]
struct Write {
    schema: Schema,
    guard: Guard,
    action: ActionCheck,
}

async fn guarded(
    state: Shared,
    req: Request<Body>,
    id: String,
    action_id: Option<String>,
    write: Write,
) -> Response {
    crate::auth_routes::with_body(state, req, "admin exchange write", move |s, p, b| async move {
        refuse(&s, &p, &b, &id, action_id.as_deref(), write).await
    })
    .await
}

/// The refusals of a `:id` write route, in the order its workflow checks them; `Ok(None)` once
/// the workflow would go on to write.
async fn refuse(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
    id: &str,
    action_id: Option<&str>,
    write: Write,
) -> Answer {
    let Some(body) = write.schema.body(parts, body) else {
        return Ok(None);
    };
    if !is_id(id) || action_id.is_some_and(|a| !is_id(a)) || !servable_refusals(state, parts).await {
        return Ok(None);
    }
    // `updateExchangeShippingMethodWorkflow` reads the shipping method and its option before its
    // checks when `custom_amount` is `null`: only the exchange's 404 then.
    let guard = if write.schema == Schema::ShippingAction
        && body.get("custom_amount").is_some_and(Value::is_null)
    {
        Guard::None
    } else {
        write.guard
    };
    let db = &state.db;
    match checked(db, id, guard).await? {
        Checked::Refused(res) => Ok(Some(res)),
        Checked::Unknown => Ok(None),
        Checked::Passed(_, Some(change)) if guard != Guard::None => match action_id {
            Some(action) => action_refusal(db, id, &change, action, write.action).await,
            None => Ok(None),
        },
        Checked::Passed(..) => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------------
// Routes

/// `GET /admin/exchanges` is [`list`]; `POST` begins an exchange (`beginExchangeOrderWorkflow`):
/// only its refusals before it writes are answered.
pub async fn begin(State(state): State<Shared>, req: Request<Body>) -> Response {
    crate::auth_routes::with_body(state, req, "admin begin exchange", |s, p, b| async move {
        let Some(body) = Schema::Begin.body(&p, &b) else {
            return Ok(None);
        };
        let Some(order_id) = body.get("order_id").and_then(Value::as_str) else {
            return Ok(None);
        };
        if !is_id(order_id) || !servable_refusals(&s, &p).await {
            return Ok(None);
        }
        let status: Option<String> = sqlx::query_scalar(
            "select status::text from \"order\" where id = $1 and deleted_at is null",
        )
        .bind(order_id)
        .fetch_optional(&s.db)
        .await?;
        Ok(match status.as_deref() {
            None => Some(medusa_http::not_found(format!(
                "Order id not found: {order_id}"
            ))),
            Some("canceled") => Some(invalid(format!(
                "Order with id {order_id} has been canceled."
            ))),
            // An order with a change in progress is refused only after the exchange was written
            // (its display id is spent): `begin_refused`.
            Some(_) => {
                let Some(user) = admin_user(&s, &p.headers).await else {
                    return Ok(None);
                };
                let text = |k: &str| body.get(k).and_then(Value::as_str);
                let new = Begin {
                    order_id,
                    owner: Owner::Exchange,
                    claim_type: None,
                    location_id: None,
                    metadata: body.get("metadata"),
                    created_by: &user.actor_id,
                    description: text("description"),
                    internal_note: text("internal_note"),
                };
                if order_changes::has_query(&p) {
                    return order_changes::begin_refused(&s.db, &new).await;
                }
                match order_changes::begin_answered(&s, &new).await? {
                    Begun::Forward => None,
                    Begun::Refused(answer) => Some(answer),
                    Begun::Done(exchange_id, order) => {
                        let node = orders::defaults(RETRIEVE_CONFIG);
                        let exchange = fetch_exchange(&s.db, &exchange_id, order_id, &node).await?;
                        Some(order_changes::begun_answer(order, exchange, "exchange", &exchange_id))
                    }
                }
            }
        })
    })
    .await
}

macro_rules! post_route {
    ($name:ident, $schema:expr, $guard:expr) => {
        pub async fn $name(
            State(state): State<Shared>,
            Path(id): Path<String>,
            req: Request<Body>,
        ) -> Response {
            let write = Write {
                schema: $schema,
                guard: $guard,
                action: ActionCheck::None,
            };
            guarded(state, req, id, None, write).await
        }
    };
}

post_route!(cancel, Schema::Cancel, Guard::ExchangeCanceled);
/// `POST /admin/exchanges/:id/inbound/items`: [`exchange_inbound`], else the refusals.
pub async fn inbound_items(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    crate::auth_routes::with_body(state, req, "admin exchange inbound items", move |s, p, b| async move {
        if let Some(res) = exchange_inbound(&s, &p, &b, &id).await? {
            return Ok(Some(res));
        }
        let write = Write {
            schema: Schema::InboundItems,
            guard: Guard::Inbound,
            action: ActionCheck::None,
        };
        refuse(&s, &p, &b, &id, None, write).await
    })
    .await
}

/// `POST /admin/exchanges/:id/inbound/items` (`orderExchangeRequestItemReturnWorkflow`) for an
/// exchange with no return yet, past the guard (the order and the exchange not canceled, one
/// active change of the exchange, the order's only one): [`order_changes::request_inbound`], then
/// `{ order_preview, return }`.
async fn exchange_inbound(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(items) = Schema::InboundItems
        .body(parts, body)
        .and_then(|b| order_changes::inbound_items_of(&b))
    else {
        return Ok(None);
    };
    if state.events.is_none()
        || !is_id(id)
        || items.iter().any(|i| !is_id(&i.id))
        || !servable(state, parts).await
    {
        return Ok(None);
    }
    let db = &state.db;
    let Some(found) = exchange(db, id).await? else {
        return Ok(None);
    };
    if found.return_id.is_some() {
        return Ok(None);
    }
    let checks = order_changes::Checks {
        order: true,
        change: true,
    };
    let owner = (Owner::Exchange, id, found.canceled);
    let owned = match order_changes::guard(db, &found.order_id, owner, checks).await? {
        order_changes::Guard::Passed(Some(change)) if !change.closed => change,
        _ => return Ok(None),
    };
    let Some(change) = order_changes::active(db, &found.order_id).await? else {
        return Ok(None);
    };
    if change.id != owned.id {
        return Ok(None);
    }
    let Some(return_id) =
        order_changes::request_inbound(state, (Owner::Exchange, id), &change, &items).await?
    else {
        return Ok(None);
    };
    Ok(Some(
        super::returns::inbound_answer(db, &return_id, &found.order_id).await?,
    ))
}
post_route!(inbound_shipping, Schema::Shipping, Guard::None);
post_route!(outbound_items, Schema::OutboundItems, Guard::Change);
post_route!(outbound_shipping, Schema::Shipping, Guard::None);

/// The `:action_id` routes: `POST` with `post`, `DELETE` with `delete`.
async fn action_route(
    state: Shared,
    (id, action): (String, String),
    req: Request<Body>,
    post: Write,
    delete: Write,
) -> Response {
    let write = if req.method() == Method::POST {
        post
    } else if req.method() == Method::DELETE {
        delete
    } else {
        return state.upstream.forward(req).await;
    };
    guarded(state, req, id, Some(action), write).await
}

/// `/admin/exchanges/:id/inbound/items/:action_id`: `POST` (`updateRequestItemReturnWorkflow`
/// after the route's own read of the exchange) answers only the exchange's 404. `DELETE` reads
/// the exchange with `refetchEntity`, which does not throw: a missing exchange is `undefined`,
/// and reading its `return_id` is a `TypeError`, Medusa's `500 unknown_error` (recorded). An
/// exchange that exists goes to Medusa.
// ported: POST, DELETE
pub async fn inbound_item_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::DELETE {
        let (id, action) = ids;
        return crate::auth_routes::with_body(
            state,
            req,
            "admin exchange inbound item removal",
            |s, p, b| async move {
                if !is_id(&id)
                    || !is_id(&action)
                    || Schema::Empty.body(&p, &b).is_none()
                    || !servable(&s, &p).await
                {
                    return Ok(None);
                }
                Ok(exchange(&s.db, &id).await?.is_none().then(unknown_error))
            },
        )
        .await;
    }
    if req.method() != Method::POST {
        return state.upstream.forward(req).await;
    }
    let write = Write {
        schema: Schema::InboundItemAction,
        guard: Guard::None,
        action: ActionCheck::None,
    };
    guarded(state, req, ids.0, Some(ids.1), write).await
}

/// `/admin/exchanges/:id/inbound/shipping-method/:action_id`: the route's own read of the
/// exchange (its 404), then the return's workflows, left to Medusa.
// ported: POST, DELETE
pub async fn inbound_shipping_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let only_404 = |schema| Write {
        schema,
        guard: Guard::None,
        action: ActionCheck::None,
    };
    action_route(
        state,
        ids,
        req,
        only_404(Schema::ShippingAction),
        only_404(Schema::Empty),
    )
    .await
}

/// `/admin/exchanges/:id/outbound/items/:action_id`: `updateExchangeAddItemWorkflow` and
/// `removeItemExchangeActionWorkflow`, up to their action lookup.
// ported: POST, DELETE
pub async fn outbound_item_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let post = Write {
        schema: Schema::OutboundItemAction,
        guard: Guard::Change,
        action: ActionCheck::UpdateItem,
    };
    let delete = Write {
        schema: Schema::Empty,
        guard: Guard::Change,
        action: ActionCheck::RemoveItem,
    };
    action_route(state, ids, req, post, delete).await
}

/// `/admin/exchanges/:id/outbound/shipping-method/:action_id`:
/// `updateExchangeShippingMethodWorkflow` and `removeExchangeShippingMethodWorkflow`, up to their
/// action lookup.
// ported: POST, DELETE
pub async fn outbound_shipping_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let post = Write {
        schema: Schema::ShippingAction,
        guard: Guard::Shipping,
        action: ActionCheck::Shipping,
    };
    let delete = Write {
        schema: Schema::Empty,
        guard: Guard::Shipping,
        action: ActionCheck::Shipping,
    };
    action_route(state, ids, req, post, delete).await
}

/// `POST /admin/exchanges/:id/request` (`confirmExchangeRequestWorkflow`, its refusals) and
/// `DELETE` (`cancelBeginOrderExchangeWorkflow`).
// ported: POST, DELETE
pub async fn request(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::POST {
        let write = Write {
            schema: Schema::Ignored,
            guard: Guard::Change,
            action: ActionCheck::None,
        };
        return guarded(state, req, id, None, write).await;
    }
    if req.method() != Method::DELETE {
        return state.upstream.forward(req).await;
    }
    crate::auth_routes::with_body(
        state,
        req,
        "admin cancel exchange request",
        |s, p, b| async move { cancel_request(&s, &p, &b, &id).await },
    )
    .await
}

/// `cancelBeginOrderExchangeWorkflow`: the exchange, its order and its active change are read and
/// checked (the order canceled, the exchange canceled, no active change), then, in parallel, the
/// exchange's return, the exchange (cascading to its additional items and transactions) and the
/// change (cascading to its actions) are soft-deleted, and the shipping methods its
/// `SHIPPING_ADD` actions added are deleted. Answer `{ id, object: "exchange", deleted: true }`.
///
/// Ported for an exchange just begun: no return (`deleteReturnsStep` gets `[undefined]` and does
/// nothing), no additional item, transaction or shipping row, and a change with no action at all.
/// Events (lab): `order.order-change.deleted`, `order.order-exchange.deleted`.
async fn cancel_request(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if !is_id(id) || Schema::Empty.body(parts, body).is_none() || !servable(state, parts).await {
        return Ok(None);
    }
    let db = &state.db;
    let (found, change) = match checked(db, id, Guard::Change).await? {
        Checked::Refused(res) => return Ok(Some(res)),
        Checked::Passed(found, Some(change)) => (found, change),
        Checked::Passed(..) | Checked::Unknown => return Ok(None),
    };
    if found.return_id.is_some() {
        return Ok(None);
    }
    let plain: bool = sqlx::query_scalar(
        "select not exists (select 1 from order_change_action where order_change_id = $1) \
         and not exists (select 1 from order_exchange_item where exchange_id = $2) \
         and not exists (select 1 from order_shipping where exchange_id = $2) \
         and not exists (select 1 from order_transaction where exchange_id = $2)",
    )
    .bind(&change)
    .bind(id)
    .fetch_one(db)
    .await?;
    if !plain {
        return Ok(None);
    }
    let at = super::writes::now();
    let mut tx = db.begin().await?;
    let deleted = sqlx::query(
        "update order_exchange set deleted_at = $2, updated_at = $2 \
         where id = $1 and deleted_at is null and return_id is null",
    )
    .bind(id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let change_deleted = sqlx::query(
        "update order_change set deleted_at = $2, updated_at = $2 where id = $1 and deleted_at is null",
    )
    .bind(&change)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() != 1 || change_deleted.rows_affected() != 1 {
        // Changed under us: let Medusa answer from what is there now.
        tx.rollback().await?;
        return Ok(None);
    }
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "order.order-change.deleted",
        ("order", "order_change", "deleted"),
        &change,
    );
    published.module(
        "order.order-exchange.deleted",
        ("order", "order_exchange", "deleted"),
        id,
    );
    published
        .publish(events, &format!("exchange {id} request canceled"))
        .await;
    Ok(Some(super::writes::deleted(id, "exchange")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_as_the_validators_take_them() {
        let ok = |schema: Schema, v: Value| matches(v.as_object().unwrap(), schema.spec());
        assert!(ok(
            Schema::Begin,
            json!({"order_id": "order_1", "metadata": null})
        ));
        assert!(!ok(Schema::Begin, json!({})));
        assert!(!ok(Schema::Begin, json!({"order_id": "o", "items": []})));
        assert!(ok(
            Schema::OutboundItems,
            json!({"items": [{"variant_id": "v", "quantity": 1, "unit_price": 5}]})
        ));
        assert!(!ok(Schema::OutboundItems, json!({"items": [{"id": "a"}]})));
        assert!(ok(
            Schema::InboundItems,
            json!({"location_id": "sloc", "items": [{"id": "a", "quantity": 1}]})
        ));
        assert!(ok(Schema::ShippingAction, json!({"custom_amount": null})));
        assert!(!ok(
            Schema::Shipping,
            json!({"shipping_option_id": "so", "metadata": null})
        ));
        assert!(ok(Schema::Cancel, json!({})));
        assert!(!ok(Schema::OutboundItemAction, json!({"reason_id": "r"})));
    }

    #[test]
    fn reads_take_columns_and_star_items() {
        let tree =
            |f: &[&str]| crate::fields::tree(&f.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(readable(&tree(&["id", "return_id", "additional_items.*"])));
        assert!(readable(&tree(&["id"])));
        assert!(!readable(&tree(&["*"])));
        assert!(!readable(&tree(&["id", "additional_items.id"])));
        assert!(!readable(&tree(&["id", "order.*"])));
        assert!(!readable(&tree(&["id", "difference_due"])));
    }
}
