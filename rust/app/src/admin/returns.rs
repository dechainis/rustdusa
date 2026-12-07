//! The Admin API's returns (`@medusajs/medusa/dist/api/admin/returns`); see
//! `rust/research/admin-returns.md`.
//!
//! Reads, through the generic reader ([`crate::graph`]) on the order module's `Return`:
//! - `GET /admin/returns`: `remoteQuery` of `returns`, live rows ordered by id, `limit` 15 by
//!   default (the validator's `createFindParams`, not the config's 20), `offset`, and `fields`
//!   with the return's own columns and `*items`. Filters, `order`, `q`, `*` go to Medusa.
//! - `GET /admin/returns/:id`: `remoteQuery` of `return` with its id, `404 Return id not found`
//!   when there is none. The order module's `find` loads the return's order with the items of its
//!   current version (`order.items`), and `formatOrder` (`formatReturn`) then gives each return
//!   item the `detail` of that order item, which the answer keeps although no field asks for it:
//!   ported for `*items` (the default `items.*`, `items.reason.*`).
//!
//! Writes: every `:id` route runs a workflow whose first step reads the return with
//! `throw_if_key_not_found` (`404 Return id not found: <id>`), and `POST /admin/returns` reads
//! the order first (`404 Order id not found: <id>`, then `400 Order with id <id> has been
//! canceled.`). Those refusals, which read and write nothing, are answered here for bodies the
//! route's validator surely takes; so are the checks the order change workflows make before they
//! write (`throwIfIsCancelled` on the order then the return, `throwIfOrderChangeIsNotActive`)
//! where the source was read for each route. `DELETE /admin/returns/:id/request`
//! (`cancelReturnRequestWorkflow`) is ported in full for a return whose change holds no shipping
//! method. The order change routes past their refusals (items requested, received, dismissed,
//! their actions, the return's update, the receive's cancel) are [`super::return_writes`]; the
//! rest (begin, confirm, cancel, shipping: `order` answers with totals, new versions) is Medusa's.
//!
//! The order change checks here (the active change of a return, the canceled order and return)
//! are the generic guard of every order change workflow (claims, exchanges, order edits share
//! it): see the research note before unifying them with `order_changes.rs`.

