//! The Admin API's claims (`@medusajs/medusa/dist/api/admin/claims`); see
//! `rust/research/admin-claims.md`.
//!
//! Reads, through the generic reader ([`crate::graph`]) on the order module's `OrderClaim`:
//! - `GET /admin/claims`: `remoteQuery` of `order_claims`, live rows ordered by id, `limit` 15 by
//!   default (the validator's `createFindParams`), `offset`, and `fields` among the claim's
//!   default columns. Filters, `order`, `*` and the claim's items go to Medusa.
//! - `GET /admin/claims/:id`: `refetchEntity` of `order_claim`, `404 Claim with id: <id> was not
//!   found` when there is none, with `*additional_items` and `*claim_items` (the defaults). Both
//!   are the same `order_claim_item` rows (both relations are `mappedBy: "claim"`), which
//!   `formatClaim` splits by `is_additional_item` and gives the `detail` of the order item of the
//!   order's current version for the same line item.
//!
//! Writes: every `:id` route runs a workflow (or a query of its own) that reads the claim with
//! `throw_if_key_not_found` (`404 OrderClaim id not found: <id>`), and `POST /admin/claims` reads
//! the order first (`404 Order id not found: <id>`). Then the workflows' validation step (the order
//! canceled, the claim canceled, no active change: [`crate::order_changes::guard`]) and, on the
//! action routes, the lookup of the action, where the source was read for each route and nothing
//! is written before. `DELETE /admin/claims/:id/request` (`cancelBeginOrderClaimWorkflow`) is
//! ported in full for a claim with no return, no shipping method and no items. Everything else
//! (the order previews of the order change engine, `order` answers with totals, confirming,
//! canceling a claim) goes to Medusa.

use super::admin_user;
use super::writes::{Published, error, object_body};
use crate::{
    Shared,
    fields::Node,
    graph::Graph,
    medusa_http,
    order_changes::{self, Begin, Begun, Checks, Guard, OwnedAction, Owner},
    store::{is_id, or_forward, orders, plain_query, reply, take_fields},
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

pub const LIST_CONFIG: &str = "admin/claims#listTransformQueryConfig";
pub const RETRIEVE_CONFIG: &str = "admin/claims#retrieveTransformQueryConfig";

/// The claim's columns the reads answer: `defaultAdminClaimFields`. `return_id` is the key of a
/// one-to-one relation (`persist: false`): left out when null, as Medusa's serializer does.
const COLUMNS: [&str; 11] = [
    "id",
    "type",
    "order_id",
    "return_id",
    "display_id",
    "order_version",
    "refund_amount",
    "created_by",
    "created_at",
    "updated_at",
    "canceled_at",
];

/// The two item relations of a claim.
const ITEM_LISTS: [&str; 2] = ["additional_items", "claim_items"];

/// Own columns only (no `*`: `fields=*` gives Medusa's defaults, not every column).
fn own_columns(node: &Node) -> bool {
    !node.star() && node.fields.iter().all(|f| COLUMNS.contains(&f.as_str()))
}

/// A field tree the retrieve answers: [`own_columns`], and the item lists only as
/// `*additional_items` / `*claim_items` (the latter optionally with `claim_items.reason.*`, which
/// names a column, not a relation: Medusa answers the column).
fn retrievable(node: &Node) -> bool {
    own_columns(node)
        && node.children.iter().all(|(name, child)| {
            child.fields == ["*"]
                && match child.children.as_slice() {
                    [] => ITEM_LISTS.contains(&name.as_str()),
                    [(reason, leaf)] => {
                        name == "claim_items"
                            && reason == "reason"
                            && leaf.fields == ["*"]
                            && leaf.children.is_empty()
                    }
                    _ => false,
                }
        })
}

/// Claims among `ids` whose answer this port has not been checked against: a refund amount
/// (`formatOrder` turns big numbers into raw twins), an order that is gone.
const UNCHECKED: &str = "select exists (select 1 from order_claim c \
     left join \"order\" o on o.id = c.order_id and o.deleted_at is null \
     where c.id = any($1) and (c.refund_amount is not null or o.id is null))";

/// The query without its `status` filter, and whether it had one. The validator takes `status`
/// (a string or a list of strings) but `OrderClaim` has no such column: the query fails, `500
/// unknown_error` (recorded case `zzzzzzzzz-list-filters-053-claims-status`). `None` for a
/// `status` written another way (an object, which the validator refuses).
fn without_status(query: Option<&str>) -> Option<(String, bool)> {
    let mut found = false;
    let mut rest = Vec::new();
    for p in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let key = p.split('=').next().unwrap_or("");
        if matches!(key, "status" | "status[]" | "status%5B%5D") {
            found = true;
        } else if key.starts_with("status") {
            return None;
        } else {
            rest.push(p);
        }
    }
    Some((rest.join("&"), found))
}

