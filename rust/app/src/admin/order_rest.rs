//! The order routes left after the lifecycle, fulfillment, payment, transfer and edit units, on
//! their shared helpers. See `rust/research/order-rest.md`.
//!
//! Standalone fulfillments (`@medusajs/medusa/dist/api/admin/fulfillments`), with Medusa's manual
//! provider:
//! - `POST /admin/fulfillments` (`createFulfillmentWorkflow`): the stock location read, then the
//!   fulfillment module's `createFulfillment`: the address (dated now), the fulfillment, its labels
//!   and items in one flush, then the provider's `{ data: {}, labels: [] }` written back (the
//!   labels' empty list changes nothing). Events: `fulfillment-address.created`,
//!   `fulfillment.created`, `fulfillment-label.created`, `fulfillment-item.created`,
//!   `fulfillment.updated`, no workflow event.
//! - `POST /admin/fulfillments/:id/shipment` (`createShipmentWorkflow`): `validateShipmentStep`
//!   (shipped, canceled, no shipping option: 400s), then `updateFulfillment` with `shipped_at`,
//!   `marked_shipped_by` and the labels, which **replace** the fulfillment's labels (the old ones
//!   hard deleted). Events: `fulfillment-label.created`, `fulfillment.updated`,
//!   `fulfillment-label.deleted`.
//! - `POST /admin/fulfillments/:id/cancel` (`cancelFulfillmentWorkflow`): the module's
//!   `cancelFulfillment` (shipped or delivered: 400; already canceled: nothing written, same
//!   answer), `fulfillment.updated`.
//!
//! The three answer `refetchFulfillment`: a remote query of `fulfillments` with the request's
//! `fields` (defaults: the columns, `order`, `*delivery_address`, `*items`, `*labels`). The bare
//! `order` of the defaults is a link alias the query drops: the answer has no `order` key.
//! Answered when the fulfillment holds at most one live item and one live label (those relations
//! are read with no ORDER BY), for a body of at most one item and one label.