use super::admin_user;
use super::change_lists;
use super::writes::{Published, error, object_body};
use crate::{
    Shared,
    fields::Node,
    graph::Graph,
    medusa_http,
    order_changes::{self, Owner, ReturnChecked},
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

pub const LIST_CONFIG: &str = "admin/returns#listTransformQueryConfig";
pub const RETRIEVE_CONFIG: &str = "admin/returns#retrieveTransformQueryConfig";

/// The return's columns the reads answer: `defaultAdminReturnFields`. `exchange_id` and
/// `claim_id` are the keys of one-to-one relations (`persist: false`): left out when null, as
/// Medusa's serializer does; a return with either set goes to Medusa.
const COLUMNS: [&str; 17] = [
    "id",
    "order_id",
    "exchange_id",
    "claim_id",
    "display_id",
    "location_id",
    "order_version",
    "status",
    "metadata",
    "no_notification",
    "refund_amount",
    "created_by",
    "created_at",
    "updated_at",
    "canceled_at",
    "requested_at",
    "received_at",
];

/// A field tree the reads answer: some of [`COLUMNS`] (no `*`: `fields=*` gives Medusa's
/// defaults, not every column), and `items` only as `*items` with, at most, `*items.reason`.
fn readable(node: &Node) -> bool {
    let items_ok = |items: &Node| {
        items.fields == ["*"]
            && match items.children.as_slice() {
                [] => true,
                [(name, reason)] => {
                    name == "reason" && reason.fields == ["*"] && reason.children.is_empty()
                }
                _ => false,
            }
    };
    !node.star()
        && node.fields.iter().all(|f| COLUMNS.contains(&f.as_str()))
        && node
            .children
            .iter()
            .all(|(name, child)| name == "items" && items_ok(child))
}

/// Returns among `ids` whose answer this port has not been checked against: a refund amount
/// (`formatOrder` turns big numbers into raw twins), a claim or an exchange.
const UNCHECKED: &str = "select exists (select 1 from \"return\" where id = any($1) and \
     (refund_amount is not null or claim_id is not null or exchange_id is not null))";

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 15)?;
        let raw_fields = q.get("fields").cloned();
        let node = take_fields(&mut q, LIST_CONFIG);
        let filters = change_lists::take_filters(&mut q, &["id", "order_id", "status"])?;
        let plain = change_lists::plain_fields(raw_fields.as_deref(), &["items", "order"]);
        (q.is_empty() && (readable(&node) || plain))
            .then_some((page, readable(&node).then_some(node), filters))
    });
    let answer = match parsed {
        Some((page, node, filters)) if admin_user(&state, req.headers()).await.is_some() => async {
            let db = &state.db;
            let filter = change_lists::where_clause(&filters);
            let sql = format!("select count(*) from \"return\" where {filter}");
            let mut count_query = sqlx::query_scalar::<_, i64>(&sql);
            for (_, v) in &filters {
                count_query = count_query.bind(v);
            }
            let count = count_query.fetch_one(db).await?;
            // Nothing matches: the answer reads no field (`fields` the reader does not take).
            if count == 0 {
                return Ok(reply(
                    StatusCode::OK,
                    json!({ "returns": [], "count": 0, "offset": page.offset, "limit": page.limit }),
                ));
            }
            let Some(node) = node else {
                return Ok(None);
            };
            let n = filters.len();
            let sql = format!(
                "select id from \"return\" where {filter} order by id limit ${} offset ${}",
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
            if sqlx::query_scalar::<_, bool>(UNCHECKED)
                .bind(&ids)
                .fetch_one(db)
                .await?
            {
                return Ok(None);
            }
            // The list (`findAndCount`, select-in) loads the order without its items: the
            // return items get no `detail`.
            let Some(mut rows) = Graph::new(db, "order").fetch("Return", &ids, &node).await?
            else {
                return Ok(None);
            };
            rows.iter_mut().for_each(place_item_references);
            Ok(reply(
                StatusCode::OK,
                json!({ "returns": rows, "count": count, "offset": page.offset, "limit": page.limit }),
            ))
        }
        .await,
        _ => Ok(None),
    };
    or_forward(&state, req, "admin returns", answer).await
}