/// A field tree the list may be asked for when no claim matches: the answer is then the empty
/// page whatever it names, as long as it is own columns, `*` or the item lists.
fn listable_when_empty(node: &Node) -> bool {
    node.fields
        .iter()
        .all(|f| f == "*" || COLUMNS.contains(&f.as_str()))
        && node.children.iter().all(|(name, child)| {
            ITEM_LISTS.contains(&name.as_str())
                && child.fields == ["*"]
                && child.children.iter().all(|(reason, leaf)| {
                    name == "claim_items"
                        && reason == "reason"
                        && leaf.fields == ["*"]
                        && leaf.children.is_empty()
                })
        })
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let Some((query, status)) = without_status(req.uri().query()) else {
        return or_forward(&state, req, "admin claims", Ok(None)).await;
    };
    // Filters and `order` as `crate::query_filters` takes them for this route.
    let parsed = crate::query_filters::parse(Some(&query)).and_then(|mut q| {
        let spec = crate::query_filters::spec(LIST_CONFIG)?;
        let list = crate::query_filters::list_query(
            &mut q,
            spec,
            LIST_CONFIG,
            ("order", "OrderClaim"),
            15,
            1,
        )?;
        (q.is_empty() && listable_when_empty(&list.2)).then_some(list)
    });
    let answer = match parsed {
        Some(_) if status && admin_user(&state, req.headers()).await.is_some() => {
            Ok(Some(unknown_error()))
        }
        Some((page, order, node, filters))
            if !status && admin_user(&state, req.headers()).await.is_some() =>
        {
            async {
                let db = &state.db;
                let Some((ids, count)) = crate::query_filters::page_ids(
                    db,
                    "order_claim",
                    "t.deleted_at is null",
                    &[],
                    &filters,
                    order.as_ref(),
                    &page,
                )
                .await?
                else {
                    return Ok(None);
                };
                // With no claim on the page, the fields only had to pass the validator.
                if !ids.is_empty() && !(own_columns(&node) && node.children.is_empty()) {
                    return Ok(None);
                }
                if sqlx::query_scalar::<_, bool>(UNCHECKED)
                    .bind(&ids)
                    .fetch_one(db)
                    .await?
                {
                    return Ok(None);
                }
                let rows = if ids.is_empty() {
                    Vec::new()
                } else {
                    let Some(rows) =
                        Graph::new(db, "order").fetch("OrderClaim", &ids, &node).await?
                    else {
                        return Ok(None);
                    };
                    rows
                };
                Ok(reply(
                    StatusCode::OK,
                    json!({ "claims": rows, "count": count, "offset": page.offset, "limit": page.limit }),
                ))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin claims", answer).await
}

/// A field tree the retrieve answers only with its 404: own columns and the order's id (the
/// claim's relation to its order, which the query would read for a claim that exists; recorded
/// case `zzzzzzzz-claims-009-one-missing-order-fields`).
fn missing_only(node: &Node) -> bool {
    own_columns(node)
        && node.children.iter().all(|(name, child)| {
            name == "order" && child.fields == ["id"] && child.children.is_empty()
        })
}

/// `GET /admin/claims/:id`.
pub async fn one(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, RETRIEVE_CONFIG);
        (q.is_empty() && (retrievable(&node) || missing_only(&node))).then_some(node)
    });
    let answer = match node {
        Some(node) if is_id(&id) && admin_user(&state, req.headers()).await.is_some() => {
            retrieve(&state.db, &id, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin claim", answer).await
}

async fn retrieve(db: &sqlx::PgPool, id: &str, node: &Node) -> Answer {
    let found: Option<String> =
        sqlx::query_scalar("select order_id from order_claim where id = $1 and deleted_at is null")
            .bind(id)
            .fetch_optional(db)
            .await?;
    let Some(order_id) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Claim with id: {id} was not found"
        ))));
    };
    if !retrievable(node) {
        return Ok(None);
    }
    Ok(fetch_claim(db, id, &order_id, node)
        .await?
        .and_then(|claim| reply(StatusCode::OK, json!({ "claim": claim }))))
}

/// The claim as the reads answer it with `node`, for a claim known to exist; `None` for one this
/// port declines. The writes answer with it too.
async fn fetch_claim(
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
    let own = Node {
        fields: node.fields.clone(),
        children: Vec::new(),
    };
    let Some(mut rows) = Graph::new(db, "order")
        .fetch("OrderClaim", &[id.to_owned()], &own)
        .await?
    else {
        return Ok(None);
    };
    let Some(Value::Object(mut claim)) = rows.pop() else {
        return Ok(None);
    };
    if !node.children.is_empty() {
        let Some(lists) = item_lists(db, id, order_id).await? else {
            return Ok(None);
        };
        for (name, _) in &node.children {
            let additional = name == "additional_items";
            let list: Vec<Value> = lists
                .iter()
                .filter(|(is_additional, _)| *is_additional == additional)
                .map(|(_, item)| item.clone())
                .collect();
            claim.insert(name.clone(), Value::Array(list));
        }
    }
    Ok(Some(Value::Object(claim)))
}

/// The claim's live items as `formatClaim` writes them, each with whether it is an additional
/// item. `None` (decline) when a list would hold more than one item (the ORM reads them with no
/// `ORDER BY`), or an item has no order item in the order's current version.
async fn item_lists(
    db: &sqlx::PgPool,
    claim_id: &str,
    order_id: &str,
) -> Result<Option<Vec<(bool, Value)>>, sqlx::Error> {
    // The detail: the one order item of the order's current version for the item's line item
    // (none or several: no detail this port has checked).
    let rows: Vec<(bool, Value, Option<Value>)> = sqlx::query_as(
        "select ci.is_additional_item, to_jsonb(ci), \
           (select case when count(*) = 1 then (array_agg(to_jsonb(i)))[1] end \
              from order_item i \
              join \"order\" o on o.id = i.order_id and o.version = i.version \
              join order_line_item l on l.id = i.item_id and l.deleted_at is null \
            where i.order_id = $2 and i.deleted_at is null and i.item_id = ci.item_id) \
         from order_claim_item ci where ci.claim_id = $1 and ci.deleted_at is null",
    )
    .bind(claim_id)
    .bind(order_id)
    .fetch_all(db)
    .await?;
    let additional = rows.iter().filter(|r| r.0).count();
    if additional > 1 || rows.len() - additional > 1 {
        return Ok(None);
    }
    let mut out = Vec::new();
    for (is_additional, item, detail) in rows {
        let Some(detail) = detail.as_ref().and_then(orders::order_item_detail) else {
            return Ok(None);
        };
        let Some(item) = claim_item(&item, detail) else {
            return Ok(None);
        };
        out.push((is_additional, Value::Object(item)));
    }
    Ok(Some(out))
}

/// An `order_claim_item` row (`to_jsonb`) as the module writes it under `*`: its columns in
/// definition order with the `quantity` getter's raw twin, `item` as `{ id }` after
/// `deleted_at` (the entity is hydrated with its columns first), the getter, then `detail`.
fn claim_item(row: &Value, detail: Map<String, Value>) -> Option<Map<String, Value>> {
    let row = row.as_object()?;
    let date = |v: &Value| -> Option<Value> {
        match v {
            Value::Null => Some(Value::Null),
            Value::String(s) => Some(Value::String(medusa_http::iso(
                chrono::DateTime::parse_from_rfc3339(s)
                    .ok()?
                    .with_timezone(&chrono::Utc),
            ))),
            _ => None,
        }
    };
    let raw = row.get("raw_quantity")?;
    let quantity = match raw.get("value")? {
        Value::String(s) => crate::decimal::Dec::parse(s)?,
        _ => return None,
    };
    if raw.as_object()?.len() != 2 || raw.get("precision")? != &json!(20) {
        return None;
    }
    let mut out = Map::new();
    for key in [
        "id",
        "reason",
        "is_additional_item",
        "note",
        "metadata",
        "claim_id",
        "item_id",
    ] {
        out.insert(key.to_owned(), row.get(key)?.clone());
    }
    out.insert("raw_quantity".into(), raw.clone());
    for key in ["created_at", "updated_at", "deleted_at"] {
        out.insert(key.to_owned(), date(row.get(key)?)?);
    }
    out.insert("item".into(), json!({ "id": row.get("item_id")? }));
    out.insert("quantity".into(), quantity.to_json()?);
    out.insert("detail".into(), Value::Object(detail));
    Some(out)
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
    /// `z.nativeEnum(ClaimType)`.
    ClaimType,
    /// `z.nativeEnum(ClaimReason)`.
    ClaimReason,
    /// `z.array(...)` of `AdminPostClaimItemsReqSchema`'s items.
    ClaimItems,
    /// `z.array(...)` of `AdminPostClaimsRequestReturnItemsReqSchema`'s items.
    ReturnItems,
    /// `z.array(...)` of `AdminPostClaimsAddItemsReqSchema`'s items.
    AddItems,
}