use super::writes::{self, Published, object_body, prelude};
use crate::{
    Shared,
    auth_routes::with_body,
    fields::Node,
    graph::Graph,
    model,
    store::{is_id, new_id, reply},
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

pub const FULFILLMENT_CONFIG: &str = "admin/fulfillments#retrieveTransformQueryConfig";

/// The manual provider of `@medusajs/fulfillment-manual`, the only one ported.
const MANUAL: &str = "manual_manual";

/// The fulfillment module's own events (`fulfillment.fulfillment.updated`).
fn fulfillment_event(
    events: &mut Published,
    name: &'static str,
    object: &str,
    action: &str,
    id: &str,
) {
    events.module(name, ("fulfillment", object, action), id);
}

/// A body none of these routes reads: none, or `{}`.
fn empty_body(parts: &Parts, body: &[u8]) -> bool {
    body.is_empty() || object_body(parts, body).is_some_and(|m| m.is_empty())
}

/// The relations of `Fulfillment` the answer may hold, read from the fulfillment module alone.
const OWN_RELATIONS: [(&str, &str); 3] = [
    ("delivery_address", "FulfillmentAddress"),
    ("items", "FulfillmentItem"),
    ("labels", "FulfillmentLabel"),
];

/// Whether the reader is known to take `node` on a fulfillment: its columns (and `*`), the bare
/// `order` Medusa drops, and the address, items and labels with their columns.
fn known_shape(node: &Node) -> bool {
    let columns = |entity: &str, fields: &[String]| {
        let e = model::entity("fulfillment", entity);
        fields
            .iter()
            .all(|f| f == "*" || e.prop(f).is_some_and(|p| p.kind == "scalar"))
    };
    let top: Vec<String> = node
        .fields
        .iter()
        .filter(|f| *f != "order")
        .cloned()
        .collect();
    columns("Fulfillment", &top)
        && node.children.iter().all(|(name, child)| {
            OWN_RELATIONS
                .iter()
                .find(|(n, _)| n == name)
                .is_some_and(|(_, entity)| {
                    child.children.is_empty() && columns(entity, &child.fields)
                })
        })
}

/// `refetchFulfillment`: the fulfillment read with `node`. `None` when the reader declines, the
/// fulfillment holds several live items or labels, or the shape is not one checked here.
async fn read_fulfillment(
    state: &Shared,
    id: &str,
    node: &Node,
) -> Result<Option<Value>, sqlx::Error> {
    if !known_shape(node) {
        return Ok(None);
    }
    let counts: (i64, i64) = sqlx::query_as(
        "select (select count(*) from fulfillment_item where fulfillment_id = $1 \
                  and deleted_at is null), \
                (select count(*) from fulfillment_label where fulfillment_id = $1 \
                  and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if counts.0 > 1 || counts.1 > 1 {
        return Ok(None);
    }
    let mut node = node.clone();
    node.fields.retain(|f| f != "order");
    let Some(mut rows) = Graph::new(&state.db, "fulfillment")
        .fetch("Fulfillment", &[id.to_owned()], &node)
        .await?
    else {
        return Ok(None);
    };
    Ok(rows.pop().filter(|_| rows.is_empty()))
}

/// The answer once the write is done. The reader took the same shape before (or, for a new
/// fulfillment, [`known_shape`] said it would): a decline now is Medusa's generic 500, since the
/// write cannot go to Medusa again.
async fn fulfillment_answer(state: &Shared, id: &str, node: &Node) -> Response {
    let read = read_fulfillment(state, id, node).await;
    match read {
        Ok(Some(f)) => {
            if let Some(res) = reply(StatusCode::OK, json!({ "fulfillment": f })) {
                return res;
            }
            eprintln!("rustdusa: fulfillment {id} written, but its answer has numbers not ported");
        }
        Ok(None) => eprintln!("rustdusa: fulfillment {id} written, but its answer was declined"),
        Err(err) => eprintln!("rustdusa: fulfillment {id} written, but its answer failed: {err}"),
    }
    writes::error(
        500,
        "unknown_error",
        "An unknown error occurred.".to_owned(),
    )
}

fn fulfillment_not_found(id: &str) -> Option<Response> {
    Some(writes::error(
        404,
        "not_found",
        format!("Fulfillment with id: {id} was not found"),
    ))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/fulfillments/:id/cancel

pub async fn cancel_fulfillment(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin fulfillment cancel",
        |s, p, b| async move { cancel_standalone(&s, &p, &b, &id).await },
    )
    .await
}

async fn cancel_standalone(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if !is_id(id) || !empty_body(parts, body) {
        return Ok(None);
    }
    let Some(p) = prelude(state, parts, FULFILLMENT_CONFIG).await else {
        return Ok(None);
    };
    let Some(row) = sqlx::query(
        "select shipped_at is not null as shipped, delivered_at is not null as delivered, \
           canceled_at is not null as canceled, provider_id \
         from fulfillment where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    else {
        return Ok(fulfillment_not_found(id));
    };
    // `canCancelFulfillmentOrThrow`, before the idempotent check.
    if row.get::<bool, _>("shipped") {
        return Ok(Some(writes::error(
            400,
            "invalid_data",
            format!("Fulfillment with id {id} already shipped"),
        )));
    }
    if row.get::<bool, _>("delivered") {
        return Ok(Some(writes::error(
            400,
            "invalid_data",
            format!("Fulfillment with id {id} already delivered"),
        )));
    }
    if row.get::<Option<String>, _>("provider_id").as_deref() != Some(MANUAL)
        || read_fulfillment(state, id, &p.node).await?.is_none()
    {
        return Ok(None);
    }
    if !row.get::<bool, _>("canceled") {
        let at = writes::now();
        let done = sqlx::query(
            "update fulfillment set canceled_at = $2, updated_at = $2 where id = $1 \
               and canceled_at is null and shipped_at is null and delivered_at is null \
               and deleted_at is null",
        )
        .bind(id)
        .bind(at)
        .execute(&state.db)
        .await?;
        if done.rows_affected() != 1 {
            return Ok(None);
        }
        let mut events = Published::new();
        fulfillment_event(
            &mut events,
            "fulfillment.fulfillment.updated",
            "fulfillment",
            "updated",
            id,
        );
        events
            .publish(p.events, &format!("fulfillment {id} canceled"))
            .await;
    }
    Ok(Some(fulfillment_answer(state, id, &p.node).await))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/fulfillments/:id/shipment

pub async fn create_shipment(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin fulfillment shipment",
        |s, p, b| async move { ship_standalone(&s, &p, &b, &id).await },
    )
    .await
}

struct Label {
    tracking_number: String,
    tracking_url: String,
    label_url: String,
}

/// `AdminCreateFulfillmentLabel`: three strings, the URLs `safeHttpUrl`.
fn label(v: &Value) -> Option<Label> {
    let label = v.as_object()?;
    if label.len() != 3 {
        return None;
    }
    let field = |k: &str| writes::string(label.get(k)?);
    let (tracking_number, tracking_url, label_url) = (
        field("tracking_number")?,
        field("tracking_url")?,
        field("label_url")?,
    );
    if !super::fulfillments::safe_url(&tracking_url) || !super::fulfillments::safe_url(&label_url) {
        return None;
    }
    Some(Label {
        tracking_number,
        tracking_url,
        label_url,
    })
}

/// A list of at most one label (the answer lists labels with no ORDER BY).
fn labels(v: &Value) -> Option<Vec<Label>> {
    let list = v.as_array()?;
    if list.len() > 1 {
        return None;
    }
    list.iter().map(label).collect()
}

async fn insert_label(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    label: &Label,
    fulfillment_id: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<String, sqlx::Error> {
    let id = new_id("fulla");
    sqlx::query(
        "insert into fulfillment_label (id, tracking_number, tracking_url, label_url, \
           fulfillment_id, created_at, updated_at) values ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(&id)
    .bind(&label.tracking_number)
    .bind(&label.tracking_url)
    .bind(&label.label_url)
    .bind(fulfillment_id)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

async fn ship_standalone(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(input) = object_body(parts, body) else {
        return Ok(None);
    };
    // Any list of valid labels for the refusals; exactly one for the write.
    let (Some(new_labels), 1) = (
        input
            .get("labels")
            .and_then(Value::as_array)
            .and_then(|l| l.iter().map(label).collect::<Option<Vec<_>>>()),
        input.len(),
    ) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, FULFILLMENT_CONFIG).await else {
        return Ok(None);
    };
    let Some(row) = sqlx::query(
        "select shipped_at is not null as shipped, canceled_at is not null as canceled, \
           shipping_option_id is not null as has_option, \
           (select array_agg(l.id) from fulfillment_label l where l.fulfillment_id = f.id \
              and l.deleted_at is null) as labels \
         from fulfillment f where f.id = $1 and f.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    else {
        return Ok(fulfillment_not_found(id));
    };
    let refused = if row.get::<bool, _>("shipped") {
        Some("Shipment has already been created")
    } else if row.get::<bool, _>("canceled") {
        Some("Cannot create shipment for a canceled fulfillment")
    } else if !row.get::<bool, _>("has_option") {
        Some("Cannot create shipment without a Shipping Option")
    } else {
        None
    };
    if let Some(message) = refused {
        return Ok(Some(writes::error(400, "not_allowed", message.to_owned())));
    }
    let old_labels: Vec<String> = row
        .get::<Option<Vec<String>>, _>("labels")
        .unwrap_or_default();
    let [new_label] = new_labels.as_slice() else {
        return Ok(None);
    };
    if old_labels.len() > 1 || read_fulfillment(state, id, &p.node).await?.is_none() {
        return Ok(None);
    }

    let at = writes::now();
    let mut tx = state.db.begin().await?;
    let shipped = sqlx::query(
        "update fulfillment set shipped_at = $2, marked_shipped_by = $3, updated_at = $2 \
         where id = $1 and shipped_at is null and canceled_at is null and deleted_at is null",
    )
    .bind(id)
    .bind(at)
    .bind(&p.actor)
    .execute(&mut *tx)
    .await?;
    if shipped.rows_affected() != 1 {
        return Ok(None);
    }
    // The ORM replaces the collection: the labels not given are deleted for good.
    sqlx::query("delete from fulfillment_label where id = any($1)")
        .bind(&old_labels)
        .execute(&mut *tx)
        .await?;
    let label_id = insert_label(&mut tx, new_label, id, at).await?;
    tx.commit().await?;

    let mut events = Published::new();
    fulfillment_event(
        &mut events,
        "fulfillment.fulfillment-label.created",
        "fulfillment_label",
        "created",
        &label_id,
    );
    fulfillment_event(
        &mut events,
        "fulfillment.fulfillment.updated",
        "fulfillment",
        "updated",
        id,
    );
    for old in &old_labels {
        fulfillment_event(
            &mut events,
            "fulfillment.fulfillment-label.deleted",
            "fulfillment_label",
            "deleted",
            old,
        );
    }
    events
        .publish(p.events, &format!("fulfillment {id} shipped"))
        .await;
    Ok(Some(fulfillment_answer(state, id, &p.node).await))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/fulfillments

pub async fn create_fulfillment(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "admin fulfillment create",
        |s, p, b| async move { create_standalone(&s, &p, &b).await },
    )
    .await
}

/// The address columns `AddressPayload` takes (strict), in the table's order.
const ADDRESS_KEYS: [&str; 10] = [
    "company",
    "first_name",
    "last_name",
    "address_1",
    "address_2",
    "city",
    "country_code",
    "province",
    "postal_code",
    "phone",
];

struct Address {
    columns: Vec<Option<String>>,
    metadata: Option<Map<String, Value>>,
}

fn address(v: &Value) -> Option<Address> {
    let input = v.as_object()?;
    let mut metadata = None;
    for (k, v) in input {
        if k == "metadata" {
            metadata = writes::nullable_metadata(v)?;
        } else if !ADDRESS_KEYS.contains(&k.as_str()) {
            return None;
        }
    }
    let columns = ADDRESS_KEYS
        .iter()
        .map(|k| match input.get(*k) {
            None => Some(None),
            Some(v) => writes::nullable_string(v),
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Address { columns, metadata })
}

struct Item {
    title: String,
    sku: String,
    barcode: String,
    quantity: String,
    line_item_id: Option<String>,
    inventory_item_id: Option<String>,
}

/// `AdminCreateFulfillmentItem`, with a whole quantity not below 0.
fn item(v: &Value) -> Option<Item> {
    let input = v.as_object()?;
    let mut out = Item {
        title: writes::string(input.get("title")?)?,
        sku: writes::string(input.get("sku")?)?,
        barcode: writes::string(input.get("barcode")?)?,
        quantity: input
            .get("quantity")?
            .as_u64()
            .filter(|n| *n < 1 << 53)?
            .to_string(),
        line_item_id: None,
        inventory_item_id: None,
    };
    for (k, v) in input {
        match k.as_str() {
            "title" | "sku" | "barcode" | "quantity" => {}
            "line_item_id" => out.line_item_id = writes::nullable_string(v)?,
            "inventory_item_id" => out.inventory_item_id = writes::nullable_string(v)?,
            _ => return None,
        }
    }
    Some(out)
}

struct NewFulfillment {
    location_id: String,
    address: Address,
    items: Vec<Item>,
    labels: Vec<Label>,
    shipping_option_id: Option<String>,
    metadata: Option<Map<String, Value>>,
}

/// `AdminCreateFulfillment`: every required key, the provider the manual one, the dates absent or
/// `null`, at most one item and one label.
fn parse_create(input: &Map<String, Value>) -> Option<NewFulfillment> {
    for (k, v) in input {
        match k.as_str() {
            "location_id" | "provider_id" | "delivery_address" | "items" | "labels"
            | "order_id" | "data" | "metadata" | "shipping_option_id" => {}
            "packed_at" | "shipped_at" | "delivered_at" | "canceled_at" if v.is_null() => {}
            _ => return None,
        }
    }
    if writes::string(input.get("provider_id")?)? != MANUAL {
        return None;
    }
    writes::string(input.get("order_id")?)?;
    // `data` is created as given, then replaced by the provider's `{}`.
    writes::nullable_metadata(input.get("data")?)?;
    let items = input.get("items")?.as_array()?;
    if items.len() > 1 {
        return None;
    }
    Some(NewFulfillment {
        location_id: writes::string(input.get("location_id")?)?,
        address: address(input.get("delivery_address")?)?,
        items: items.iter().map(item).collect::<Option<_>>()?,
        labels: labels(input.get("labels")?)?,
        shipping_option_id: match input.get("shipping_option_id") {
            None => None,
            Some(v) => writes::nullable_string(v)?,
        },
        metadata: writes::nullable_metadata(input.get("metadata")?)?,
    })
}

async fn create_standalone(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some(new) = object_body(parts, body).as_ref().and_then(parse_create) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, FULFILLMENT_CONFIG).await else {
        return Ok(None);
    };
    if !known_shape(&p.node) {
        return Ok(None);
    }
    // The location (else the workflow's 404), the provider and the option exist.
    let ok: bool = sqlx::query_scalar(
        "select exists (select 1 from stock_location where id = $1 and deleted_at is null) \
           and exists (select 1 from fulfillment_provider where id = $2 and deleted_at is null) \
           and ($3::text is null or exists (select 1 from shipping_option where id = $3 \
                and deleted_at is null))",
    )
    .bind(&new.location_id)
    .bind(MANUAL)
    .bind(&new.shipping_option_id)
    .fetch_one(&state.db)
    .await?;
    if !ok {
        return Ok(None);
    }

    let at = writes::now();
    let mut tx = state.db.begin().await?;
    let address_id = new_id("fuladdr");
    let a = &new.address.columns;
    sqlx::query(
        "insert into fulfillment_address (id, company, first_name, last_name, address_1, \
           address_2, city, country_code, province, postal_code, phone, metadata, created_at, \
           updated_at) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)",
    )
    .bind(&address_id)
    .bind(&a[0])
    .bind(&a[1])
    .bind(&a[2])
    .bind(&a[3])
    .bind(&a[4])
    .bind(&a[5])
    .bind(&a[6])
    .bind(&a[7])
    .bind(&a[8])
    .bind(&a[9])
    .bind(new.address.metadata.clone().map(Value::Object))
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let id = new_id("ful");
    sqlx::query(
        "insert into fulfillment (id, location_id, data, provider_id, shipping_option_id, \
           metadata, delivery_address_id, created_by, created_at, updated_at) \
         values ($1, $2, '{}'::jsonb, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(&id)
    .bind(&new.location_id)
    .bind(MANUAL)
    .bind(&new.shipping_option_id)
    .bind(new.metadata.clone().map(Value::Object))
    .bind(&address_id)
    .bind(&p.actor)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let mut label_ids = Vec::new();
    for label in &new.labels {
        label_ids.push(insert_label(&mut tx, label, &id, at).await?);
    }
    let mut item_ids = Vec::new();
    for item in &new.items {
        let item_id = new_id("fulit");
        sqlx::query(
            "insert into fulfillment_item (id, title, sku, barcode, quantity, raw_quantity, \
               line_item_id, inventory_item_id, fulfillment_id, created_at, updated_at) \
             values ($1, $2, $3, $4, $5::numeric, $6, $7, $8, $9, $10, $10)",
        )
        .bind(&item_id)
        .bind(&item.title)
        .bind(&item.sku)
        .bind(&item.barcode)
        .bind(&item.quantity)
        .bind(json!({ "value": item.quantity, "precision": 20 }))
        .bind(&item.line_item_id)
        .bind(&item.inventory_item_id)
        .bind(&id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        item_ids.push(item_id);
    }
    tx.commit().await?;

    let mut events = Published::new();
    fulfillment_event(
        &mut events,
        "fulfillment.fulfillment-address.created",
        "fulfillment_address",
        "created",
        &address_id,
    );
    fulfillment_event(
        &mut events,
        "fulfillment.fulfillment.created",
        "fulfillment",
        "created",
        &id,
    );
    for l in &label_ids {
        fulfillment_event(
            &mut events,
            "fulfillment.fulfillment-label.created",
            "fulfillment_label",
            "created",
            l,
        );
    }
    for i in &item_ids {
        fulfillment_event(
            &mut events,
            "fulfillment.fulfillment-item.created",
            "fulfillment_item",
            "created",
            i,
        );
    }
    fulfillment_event(
        &mut events,
        "fulfillment.fulfillment.updated",
        "fulfillment",
        "updated",
        &id,
    );
    events
        .publish(p.events, &format!("fulfillment {id} created"))
        .await;
    Ok(Some(fulfillment_answer(state, &id, &p.node).await))
}

// =============================================================================================
// Order routes

use super::fulfillments::{self as ful, Counter, Versioned, change_events, quantity, versioned};
use crate::{
    locking,
    store::orders::{self, Mode, Shape},
};

/// The order answered by the admin routes: a plain `remoteQuery` of the order with `node`.
async fn graph_order(state: &Shared, id: &str, node: &Node) -> Result<Option<Value>, sqlx::Error> {
    let Some(shape) = Shape::of(node, &orders::defaults(super::orders::RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    Ok(orders::read(&state.db, id, shape, Mode::Graph, true)
        .await?
        .map(Value::Object))
}

/// `{ order }` once the write is done (the same read was taken before writing).
async fn order_answer(state: &Shared, id: &str, node: &Node) -> Response {
    match graph_order(state, id, node).await {
        Ok(Some(order)) => {
            if let Some(res) = reply(StatusCode::OK, json!({ "order": order })) {
                return res;
            }
            eprintln!("rustdusa: order {id} written, but its answer has numbers not ported");
        }
        Ok(None) => eprintln!("rustdusa: order {id} written, but its answer was declined"),
        Err(err) => eprintln!("rustdusa: order {id} written, but its answer failed: {err}"),
    }
    writes::error(
        500,
        "unknown_error",
        "An unknown error occurred.".to_owned(),
    )
}

fn order_not_found(id: &str) -> Option<Response> {
    Some(writes::error(
        404,
        "not_found",
        format!("Order id not found: {id}"),
    ))
}

fn invalid(message: String) -> Option<Response> {
    Some(writes::error(400, "invalid_data", message))
}

fn not_allowed(message: &str) -> Option<Response> {
    Some(writes::error(400, "not_allowed", message.to_owned()))
}

/// The order's row as these routes read it.
struct OrderRow {
    status: String,
    version: i32,
    draft: bool,
    customer_id: Option<String>,
    email: Option<String>,
}

async fn order_row(state: &Shared, id: &str) -> Result<Option<OrderRow>, sqlx::Error> {
    let row = sqlx::query(
        "select status::text as status, version, is_draft_order, customer_id, email \
         from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.map(|r| OrderRow {
        status: r.get("status"),
        version: r.get("version"),
        draft: r.get("is_draft_order"),
        customer_id: r.get("customer_id"),
        email: r.get("email"),
    }))
}

/// `{}` or `{ no_notification }`: the body of the delivery and of a fulfillment's cancel.
fn no_notification_body(parts: &Parts, body: &[u8]) -> Option<Option<bool>> {
    if body.is_empty() {
        return Some(None);
    }
    let input = object_body(parts, body)?;
    let mut flag = None;
    for (k, v) in &input {
        match k.as_str() {
            "no_notification" => flag = Some(v.as_bool()?),
            _ => return None,
        }
    }
    Some(flag)
}

/// A workflow event that names the order too (`inventory-level.updated`).
fn order_scoped(events: &mut Published, name: &'static str, id: &str, order_id: &str) {
    events.workflow(name, id);
    if let Some(last) = events.events.last_mut() {
        last.data = json!({ "id": id, "order_id": order_id });
    }
}

/// One item of a fulfillment of the order, with what the order module and the inventory need:
/// one per line item, of a live variant that manages inventory through one inventory item of
/// required quantity 1 (so the line item's quantity is the fulfillment item's, `MathBN.div`
/// written as a string).
struct FulfilledItem {
    line_item_id: String,
    inventory_item_id: String,
    quantity: i64,
    allow_backorder: bool,
}

/// The items of a fulfillment, when every one is a [`FulfilledItem`] of a line item of the
/// order's current version; `None` otherwise.
async fn fulfilled_items(
    state: &Shared,
    fulfillment_id: &str,
    current: &Versioned,
) -> Result<Option<Vec<FulfilledItem>>, sqlx::Error> {
    let rows = sqlx::query(
        "select fi.line_item_id, fi.inventory_item_id, fi.quantity::text as q, \
           fi.raw_quantity->>'value' as raw_q, \
           (select array_agg(i.inventory_item_id || ':' || i.required_quantity) \
              from order_line_item li \
              join product_variant v on v.id = li.variant_id and v.deleted_at is null \
              join product_variant_inventory_item i on i.variant_id = v.id and i.deleted_at is null \
              where li.id = fi.line_item_id) as inventory, \
           (select v.manage_inventory from order_line_item li \
              join product_variant v on v.id = li.variant_id and v.deleted_at is null \
              where li.id = fi.line_item_id) as managed, \
           (select v.allow_backorder from order_line_item li \
              join product_variant v on v.id = li.variant_id and v.deleted_at is null \
              where li.id = fi.line_item_id) as backorder \
         from fulfillment_item fi where fi.fulfillment_id = $1 and fi.deleted_at is null",
    )
    .bind(fulfillment_id)
    .fetch_all(&state.db)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut out: Vec<FulfilledItem> = Vec::new();
    for r in &rows {
        let (Some(line_item_id), Some(inventory_item_id)) = (
            r.get::<Option<String>, _>("line_item_id"),
            r.get::<Option<String>, _>("inventory_item_id"),
        ) else {
            return Ok(None);
        };
        let text: String = r.get("q");
        let Some(n) = quantity(&text) else {
            return Ok(None);
        };
        let inventory: Option<Vec<String>> = r.get("inventory");
        if r.get::<Option<String>, _>("raw_q").as_deref() != Some(text.as_str())
            || inventory != Some(vec![format!("{inventory_item_id}:1")])
            || r.get::<Option<bool>, _>("managed") != Some(true)
            || n == 0
            || out.iter().any(|f| f.line_item_id == line_item_id)
            || !current.items.iter().any(|i| i.line_item_id == line_item_id)
        {
            return Ok(None);
        }
        out.push(FulfilledItem {
            line_item_id,
            inventory_item_id,
            quantity: n,
            allow_backorder: r.get::<Option<bool>, _>("backorder").unwrap_or(false),
        });
    }
    Ok(Some(out))
}

/// The fulfillment's state, when it is linked to the order.
struct FulfillmentState {
    canceled: bool,
    shipped: bool,
    delivered: bool,
    provider: Option<String>,
    location_id: String,
}

async fn order_fulfillment(
    state: &Shared,
    order_id: &str,
    fulfillment_id: &str,
) -> Result<Option<FulfillmentState>, sqlx::Error> {
    let row = sqlx::query(
        "select f.canceled_at is not null as canceled, f.shipped_at is not null as shipped, \
           f.delivered_at is not null as delivered, f.provider_id, f.location_id \
         from fulfillment f join order_fulfillment l on l.fulfillment_id = f.id \
           and l.order_id = $2 and l.deleted_at is null \
         where f.id = $1 and f.deleted_at is null",
    )
    .bind(fulfillment_id)
    .bind(order_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.map(|r| FulfillmentState {
        canceled: r.get("canceled"),
        shipped: r.get("shipped"),
        delivered: r.get("delivered"),
        provider: r.get("provider_id"),
        location_id: r.get("location_id"),
    }))
}

/// The order's version is still the one checked; locks the row for the transaction.
async fn same_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    order_id: &str,
    version: i32,
) -> Result<bool, sqlx::Error> {
    let still: Option<i32> =
        sqlx::query_scalar("select version from \"order\" where id = $1 for update")
            .bind(order_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(still == Some(version))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/orders/:id/fulfillments/:fulfillment_id/mark-as-delivered

pub async fn mark_as_delivered(
    State(state): State<Shared>,
    Path((id, fulfillment_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin order delivery", |s, p, b| async move {
        deliver(&s, &p, &b, &id, &fulfillment_id).await
    })
    .await
}

/// `markOrderFulfillmentAsDeliveredWorkflow`: the fulfillment and the order read (404s, in that
/// order), the fulfillment checked to be the order's, then under the order's lock (and the
/// fulfillment's, in `markFulfillmentAsDeliveredWorkflow`) the fulfillment's checks and
/// `delivered_at`, then `registerDelivery`: a change with no `created_by` of one `DELIVER_ITEM`
/// per line item, applied as a new version. Events: `delivery.created`, `fulfillment.updated`
/// and the change's. The workflow reads no `status`, so a canceled order is not refused.
async fn deliver(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    order_id: &str,
    fulfillment_id: &str,
) -> Answer {
    if !is_id(order_id) || !is_id(fulfillment_id) {
        return Ok(None);
    }
    let Some(no_notification) = no_notification_body(parts, body) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, super::orders::RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    let exists: bool = sqlx::query_scalar(
        "select exists (select 1 from fulfillment where id = $1 and deleted_at is null)",
    )
    .bind(fulfillment_id)
    .fetch_one(&state.db)
    .await?;
    if !exists {
        return Ok(Some(writes::error(
            404,
            "not_found",
            format!("Fulfillment id not found: {fulfillment_id}"),
        )));
    }
    let Some(order) = order_row(state, order_id).await? else {
        return Ok(order_not_found(order_id));
    };
    if order.draft {
        return Ok(None);
    }
    let Some(f) = order_fulfillment(state, order_id, fulfillment_id).await? else {
        return Ok(invalid(format!(
            "Fulfillment with id {fulfillment_id} not found in the order"
        )));
    };
    // `validateFulfillmentDeliverabilityStep`, under the locks.
    if f.canceled {
        return Ok(not_allowed(
            "Cannot deliver an already canceled fulfillment",
        ));
    }
    if f.delivered {
        return Ok(not_allowed("Fulfillment has already been marked delivered"));
    }
    let Some(current) = versioned(state, order_id, order.version).await? else {
        return Ok(None);
    };
    let Some(items) = fulfilled_items(state, fulfillment_id, &current).await? else {
        return Ok(None);
    };
    // `DELIVER_ITEM`'s validation: within what was fulfilled and ordered.
    for fi in &items {
        let Some(item) = current
            .items
            .iter()
            .find(|i| i.line_item_id == fi.line_item_id)
        else {
            return Ok(None);
        };
        if item.delivered + fi.quantity > item.fulfilled.min(item.quantity) {
            return Ok(None);
        }
    }
    if graph_order(state, order_id, &p.node).await?.is_none() {
        return Ok(None);
    }
    let changes: Vec<(String, i64, Value)> = items
        .iter()
        .map(|fi| {
            (
                fi.line_item_id.clone(),
                fi.quantity,
                json!(fi.quantity.to_string()),
            )
        })
        .collect();
    let write = async {
        let at = writes::now();
        let mut tx = state.db.begin().await?;
        if !same_version(&mut tx, order_id, current.version).await? {
            return Ok(None);
        }
        let done = sqlx::query(
            "update fulfillment set delivered_at = $2, updated_at = $2 where id = $1 \
               and delivered_at is null and canceled_at is null and deleted_at is null",
        )
        .bind(fulfillment_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() != 1 {
            return Ok(None);
        }
        let applied = ful::apply_new_version(
            &mut tx,
            order_id,
            &current,
            None,
            ("fulfillment", fulfillment_id),
            ("DELIVER_ITEM", Counter::Delivered),
            &changes,
            at,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(applied))
    };
    let fulfillment_locked = locking::hold(&state.locking, fulfillment_id, locking::CART, write);
    let Some((change_id, action_ids)) =
        locking::hold(&state.locking, order_id, locking::CART, fulfillment_locked).await?
    else {
        return Ok(None);
    };

    let mut events = Published::new();
    events.workflow("delivery.created", fulfillment_id);
    if let (Some(flag), Some(last)) = (no_notification, events.events.last_mut()) {
        last.data["no_notification"] = flag.into();
    }
    fulfillment_event(
        &mut events,
        "fulfillment.fulfillment.updated",
        "fulfillment",
        "updated",
        fulfillment_id,
    );
    change_events(&mut events, &change_id, &action_ids);
    events
        .publish(p.events, &format!("fulfillment {fulfillment_id} delivered"))
        .await;
    Ok(Some(order_answer(state, order_id, &p.node).await))
}

// ---------------------------------------------------------------------------------------------
// POST /admin/orders/:id/fulfillments/:fulfillment_id/cancel

pub async fn cancel_order_fulfillment(
    State(state): State<Shared>,
    Path((id, fulfillment_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin order fulfillment cancel",
        |s, p, b| async move { cancel_for_order(&s, &p, &b, &id, &fulfillment_id).await },
    )
    .await
}

/// What the cancel does to one item's stock: its level and reservation.
struct Restock {
    item: FulfilledItem,
    level_id: String,
    stocked: i64,
    reserved: i64,
    /// The live reservation of the line item and inventory item, with its quantity.
    reservation: Option<(String, i64)>,
}

/// `cancelOrderFulfillmentWorkflow`: the order read (404), `cancelOrderFulfillmentValidateOrder`
/// (a canceled order, a fulfillment not the order's, canceled or shipped: 400s), then the stock
/// put back at the fulfillment's location (`adjustInventoryLevelsStep`), each item's reservation
/// raised again or created (`allow_backorder` the variant's), the order module's
/// `cancelFulfillment` (a change with no `created_by`, `CANCEL_ITEM_FULFILLMENT` per line item,
/// applied as a new version), and last the fulfillment's `cancelFulfillment`. Events:
/// `order.fulfillment_canceled`, `inventory-level.updated`, `reservation-item.created` /
/// `.updated` (with the order id), and the modules' own.
///
/// The inventory steps lock the inventory items with `locking.execute`: answered only with
/// Medusa's in-memory locking, as the reservation routes are. A delivered fulfillment passes the
/// workflow's checks and fails at its last step (compensated): Medusa's.
async fn cancel_for_order(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    order_id: &str,
    fulfillment_id: &str,
) -> Answer {
    if !is_id(order_id) || !is_id(fulfillment_id) {
        return Ok(None);
    }
    let Some(no_notification) = no_notification_body(parts, body) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, super::orders::RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    let Some(order) = order_row(state, order_id).await? else {
        return Ok(order_not_found(order_id));
    };
    if order.draft {
        return Ok(None);
    }
    if order.status == "canceled" {
        return Ok(invalid(format!(
            "Order with id {order_id} has been canceled."
        )));
    }
    let Some(f) = order_fulfillment(state, order_id, fulfillment_id).await? else {
        return Ok(invalid(format!(
            "Fulfillment with id {fulfillment_id} not found in the order"
        )));
    };
    if f.canceled {
        return Ok(not_allowed("The fulfillment is already canceled"));
    }
    if f.shipped {
        return Ok(not_allowed(
            "The fulfillment has already been shipped. Shipped fulfillments cannot be canceled",
        ));
    }
    if f.delivered
        || f.provider.as_deref() != Some(MANUAL)
        || !matches!(state.locking, locking::Locking::Memory)
    {
        return Ok(None);
    }
    let Some(current) = versioned(state, order_id, order.version).await? else {
        return Ok(None);
    };
    let Some(items) = fulfilled_items(state, fulfillment_id, &current).await? else {
        return Ok(None);
    };
    let mut restocks: Vec<Restock> = Vec::new();
    for fi in items {
        let Some(item) = current
            .items
            .iter()
            .find(|i| i.line_item_id == fi.line_item_id)
        else {
            return Ok(None);
        };
        // `CANCEL_ITEM_FULFILLMENT`'s validation.
        if fi.quantity > item.fulfilled {
            return Ok(None);
        }
        let Some(level) = sqlx::query(
            "select id, stocked_quantity::text as s, reserved_quantity::text as r, \
               raw_stocked_quantity->>'value' as raw_s, raw_reserved_quantity->>'value' as raw_r \
             from inventory_level where inventory_item_id = $1 and location_id = $2 \
               and deleted_at is null",
        )
        .bind(&fi.inventory_item_id)
        .bind(&f.location_id)
        .fetch_optional(&state.db)
        .await?
        else {
            return Ok(None);
        };
        let (s, r): (String, String) = (level.get("s"), level.get("r"));
        let (Some(stocked), Some(reserved)) = (quantity(&s), quantity(&r)) else {
            return Ok(None);
        };
        let reservations = sqlx::query(
            "select id, quantity::text as q, raw_quantity->>'value' as raw_q \
             from reservation_item where line_item_id = $1 and inventory_item_id = $2 \
               and deleted_at is null",
        )
        .bind(&fi.line_item_id)
        .bind(&fi.inventory_item_id)
        .fetch_all(&state.db)
        .await?;
        let reservation = match reservations.as_slice() {
            [] => None,
            [one] => {
                let text: String = one.get("q");
                let Some(q) = quantity(&text) else {
                    return Ok(None);
                };
                if one.get::<Option<String>, _>("raw_q").as_deref() != Some(text.as_str()) {
                    return Ok(None);
                }
                Some((one.get::<String, _>("id"), q))
            }
            _ => return Ok(None),
        };
        // A new reservation passes `ensureInventoryLevels` once the stock is back; an update
        // checks only the increase, the same way.
        let level_id: String = level.get("id");
        if level.get::<Option<String>, _>("raw_s").as_deref() != Some(s.as_str())
            || level.get::<Option<String>, _>("raw_r").as_deref() != Some(r.as_str())
            || (!fi.allow_backorder && stocked < reserved)
            || restocks.iter().any(|x| x.level_id == level_id)
        {
            return Ok(None);
        }
        restocks.push(Restock {
            item: fi,
            level_id,
            stocked,
            reserved,
            reservation,
        });
    }
    if graph_order(state, order_id, &p.node).await?.is_none() {
        return Ok(None);
    }

    let at = writes::now();
    let mut tx = state.db.begin().await?;
    if !same_version(&mut tx, order_id, current.version).await? {
        return Ok(None);
    }
    let raw = |n: i64| json!({ "value": n.to_string(), "precision": 20 });
    let mut created = Vec::new();
    let mut updated = Vec::new();
    for x in &restocks {
        let n = x.item.quantity;
        let level = sqlx::query(
            "update inventory_level set stocked_quantity = $2::numeric, raw_stocked_quantity = $3, \
               reserved_quantity = $4::numeric, raw_reserved_quantity = $5, updated_at = $6 \
             where id = $1 and stocked_quantity = $7::numeric and reserved_quantity = $8::numeric",
        )
        .bind(&x.level_id)
        .bind((x.stocked + n).to_string())
        .bind(raw(x.stocked + n))
        .bind((x.reserved + n).to_string())
        .bind(raw(x.reserved + n))
        .bind(at)
        .bind(x.stocked.to_string())
        .bind(x.reserved.to_string())
        .execute(&mut *tx)
        .await?;
        if level.rows_affected() != 1 {
            return Ok(None);
        }
        match &x.reservation {
            Some((id, q)) => {
                let done = sqlx::query(
                    "update reservation_item set quantity = $2::numeric, raw_quantity = $3, \
                       updated_at = $4 where id = $1 and quantity = $5::numeric \
                       and deleted_at is null",
                )
                .bind(id)
                .bind((q + n).to_string())
                .bind(raw(q + n))
                .bind(at)
                .bind(q.to_string())
                .execute(&mut *tx)
                .await?;
                if done.rows_affected() != 1 {
                    return Ok(None);
                }
                updated.push(id.clone());
            }
            None => {
                let id = new_id("resitem");
                sqlx::query(
                    "insert into reservation_item (id, location_id, quantity, raw_quantity, \
                       line_item_id, allow_backorder, inventory_item_id, created_at, updated_at) \
                     values ($1, $2, $3::numeric, $4, $5, $6, $7, $8, $8)",
                )
                .bind(&id)
                .bind(&f.location_id)
                .bind(n.to_string())
                .bind(raw(n))
                .bind(&x.item.line_item_id)
                .bind(x.item.allow_backorder)
                .bind(&x.item.inventory_item_id)
                .bind(at)
                .execute(&mut *tx)
                .await?;
                created.push(id);
            }
        }
    }
    let changes: Vec<(String, i64, Value)> = restocks
        .iter()
        .map(|x| {
            let n = x.item.quantity;
            (x.item.line_item_id.clone(), n, json!(n.to_string()))
        })
        .collect();
    let (change_id, action_ids) = ful::apply_new_version(
        &mut tx,
        order_id,
        &current,
        None,
        ("fulfillment", fulfillment_id),
        ("CANCEL_ITEM_FULFILLMENT", Counter::Unfulfilled),
        &changes,
        at,
    )
    .await?;
    let canceled = sqlx::query(
        "update fulfillment set canceled_at = $2, updated_at = $2 where id = $1 \
           and canceled_at is null and shipped_at is null and delivered_at is null",
    )
    .bind(fulfillment_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if canceled.rows_affected() != 1 {
        return Ok(None);
    }
    tx.commit().await?;

    let mut events = Published::new();
    events.workflow("order.fulfillment_canceled", order_id);
    if let Some(last) = events.events.last_mut() {
        last.data = json!({ "order_id": order_id, "fulfillment_id": fulfillment_id });
        if let Some(flag) = no_notification {
            last.data["no_notification"] = flag.into();
        }
    }
    for x in &restocks {
        order_scoped(
            &mut events,
            "inventory-level.updated",
            &x.level_id,
            order_id,
        );
    }
    for id in &created {
        order_scoped(&mut events, "reservation-item.created", id, order_id);
    }
    for id in &updated {
        order_scoped(&mut events, "reservation-item.updated", id, order_id);
    }
    // The level is updated twice: the stock, then the reservation.
    for x in &restocks {
        for _ in 0..2 {
            events.module(
                "inventory.inventory-level.updated",
                ("inventory", "inventory_level", "updated"),
                &x.level_id,
            );
        }
    }
    for id in &created {
        events.module(
            "inventory.reservation-item.created",
            ("inventory", "reservation_item", "created"),
            id,
        );
    }
    for id in &updated {
        events.module(
            "inventory.reservation-item.updated",
            ("inventory", "reservation_item", "updated"),
            id,
        );
    }
    change_events(&mut events, &change_id, &action_ids);
    fulfillment_event(
        &mut events,
        "fulfillment.fulfillment.updated",
        "fulfillment",
        "updated",
        fulfillment_id,
    );
    events
        .publish(
            p.events,
            &format!("fulfillment {fulfillment_id} of order {order_id} canceled"),
        )
        .await;
    Ok(Some(order_answer(state, order_id, &p.node).await))
}

// ---------------------------------------------------------------------------------------------
// Transfers that confirm their change: POST /admin/orders/:id/transfer/guest and
// POST /store/orders/:id/transfer/accept

/// `{ value, precision: 20 }`, a big number's raw column.
fn raw_number(text: &str) -> Value {
    json!({ "value": text, "precision": 20 })
}

/// The ids the version copy writes, for their events.
struct Copied {
    items: Vec<String>,
    shipping: Vec<String>,
    summary: String,
}

/// `confirmOrderChanges` with a `TRANSFER_CUSTOMER` action, past the change itself: the order's
/// items and shipping rows copied unchanged to the next version (the items with their line
/// item's unit price, the shipping rows with their own dates), the summary as
/// `getSummaryFromOrder` writes it with no transaction or credit line, and the order's
/// `customer_id`, `email` and `version`.
async fn copy_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    order_id: &str,
    current: &Versioned,
    (customer_id, email): (&str, Option<&str>),
    at: chrono::DateTime<chrono::Utc>,
) -> Result<Copied, sqlx::Error> {
    let version = current.version + 1;
    let mut copied = Copied {
        items: Vec::new(),
        shipping: Vec::new(),
        summary: new_id("ordsum"),
    };
    for s in &current.shipping {
        let id = new_id("ordspmv");
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&id)
        .bind(order_id)
        .bind(version)
        .bind(s.get::<String, _>("shipping_method_id"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("created_at"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("updated_at"))
        .execute(&mut **tx)
        .await?;
        copied.shipping.push(id);
    }
    let t = &current.total;
    let zero = raw_number("0");
    let total = raw_number(t);
    let n: Value = serde_json::from_str(t).unwrap_or(Value::Null);
    let totals = json!({
        "paid_total": 0, "raw_paid_total": zero,
        "refunded_total": 0, "raw_refunded_total": zero,
        "accounting_total": n, "raw_accounting_total": total,
        "credit_line_total": 0, "raw_credit_line_total": zero,
        "transaction_total": 0, "raw_transaction_total": zero,
        "pending_difference": n, "raw_pending_difference": total,
        "current_order_total": n, "raw_current_order_total": total,
        "original_order_total": n, "raw_original_order_total": total,
    });
    sqlx::query(
        "insert into order_summary (id, order_id, version, totals, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&copied.summary)
    .bind(order_id)
    .bind(version)
    .bind(totals)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    for item in &current.items {
        let id = new_id("orditem");
        let num = |v: i64| v.to_string();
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
        .bind(&id)
        .bind(order_id)
        .bind(version)
        .bind(&item.line_item_id)
        .bind(num(item.quantity))
        .bind(raw_number(&num(item.quantity)))
        .bind(num(item.fulfilled))
        .bind(raw_number(&num(item.fulfilled)))
        .bind(num(item.shipped))
        .bind(raw_number(&num(item.shipped)))
        .bind(num(item.return_requested))
        .bind(raw_number(&num(item.return_requested)))
        .bind(num(item.return_received))
        .bind(raw_number(&num(item.return_received)))
        .bind(num(item.return_dismissed))
        .bind(raw_number(&num(item.return_dismissed)))
        .bind(num(item.written_off))
        .bind(raw_number(&num(item.written_off)))
        .bind(item.metadata.clone())
        .bind(at)
        .bind(num(item.delivered))
        .bind(raw_number(&num(item.delivered)))
        .bind(&item.unit_price)
        .bind(raw_number(&item.unit_price))
        .execute(&mut **tx)
        .await?;
        copied.items.push(id);
    }
    sqlx::query(
        "update \"order\" set customer_id = $2, email = coalesce($3, email), version = $4, \
           updated_at = $5 where id = $1",
    )
    .bind(order_id)
    .bind(customer_id)
    .bind(email)
    .bind(version)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(copied)
}

/// The events of a confirmed transfer, past the change's creation: the copied rows, the change
/// and the action updated, the order updated.
fn transfer_events(
    events: &mut Published,
    order_id: &str,
    change_id: &str,
    action_id: &str,
    c: &Copied,
) {
    for id in &c.shipping {
        events.module(
            "order.order-shipping.created",
            ("order", "order_shipping", "created"),
            id,
        );
    }
    events.module(
        "order.order-summary.created",
        ("order", "order_summary", "created"),
        &c.summary,
    );
    for id in &c.items {
        events.module(
            "order.order-item.created",
            ("order", "order_item", "created"),
            id,
        );
    }
    events.module(
        "order.order-change.updated",
        ("order", "order_change", "updated"),
        change_id,
    );
    events.module(
        "order.order.updated",
        ("order", "order", "updated"),
        order_id,
    );
    events.module(
        "order.order-change-action.updated",
        ("order", "order_change_action", "updated"),
        action_id,
    );
}

pub async fn transfer_to_guest(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin order transfer to guest",
        |s, p, b| async move { guest(&s, &p, &b, &id).await },
    )
    .await
}

/// `transferOrderToGuestWorkflow`: the order read (404), `findOrCreateCustomerStep` with the
/// email (lower-cased by `validateEmail`; a guest created when no customer has it), the checks
/// (a canceled order, the order's own customer, a registered customer: 400s), then a `transfer`
/// change made by the user and confirmed by them at once, with one `TRANSFER_CUSTOMER` action
/// (`original_email`, `new_email`): the order moves to the customer and its email to theirs, at
/// a new version. No workflow event.
///
/// Answered for an email no customer has (when the order is not canceled: Medusa would create the
/// customer, then delete it) or that one customer has exactly, on an order [`versioned`] takes.
async fn guest(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    if !is_id(order_id) {
        return Ok(None);
    }
    let Some(input) = object_body(parts, body) else {
        return Ok(None);
    };
    let (mut email, mut description, mut note) = (None, None, None);
    for (k, v) in &input {
        let Some(s) = writes::string(v) else {
            return Ok(None);
        };
        match k.as_str() {
            "email" => email = Some(s),
            "description" => description = Some(s),
            "internal_note" => note = Some(s),
            _ => return Ok(None),
        }
    }
    let Some(email) = email
        .as_deref()
        .and_then(crate::store::cart_update::plain_email)
        .map(str::to_ascii_lowercase)
    else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, super::orders::RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    let Some(order) = order_row(state, order_id).await? else {
        return Ok(order_not_found(order_id));
    };
    if order.draft {
        return Ok(None);
    }
    let found = sqlx::query(
        "select id, email, has_account from customer where lower(email) = $1 and deleted_at is null",
    )
    .bind(&email)
    .fetch_all(&state.db)
    .await?;
    let canceled = order.status == "canceled";
    let existing = match found.as_slice() {
        [] if canceled => return Ok(None),
        [] => None,
        [one] if one.get::<String, _>("email") == email => Some((
            one.get::<String, _>("id"),
            one.get::<bool, _>("has_account"),
        )),
        _ => return Ok(None),
    };
    if canceled {
        return Ok(invalid(format!(
            "Order with id {order_id} has been canceled."
        )));
    }
    if let Some((customer_id, has_account)) = &existing {
        if order.customer_id.as_deref() == Some(customer_id.as_str()) {
            return Ok(invalid(format!(
                "Order: {order_id} already belongs to customer: {customer_id}"
            )));
        }
        if *has_account {
            return Ok(invalid(format!(
                "Cannot transfer order: {order_id} to registered customer account: {email}. \
                 Only guest customers are allowed."
            )));
        }
    }
    let Some(current) = versioned(state, order_id, order.version).await? else {
        return Ok(None);
    };
    if graph_order(state, order_id, &p.node).await?.is_none() {
        return Ok(None);
    }

    let at = writes::now();
    let mut tx = state.db.begin().await?;
    if !same_version(&mut tx, order_id, current.version).await? {
        return Ok(None);
    }
    let (customer_id, created) = match existing {
        Some((id, _)) => (id, false),
        None => {
            let id = new_id("cus");
            sqlx::query(
                "insert into customer (id, email, has_account, created_at, updated_at) \
                 values ($1, $2, false, $3, $3)",
            )
            .bind(&id)
            .bind(&email)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            (id, true)
        }
    };
    let version = current.version + 1;
    let change_id = new_id("ordch");
    sqlx::query(
        "insert into order_change (id, order_id, version, change_type, description, \
           internal_note, status, created_by, confirmed_by, confirmed_at, created_at, updated_at) \
         values ($1, $2, $3, 'transfer', $4, $5, 'confirmed', $6, $6, $7, $7, $7)",
    )
    .bind(&change_id)
    .bind(order_id)
    .bind(version)
    .bind(&description)
    .bind(&note)
    .bind(&p.actor)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let action_id = new_id("ordchact");
    sqlx::query(
        "insert into order_change_action (id, order_id, version, order_change_id, reference, \
           reference_id, action, details, applied, created_at, updated_at) \
         values ($1, $2, $3, $4, 'customer', $5, 'TRANSFER_CUSTOMER', $6, true, $7, $7)",
    )
    .bind(&action_id)
    .bind(order_id)
    .bind(version)
    .bind(&change_id)
    .bind(&customer_id)
    .bind(json!({ "original_email": order.email, "new_email": email }))
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let copied = copy_version(
        &mut tx,
        order_id,
        &current,
        (&customer_id, Some(&email)),
        at,
    )
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    if created {
        events.module(
            "customer.customer.created",
            ("customer", "customer", "created"),
            &customer_id,
        );
    }
    events.module(
        "order.order-change.created",
        ("order", "order_change", "created"),
        &change_id,
    );
    events.module(
        "order.order-change-action.created",
        ("order", "order_change_action", "created"),
        &action_id,
    );
    transfer_events(&mut events, order_id, &change_id, &action_id, &copied);
    events
        .publish(
            p.events,
            &format!("order {order_id} transferred to a guest"),
        )
        .await;
    Ok(Some(order_answer(state, order_id, &p.node).await))
}

pub async fn accept_transfer(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "store order transfer accept",
        |s, p, b| async move { accept(&s, &p, &b, &id).await },
    )
    .await
}

/// The store order as `getOrderDetailWorkflow` answers it (drafts included, as the transfer
/// routes do not filter them).
async fn detail_order(state: &Shared, id: &str, node: &Node) -> Result<Option<Value>, sqlx::Error> {
    let Some(shape) = Shape::of(node, &orders::defaults(orders::RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    Ok(orders::read(&state.db, id, shape, Mode::Detail, true)
        .await?
        .map(Value::Object))
}

/// `acceptOrderTransferWorkflow`: the order read (404), its `requested` change, the checks (a
/// canceled order, no transfer request: 400s; a token that is not the action's: `Invalid
/// token.`), then `confirmOrderChanges` with no user: the change `confirmed`, the action applied,
/// the order moved to the action's customer (and to its `new_email`, when the request asked to
/// update it) at a new version. No workflow event. The answer: `getOrderDetailWorkflow` with the
/// store's fields. No customer token is needed: the token is the proof.
async fn accept(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    if !is_id(order_id) {
        return Ok(None);
    }
    let Some(input) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some(token) = input
        .get("token")
        .and_then(writes::string)
        .filter(|t| !t.is_empty() && input.len() == 1)
    else {
        return Ok(None);
    };
    let Some(events_bus) = state.events.as_ref() else {
        return Ok(None);
    };
    let Some(mut q) = crate::store::plain_query(parts.uri.query()) else {
        return Ok(None);
    };
    let node = crate::store::take_fields(&mut q, orders::RETRIEVE_CONFIG);
    if !q.is_empty() || !crate::store::answerable(state, &parts.headers).await {
        return Ok(None);
    }
    let Some(order) = order_row(state, order_id).await? else {
        return Ok(order_not_found(order_id));
    };
    if order.draft {
        return Ok(None);
    }
    if order.status == "canceled" {
        return Ok(invalid(format!(
            "Order with id {order_id} has been canceled."
        )));
    }
    let changes = sqlx::query(
        "select id, change_type, version from order_change where order_id = $1 \
           and status = 'requested' and deleted_at is null",
    )
    .bind(order_id)
    .fetch_all(&state.db)
    .await?;
    let no_request = || {
        invalid(format!(
            "Order {order_id} does not have an order transfer request."
        ))
    };
    let change = match changes.as_slice() {
        [] => return Ok(no_request()),
        [one] => one,
        _ => return Ok(None),
    };
    if change.get::<Option<String>, _>("change_type").as_deref() != Some("transfer") {
        return Ok(no_request());
    }
    let change_id: String = change.get("id");
    let actions = sqlx::query(
        "select id, action, reference_id, details from order_change_action \
         where order_change_id = $1 and deleted_at is null",
    )
    .bind(&change_id)
    .fetch_all(&state.db)
    .await?;
    let [action] = actions.as_slice() else {
        return Ok(None);
    };
    if action.get::<String, _>("action") != "TRANSFER_CUSTOMER" {
        return Ok(None);
    }
    let details: Option<sqlx::types::Json<Value>> = action.get("details");
    let details = details.map(|d| d.0).unwrap_or(Value::Null);
    if details.get("token").and_then(Value::as_str) != Some(token.as_str()) {
        return Ok(not_allowed("Invalid token."));
    }
    let Some(customer_id) = action.get::<Option<String>, _>("reference_id") else {
        return Ok(None);
    };
    let new_email = match details.get("new_email") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => return Ok(None),
    };
    if change.get::<i32, _>("version") != order.version + 1 {
        return Ok(None);
    }
    let Some(current) =
        ful::versioned_with(state, order_id, order.version, Some(&change_id)).await?
    else {
        return Ok(None);
    };
    if detail_order(state, order_id, &node).await?.is_none() {
        return Ok(None);
    }
    let action_id: String = action.get("id");

    let at = writes::now();
    let mut tx = state.db.begin().await?;
    if !same_version(&mut tx, order_id, current.version).await? {
        return Ok(None);
    }
    let confirmed = sqlx::query(
        "update order_change set status = 'confirmed', confirmed_at = $2, updated_at = $2 \
         where id = $1 and status = 'requested' and deleted_at is null",
    )
    .bind(&change_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if confirmed.rows_affected() != 1 {
        return Ok(None);
    }
    sqlx::query("update order_change_action set applied = true, updated_at = $2 where id = $1")
        .bind(&action_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    let copied = copy_version(
        &mut tx,
        order_id,
        &current,
        (&customer_id, new_email.as_deref()),
        at,
    )
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    transfer_events(&mut events, order_id, &change_id, &action_id, &copied);
    events
        .publish(events_bus, &format!("order {order_id} transfer accepted"))
        .await;
    Ok(Some(match detail_order(state, order_id, &node).await {
        Ok(Some(order)) => reply(StatusCode::OK, json!({ "order": order })).unwrap_or_else(|| {
            writes::error(
                500,
                "unknown_error",
                "An unknown error occurred.".to_owned(),
            )
        }),
        _ => {
            eprintln!("rustdusa: order {order_id} transferred, but its answer was declined");
            writes::error(
                500,
                "unknown_error",
                "An unknown error occurred.".to_owned(),
            )
        }
    }))
}

// ---------------------------------------------------------------------------------------------
// Refusals: the routes whose success stays Medusa's, answered when Medusa refuses before
// writing.

/// `POST /admin/orders/:id/cancel` (`cancelOrderWorkflow`): a missing order (404), a canceled
/// one, a completed one, or one with a fulfillment not canceled (400s). Canceling cancels the
/// payments, deletes the reservations and adds a refund credit line even for 0: Medusa's.
pub async fn cancel_order(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin order cancel", |s, p, b| async move {
        if !is_id(&id) || !empty_body(&p, &b) {
            return Ok(None);
        }
        if prelude(&s, &p, super::orders::RETRIEVE_CONFIG).await.is_none() {
            return Ok(None);
        }
        let Some(order) = order_row(&s, &id).await? else {
            return Ok(order_not_found(&id));
        };
        if order.draft {
            return Ok(None);
        }
        if order.status == "canceled" {
            return Ok(invalid(format!("Order with id {id} has been canceled.")));
        }
        if order.status == "completed" {
            return Ok(not_allowed(
                "Cannot cancel a completed order. Please use the return process to handle \
                 refunds or exchanges.",
            ));
        }
        let open: i64 = sqlx::query_scalar(
            "select count(*) from order_fulfillment l join fulfillment f on f.id = l.fulfillment_id \
               and f.deleted_at is null and f.canceled_at is null \
             where l.order_id = $1 and l.deleted_at is null",
        )
        .bind(&id)
        .fetch_one(&s.db)
        .await?;
        Ok((open > 0)
            .then(|| not_allowed("All fulfillments must be canceled before canceling an order"))
            .flatten())
    })
    .await
}

/// A JSON number as a decimal, when its text is plain.
fn number(v: &Value) -> Option<crate::decimal::Dec> {
    let Value::Number(n) = v else {
        return None;
    };
    let text = n.to_string();
    (!text.contains(['e', 'E']))
        .then(|| crate::decimal::Dec::parse(&text))
        .flatten()
}

fn negative(d: &crate::decimal::Dec) -> bool {
    !d.is_zero() && d.le(&crate::decimal::Dec::zero())
}

/// `POST /admin/orders/:id/credit-lines` (`createOrderCreditLinesWorkflow`): a missing order
/// (404) and `validateOrderCreditLinesStep`'s refusals against the summary's pending difference.
/// A canceled order is not refused. The credit line itself (a version with new totals): Medusa's.
pub async fn credit_lines(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin order credit lines",
        |s, p, b| async move { credit_line_refusal(&s, &p, &b, &id).await },
    )
    .await
}

async fn credit_line_refusal(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    use crate::decimal::Dec;
    if !is_id(id) {
        return Ok(None);
    }
    let Some(input) = object_body(parts, body) else {
        return Ok(None);
    };
    let parse = || -> Option<Dec> {
        let mut amount = None;
        for (k, v) in &input {
            match k.as_str() {
                "amount" => amount = Some(number(v)?),
                "reference" | "reference_id" => {
                    writes::string(v)?;
                }
                "metadata" => {
                    writes::nullable_metadata(v)?;
                }
                _ => return None,
            }
        }
        amount
    };
    let (Some(amount), true, true) = (
        parse(),
        input.contains_key("reference"),
        input.contains_key("reference_id"),
    ) else {
        return Ok(None);
    };
    if prelude(state, parts, super::orders::RETRIEVE_CONFIG)
        .await
        .is_none()
    {
        return Ok(None);
    }
    let Some(order) = order_row(state, id).await? else {
        return Ok(order_not_found(id));
    };
    if order.draft {
        return Ok(None);
    }
    let pending: Vec<Option<String>> = sqlx::query_scalar(
        "select totals->'raw_pending_difference'->>'value' from order_summary \
         where order_id = $1 and version = $2 and deleted_at is null",
    )
    .bind(id)
    .bind(order.version)
    .fetch_all(&state.db)
    .await?;
    let [Some(pending)] = pending.as_slice() else {
        return Ok(None);
    };
    let Some(pd) = Dec::parse(pending) else {
        return Ok(None);
    };
    let message = if pd.is_zero() {
        "Can only create credit lines if the order has a positive or negative pending difference"
    } else if !negative(&pd) && negative(&amount) {
        "Can only create positive credit lines if the order has a positive pending difference"
    } else if negative(&pd) && !negative(&amount) && !amount.is_zero() {
        "Can only create negative credit lines if the order has a negative pending difference"
    } else if negative(&pd) && !amount.abs().le(&pd.abs()) {
        "Cannot create more negative credit lines with amount more than the pending difference"
    } else if !negative(&pd) && !amount.le(&pd) {
        "Cannot create more positive credit lines with amount more than the pending difference"
    } else {
        return Ok(None);
    };
    Ok(invalid(message.to_owned()))
}

/// `POST /admin/payments/:id/refund` (`refundPaymentWorkflow`): a missing payment (404) and, for
/// an `amount`, `validateRefundPaymentExceedsCapturedAmountStep` when the refunds would pass the
/// captures by at least 1 (the step allows the currency's epsilon). The refund itself (the
/// provider, a transaction, a credit line version): Medusa's.
pub async fn refund_payment(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin payment refund", |s, p, b| async move {
        refund_refusal(&s, &p, &b, &id).await
    })
    .await
}

async fn refund_refusal(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    use crate::decimal::Dec;
    if !is_id(id) {
        return Ok(None);
    }
    let Some(input) = object_body(parts, body) else {
        return Ok(None);
    };
    let parse = || -> Option<Option<Dec>> {
        let mut amount = None;
        for (k, v) in &input {
            match k.as_str() {
                "amount" => amount = Some(number(v).filter(|d| !d.is_zero() && !negative(d))?),
                "refund_reason_id" | "note" => {
                    writes::string(v)?;
                }
                "idempotency_key" => {
                    writes::string(v).filter(|s| (1..=255).contains(&s.chars().count()))?;
                }
                _ => return None,
            }
        }
        Some(amount)
    };
    let Some(amount) = parse() else {
        return Ok(None);
    };
    if prelude(state, parts, "admin/payments#retrieveTransformQueryConfig")
        .await
        .is_none()
    {
        return Ok(None);
    }
    let Some(row) = sqlx::query(
        "select (select array_agg(raw_amount->>'value') from capture c where c.payment_id = p.id \
                  and c.deleted_at is null) as captures, \
                (select array_agg(raw_amount->>'value') from refund r where r.payment_id = p.id \
                  and r.deleted_at is null) as refunds \
         from payment p where p.id = $1 and p.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    else {
        return Ok(Some(writes::error(
            404,
            "not_found",
            format!("Payment id not found: {id}"),
        )));
    };
    let Some(amount) = amount else {
        return Ok(None);
    };
    let sum = |col: &str| -> Option<Dec> {
        row.get::<Option<Vec<Option<String>>>, _>(col)
            .unwrap_or_default()
            .iter()
            .try_fold(Dec::zero(), |acc, v| {
                Some(acc.add(&Dec::parse(v.as_deref()?)?))
            })
    };
    let (Some(captured), Some(refunded)) = (sum("captures"), sum("refunds")) else {
        return Ok(None);
    };
    // captured - (refunded + amount) <= -1
    let left = captured.sub(&refunded.add(&amount));
    if left.add(&Dec::from(1)).le(&Dec::zero()) {
        return Ok(invalid(
            "You are not allowed to refund more than the captured amount".to_owned(),
        ));
    }
    Ok(None)
}

/// `POST /admin/orders/:id/payment-sessions/authorize`
/// (`authorizePaymentSessionForOrderWorkflow`): a missing session (404, whatever the order) and
/// a session not `pending_authorization` (400: every session of the system provider). The order
/// in the path is read only for the answer.
pub async fn authorize_session(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "admin order authorize session",
        |s, p, b| async move {
            if !is_id(&id) {
                return Ok(None);
            }
            let Some(input) = object_body(&p, &b) else {
                return Ok(None);
            };
            let (Some(session_id), 1) = (
                input.get("payment_session_id").and_then(writes::string),
                input.len(),
            ) else {
                return Ok(None);
            };
            if prelude(&s, &p, super::orders::RETRIEVE_CONFIG)
                .await
                .is_none()
            {
                return Ok(None);
            }
            let status: Option<String> = sqlx::query_scalar(
                "select status::text from payment_session where id = $1 and deleted_at is null",
            )
            .bind(&session_id)
            .fetch_optional(&s.db)
            .await?;
            Ok(match status.as_deref() {
                None => Some(writes::error(
                    404,
                    "not_found",
                    format!("PaymentSession id not found: {session_id}"),
                )),
                Some("pending_authorization") => None,
                Some(_) => not_allowed(&format!(
                    "Payment session {session_id} is not in pending_authorization status"
                )),
            })
        },
    )
    .await
}

/// `GET /admin/orders/:id/shipping-options` (`listShippingOptionsForOrderWorkflow`): a missing
/// order's 404. The list (the options of the order's sales channel locations, priced, with an
/// `insufficient_inventory` flag): Medusa's.
pub async fn shipping_options(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let plain =
        req.uri().query().is_none() && !req.headers().contains_key(axum::http::header::COOKIE);
    let headers = req.headers().clone();
    let answer = async {
        if !is_id(&id) || !plain || super::admin_user(&state, &headers).await.is_none() {
            return Ok(None);
        }
        Ok(match order_row(&state, &id).await? {
            None => order_not_found(&id),
            Some(_) => None,
        })
    }
    .await;
    crate::store::or_forward(&state, req, "admin order shipping options", answer).await
}

// ---------------------------------------------------------------------------------------------
// Order edits: POST /admin/order-edits/:id/shipping-method and POST / DELETE
// /admin/order-edits/:id/shipping-method/:action_id, their refusals

/// What the order edit writes need before their body: Medusa's bus, no cookie, no query string,
/// an admin user (as `order_edits.rs`).
async fn edit_prelude(state: &Shared, parts: &Parts) -> bool {
    state.events.is_some()
        && !parts.headers.contains_key(axum::http::header::COOKIE)
        && parts.uri.query().is_none()
        && super::admin_user(state, &parts.headers).await.is_some()
}

/// `z.record(...)`, `z.string()` and `z.number()` as the shipping method schemas take them,
/// each optionally `null`.
fn edit_field(v: &Value, kind: &str, nullable: bool) -> bool {
    match (kind, v) {
        (_, Value::Null) => nullable,
        ("string", v) => writes::string(v).is_some(),
        ("number", v) => number(v).is_some(),
        ("record", v) => crate::store::customer_writes::metadata(v).is_some(),
        _ => false,
    }
}

/// The order's live active changes (`pending` or `requested`).
async fn active_count(state: &Shared, order_id: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "select count(*) from order_change where order_id = $1 and deleted_at is null \
           and status in ('pending', 'requested')",
    )
    .bind(order_id)
    .fetch_one(&state.db)
    .await
}

fn no_active_change() -> Option<Response> {
    invalid("An active Order Change is required to proceed".to_owned())
}

/// `POST /admin/order-edits/:id/shipping-method` (`createOrderEditShippingMethodWorkflow`): the
/// order read first (404). The workflow never runs its validation step: with no active change it
/// fails later with a 500, and with one it adds the method. Only the 404 is answered.
pub async fn edit_add_shipping_method(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "order edit add shipping method",
        |s, p, b| async move {
            if !is_id(&id) {
                return Ok(None);
            }
            let Some(input) = object_body(&p, &b) else {
                return Ok(None);
            };
            let spec = [
                ("shipping_option_id", "string", false),
                ("custom_amount", "number", false),
                ("description", "string", false),
                ("internal_note", "string", false),
                ("metadata", "record", false),
            ];
            let valid = input.contains_key("shipping_option_id")
                && input.iter().all(|(k, v)| {
                    spec.iter()
                        .any(|(name, kind, nullable)| name == k && edit_field(v, kind, *nullable))
                });
            if !valid || !edit_prelude(&s, &p).await {
                return Ok(None);
            }
            Ok(match order_row(&s, &id).await? {
                None => order_not_found(&id),
                Some(_) => None,
            })
        },
    )
    .await
}

/// `POST` (`updateOrderEditShippingMethodWorkflow`: the order read, 404, then the active change,
/// 400 without one) and `DELETE` (`removeOrderEditShippingMethodWorkflow`: no order read; no
/// active change is a 400 even for a missing order) of
/// `/admin/order-edits/:id/shipping-method/:action_id`. A `custom_amount: null` reads the
/// action before validating (a 500 without a change), and an action that is missing or not a
/// `SHIPPING_ADD` is a plain `Error` (a 500): Medusa's, as every success.
// ported: POST, DELETE
pub async fn edit_shipping_method_action(
    State(state): State<Shared>,
    Path((id, _action_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method != axum::http::Method::POST && method != axum::http::Method::DELETE {
        return state.upstream.forward(req).await;
    }
    with_body(
        state,
        req,
        "order edit shipping method action",
        |s, p, b| async move {
            if !is_id(&id) {
                return Ok(None);
            }
            if method == axum::http::Method::DELETE {
                if !b.is_empty() || !edit_prelude(&s, &p).await {
                    return Ok(None);
                }
                return Ok((active_count(&s, &id).await? == 0)
                    .then(no_active_change)
                    .flatten());
            }
            let input = if b.is_empty() {
                Map::new()
            } else {
                let Some(input) = object_body(&p, &b) else {
                    return Ok(None);
                };
                input
            };
            let spec = [
                ("custom_amount", "number", true),
                ("internal_note", "string", true),
                ("metadata", "record", true),
            ];
            let valid = input.iter().all(|(k, v)| {
                spec.iter()
                    .any(|(name, kind, nullable)| name == k && edit_field(v, kind, *nullable))
            });
            if !valid
                || input.get("custom_amount") == Some(&Value::Null)
                || !edit_prelude(&s, &p).await
            {
                return Ok(None);
            }
            if order_row(&s, &id).await?.is_none() {
                return Ok(order_not_found(&id));
            }
            Ok((active_count(&s, &id).await? == 0)
                .then(no_active_change)
                .flatten())
        },
    )
    .await
}