/// `GET` and `POST` on `/admin/returns/:id`.
// ported: GET, POST
pub async fn one(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::POST {
        return super::return_writes::update(state, req, id).await;
    }
    if req.method() != Method::GET {
        return state.upstream.forward(req).await;
    }
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let raw_fields = q.get("fields").cloned();
        let node = take_fields(&mut q, RETRIEVE_CONFIG);
        let plain = change_lists::plain_fields(raw_fields.as_deref(), &["items", "order"]);
        (q.is_empty() && (readable(&node) || plain)).then_some(readable(&node).then_some(node))
    });
    let answer = match node {
        Some(node) if is_id(&id) && admin_user(&state, req.headers()).await.is_some() => {
            match node {
                Some(node) => retrieve(&state.db, &id, &node).await,
                // Fields the reader does not take: only a missing return's 404, which reads none.
                None => missing(&state.db, &id).await,
            }
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin return", answer).await
}

/// The retrieve's `404 Return id not found` for a return that does not exist; `None` otherwise.
async fn missing(db: &sqlx::PgPool, id: &str) -> Answer {
    let found: Option<String> =
        sqlx::query_scalar("select id from \"return\" where id = $1 and deleted_at is null")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(found.is_none().then(|| not_found("Return", id)))
}

async fn retrieve(db: &sqlx::PgPool, id: &str, node: &Node) -> Answer {
    let found: Option<String> =
        sqlx::query_scalar("select order_id from \"return\" where id = $1 and deleted_at is null")
            .bind(id)
            .fetch_optional(db)
            .await?;
    let Some(order_id) = found else {
        return Ok(Some(not_found("Return", id)));
    };
    Ok(fetch_return(db, id, &order_id, node)
        .await?
        .and_then(|row| reply(StatusCode::OK, json!({ "return": row }))))
}

/// The return as the reads answer it with `node`, for a return known to exist; `None` for one
/// this port declines (see [`UNCHECKED`]). The order change routes answer with it too
/// ([`super::return_writes`]).
pub(super) async fn fetch_return(
    db: &sqlx::PgPool,
    id: &str,
    order_id: &str,
    node: &Node,
) -> Result<Option<Value>, sqlx::Error> {
    if sqlx::query_scalar::<_, bool>(UNCHECKED)
        .bind([id])
        .fetch_one(db)
        .await?
    {
        return Ok(None);
    }
    fetch_checked_return(db, id, order_id, node).await
}

/// [`fetch_return`] past its check, for a return of a claim or an exchange just requested with no
/// refund amount (its key written at its place among the defaults, the other left out: seen on
/// Medusa 2.23.1, `scenarios/order-changes-core.json`).
async fn fetch_checked_return(
    db: &sqlx::PgPool,
    id: &str,
    order_id: &str,
    node: &Node,
) -> Result<Option<Value>, sqlx::Error> {
    let Some(mut rows) = Graph::new(db, "order")
        .fetch("Return", &[id.to_owned()], node)
        .await?
    else {
        return Ok(None);
    };
    let Some(mut row) = rows.pop() else {
        return Ok(None);
    };
    place_item_references(&mut row);
    if let Some(Value::Array(items)) = row.get_mut("items")
        && !items.is_empty()
        && !with_details(db, order_id, items).await?
    {
        return Ok(None);
    }
    Ok(Some(row))
}

/// The answer of a claim's or an exchange's inbound items: `{ order_preview, return }`, read after
/// the write; Medusa's 500 should a reader decline now.
pub(super) async fn inbound_answer(
    db: &sqlx::PgPool,
    return_id: &str,
    order_id: &str,
) -> Result<Response, sqlx::Error> {
    let preview = order_changes::preview(db, order_id).await?;
    let fresh: bool = sqlx::query_scalar(
        "select refund_amount is null from \"return\" where id = $1 and deleted_at is null",
    )
    .bind(return_id)
    .fetch_optional(db)
    .await?
    .unwrap_or(false);
    let ret = if fresh {
        fetch_checked_return(db, return_id, order_id, &orders::defaults(RETRIEVE_CONFIG)).await?
    } else {
        None
    };
    Ok(preview
        .zip(ret)
        .and_then(|(p, r)| reply(StatusCode::OK, json!({ "order_preview": p, "return": r })))
        .unwrap_or_else(|| {
            eprintln!("rustdusa: return {return_id} requested, but its answer was declined");
            error(500, "unknown_error", "An unknown error occurred.".into())
        }))
}

/// Where Medusa writes a return item's to-one references (`*items`): `reason`, then `item`, right
/// after `deleted_at` and before the big number getters, with or without a reason (the order
/// module's `ReturnItem` entity is hydrated with its columns first). The generic reader writes
/// them at their places in the model (after `reason_id`, after `item_id`). Seen on Medusa 2.23.1
/// (`scenarios/admin-returns.json`), in the list and the retrieve.
fn place_item_references(row: &mut Value) {
    let Some(Value::Array(items)) = row.get_mut("items") else {
        return;
    };
    for item in items {
        let Value::Object(map) = item else { continue };
        let moved: Vec<(String, Value)> = ["reason", "item"]
            .iter()
            .filter_map(|k| map.shift_remove(*k).map(|v| ((*k).to_owned(), v)))
            .collect();
        let mut out = Map::new();
        for (k, v) in std::mem::take(map) {
            let last = k == "deleted_at";
            out.insert(k, v);
            if last {
                out.extend(moved.iter().cloned());
            }
        }
        *map = out;
    }
}

/// Appends to each return item the `detail` `formatReturn` gives it: the order item of the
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

fn not_found(entity: &str, id: &str) -> Response {
    medusa_http::not_found(format!("{entity} id not found: {id}"))
}

fn invalid(message: String) -> Option<Response> {
    Some(error(400, "invalid_data", message))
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
    /// `z.number().min(1)`.
    NumMin1,
    /// `z.number().nullish()`.
    NumOrNull,
    /// `z.record(z.string(), z.unknown())`.
    Record,
    /// The same, `.nullish()`.
    RecordOrNull,
    /// `z.array(<object>)` of `AdminPostReturnsRequestItemsReqSchema`'s items.
    RequestItems,
    /// `z.array(ReceiveItemSchema)`.
    ReceiveItems,
}

const REQUEST_ITEM: &[(&str, Ty, bool)] = &[
    ("id", Ty::Str, true),
    ("quantity", Ty::Num, true),
    ("description", Ty::Str, false),
    ("internal_note", Ty::Str, false),
    ("reason_id", Ty::Str, false),
    ("metadata", Ty::Record, false),
];

const RECEIVE_ITEM: &[(&str, Ty, bool)] = &[
    ("id", Ty::Str, true),
    ("quantity", Ty::NumMin1, true),
    ("internal_note", Ty::Str, false),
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
        Ty::NumMin1 => v.as_f64().is_some_and(|n| n >= 1.0),
        Ty::NumOrNull => v.is_null() || v.is_number(),
        Ty::Record => v.is_object(),
        Ty::RecordOrNull => v.is_null() || v.is_object(),
        Ty::RequestItems => items(v, REQUEST_ITEM),
        Ty::ReceiveItems => items(v, RECEIVE_ITEM),
    }
}