const CLAIM_ITEM: &[(&str, Ty, bool)] = &[
    ("id", Ty::Str, true),
    ("quantity", Ty::Num, true),
    ("reason", Ty::ClaimReason, false),
    ("description", Ty::Str, false),
    ("internal_note", Ty::Str, false),
    ("metadata", Ty::RecordOrNull, false),
];

const RETURN_ITEM: &[(&str, Ty, bool)] = &[
    ("id", Ty::Str, true),
    ("quantity", Ty::Num, true),
    ("description", Ty::Str, false),
    ("internal_note", Ty::Str, false),
    ("reason_id", Ty::Str, false),
    ("metadata", Ty::Record, false),
];

const ADD_ITEM: &[(&str, Ty, bool)] = &[
    ("variant_id", Ty::Str, true),
    ("quantity", Ty::Num, true),
    ("unit_price", Ty::Num, false),
    ("internal_note", Ty::Str, false),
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
        Ty::ClaimType => matches!(v.as_str(), Some("refund" | "replace")),
        Ty::ClaimReason => matches!(
            v.as_str(),
            Some("missing_item" | "wrong_item" | "production_failure" | "other")
        ),
        Ty::ClaimItems => items(v, CLAIM_ITEM),
        Ty::ReturnItems => items(v, RETURN_ITEM),
        Ty::AddItems => items(v, ADD_ITEM),
    }
}

/// The body a write route validates.
#[derive(Clone, Copy)]
enum Schema {
    /// `AdminPostOrderClaimsReqSchema` (`POST /admin/claims`).
    Begin,
    /// `AdminPostClaimItemsReqSchema`.
    ClaimItems,
    /// `AdminPostClaimsRequestReturnItemsReqSchema` (inbound items).
    ReturnItems,
    /// `AdminPostClaimsAddItemsReqSchema` (outbound items).
    AddItems,
    /// `AdminPostClaimsRequestItemsActionReqSchema` (the `:action_id` item routes).
    ItemAction,
    /// `AdminPostClaimsShippingReqSchema`.
    Shipping,
    /// `AdminPostClaimsShippingActionReqSchema`.
    ShippingAction,
    /// `AdminPostCancelClaimReqSchema`: `{ no_notification? }`.
    Cancel,
    /// `POST /:id/request` validates no body: any JSON object (or none) is taken.
    Any,
    /// A DELETE route: no body.
    Empty,
}

impl Schema {
    fn spec(self) -> &'static [(&'static str, Ty, bool)] {
        match self {
            Schema::Begin => &[
                ("type", Ty::ClaimType, true),
                ("order_id", Ty::Str, true),
                ("description", Ty::Str, false),
                ("internal_note", Ty::Str, false),
                ("reason_id", Ty::StrOrNull, false),
                ("metadata", Ty::RecordOrNull, false),
            ],
            Schema::ClaimItems => &[("items", Ty::ClaimItems, true)],
            Schema::ReturnItems => &[
                ("location_id", Ty::Str, false),
                ("items", Ty::ReturnItems, true),
            ],
            Schema::AddItems => &[("items", Ty::AddItems, true)],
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
            Schema::Cancel => &[("no_notification", Ty::Bool, false)],
            Schema::Any | Schema::Empty => &[],
        }
    }

    /// The body when the validator surely takes it: a JSON object for a POST, nothing for a
    /// DELETE.
    fn body(self, parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
        match self {
            Schema::Empty => body.is_empty().then(Map::new),
            Schema::Any if body.is_empty() => Some(Map::new()),
            Schema::Any => object_body(parts, body),
            _ => {
                let body = object_body(parts, body)?;
                matches(&body, self.spec()).then_some(body)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Writes

/// Which write a request is, as far as its refusals are ported.
#[derive(Clone, Copy, PartialEq)]
enum Route {
    /// `POST /:id/claim-items` (`orderClaimItemWorkflow`), `POST /:id/outbound/items`
    /// (`orderClaimAddNewItemWorkflow`), `POST /:id/request` (`confirmClaimRequestWorkflow`):
    /// the claim, then the order, the claim and the change.
    Guarded,
    /// `POST /:id/inbound/items` (`orderClaimRequestItemReturnWorkflow`).
    InboundItems,
    /// `POST /:id/{in,out}bound/shipping-method` (`createClaimShippingMethodWorkflow`).
    Shipping,
    /// `POST /:id/claim-items/:action_id` (`updateClaimItemWorkflow`) and its DELETE
    /// (`removeItemClaimActionWorkflow`): a `WRITE_OFF_ITEM` action, or a plain `Error` (500).
    ClaimItemAction,
    /// `POST /:id/outbound/items/:action_id` (`updateClaimAddItemWorkflow`): an `ITEM_ADD`
    /// action, or a 400.
    UpdateAddItem,
    /// `DELETE /:id/outbound/items/:action_id` (`removeAddItemClaimActionWorkflow`): an
    /// `ITEM_ADD` action, or a 500.
    RemoveAddItem,
    /// `POST /:id/outbound/shipping-method/:action_id` (`updateClaimShippingMethodWorkflow`) and
    /// `DELETE /:id/{in,out}bound/shipping-method/:action_id`
    /// (`removeClaimShippingMethodWorkflow`): the claim and the change (not the order), then a
    /// `SHIPPING_ADD` action, or a 500.
    ShippingAction,
    /// `POST /:id/cancel` (`cancelOrderClaimWorkflow`).
    Cancel,
    /// `DELETE /:id/inbound/items/:action_id`: the route reads the claim without
    /// `throwIfKeyNotFound`, so a missing one is a `TypeError` (500).
    RemoveInboundItem,
    /// Only the claim's 404 (the rest reads the claim's return, left to Medusa).
    NotFoundOnly,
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
        && order_changes::refusal_query(parts.uri.query(), &crate::validation::schemas::Q_CLAIM)
        && admin_user(state, &parts.headers).await.is_some()
}

fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "code": "unknown_error", "type": "unknown_error",
                 "message": "An unknown error occurred." }),
    )
}

