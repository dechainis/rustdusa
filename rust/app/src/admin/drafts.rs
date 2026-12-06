//! Draft orders past their refusals (`@medusajs/medusa/dist/api/admin/draft-orders` and
//! `core-flows/dist/draft-order`), and the zod schemas of the draft order and order update
//! routes. See `rust/research/drafts.md`.
//!
//! - [`zod`]: the body validation of `validateAndTransformBody` for the nested schemas these
//!   routes use (addresses, item lists with a refinement), so that their 400s are answered here.
//! - [`update_draft`]: the success of `POST /admin/draft-orders/:id` (`updateDraftOrderWorkflow`)
//!   for one of `email`, `metadata`, `customer_id` or `sales_channel_id`.
//! - [`convert_draft`]: the success of `POST /admin/draft-orders/:id/convert-to-order`
//!   (`convertDraftOrderWorkflow`) for a draft with no item and no shipping method.
//!
//! What stays Medusa's, and why, is in the research note: creating a draft
//! (`createOrderWorkflow`), addresses and `locale` in an update, converting a draft with items
//! (tax lines and reservations), and the success of the edit routes whose preview needs
//! actions the shared order change core does not build yet.

use super::{
    admin_user,
    order_lifecycle::{self, PropertyChange},
    writes::{Published, now},
};
use crate::{
    Shared,
    fields::Node,
    locking, order_changes,
    store::{
        is_id,
        orders::{self, Mode, Shape},
        reply,
    },
};
use axum::{
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

/// A flat or nested zod object schema as `validateAndTransformBody` runs it (`zodValidator`): the
/// top level made strict, nested objects as their own schema says, every issue in the order zod
/// finds it (the shape's keys in order, a strict object's unknown keys last), at most three,
/// joined by `; ` after `Invalid request: ` (`formatError`). Only the issues whose messages are
/// certain are written; anything else is [`Check::Unknown`] and the request goes to Medusa.
pub(crate) mod zod {
    use serde_json::{Map, Value};

    #[derive(Clone, Copy)]
    pub enum Ty {
        /// `z.string()`.
        Str,
        /// `z.number()`.
        Num,
        /// `z.boolean()`.
        Bool,
        /// `z.record(z.string(), z.unknown())`.
        Record,
        /// `z.array(z.string())`.
        StrArray,
        /// A nested `z.object`, strict (`.strict()`, unknown keys an issue) or not (stripped).
        Object(&'static [F], bool),
        /// `z.array(z.object(...))` (each object not strict), with an optional refinement.
        Objects(&'static [F], Option<Refine>),
    }

    /// The refinements these schemas use.
    #[derive(Clone, Copy)]
    pub enum Refine {
        /// `AdminAddDraftOrderItems`: every item with a `variant_id` or a `title`.
        VariantOrTitle,
    }

    #[derive(Clone, Copy, PartialEq)]
    pub enum Opt {
        Required,
        /// `.optional()`.
        Optional,
        /// `.nullish()` (or `.nullable().optional()`).
        Nullish,
    }

    pub struct F {
        pub name: &'static str,
        pub ty: Ty,
        pub opt: Opt,
    }

    pub const fn req(name: &'static str, ty: Ty) -> F {
        F {
            name,
            ty,
            opt: Opt::Required,
        }
    }
    pub const fn opt(name: &'static str, ty: Ty) -> F {
        F {
            name,
            ty,
            opt: Opt::Optional,
        }
    }
    pub const fn nullish(name: &'static str, ty: Ty) -> F {
        F {
            name,
            ty,
            opt: Opt::Nullish,
        }
    }

    #[derive(Debug, PartialEq)]
    pub enum Check {
        Valid,
        /// The 400's message, `Invalid request: ...`.
        Invalid(String),
        Unknown,
    }

    /// How a template literal prints a received value, for the values written here.
    fn printed(v: &Value) -> Option<String> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Null => Some("null".into()),
            Value::Object(_) => Some("[object Object]".into()),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    return (i.unsigned_abs() <= 1 << 53).then(|| i.to_string());
                }
                let f = n.as_f64()?;
                (f.fract() != 0.0 && f.abs() >= 1e-6 && f.abs() < 1e21).then(|| f.to_string())
            }
            Value::Array(_) => None,
        }
    }

    fn path_of(path: &[String], last: &str) -> String {
        path.iter()
            .map(String::as_str)
            .chain([last])
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// A wrong type. `formatInvalidType` reads the received value from the body by the issue's
    /// path with `isObject` at each level, which an array fails: below an array the value reads
    /// as missing and the issue is written as a required field (recorded: `items, 1, title`,
    /// `promo_codes, 0`).
    fn wrong(expected: &str, path: &str, v: &Value, in_array: bool) -> Option<String> {
        if in_array {
            return Some(format!("Field '{path}' is required"));
        }
        Some(format!(
            "Expected type: '{expected}' for field '{path}', got: '{}'",
            printed(v)?
        ))
    }

    /// The issues of one object, in zod's order; `None` when one of them is not written here.
    fn object(
        body: &Map<String, Value>,
        spec: &[F],
        strict: bool,
        path: &[String],
        in_array: bool,
        issues: &mut Vec<String>,
    ) -> Option<()> {
        for field in spec {
            let at = path_of(path, field.name);
            let v = match body.get(field.name) {
                None => {
                    if field.opt == Opt::Required {
                        issues.push(format!("Field '{at}' is required"));
                    }
                    continue;
                }
                Some(Value::Null) if field.opt == Opt::Nullish => continue,
                Some(v) => v,
            };
            let mut inner = path.to_vec();
            inner.push(field.name.to_owned());
            match field.ty {
                Ty::Str if !v.is_string() => issues.push(wrong("string", &at, v, in_array)?),
                Ty::Num if !v.is_number() => issues.push(wrong("number", &at, v, in_array)?),
                Ty::Bool if !v.is_boolean() => issues.push(wrong("boolean", &at, v, in_array)?),
                Ty::Record if !v.is_object() => issues.push(wrong("record", &at, v, in_array)?),
                Ty::Str | Ty::Num | Ty::Bool | Ty::Record => {}
                Ty::StrArray => {
                    for (i, s) in v.as_array()?.iter().enumerate() {
                        if !s.is_string() {
                            issues.push(wrong("string", &path_of(&inner, &i.to_string()), s, true)?);
                        }
                    }
                }
                Ty::Object(spec, strict) => object(v.as_object()?, spec, strict, &inner, in_array, issues)?,
                Ty::Objects(spec, refine) => {
                    let before = issues.len();
                    let list = v.as_array()?;
                    for (i, item) in list.iter().enumerate() {
                        let mut at_item = inner.clone();
                        at_item.push(i.to_string());
                        object(item.as_object()?, spec, false, &at_item, true, issues)?;
                    }
                    if issues.len() == before
                        && let Some(Refine::VariantOrTitle) = refine
                        && !list.iter().all(|item| {
                            ["variant_id", "title"].iter().any(|k| {
                                item.get(*k)
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| !s.is_empty())
                            })
                        })
                    {
                        issues.push("Items must have either a variant_id or a title".into());
                    }
                }
            }
        }
        if strict {
            let unknown: Vec<&str> = body
                .keys()
                .map(String::as_str)
                .filter(|k| !spec.iter().any(|f| f.name == *k))
                .collect();
            if !unknown.is_empty() {
                issues.push(format!("Unrecognized fields: '{}'", unknown.join(", ")));
            }
        }
        Some(())
    }

    /// `zodValidator(schema, body)` for a body object (the top level is made strict).
    pub fn check(body: &Map<String, Value>, spec: &[F]) -> Check {
        let mut issues = Vec::new();
        if object(body, spec, true, &[], false, &mut issues).is_none() {
            return Check::Unknown;
        }
        if issues.is_empty() {
            return Check::Valid;
        }
        issues.truncate(3);
        Check::Invalid(format!("Invalid request: {}", issues.join("; ")))
    }

    /// `AddressPayload` (`common-validators`), strict.
    pub const ADDRESS: &[F] = &[
        nullish("first_name", Ty::Str),
        nullish("last_name", Ty::Str),
        nullish("phone", Ty::Str),
        nullish("company", Ty::Str),
        nullish("address_1", Ty::Str),
        nullish("address_2", Ty::Str),
        nullish("city", Ty::Str),
        nullish("country_code", Ty::Str),
        nullish("province", Ty::Str),
        nullish("postal_code", Ty::Str),
        nullish("metadata", Ty::Record),
    ];

    /// `AdminUpdateDraftOrder`.
    pub const UPDATE_DRAFT: &[F] = &[
        opt("email", Ty::Str),
        opt("customer_id", Ty::Str),
        opt("sales_channel_id", Ty::Str),
        opt("shipping_address", Ty::Object(ADDRESS, true)),
        opt("billing_address", Ty::Object(ADDRESS, true)),
        nullish("metadata", Ty::Record),
        opt("locale", Ty::Str),
    ];

    /// `AdminUpdateOrder` (`POST /admin/orders/:id`).
    pub const UPDATE_ORDER: &[F] = &[
        opt("email", Ty::Str),
        opt("shipping_address", Ty::Object(ADDRESS, true)),
        opt("billing_address", Ty::Object(ADDRESS, true)),
        nullish("locale", Ty::Str),
        nullish("metadata", Ty::Record),
    ];

    /// `AdminCompleteOrder`: `WithAdditionalData(z.object({}))`.
    pub const COMPLETE_ORDER: &[F] = &[opt("additional_data", Ty::Record)];

    /// `AdminUpdateDraftOrderItem`.
    pub const UPDATE_ITEM: &[F] = &[
        req("quantity", Ty::Num),
        nullish("unit_price", Ty::Num),
        nullish("compare_at_unit_price", Ty::Num),
        opt("internal_note", Ty::Str),
        nullish("metadata", Ty::Record),
    ];

    /// `AdminUpdateDraftOrderActionItem`.
    pub const ACTION_ITEM: &[F] = &[
        req("quantity", Ty::Num),
        nullish("unit_price", Ty::Num),
        nullish("compare_at_unit_price", Ty::Num),
        opt("internal_note", Ty::Str),
    ];

    const NEW_ITEM: &[F] = &[
        opt("variant_id", Ty::Str),
        opt("title", Ty::Str),
        req("quantity", Ty::Num),
        nullish("unit_price", Ty::Num),
        nullish("compare_at_unit_price", Ty::Num),
        nullish("internal_note", Ty::Str),
        opt("allow_backorder", Ty::Bool),
        opt("metadata", Ty::Record),
    ];

    /// `AdminAddDraftOrderItems`.
    pub const ADD_ITEMS: &[F] = &[req(
        "items",
        Ty::Objects(NEW_ITEM, Some(Refine::VariantOrTitle)),
    )];

    /// `AdminAddDraftOrderPromotions` and `AdminRemoveDraftOrderPromotions`.
    pub const PROMO_CODES: &[F] = &[req("promo_codes", Ty::StrArray)];

    /// `AdminAddDraftOrderShippingMethod`.
    pub const ADD_SHIPPING: &[F] = &[
        req("shipping_option_id", Ty::Str),
        opt("custom_amount", Ty::Num),
        opt("description", Ty::Str),
        opt("internal_note", Ty::Str),
        opt("metadata", Ty::Record),
    ];

    /// `AdminUpdateDraftOrderActionShippingMethod`.
    pub const ACTION_SHIPPING: &[F] = &[
        req("shipping_option_id", Ty::Str),
        nullish("custom_amount", Ty::Num),
        nullish("description", Ty::Str),
        nullish("internal_note", Ty::Str),
        nullish("metadata", Ty::Record),
    ];

    /// `AdminUpdateDraftOrderShippingMethod`.
    pub const UPDATE_SHIPPING: &[F] = &[
        opt("shipping_option_id", Ty::Str),
        opt("custom_amount", Ty::Num),
        nullish("internal_note", Ty::Str),
    ];

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        fn run(body: Value, spec: &[F]) -> Check {
            let Value::Object(body) = body else { panic!() };
            check(&body, spec)
        }

        fn invalid(m: &str) -> Check {
            Check::Invalid(format!("Invalid request: {m}"))
        }

        #[test]
        fn issues_as_recorded() {
            assert_eq!(
                run(json!({"status": "pending"}), UPDATE_DRAFT),
                invalid("Unrecognized fields: 'status'")
            );
            assert_eq!(
                run(json!({"items": [{"quantity": 1}]}), ADD_ITEMS),
                invalid("Items must have either a variant_id or a title")
            );
            assert_eq!(
                run(json!({"unit_price": 2}), ACTION_ITEM),
                invalid("Field 'quantity' is required")
            );
            assert_eq!(
                run(json!({"quantity": 1, "internal_note": null}), UPDATE_ITEM),
                invalid("Expected type: 'string' for field 'internal_note', got: 'null'")
            );
            assert_eq!(
                run(json!({}), PROMO_CODES),
                invalid("Field 'promo_codes' is required")
            );
            assert_eq!(
                run(json!({"custom_amount": 2}), ADD_SHIPPING),
                invalid("Field 'shipping_option_id' is required")
            );
            assert_eq!(
                run(json!({"note": "x"}), UPDATE_ORDER),
                invalid("Unrecognized fields: 'note'")
            );
            assert_eq!(
                run(json!({"shipping_address": {"city": "Lima"}}), UPDATE_DRAFT),
                Check::Valid
            );
        }

        #[test]
        fn nested_paths_and_order() {
            assert_eq!(
                run(
                    json!({"items": [{"title": "a"}, {"title": 1, "quantity": 1}], "x": 1}),
                    ADD_ITEMS
                ),
                invalid(
                    "Field 'items, 0, quantity' is required; Field 'items, 1, title' is \
                     required; Unrecognized fields: 'x'"
                )
            );
            assert_eq!(
                run(
                    json!({"shipping_address": {"city": 2, "zip": "1"}, "email": 1}),
                    UPDATE_ORDER
                ),
                invalid(
                    "Expected type: 'string' for field 'email', got: '1'; Expected type: \
                     'string' for field 'shipping_address, city', got: '2'; Unrecognized \
                     fields: 'zip'"
                )
            );
            assert_eq!(
                run(json!({"metadata": 1}), UPDATE_ORDER),
                invalid("Expected type: 'record' for field 'metadata', got: '1'")
            );
            assert_eq!(
                run(json!({"promo_codes": [1]}), PROMO_CODES),
                invalid("Field 'promo_codes, 0' is required")
            );
            // An array where an object or a string is expected is not written here.
            assert_eq!(run(json!({"items": {}}), ADD_ITEMS), Check::Unknown);
            assert_eq!(run(json!({"quantity": [1]}), UPDATE_ITEM), Check::Unknown);
        }
    }
}