/// The body a write route validates.
#[derive(Clone, Copy)]
pub(super) enum Schema {
    /// `AdminPostReturnsReqSchema` (`POST /admin/returns`).
    Begin,
    /// `AdminPostReturnsReturnReqSchema` (`POST /admin/returns/:id`).
    Update,
    /// `AdminPostReturnsRequestItemsReqSchema`.
    RequestItems,
    /// `AdminPostReceiveReturnItemsReqSchema` (receive and dismiss items).
    ReceiveItems,
    /// `AdminPostReturnsRequestItemsActionReqSchema` (the `:action_id` item routes).
    ItemAction,
    /// `AdminPostReturnsShippingReqSchema`.
    Shipping,
    /// `AdminPostReturnsShippingActionReqSchema`.
    ShippingAction,
    /// `AdminPostReturnsConfirmRequestReqSchema` and `AdminPostCancelReturnReqSchema`:
    /// `{ no_notification? }`.
    NoNotification,
    /// `AdminPostReceiveReturnsReqSchema`.
    Receive,
    /// A DELETE route: no body.
    Empty,
}

impl Schema {
    fn spec(self) -> &'static [(&'static str, Ty, bool)] {
        match self {
            Schema::Begin => &[
                ("order_id", Ty::Str, true),
                ("location_id", Ty::Str, false),
                ("description", Ty::Str, false),
                ("internal_note", Ty::Str, false),
                ("no_notification", Ty::Bool, false),
                ("metadata", Ty::RecordOrNull, false),
            ],
            Schema::Update => &[
                ("location_id", Ty::Str, false),
                ("no_notification", Ty::Bool, false),
                ("metadata", Ty::RecordOrNull, false),
            ],
            Schema::RequestItems => &[("items", Ty::RequestItems, true)],
            Schema::ReceiveItems => &[("items", Ty::ReceiveItems, true)],
            Schema::ItemAction => &[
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
            Schema::NoNotification => &[("no_notification", Ty::Bool, false)],
            Schema::Receive => &[
                ("internal_note", Ty::Str, false),
                ("description", Ty::Str, false),
                ("metadata", Ty::RecordOrNull, false),
            ],
            Schema::Empty => &[],
        }
    }

    /// The body when the validator surely takes it: a JSON object for a POST, nothing for a
    /// DELETE.
    pub(super) fn body(self, parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
        if let Schema::Empty = self {
            return body.is_empty().then(Map::new);
        }
        let body = object_body(parts, body)?;
        matches(&body, self.spec()).then_some(body)
    }
}