fn invalid(message: String) -> Option<Response> {
    Some(error(400, "invalid_data", message))
}

fn missing_claim(id: &str) -> Response {
    medusa_http::not_found(format!("OrderClaim id not found: {id}"))
}

/// A claim as the workflows read it.
struct Claim {
    order_id: String,
    canceled: bool,
    return_id: Option<String>,
}

async fn find_claim(db: &sqlx::PgPool, id: &str) -> Result<Option<Claim>, sqlx::Error> {
    let row: Option<(String, bool, Option<String>)> = sqlx::query_as(
        "select order_id, canceled_at is not null, return_id from order_claim \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(order_id, canceled, return_id)| Claim {
        order_id,
        canceled,
        return_id,
    }))
}

async fn guarded(
    state: Shared,
    req: Request<Body>,
    id: String,
    action: Option<String>,
    schema: Schema,
    route: Route,
) -> Response {
    crate::auth_routes::with_body(state, req, "admin claim write", move |s, p, b| async move {
        refuse(&s, &p, &b, &id, action.as_deref(), schema, route).await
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
    action: Option<&str>,
    schema: Schema,
    route: Route,
) -> Answer {
    let Some(body) = schema.body(parts, body) else {
        return Ok(None);
    };
    if !is_id(id) || action.is_some_and(|a| !is_id(a)) || !servable_refusals(state, parts).await {
        return Ok(None);
    }
    let db = &state.db;
    let Some(claim) = find_claim(db, id).await? else {
        return Ok(Some(if route == Route::RemoveInboundItem {
            unknown_error()
        } else {
            missing_claim(id)
        }));
    };
    let owner = (Owner::Claim, id, claim.canceled);
    let both = Checks {
        order: true,
        change: true,
    };
    match route {
        Route::NotFoundOnly | Route::RemoveInboundItem => Ok(None),
        Route::Guarded => Ok(refusal(order_changes::guard(db, &claim.order_id, owner, both).await?)),
        Route::InboundItems => {
            // Without a return the workflow creates one before it validates: left to Medusa.
            let Some(return_id) = &claim.return_id else {
                return Ok(None);
            };
            let return_canceled: Option<bool> = sqlx::query_scalar(
                "select canceled_at is not null from \"return\" where id = $1 and deleted_at is null",
            )
            .bind(return_id)
            .fetch_optional(db)
            .await?;
            // A return that is gone: Medusa's 404 on it, not ported.
            let Some(return_canceled) = return_canceled else {
                return Ok(None);
            };
            // `throwIfIsCancelled` on the order, the claim, then the return, then the change.
            let early = Checks {
                order: true,
                change: false,
            };
            match order_changes::guard(db, &claim.order_id, owner, early).await? {
                Guard::Refused(message) => return Ok(invalid(message)),
                Guard::Unchecked => return Ok(None),
                Guard::Passed(_) => {}
            }
            if return_canceled {
                return Ok(invalid(order_changes::canceled_message("Return", return_id)));
            }
            Ok(refusal(order_changes::guard(db, &claim.order_id, owner, both).await?))
        }
        Route::Shipping => {
            // The shipping option's input is built from `orderChange.actions` before the
            // validation step runs: with no active change that is a `TypeError` (500), whatever
            // else is canceled. With one, the option is fetched and priced: left to Medusa.
            let order_live: bool = sqlx::query_scalar(
                "select exists (select 1 from \"order\" where id = $1 and deleted_at is null)",
            )
            .bind(&claim.order_id)
            .fetch_one(db)
            .await?;
            let none = order_live
                && order_changes::owned_active_changes(db, &claim.order_id, Owner::Claim, id)
                    .await?
                    .is_empty();
            Ok(none.then(unknown_error))
        }
        Route::ClaimItemAction | Route::UpdateAddItem | Route::RemoveAddItem => {
            let wanted = if route == Route::ClaimItemAction {
                "WRITE_OFF_ITEM"
            } else {
                "ITEM_ADD"
            };
            let change = match order_changes::guard(db, &claim.order_id, owner, both).await? {
                Guard::Passed(Some(change)) => change,
                other => return Ok(refusal(other)),
            };
            let Some(action) = action else {
                return Ok(None);
            };
            let kind = order_changes::action_kind(db, &change.id, action).await?;
            Ok(match (route, kind.as_deref()) {
                (_, Some(k)) if k == wanted => None,
                (Route::UpdateAddItem, None) => invalid(format!(
                    "No request to add item for claim {id} in order change {}",
                    change.id
                )),
                (Route::UpdateAddItem, Some(_)) => {
                    invalid(format!("Action {action} is not adding an item"))
                }
                // A plain `Error` in the validation step.
                _ => Some(unknown_error()),
            })
        }
        Route::ShippingAction => {
            // A `custom_amount: null` reads the action before the validation step.
            if body.get("custom_amount").is_some_and(Value::is_null) {
                return Ok(None);
            }
            let checks = Checks {
                order: false,
                change: true,
            };
            let change = match order_changes::guard(db, &claim.order_id, owner, checks).await? {
                Guard::Passed(Some(change)) => change,
                other => return Ok(refusal(other)),
            };
            let Some(action) = action else {
                return Ok(None);
            };
            let kind = order_changes::action_kind(db, &change.id, action).await?;
            Ok((kind.as_deref() != Some("SHIPPING_ADD")).then(unknown_error))
        }
        Route::Cancel => {
            // `throwIfIsCancelled(orderClaim, "Claim")` comes after the claim's return is read;
            // ported for a claim whose return is there (a claim without one reads the return
            // with no id).
            let Some(return_id) = &claim.return_id else {
                return Ok(None);
            };
            let live: bool = sqlx::query_scalar(
                "select exists (select 1 from \"return\" where id = $1 and deleted_at is null)",
            )
            .bind(return_id)
            .fetch_one(db)
            .await?;
            Ok((live && claim.canceled)
                .then(|| invalid(order_changes::canceled_message("Claim", id)))
                .flatten())
        }
    }
}

/// The answer of a guard that did not pass; `None` (forward) for one that did or was not
/// checked.
fn refusal(guard: Guard) -> Option<Response> {
    match guard {
        Guard::Refused(message) => invalid(message),
        Guard::Unchecked | Guard::Passed(_) => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Routes

/// `GET /admin/claims` is [`list`]; `POST` begins a claim (`beginClaimOrderWorkflow`): only the
/// order's 404 is answered. Its validation step checks `canceled_at`, which its query does not
/// read (`fields: ["id", "status"]`): Medusa begins claims on canceled orders.
pub async fn begin(State(state): State<Shared>, req: Request<Body>) -> Response {
    crate::auth_routes::with_body(state, req, "admin begin claim", |s, p, b| async move {
        let Some(body) = Schema::Begin.body(&p, &b) else {
            return Ok(None);
        };
        let Some(order_id) = body.get("order_id").and_then(Value::as_str) else {
            return Ok(None);
        };
        if !is_id(order_id) || !servable_refusals(&s, &p).await {
            return Ok(None);
        }
        let found: bool = sqlx::query_scalar(
            "select exists (select 1 from \"order\" where id = $1 and deleted_at is null)",
        )
        .bind(order_id)
        .fetch_one(&s.db)
        .await?;
        if !found {
            return Ok(Some(medusa_http::not_found(format!(
                "Order id not found: {order_id}"
            ))));
        }
        let Some(user) = admin_user(&s, &p.headers).await else {
            return Ok(None);
        };
        let text = |k: &str| body.get(k).and_then(Value::as_str);
        let new = Begin {
            order_id,
            owner: Owner::Claim,
            claim_type: text("type"),
            location_id: None,
            metadata: body.get("metadata"),
            created_by: &user.actor_id,
            description: text("description"),
            internal_note: text("internal_note"),
        };
        if order_changes::has_query(&p) {
            return order_changes::begin_refused(&s.db, &new).await;
        }
        Ok(match order_changes::begin_answered(&s, &new).await? {
            Begun::Forward => None,
            Begun::Refused(answer) => Some(answer),
            Begun::Done(claim_id, order) => {
                let node = orders::defaults(RETRIEVE_CONFIG);
                let claim = fetch_claim(&s.db, &claim_id, order_id, &node).await?;
                Some(order_changes::begun_answer(order, claim, "claim", &claim_id))
            }
        })
    })
    .await
}

macro_rules! post_route {
    ($name:ident, $schema:expr, $route:expr) => {
        pub async fn $name(
            State(state): State<Shared>,
            Path(id): Path<String>,
            req: Request<Body>,
        ) -> Response {
            guarded(state, req, id, None, $schema, $route).await
        }
    };
}

post_route!(cancel, Schema::Cancel, Route::Cancel);
/// `POST /admin/claims/:id/claim-items`: [`add_claim_items`], else the refusals.
pub async fn claim_items(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    crate::auth_routes::with_body(state, req, "admin claim items", move |s, p, b| async move {
        match add_claim_items(&s, &p, &b, &id).await? {
            Some(res) => Ok(Some(res)),
            None => refuse(&s, &p, &b, &id, None, Schema::ClaimItems, Route::Guarded).await,
        }
    })
    .await
}
/// `POST /admin/claims/:id/inbound/items`: [`claim_inbound`], else the refusals.
pub async fn inbound_items(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    crate::auth_routes::with_body(state, req, "admin claim inbound items", move |s, p, b| async move {
        match claim_inbound(&s, &p, &b, &id).await? {
            Some(res) => Ok(Some(res)),
            None => refuse(&s, &p, &b, &id, None, Schema::ReturnItems, Route::InboundItems).await,
        }
    })
    .await
}
post_route!(outbound_items, Schema::AddItems, Route::Guarded);
post_route!(inbound_shipping, Schema::Shipping, Route::Shipping);
post_route!(outbound_shipping, Schema::Shipping, Route::Shipping);

/// An `:action_id` route: its POST and DELETE.
async fn action_route(
    state: Shared,
    (id, action): (String, String),
    req: Request<Body>,
    post: (Schema, Route),
    delete: Route,
) -> Response {
    let (schema, route) = if req.method() == Method::POST {
        post
    } else if req.method() == Method::DELETE {
        (Schema::Empty, delete)
    } else {
        return state.upstream.forward(req).await;
    };
    guarded(state, req, id, Some(action), schema, route).await
}

// ported: POST, DELETE
pub async fn claim_item_action(
    State(state): State<Shared>,
    Path((id, action)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let delete = req.method() == Method::DELETE;
    if !delete && req.method() != Method::POST {
        return state.upstream.forward(req).await;
    }
    let schema = if delete {
        Schema::Empty
    } else {
        Schema::ItemAction
    };
    crate::auth_routes::with_body(state, req, "admin claim item action", move |s, p, b| async move {
        match change_claim_item(&s, &p, &b, &id, &action, delete).await? {
            Some(res) => Ok(Some(res)),
            None => refuse(&s, &p, &b, &id, Some(&action), schema, Route::ClaimItemAction).await,
        }
    })
    .await
}

// ported: POST, DELETE
pub async fn outbound_item_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let post = (Schema::ItemAction, Route::UpdateAddItem);
    action_route(state, ids, req, post, Route::RemoveAddItem).await
}

/// `POST` reads the claim then updates a return item (`updateRequestItemReturnWorkflow`): only
/// the claim's 404. `DELETE` reads the claim without `throwIfKeyNotFound`: a missing claim is a
/// 500.
// ported: POST, DELETE
pub async fn inbound_item_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let post = (Schema::ItemAction, Route::NotFoundOnly);
    action_route(state, ids, req, post, Route::RemoveInboundItem).await
}

/// `POST` updates the claim's return shipping method (`updateReturnShippingMethodWorkflow`): only
/// the claim's 404. `DELETE` is `removeClaimShippingMethodWorkflow`, as on the outbound route.
// ported: POST, DELETE
pub async fn inbound_shipping_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let post = (Schema::ShippingAction, Route::NotFoundOnly);
    action_route(state, ids, req, post, Route::ShippingAction).await
}

// ported: POST, DELETE
pub async fn outbound_shipping_action(
    State(state): State<Shared>,
    Path(ids): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let post = (Schema::ShippingAction, Route::ShippingAction);
    action_route(state, ids, req, post, Route::ShippingAction).await
}

/// `POST /admin/claims/:id/request` (`confirmClaimRequestWorkflow`: [`confirm_request`], else
/// its refusals) and `DELETE` (`cancelBeginOrderClaimWorkflow`).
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
            "admin confirm claim request",
            move |s, p, b| async move {
                match confirm_request(&s, &p, &b, &id).await? {
                    Some(res) => Ok(Some(res)),
                    None => refuse(&s, &p, &b, &id, None, Schema::Any, Route::Guarded).await,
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
        "admin cancel claim request",
        |s, p, b| async move { cancel_request(&s, &p, &b, &id).await },
    )
    .await
}

/// `POST /admin/claims/:id/request` past its refusals ([`order_changes::confirm_claim_request`]),
/// then `{ order_preview, claim, return }`: the claim read again with the route's defaults
/// (`retrieveTransformQueryConfig`), the claim's return with `defaultAdminDetailsReturnFields`
/// (left out when the claim has none). Answered with no query string, for a claim whose change
/// is the order's only active change ([`ready`]) and whose claim and return the readers take now
/// (a return with no refund amount); anything else goes to the refusals, then to Medusa.
async fn confirm_request(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    if Schema::Any.body(parts, body).is_none() {
        return Ok(None);
    }
    let Some(Ready { claim, change }) = ready(state, parts, id).await? else {
        return Ok(None);
    };
    let Some(user) = admin_user(state, &parts.headers).await else {
        return Ok(None);
    };
    let db = &state.db;
    let node = orders::defaults(RETRIEVE_CONFIG);
    if fetch_claim(db, id, &claim.order_id, &node).await?.is_none() {
        return Ok(None);
    }
    if let Some(return_id) = &claim.return_id {
        let fresh: bool = sqlx::query_scalar(
            "select refund_amount is null from \"return\" where id = $1 and deleted_at is null",
        )
        .bind(return_id)
        .fetch_optional(db)
        .await?
        .unwrap_or(false);
        if !fresh {
            return Ok(None);
        }
    }
    let done = order_changes::confirm_claim_request(
        state,
        id,
        claim.return_id.as_deref(),
        &change,
        &user.actor_id,
    )
    .await?;
    let preview = match done {
        None => return Ok(None),
        Some(order_changes::ClaimConfirmed::Refused(message)) => return Ok(invalid(message)),
        Some(order_changes::ClaimConfirmed::Done(preview)) => preview,
    };
    let answer = fetch_claim(db, id, &claim.order_id, &node).await?;
    let ret = match &claim.return_id {
        None => Some(None),
        Some(return_id) => super::returns::fetch_checked_return(
            db,
            return_id,
            &claim.order_id,
            &orders::defaults(super::returns::RETRIEVE_CONFIG),
        )
        .await?
        .map(Some),
    };
    Ok(Some(
        answer
            .zip(ret)
            .and_then(|(c, r)| {
                let mut out = Map::new();
                out.insert("order_preview".into(), Value::Object(preview));
                out.insert("claim".into(), c);
                if let Some(r) = r {
                    out.insert("return".into(), r);
                }
                reply(StatusCode::OK, Value::Object(out))
            })
            .unwrap_or_else(|| {
                eprintln!("rustdusa: claim {id} confirmed, but its answer was declined");
                unknown_error()
            }),
    ))
}

/// `cancelBeginOrderClaimWorkflow`: the claim, its order and its active change are read and
/// checked (the order canceled, the claim canceled, no active change), then, in parallel, the
/// claim's return, the claim and the change are soft-deleted (the change's actions by cascade)
/// and the shipping methods its `SHIPPING_ADD` actions added are deleted. Answer `{ id, object:
/// "claim", deleted: true }`.
///
/// Ported for a claim with no return, no items, shipping methods or transactions, whose change
/// holds no shipping method and no deleted action (a begun claim with claimed or added items, as
/// the admin cancels it before confirming); anything else goes to Medusa. With no return,
/// `deleteReturnsStep([undefined])` deletes nothing.
async fn cancel_request(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    if !is_id(id) || Schema::Empty.body(parts, body).is_none() || !servable(state, parts).await {
        return Ok(None);
    }
    let db = &state.db;
    let Some(claim) = find_claim(db, id).await? else {
        return Ok(Some(missing_claim(id)));
    };
    let checks = Checks {
        order: true,
        change: true,
    };
    let change = match order_changes::guard(db, &claim.order_id, (Owner::Claim, id, claim.canceled), checks)
        .await?
    {
        Guard::Passed(Some(change)) => change,
        other => return Ok(refusal(other)),
    };
    if claim.return_id.is_some() {
        return Ok(None);
    }
    let plain: bool = sqlx::query_scalar(
        "select not exists (select 1 from order_change_action where order_change_id = $1 \
           and (action = 'SHIPPING_ADD' or deleted_at is not null)) \
         and not exists (select 1 from order_claim_item where claim_id = $2) \
         and not exists (select 1 from order_shipping where claim_id = $2) \
         and not exists (select 1 from order_transaction where claim_id = $2)",
    )
    .bind(&change.id)
    .bind(id)
    .fetch_one(db)
    .await?;
    if !plain {
        return Ok(None);
    }
    let at = super::writes::now();
    let mut tx = db.begin().await?;
    let deleted = sqlx::query(
        "update order_claim set deleted_at = $2, updated_at = $2 \
         where id = $1 and deleted_at is null and return_id is null",
    )
    .bind(id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let change_deleted = sqlx::query(
        "update order_change set deleted_at = $2, updated_at = $2 where id = $1 and deleted_at is null",
    )
    .bind(&change.id)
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
    .bind(&change.id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "order.order-claim.deleted",
        ("order", "order_claim", "deleted"),
        id,
    );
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
        .publish(events, &format!("claim {id} request canceled"))
        .await;
    Ok(Some(super::writes::deleted(id, "claim")))
}

// ---------------------------------------------------------------------------------------------
// Claim items: `WRITE_OFF_ITEM` actions and the preview

/// One item of `POST /:id/claim-items` this port writes: a whole quantity, an optional reason and
/// note (no description, no metadata).
struct ClaimItem {
    id: String,
    quantity: i64,
    reason: Option<String>,
    internal_note: Option<String>,
}

fn claim_items_of(body: &Map<String, Value>) -> Option<Vec<ClaimItem>> {
    let mut out = Vec::new();
    for item in body.get("items")?.as_array()? {
        let item = item.as_object()?;
        if item.contains_key("description") || item.contains_key("metadata") {
            return None;
        }
        let id = item.get("id")?.as_str()?;
        if !is_id(id) {
            return None;
        }
        let text = |k: &str| match item.get(k) {
            None => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        };
        out.push(ClaimItem {
            id: id.to_owned(),
            quantity: order_changes::whole(item.get("quantity")?)?,
            reason: text("reason")?,
            internal_note: text("internal_note")?,
        });
    }
    (!out.is_empty()).then_some(out)
}

/// A claim whose writes this port answers in full: the claim and its active change past the
/// guard (the order and the claim not canceled, one active change of the claim, not closed),
/// that change being the order's only active change (the preview reads the order's).
struct Ready {
    claim: Claim,
    change: order_changes::Change,
}

async fn ready(state: &Shared, parts: &Parts, id: &str) -> Result<Option<Ready>, sqlx::Error> {
    if state.events.is_none() || !is_id(id) || !servable(state, parts).await {
        return Ok(None);
    }
    let db = &state.db;
    let Some(claim) = find_claim(db, id).await? else {
        return Ok(None);
    };
    let both = Checks {
        order: true,
        change: true,
    };
    let owned = match order_changes::guard(db, &claim.order_id, (Owner::Claim, id, claim.canceled), both)
        .await?
    {
        Guard::Passed(Some(change)) if !change.closed => change,
        _ => return Ok(None),
    };
    let Some(change) = order_changes::active(db, &claim.order_id).await? else {
        return Ok(None);
    };
    Ok((change.id == owned.id).then_some(Ready { claim, change }))
}

/// The answer of the claim item routes: `{ order_preview, claim }`, read after the write; Medusa's
/// 500 should a reader decline now (both were checked before writing).
async fn preview_answer(db: &sqlx::PgPool, id: &str, order_id: &str) -> Result<Response, sqlx::Error> {
    let preview = order_changes::preview(db, order_id).await?;
    let claim = fetch_claim(db, id, order_id, &orders::defaults(RETRIEVE_CONFIG)).await?;
    Ok(preview
        .zip(claim)
        .and_then(|(p, c)| reply(StatusCode::OK, json!({ "order_preview": p, "claim": c })))
        .unwrap_or_else(|| {
            eprintln!("rustdusa: claim {id} changed, but its answer was declined");
            unknown_error()
        }))
}

/// `POST /admin/claims/:id/claim-items` (`orderClaimItemWorkflow`): one `WRITE_OFF_ITEM` per item
/// (`reference` the claim, details `reference_id`, `reason`, `quantity`), each
/// `order.order-change-action.created`, then the preview. The action's `validate` runs only in
/// the preview, after Medusa wrote it (its compensation deletes the row, the `ordering` sequence
/// spent): a body whose actions would not validate goes to Medusa before anything is written.
/// With no promotion on the order, `computeAdjustmentsForPreviewWorkflow` writes nothing.
async fn add_claim_items(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(items) = Schema::ClaimItems
        .body(parts, body)
        .and_then(|b| claim_items_of(&b))
    else {
        return Ok(None);
    };
    let Some(Ready { claim, change }) = ready(state, parts, id).await? else {
        return Ok(None);
    };
    let db = &state.db;
    let new: Vec<OwnedAction> = items
        .iter()
        .map(|item| {
            let mut details = Map::new();
            details.insert("reference_id".into(), json!(item.id));
            if let Some(reason) = &item.reason {
                details.insert("reason".into(), json!(reason));
            }
            details.insert("quantity".into(), json!(item.quantity));
            OwnedAction {
                change: &change,
                owner: (Owner::Claim, id),
                return_id: None,
                reference: ("order_claim", id),
                action: "WRITE_OFF_ITEM",
                details: Value::Object(details),
                internal_note: item.internal_note.as_deref(),
            }
        })
        .collect();
    let mut actions = order_changes::live_actions(db, &change.id).await?;
    actions.extend(new.iter().map(OwnedAction::pending));
    if order_changes::preview_with(db, &claim.order_id, &change, &actions)
        .await?
        .is_none()
        || fetch_claim(db, id, &claim.order_id, &orders::defaults(RETRIEVE_CONFIG))
            .await?
            .is_none()
    {
        return Ok(None);
    }
    let at = super::writes::now();
    let mut tx = db.begin().await?;
    let mut ids = Vec::new();
    for action in &new {
        ids.push(order_changes::add_owned_action(&mut tx, action, at).await?);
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
    let events = state.events.as_ref().expect("checked by ready");
    published
        .publish(events, &format!("claim {id} items claimed"))
        .await;
    Ok(Some(preview_answer(db, id, &claim.order_id).await?))
}

/// `POST /admin/claims/:id/claim-items/:action_id` (`updateClaimItemWorkflow`: the action's
/// `details` merged with `{ quantity }`, its `internal_note` set) and `DELETE`
/// (`removeItemClaimActionWorkflow`: the action soft-deleted; with no shipping method on the
/// change `refreshClaimShippingWorkflow` changes nothing), each with its module event, then the
/// preview. Answered for an update with an `internal_note` (and maybe a whole `quantity`; no
/// reason, no metadata), when the action is one of the change's `WRITE_OFF_ITEM`s and the
/// change holds no shipping method. A missing or other action is the refusal's 500.
async fn change_claim_item(
    state: &Shared,
    parts: &Parts,
    body: &Bytes,
    id: &str,
    action_id: &str,
    delete: bool,
) -> Answer {
    let update = if delete {
        if Schema::Empty.body(parts, body).is_none() {
            return Ok(None);
        }
        None
    } else {
        let Some(body) = Schema::ItemAction.body(parts, body) else {
            return Ok(None);
        };
        if body.contains_key("reason_id") || body.contains_key("metadata") {
            return Ok(None);
        }
        let Some(Value::String(note)) = body.get("internal_note") else {
            return Ok(None);
        };
        let quantity = match body.get("quantity") {
            None => None,
            Some(v) => match order_changes::whole(v) {
                Some(q) => Some(q),
                None => return Ok(None),
            },
        };
        Some((quantity, note.clone()))
    };
    if !is_id(action_id) {
        return Ok(None);
    }
    let Some(Ready { claim, change }) = ready(state, parts, id).await? else {
        return Ok(None);
    };
    let db = &state.db;
    let mut actions = order_changes::live_actions(db, &change.id).await?;
    if actions
        .iter()
        .any(|a| a.get("action").and_then(Value::as_str) == Some("SHIPPING_ADD"))
    {
        return Ok(None);
    }
    let Some(index) = actions.iter().position(|a| {
        a.get("id").and_then(Value::as_str) == Some(action_id)
            && a.get("action").and_then(Value::as_str) == Some("WRITE_OFF_ITEM")
    }) else {
        return Ok(None);
    };
    let details = match &update {
        None => {
            actions.remove(index);
            None
        }
        Some((quantity, note)) => {
            let Some(action) = actions[index].as_object_mut() else {
                return Ok(None);
            };
            let Some(Value::Object(mut details)) = action.get("details").cloned() else {
                return Ok(None);
            };
            if let Some(q) = quantity {
                details.insert("quantity".into(), json!(q));
            }
            action.insert("details".into(), Value::Object(details.clone()));
            action.insert("internal_note".into(), json!(note));
            Some(Value::Object(details))
        }
    };
    if order_changes::preview_with(db, &claim.order_id, &change, &actions)
        .await?
        .is_none()
        || fetch_claim(db, id, &claim.order_id, &orders::defaults(RETRIEVE_CONFIG))
            .await?
            .is_none()
    {
        return Ok(None);
    }
    let at = super::writes::now();
    let mut tx = db.begin().await?;
    let written = match (&update, &details) {
        (Some((_, note)), Some(details)) => {
            sqlx::query(
                "update order_change_action set details = $2, internal_note = $3, updated_at = $4 \
                 where id = $1 and deleted_at is null",
            )
            .bind(action_id)
            .bind(details)
            .bind(note)
            .bind(at)
            .execute(&mut *tx)
            .await?
        }
        _ => {
            sqlx::query(
                "update order_change_action set deleted_at = $2, updated_at = $2 \
                 where id = $1 and deleted_at is null",
            )
            .bind(action_id)
            .bind(at)
            .execute(&mut *tx)
            .await?
        }
    };
    if written.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(None);
    }
    tx.commit().await?;
    let mut published = Published::new();
    let (name, verb) = if update.is_some() {
        ("order.order-change-action.updated", "updated")
    } else {
        ("order.order-change-action.deleted", "deleted")
    };
    published.module(name, ("order", "order_change_action", verb), action_id);
    let events = state.events.as_ref().expect("checked by ready");
    published
        .publish(events, &format!("claim {id} action {action_id} changed"))
        .await;
    Ok(Some(preview_answer(db, id, &claim.order_id).await?))
}

/// `POST /admin/claims/:id/inbound/items` (`orderClaimRequestItemReturnWorkflow`) for a claim with
/// no return yet: [`order_changes::request_inbound`], then `{ order_preview, return }` (the return
/// with the retrieve defaults, `defaultAdminDetailsReturnFields`).
async fn claim_inbound(state: &Shared, parts: &Parts, body: &Bytes, id: &str) -> Answer {
    let Some(items) = Schema::ReturnItems
        .body(parts, body)
        .and_then(|b| order_changes::inbound_items_of(&b))
    else {
        return Ok(None);
    };
    if items.iter().any(|i| !is_id(&i.id)) {
        return Ok(None);
    }
    let Some(Ready { claim, change }) = ready(state, parts, id).await? else {
        return Ok(None);
    };
    if claim.return_id.is_some() {
        return Ok(None);
    }
    let db = &state.db;
    let Some(return_id) =
        order_changes::request_inbound(state, (Owner::Claim, id), &change, &items).await?
    else {
        return Ok(None);
    };
    Ok(Some(
        super::returns::inbound_answer(db, &return_id, &claim.order_id).await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_as_the_validators_take_them() {
        let ok = |schema: Schema, v: Value| matches(v.as_object().unwrap(), schema.spec());
        assert!(ok(
            Schema::Begin,
            json!({"type": "refund", "order_id": "order_1", "reason_id": null, "metadata": null})
        ));
        assert!(!ok(Schema::Begin, json!({"type": "swap", "order_id": "o"})));
        assert!(!ok(Schema::Begin, json!({"order_id": "o"})));
        assert!(!ok(
            Schema::Begin,
            json!({"type": "refund", "order_id": "o", "refund_amount": 1})
        ));
        assert!(ok(
            Schema::ClaimItems,
            json!({"items": [{"id": "a", "quantity": 1, "reason": "other", "metadata": null}]})
        ));
        assert!(!ok(
            Schema::ClaimItems,
            json!({"items": [{"id": "a", "quantity": 1, "reason": "broken"}]})
        ));
        assert!(!ok(
            Schema::ReturnItems,
            json!({"items": [{"id": "a", "quantity": 1, "metadata": null}]})
        ));
        assert!(ok(
            Schema::AddItems,
            json!({"items": [{"variant_id": "v", "quantity": 1, "unit_price": 5}]})
        ));
        assert!(ok(Schema::ShippingAction, json!({"custom_amount": null})));
        assert!(!ok(Schema::Shipping, json!({"custom_amount": 5})));
        assert!(ok(Schema::Cancel, json!({})));
    }

    #[test]
    fn reads_take_columns_and_star_items() {
        let tree =
            |f: &[&str]| crate::fields::tree(&f.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(retrievable(&tree(&[
            "id",
            "type",
            "additional_items.*",
            "claim_items.*",
            "claim_items.reason.*"
        ])));
        assert!(retrievable(&tree(&["id"])));
        assert!(!retrievable(&tree(&["*"])));
        assert!(!retrievable(&tree(&["id", "claim_items.id"])));
        assert!(!retrievable(&tree(&["id", "order.*"])));
        assert!(!retrievable(&tree(&["id", "additional_items.*", "additional_items.reason.*"])));
        assert!(!own_columns(&tree(&["id", "metadata"])));
    }
}