/// The body as `validateAndTransformBody` sees it: an empty body is `{}`, else a JSON object
/// sent as JSON. `None` for anything else (Medusa's parser answers it).
pub(crate) fn body_object(parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
    if body.is_empty() {
        return Some(Map::new());
    }
    if !crate::auth_routes::is_json(&parts.headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// What [`zod::check`] gives a route: go on with the body, answer its 400, or decline.
pub(crate) enum Validated {
    Body(Map<String, Value>),
    Answer(Response),
    Decline,
}

pub(crate) fn validate(parts: &Parts, body: &[u8], spec: &[zod::F]) -> Validated {
    let Some(object) = body_object(parts, body) else {
        return Validated::Decline;
    };
    match zod::check(&object, spec) {
        zod::Check::Valid => Validated::Body(object),
        zod::Check::Invalid(message) => {
            Validated::Answer(super::writes::error(400, "invalid_data", message))
        }
        zod::Check::Unknown => Validated::Decline,
    }
}

/// Medusa's answer to a plain `Error` thrown in a workflow.
pub(crate) fn unknown_error() -> Response {
    crate::medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({
            "code": "unknown_error",
            "type": "unknown_error",
            "message": "An unknown error occurred.",
        }),
    )
}

/// The query of the routes that run `validateAndTransformQuery(createSelectParams())` with the
/// draft retrieve config: none, or `fields` alone that the order reader takes.
pub(crate) fn select_node(parts: &Parts) -> Option<Node> {
    let mut q = crate::store::plain_query(parts.uri.query())?;
    let node = crate::store::take_fields(&mut q, super::draft_orders::RETRIEVE_CONFIG);
    (q.is_empty()
        && Shape::of(
            &node,
            &orders::defaults(super::draft_orders::RETRIEVE_CONFIG),
        )
        .is_some())
    .then_some(node)
}

/// The order a draft write answers with: `query.graph` of the order with the request's fields.
async fn graph_order(state: &Shared, id: &str, node: &Node) -> Result<Option<Value>, sqlx::Error> {
    let Some(shape) = Shape::of(
        node,
        &orders::defaults(super::draft_orders::RETRIEVE_CONFIG),
    ) else {
        return Ok(None);
    };
    Ok(orders::read(&state.db, id, shape, Mode::Graph, true)
        .await?
        .map(Value::Object))
}

/// `{ <key>: <order> }` read once the write committed; a reader that declines now is a 500.
async fn answer_after_write(state: &Shared, id: &str, node: &Node, key: &str) -> Response {
    match graph_order(state, id, node).await {
        Ok(Some(order)) => reply(StatusCode::OK, json!({ key: order })).unwrap_or_else(|| {
            eprintln!(
                "rustdusa: draft order {id} written, but its answer has numbers JS prints otherwise"
            );
            unknown_error()
        }),
        Ok(None) => {
            eprintln!("rustdusa: draft order {id} written, but its answer declined");
            unknown_error()
        }
        Err(err) => {
            eprintln!("rustdusa: draft order {id} written, but its answer failed: {err}");
            unknown_error()
        }
    }
}

/// The columns the draft writes read.
struct DraftRow {
    status: String,
    is_draft_order: bool,
    email: Option<String>,
    customer_id: Option<String>,
    sales_channel_id: Option<String>,
    metadata: Option<Value>,
    version: i32,
}

async fn draft_row(db: &sqlx::PgPool, id: &str) -> Result<Option<DraftRow>, sqlx::Error> {
    let row = sqlx::query(
        "select status::text as status, is_draft_order, email, customer_id, sales_channel_id, \
           metadata, version from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| DraftRow {
        status: r.get("status"),
        is_draft_order: r.get("is_draft_order"),
        email: r.get("email"),
        customer_id: r.get("customer_id"),
        sales_channel_id: r.get("sales_channel_id"),
        metadata: r
            .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
            .map(|j| j.0),
        version: r.get("version"),
    }))
}