/// What a write route checks before it writes, past the return's 404: the order change core's
/// [`order_changes::ReturnGuard`].
pub(super) use crate::order_changes::ReturnGuard as Guard;

/// Whether a write may be answered here: a plain bearer token of an admin user, no cookie, no
/// query string (the routes validate `fields` and filters there, not checked here).
pub(super) async fn servable(state: &Shared, parts: &Parts) -> bool {
    !parts.headers.contains_key(header::COOKIE)
        && parts.uri.query().is_none_or(str::is_empty)
        && admin_user(state, &parts.headers).await.is_some()
}

/// [`servable`] for the refusals only: a query string the route's query schema accepts and
/// that does not change them ([`order_changes::refusal_query`]) is allowed.
pub(super) async fn servable_refusals(state: &Shared, parts: &Parts) -> bool {
    !parts.headers.contains_key(header::COOKIE)
        && order_changes::refusal_query(parts.uri.query(), &crate::validation::schemas::Q_RETURN)
        && admin_user(state, &parts.headers).await.is_some()
}

async fn guarded(
    state: Shared,
    req: Request<Body>,
    id: String,
    schema: Schema,
    guard: Guard,
) -> Response {
    crate::auth_routes::with_body(
        state,
        req,
        "admin return write",
        move |s, p, b| async move { refuse(&s, &p, &b, &id, schema, guard).await },
    )
    .await
}

/// The refusals of a `:id` write route, in the order its workflow checks them; `Ok(None)` once
/// the workflow would go on to write.
pub(super) async fn refuse(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
    id: &str,
    schema: Schema,
    guard: Guard,
) -> Answer {
    if !is_id(id) || schema.body(parts, body).is_none() || !servable_refusals(state, parts).await {
        return Ok(None);
    }
    let found = checked(&state.db, id, guard).await?;
    Ok(match found {
        Checked::Refused(res) => Some(res),
        Checked::Active(_) => None,
    })
}

/// What [`checked`] found.
pub(super) enum Checked {
    /// The answer of a refusal.
    Refused(Response),
    /// The workflow goes on (to Medusa), with the return's order id.
    Active(String),
}

/// The return's 404 and the checks of `guard` ([`order_changes::return_guard`]), as answers.
pub(super) async fn checked(db: &sqlx::PgPool, id: &str, guard: Guard) -> Result<Checked, sqlx::Error> {
    Ok(match order_changes::return_guard(db, id, guard).await? {
        ReturnChecked::NotFound => Checked::Refused(not_found("Return", id)),
        ReturnChecked::Refused(message) => Checked::Refused(error(400, "invalid_data", message)),
        ReturnChecked::Active(order_id) => Checked::Active(order_id),
    })
}

/// The return's order changes the workflows read as its active one (`status` pending or
/// requested), with whether each has been confirmed, declined or canceled
/// ([`order_changes::owned_active_changes`]).
pub(super) async fn active_changes(
    db: &sqlx::PgPool,
    order_id: &str,
    return_id: &str,
) -> Result<Vec<(String, bool)>, sqlx::Error> {
    Ok(
        order_changes::owned_active_changes(db, order_id, Owner::Return, return_id)
            .await?
            .into_iter()
            .map(|change| (change.id, change.closed))
            .collect(),
    )
}

// ---------------------------------------------------------------------------------------------
// Routes

/// `GET /admin/returns` is [`list`]; `POST` begins a return (`beginReturnOrderWorkflow`): only
/// its refusals before it writes are answered.
pub async fn begin(State(state): State<Shared>, req: Request<Body>) -> Response {
    crate::auth_routes::with_body(state, req, "admin begin return", |s, p, b| async move {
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
            None => Some(not_found("Order", order_id)),
            Some("canceled") => invalid(format!("Order with id {order_id} has been canceled.")),
            // An order with a change in progress is refused only after the return was written
            // (its display id is spent): `begin_refused`.
            Some(_) => {
                let Some(user) = admin_user(&s, &p.headers).await else {
                    return Ok(None);
                };
                let text = |k: &str| body.get(k).and_then(Value::as_str);
                let new = order_changes::Begin {
                    order_id,
                    owner: Owner::Return,
                    claim_type: None,
                    location_id: text("location_id"),
                    metadata: body.get("metadata"),
                    created_by: &user.actor_id,
                    description: text("description"),
                    internal_note: text("internal_note"),
                };
                if order_changes::has_query(&p) {
                    return order_changes::begin_refused(&s.db, &new).await;
                }
                match order_changes::begin_answered(&s, &new).await? {
                    order_changes::Begun::Forward => None,
                    order_changes::Begun::Refused(answer) => Some(answer),
                    order_changes::Begun::Done(return_id, order) => {
                        let node = orders::defaults(RETRIEVE_CONFIG);
                        let ret = fetch_return(&s.db, &return_id, order_id, &node).await?;
                        Some(order_changes::begun_answer(order, ret, "return", &return_id))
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
            guarded(state, req, id, $schema, $guard).await
        }
    };
}

post_route!(cancel, Schema::NoNotification, Guard::ReturnCanceled);
/// `POST /admin/returns/:id/request-items`, `receive-items` and `dismiss-items`: see
/// [`super::return_writes`].
macro_rules! items_route {
    ($name:ident, $kind:expr) => {
        pub async fn $name(
            State(state): State<Shared>,
            Path(id): Path<String>,
            req: Request<Body>,
        ) -> Response {
            super::return_writes::add_items(state, req, id, $kind).await
        }
    };
}

items_route!(request_items, super::return_writes::Kind::Request);
items_route!(receive_items, super::return_writes::Kind::Receive);
items_route!(dismiss_items, super::return_writes::Kind::Dismiss);
post_route!(shipping_method, Schema::Shipping, Guard::None);

/// `POST /admin/returns/:id/receive/confirm` (`confirmReturnReceiveWorkflow`): see
/// [`super::return_receive::confirm`]; otherwise only the return's 404.
pub async fn confirm_receive(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    crate::auth_routes::with_body(state, req, "admin confirm receive", |s, p, b| async move {
        match super::return_receive::confirm(&s, &p, &b, &id).await? {
            Some(answer) => Ok(Some(answer)),
            None => refuse(&s, &p, &b, &id, Schema::NoNotification, Guard::None).await,
        }
    })
    .await
}

/// `POST` and `DELETE` on an `:action_id` route (`request-items`, `receive-items`,
/// `dismiss-items`): [`super::return_writes::item_action`].
// ported: POST, DELETE
pub async fn item_action(
    State(state): State<Shared>,
    Path((id, action)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::POST || req.method() == Method::DELETE {
        return super::return_writes::item_action(state, req, id, action).await;
    }
    state.upstream.forward(req).await
}

// ported: POST, DELETE
pub async fn shipping_action(
    State(state): State<Shared>,
    Path((id, _action)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let schema = if req.method() == Method::DELETE {
        Schema::Empty
    } else if req.method() == Method::POST {
        Schema::ShippingAction
    } else {
        return state.upstream.forward(req).await;
    };
    guarded(state, req, id, schema, Guard::None).await
}

/// `POST /admin/returns/:id/receive` (`beginReceiveReturnWorkflow`) and `DELETE`
/// (`cancelReturnReceiveWorkflow`, only the return's 404).
// ported: POST, DELETE
pub async fn receive(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::POST {
        return crate::auth_routes::with_body(state, req, "admin begin receive", |s, p, b| async move {
            match super::return_receive::begin(&s, &p, &b, &id).await? {
                Some(answer) => Ok(Some(answer)),
                None => refuse(&s, &p, &b, &id, Schema::Receive, Guard::Canceled).await,
            }
        })
        .await;
    }
    if req.method() == Method::DELETE {
        return super::return_writes::cancel_receive(state, req, id).await;
    }
    state.upstream.forward(req).await
}

/// `POST /admin/returns/:id/request` (`confirmReturnRequestWorkflow`, only the return's 404) and
/// `DELETE` (`cancelReturnRequestWorkflow`).
// ported: POST, DELETE
pub async fn request(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::POST {
        return crate::auth_routes::with_body(
            state,
            req,
            "admin confirm return request",
            |s, p, b| async move {
                match confirm_request(&s, &p, &b, &id).await? {
                    Some(answer) => Ok(Some(answer)),
                    None => refuse(&s, &p, &b, &id, Schema::NoNotification, Guard::Change).await,
                }
            },
        )
        .await;
    }
    if req.method() != Method::DELETE {
        return state.upstream.forward(req).await;
    }
    crate::auth_routes::with_body(
        state,
        req,
        "admin cancel return request",
        |s, p, b| async move { cancel_request(&s, &p, &b, &id).await },
    )
    .await
}

/// `POST /admin/returns/:id/request` (`confirmReturnRequestWorkflow`) past its refusals:
/// [`order_changes::confirm_return_request`], then `{ order_preview, return }`, the return read
/// with the route's default fields. Answered with no query string, for a return of its own
/// (no claim, exchange or refund amount: what [`fetch_return`] reads) whose order has that one
/// active change (the return's items are read with no `ORDER BY`, as Medusa reads them: both
/// insert them in one transaction in the actions' `ordering`); the body's `no_notification` is validated and not used (the route passes only
/// the return and the user). Anything else (`None`) goes to the refusals, then to Medusa.
async fn confirm_request(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    if !is_id(id)
        || state.events.is_none()
        || Schema::NoNotification.body(parts, body).is_none()
        || !servable(state, parts).await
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
    let unchecked: bool = sqlx::query_scalar(UNCHECKED).bind([id]).fetch_one(db).await?;
    let existing: i64 =
        sqlx::query_scalar("select count(*) from return_item where return_id = $1")
            .bind(id)
            .fetch_one(db)
            .await?;
    if unchecked || existing > 0 {
        return Ok(None);
    }
    let all = order_changes::active_changes(db, &order_id).await?;
    let [change] = all.as_slice() else {
        return Ok(None);
    };
    let Some(preview) =
        order_changes::confirm_return_request(state, id, &order_id, &change.id, &user.actor_id)
            .await?
    else {
        return Ok(None);
    };
    let node = orders::defaults(RETRIEVE_CONFIG);
    let ret = fetch_checked_return(db, id, &order_id, &node).await?;
    Ok(Some(
        ret.and_then(|r| reply(StatusCode::OK, json!({ "order_preview": preview, "return": r })))
            .unwrap_or_else(|| {
                eprintln!("rustdusa: return {id} requested, but its answer was declined");
                error(500, "unknown_error", "An unknown error occurred.".into())
            }),
    ))
}

/// `cancelReturnRequestWorkflow`: the return, its order and its active change are read, checked
/// (the order canceled, the return canceled, no active change), then, in parallel, the return
/// and the change are soft-deleted (the change's actions with it, by cascade) and the shipping
/// methods its `SHIPPING_ADD` actions added are deleted. Answer `{ id, object: "return",
/// deleted: true }`.
///
/// Ported for a change with no shipping method and a return with no items, shipping methods or
/// transactions (the return's own cascade), none of them soft-deleted before; anything else goes
/// to Medusa, and so does a change with an action updated before (Medusa's cascade then clears its
/// `return_id`, see `rust/research/admin-return-writes.md`).
async fn cancel_request(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if !is_id(id) || Schema::Empty.body(parts, body).is_none() || !servable(state, parts).await {
        return Ok(None);
    }
    let db = &state.db;
    let order_id = match checked(db, id, Guard::Change).await? {
        Checked::Refused(res) => return Ok(Some(res)),
        Checked::Active(order_id) if !order_id.is_empty() => order_id,
        Checked::Active(_) => return Ok(None),
    };
    let changes = active_changes(db, &order_id, id).await?;
    let [(change, false)] = changes.as_slice() else {
        // Several (the workflow takes the first one Postgres returns), or one already confirmed,
        // declined or canceled (`Order change <id> is not active to be modified`).
        return Ok(None);
    };
    let plain: bool = sqlx::query_scalar(
        "select not exists (select 1 from order_change_action where order_change_id = $1 \
           and (action = 'SHIPPING_ADD' or deleted_at is not null or updated_at <> created_at)) \
         and not exists (select 1 from return_item where return_id = $2) \
         and not exists (select 1 from order_shipping where return_id = $2) \
         and not exists (select 1 from order_transaction where return_id = $2)",
    )
    .bind(change)
    .bind(id)
    .fetch_one(db)
    .await?;
    if !plain {
        return Ok(None);
    }
    let at = super::writes::now();
    let mut tx = db.begin().await?;
    let deleted = sqlx::query(
        "update \"return\" set deleted_at = $2, updated_at = $2 where id = $1 and deleted_at is null",
    )
    .bind(id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let change_deleted = sqlx::query(
        "update order_change set deleted_at = $2, updated_at = $2 where id = $1 and deleted_at is null",
    )
    .bind(change)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if deleted.rows_affected() != 1 || change_deleted.rows_affected() != 1 {
        // Changed under us: let Medusa answer from what is there now.
        tx.rollback().await?;
        return Ok(None);
    }
    let actions: Vec<String> = sqlx::query_scalar(
        "update order_change_action set deleted_at = $2, updated_at = $2 \
         where order_change_id = $1 and deleted_at is null returning id",
    )
    .bind(change)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module("order.return.deleted", ("order", "return", "deleted"), id);
    published.module(
        "order.order-change.deleted",
        ("order", "order_change", "deleted"),
        change,
    );
    for action in &actions {
        published.module(
            "order.order-change-action.deleted",
            ("order", "order_change_action", "deleted"),
            action,
        );
    }
    published
        .publish(events, &format!("return {id} request canceled"))
        .await;
    Ok(Some(super::writes::deleted(id, "return")))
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
        assert!(!ok(Schema::Begin, json!({"order_id": "o", "refund": 1})));
        assert!(ok(
            Schema::RequestItems,
            json!({"items": [{"id": "a", "quantity": 0, "reason_id": "rr"}]})
        ));
        assert!(!ok(Schema::RequestItems, json!({"items": [{"id": "a"}]})));
        assert!(!ok(
            Schema::ReceiveItems,
            json!({"items": [{"id": "a", "quantity": 0}]})
        ));
        assert!(ok(Schema::ReceiveItems, json!({"items": []})));
        assert!(ok(Schema::ShippingAction, json!({"custom_amount": null})));
        assert!(!ok(
            Schema::Shipping,
            json!({"shipping_option_id": "so", "metadata": null})
        ));
        assert!(ok(Schema::NoNotification, json!({})));
    }

    #[test]
    fn reads_take_columns_and_star_items() {
        let tree =
            |f: &[&str]| crate::fields::tree(&f.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(readable(&tree(&[
            "id",
            "status",
            "items.*",
            "items.reason.*"
        ])));
        assert!(readable(&tree(&["id"])));
        assert!(!readable(&tree(&["*"])));
        assert!(!readable(&tree(&["id", "items.id"])));
        assert!(!readable(&tree(&["id", "order.*"])));
        assert!(!readable(&tree(&["id", "total"])));
    }
}