/// The admin user's id, with Medusa's bus and no cookie (the query is the caller's).
async fn actor(state: &Shared, parts: &Parts) -> Option<String> {
    state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    admin_user(state, &parts.headers).await.map(|u| u.actor_id)
}

/// A string column an update sets: a string Postgres stores, not empty (an empty one is skipped
/// by the change list's `if (input.x)` but still written by the module: not checked).
fn plain_string(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .map(str::to_owned)
}

/// `updateDraftOrderWorkflow` for a body of `email`, `metadata` (a non-empty object),
/// `customer_id` or `sales_channel_id` (one property: several changes get unstable orderings), different from the stored value, on a `draft`
/// with no active change: `updateOrders` (the metadata merged), one confirmed `update_order`
/// change per property in the workflow's order (customer, email, sales channel, metadata; `new`
/// the updated order's value), `order.updated`, then the preview (read and dropped: the route
/// answers `query.graph` with the request's fields). Called after the body validated and the
/// refusals ran; `None` declines.
pub(crate) async fn update_draft(
    state: &Shared,
    parts: &Parts,
    body: &Map<String, Value>,
    order_id: &str,
) -> Answer {
    let Some(node) = select_node(parts) else {
        return Ok(None);
    };
    let Some(user) = actor(state, parts).await else {
        return Ok(None);
    };
    if body.is_empty() || !is_id(order_id) {
        return Ok(None);
    }
    let mut email = None;
    let mut customer_id = None;
    let mut sales_channel_id = None;
    let mut metadata = None;
    for (k, v) in body {
        match k.as_str() {
            "email" => email = Some(plain_string(v)),
            "customer_id" => customer_id = Some(plain_string(v)),
            "sales_channel_id" => sales_channel_id = Some(plain_string(v)),
            "metadata" => {
                metadata =
                    Some(crate::store::customer_writes::metadata(v).filter(|m| !m.is_empty()))
            }
            _ => return Ok(None),
        }
    }
    if [&email, &customer_id, &sales_channel_id]
        .iter()
        .any(|v| matches!(v, Some(None)))
        || matches!(metadata, Some(None))
    {
        return Ok(None);
    }
    let (email, customer_id, sales_channel_id, metadata) = (
        email.flatten(),
        customer_id.flatten(),
        sales_channel_id.flatten(),
        metadata.flatten(),
    );
    locking::hold(&state.locking, order_id, locking::CART, async {
        let Some(row) = draft_row(&state.db, order_id).await? else {
            return Ok(None);
        };
        if row.status != "draft" || !row.is_draft_order {
            return Ok(None);
        }
        if !order_changes::active_changes(&state.db, order_id)
            .await?
            .is_empty()
            || graph_order(state, order_id, &node).await?.is_none()
        {
            return Ok(None);
        }
        let mut changes = Vec::new();
        let differs = |new: &Option<String>, old: &Option<String>| match new {
            Some(n) => (old.as_ref() != Some(n)).then_some(true),
            None => Some(false),
        };
        let (Some(set_customer), Some(set_email), Some(set_channel)) = (
            differs(&customer_id, &row.customer_id),
            differs(&email, &row.email),
            differs(&sales_channel_id, &row.sales_channel_id),
        ) else {
            return Ok(None);
        };
        let string = |s: &Option<String>| s.clone().map_or(Value::Null, Value::String);
        if set_customer {
            changes.push(PropertyChange {
                kind: "customer_id",
                old: string(&row.customer_id),
                new: string(&customer_id),
            });
        }
        if set_email {
            changes.push(PropertyChange {
                kind: "email",
                old: string(&row.email),
                new: string(&email),
            });
        }
        if set_channel {
            changes.push(PropertyChange {
                kind: "sales_channel_id",
                old: string(&row.sales_channel_id),
                new: string(&sales_channel_id),
            });
        }
        let mut new_metadata = None;
        if let Some(m) = &metadata {
            let Some(Some(written)) =
                super::writes::updated_metadata(row.metadata.clone(), &Some(m.clone()))
            else {
                return Ok(None);
            };
            if Some(&written) == row.metadata.as_ref() {
                return Ok(None);
            }
            changes.push(PropertyChange {
                kind: "metadata",
                old: row.metadata.clone().unwrap_or(Value::Null),
                new: written.clone(),
            });
            new_metadata = Some(written);
        }
        // `registerOrderChange_` creates several changes (and their actions) in one call: which
        // action gets which `ordering` against which id is not stable between runs (seen on the
        // scenario). One property per request only.
        if changes.len() != 1 {
            return Ok(None);
        }
        let at = now();
        let mut tx = state.db.begin().await?;
        let updated = sqlx::query(
            "update \"order\" set \
               email = case when $2 then $3 else email end, \
               customer_id = case when $4 then $5 else customer_id end, \
               sales_channel_id = case when $6 then $7 else sales_channel_id end, \
               metadata = case when $8 then $9 else metadata end, updated_at = $10 \
             where id = $1 and deleted_at is null and version = $11 and status = 'draft'",
        )
        .bind(order_id)
        .bind(set_email)
        .bind(&email)
        .bind(set_customer)
        .bind(&customer_id)
        .bind(set_channel)
        .bind(&sales_channel_id)
        .bind(new_metadata.is_some())
        .bind(&new_metadata)
        .bind(at)
        .bind(row.version)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Ok(None);
        }
        let ids =
            order_lifecycle::register_changes(&mut tx, order_id, row.version, &user, at, &changes)
                .await?;
        tx.commit().await?;

        let mut events = Published::new();
        events.module(
            "order.order.updated",
            ("order", "order", "updated"),
            order_id,
        );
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
        events.workflow("order.updated", order_id);
        let bus = state.events.as_ref().expect("checked by actor()");
        events
            .publish(bus, &format!("draft order {order_id} updated"))
            .await;
        Ok(Some(
            answer_after_write(state, order_id, &node, "draft_order").await,
        ))
    })
    .await
}

/// `convertDraftOrderWorkflow` on a `draft` with no line item and no shipping method: the tax
/// line recompute and the reservations have nothing to do (no item, no method), so the workflow
/// writes `status: pending, is_draft_order: false` (`order.order.updated`) and emits
/// `order.placed` (critical priority). The answer is `query.graph` of the order with the
/// request's fields. Called after the refusals; `None` declines.
pub(crate) async fn convert_draft(state: &Shared, parts: &Parts, order_id: &str) -> Answer {
    let Some(node) = select_node(parts) else {
        return Ok(None);
    };
    if actor(state, parts).await.is_none() || !is_id(order_id) {
        return Ok(None);
    }
    locking::hold(&state.locking, order_id, locking::CART, async {
        let Some(row) = draft_row(&state.db, order_id).await? else {
            return Ok(None);
        };
        if row.status != "draft" || !row.is_draft_order {
            return Ok(None);
        }
        let content: i64 = sqlx::query_scalar(
            "select (select count(*) from order_item where order_id = $1 and deleted_at is null) \
             + (select count(*) from order_shipping where order_id = $1 and deleted_at is null)",
        )
        .bind(order_id)
        .fetch_one(&state.db)
        .await?;
        if content > 0 || graph_order(state, order_id, &node).await?.is_none() {
            return Ok(None);
        }
        let at = now();
        let mut tx = state.db.begin().await?;
        let updated = sqlx::query(
            "update \"order\" set status = 'pending', is_draft_order = false, updated_at = $2 \
             where id = $1 and deleted_at is null and status = 'draft' and is_draft_order",
        )
        .bind(order_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Ok(None);
        }
        tx.commit().await?;

        let mut events = Published::new();
        events.module(
            "order.order.updated",
            ("order", "order", "updated"),
            order_id,
        );
        events.workflow("order.placed", order_id);
        let bus = state.events.as_ref().expect("checked by actor()");
        let prioritized = events
            .events
            .into_iter()
            .map(|e| {
                let priority = (e.name == "order.placed").then_some(crate::events::PRIORITY_CRITICAL);
                (e, priority)
            })
            .collect();
        if let Err(err) = bus.emit_prioritized(prioritized).await {
            eprintln!("rustdusa: draft order {order_id} converted, but its events were not published: {err}");
        }
        Ok(Some(answer_after_write(state, order_id, &node, "order").await))
    })
    .await
}
