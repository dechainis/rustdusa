//! `POST /admin/orders/:id/fulfillments`: `createOrderFulfillmentWorkflow`
//! (`@medusajs/core-flows/dist/order/workflows/create-fulfillment.js`) with Medusa's manual
//! fulfillment provider, and the fulfillment's shipment ([`create_shipment`]). See `rust/research/order-lifecycle.md`.
//!
//! What the workflow writes, all in one transaction here:
//! - the fulfillment module's `createFulfillment`: a `fulfillment_address` copied from the order's
//!   shipping address (its `created_at` and `updated_at` included), the `fulfillment` (packed now,
//!   `data` the provider's `{}`), one `fulfillment_item` per reservation of each item;
//! - the `order_fulfillment` link;
//! - the inventory: each reservation's quantity less the fulfilled one (deleted at 0), the level's
//!   `stocked_quantity` and `reserved_quantity` less it;
//! - the order module's `registerFulfillment`: an order change (confirmed) of one `FULFILL_ITEM`
//!   action per item, applied as a new order version (`applyChangesToOrder`): every item's
//!   `order_item` row and every `order_shipping` row copied to the new version (the items with
//!   their line item's unit price, the fulfilled quantities added), a new `order_summary`, the
//!   order's `version`;
//! - the events: `order.fulfillment_created`, `inventory-level.updated`,
//!   `reservation-item.updated` / `.deleted`, and the modules' own.
//!
//! Answered with no query but `fields` and a body of `items` (and `no_notification`) when every
//! item: exists in the order's current version, requires shipping, has a live variant that
//! manages inventory through one inventory item (required quantity 1), whose product's shipping
//! profile is the option's, and one reservation at the option's stock location holding at least
//! the quantity to fulfill (which the order item also has left to fulfill). The order: not
//! canceled, one shipping method (whose option, with the manual provider, picks the location),
//! a shipping address, no order change in progress, no transaction, credit line or adjustment,
//! one summary row, whole quantities, plain prices, and an answer the order reader takes.
//! Anything else, Medusa's refusals included, goes to Medusa.

use super::writes::{self, Published, object_body, prelude};
use crate::{
    Shared,
    auth_routes::with_body,
    fields::Node,
    store::{
        is_id, new_id,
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
use serde_json::{Value, json};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

/// The manual provider of `@medusajs/fulfillment-manual`, the only one ported.
const MANUAL: &str = "manual_manual";

/// One item of the body: an order line item and the quantity to fulfill.
struct Wanted {
    id: String,
    quantity: i64,
}

/// A whole, positive JavaScript number, as `z.number()` takes it.
fn whole(v: &Value) -> Option<i64> {
    let n = v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9e15)
            .map(|f| f as i64)
    })?;
    (n > 0).then_some(n)
}

fn parse_body(parts: &Parts, body: &[u8]) -> Option<(Vec<Wanted>, Option<bool>)> {
    let input = object_body(parts, body)?;
    let mut items = None;
    let mut no_notification = None;
    for (k, v) in &input {
        match k.as_str() {
            "items" => {
                let mut list: Vec<Wanted> = Vec::new();
                for item in v.as_array()? {
                    let item = item.as_object()?;
                    if item.len() != 2 {
                        return None;
                    }
                    let id = writes::string(item.get("id")?)?;
                    if !is_id(&id) || list.iter().any(|w| w.id == id) {
                        return None;
                    }
                    list.push(Wanted {
                        id,
                        quantity: whole(item.get("quantity")?)?,
                    });
                }
                if list.is_empty() {
                    return None;
                }
                items = Some(list);
            }
            "no_notification" => no_notification = Some(v.as_bool()?),
            _ => return None,
        }
    }
    Some((items?, no_notification))
}

// The order version helpers moved to the order change core; re-exported for the callers here
// and in `order_rest`.
pub(crate) use crate::order_changes::{
    Counter, Versioned, apply_new_version, change_events, quantity, versioned, versioned_with,
};
#[cfg(test)]
use crate::order_changes::{js_number, plain_price};

fn raw(text: &str) -> Value {
    json!({ "value": text, "precision": 20 })
}

pub async fn create_for_order(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin order fulfillment", |s, p, b| async move {
        create(&s, &p, &b, &id).await
    })
    .await
}

/// One reservation to draw from, with its level.
struct Draw {
    item: usize,
    quantity: i64,
    reservation_id: String,
    reservation_quantity: i64,
    inventory_item_id: String,
    level_id: String,
    stocked: i64,
    reserved: i64,
    sku: String,
    title: String,
}

async fn create(state: &Shared, parts: &Parts, body: &[u8], order_id: &str) -> Answer {
    if let Some(answer) = super::order_refusals::fulfillment(state, parts, body, order_id).await? {
        return Ok(Some(answer));
    }
    if !is_id(order_id) {
        return Ok(None);
    }
    let Some((wanted, no_notification)) = parse_body(parts, body) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, super::orders::RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    let db = &state.db;
    let Some(order) = sqlx::query(
        "select status::text as status, version, shipping_address_id from \"order\" \
         where id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    let status: String = order.get("status");
    let version: i32 = order.get("version");
    if status == "canceled" || status == "draft" {
        return Ok(None);
    }
    let Some(address_id) = order.get::<Option<String>, _>("shipping_address_id") else {
        return Ok(None);
    };
    let Some(current) = versioned(state, order_id, version).await? else {
        return Ok(None);
    };
    // The answer is read before writing: an order the reader declines goes to Medusa whole.
    if graph_order(state, order_id, &p.node).await?.is_none() {
        return Ok(None);
    }

    // The shipping option of the order's one shipping method, its profile and location.
    let methods = sqlx::query(
        "select m.shipping_option_id, m.data from order_shipping s \
         join order_shipping_method m on m.id = s.shipping_method_id and m.deleted_at is null \
         where s.order_id = $1 and s.version = $2 and s.deleted_at is null",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    let [method] = methods.as_slice() else {
        return Ok(None);
    };
    let Some(option_id) = method.get::<Option<String>, _>("shipping_option_id") else {
        return Ok(None);
    };
    let Some(option) = sqlx::query(
        "select o.provider_id, o.shipping_profile_id, \
           (select array_agg(l.stock_location_id) from location_fulfillment_set l \
              where l.fulfillment_set_id = z.fulfillment_set_id and l.deleted_at is null) \
              as locations \
         from shipping_option o join service_zone z on z.id = o.service_zone_id \
         where o.id = $1 and o.deleted_at is null",
    )
    .bind(&option_id)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    let locations: Option<Vec<String>> = option.get("locations");
    let (Some(provider), Some(profile), Some([location])) = (
        option.get::<Option<String>, _>("provider_id"),
        option.get::<Option<String>, _>("shipping_profile_id"),
        locations.as_deref(),
    ) else {
        return Ok(None);
    };
    if provider != MANUAL {
        return Ok(None);
    }
    let location = location.clone();

    // Every item requires shipping, as `throwIfItemsAreNotGroupedByShippingRequirement` and the
    // fulfillment's `requires_shipping` need here, and draws on one reservation.
    let mut draws = Vec::new();
    for w in &wanted {
        let Some(index) = current.items.iter().position(|i| i.line_item_id == w.id) else {
            return Ok(None);
        };
        let item = &current.items[index];
        if !item.requires_shipping || w.quantity > item.quantity - item.fulfilled {
            return Ok(None);
        }
        let (Some(variant_id), Some(product_id)) = (&item.variant_id, &item.product_id) else {
            return Ok(None);
        };
        let Some(found) = sqlx::query(
            "select v.manage_inventory, v.product_id, \
               (select array_agg(s.shipping_profile_id) from product_shipping_profile s \
                  where s.product_id = v.product_id and s.deleted_at is null) as profiles, \
               (select array_agg(i.inventory_item_id || ':' || i.required_quantity) \
                  from product_variant_inventory_item i \
                  where i.variant_id = v.id and i.deleted_at is null) as inventory \
             from product_variant v join product p on p.id = v.product_id and p.deleted_at is null \
             where v.id = $1 and v.deleted_at is null",
        )
        .bind(variant_id)
        .fetch_optional(db)
        .await?
        else {
            return Ok(None);
        };
        let profiles: Option<Vec<String>> = found.get("profiles");
        let inventory: Option<Vec<String>> = found.get("inventory");
        if !found.get::<bool, _>("manage_inventory")
            || found.get::<String, _>("product_id") != *product_id
            || profiles.as_deref() != Some(std::slice::from_ref(&profile))
        {
            return Ok(None);
        }
        let Some([link]) = inventory.as_deref() else {
            return Ok(None);
        };
        let Some((inventory_item_id, "1")) = link.split_once(':') else {
            return Ok(None);
        };
        let reservations = sqlx::query(
            "select r.id, r.quantity::text as q, r.inventory_item_id, r.location_id, \
               r.raw_quantity->>'value' as raw_q \
             from reservation_item r where r.line_item_id = $1 and r.deleted_at is null",
        )
        .bind(&w.id)
        .fetch_all(db)
        .await?;
        let [reservation] = reservations.as_slice() else {
            return Ok(None);
        };
        let reserved_text: String = reservation.get("q");
        let Some(reservation_quantity) = quantity(&reserved_text) else {
            return Ok(None);
        };
        if reservation.get::<Option<String>, _>("raw_q").as_deref() != Some(reserved_text.as_str())
            || reservation.get::<String, _>("inventory_item_id") != inventory_item_id
            || reservation.get::<String, _>("location_id") != location
            || w.quantity > reservation_quantity
        {
            return Ok(None);
        }
        let Some(level) = sqlx::query(
            "select l.id, l.stocked_quantity::text as s, l.reserved_quantity::text as r, \
               l.raw_stocked_quantity->>'value' as raw_s, l.raw_reserved_quantity->>'value' as raw_r, \
               i.title, i.sku \
             from inventory_level l join inventory_item i on i.id = l.inventory_item_id \
             where l.inventory_item_id = $1 and l.location_id = $2 and l.deleted_at is null",
        )
        .bind(inventory_item_id)
        .bind(&location)
        .fetch_optional(db)
        .await?
        else {
            return Ok(None);
        };
        let (s, r): (String, String) = (level.get("s"), level.get("r"));
        let (Some(stocked), Some(reserved)) = (quantity(&s), quantity(&r)) else {
            return Ok(None);
        };
        if level.get::<Option<String>, _>("raw_s").as_deref() != Some(s.as_str())
            || level.get::<Option<String>, _>("raw_r").as_deref() != Some(r.as_str())
            || reserved < w.quantity
            || draws.iter().any(|d: &Draw| d.level_id == level.get::<String, _>("id"))
        {
            return Ok(None);
        }
        // `iItem.inventory.title || variant_title || title`, and the same for the sku.
        let nonempty = |s: Option<String>| s.filter(|s| !s.is_empty());
        let title = nonempty(level.get("title"))
            .or_else(|| nonempty(item.variant_title.clone()))
            .unwrap_or_else(|| item.title.clone());
        let sku = nonempty(level.get("sku"))
            .or_else(|| nonempty(item.variant_sku.clone()))
            .unwrap_or_default();
        draws.push(Draw {
            item: index,
            quantity: w.quantity,
            reservation_id: reservation.get("id"),
            reservation_quantity,
            inventory_item_id: inventory_item_id.to_owned(),
            level_id: level.get("id"),
            stocked,
            reserved,
            sku,
            title,
        });
    }

    let at = writes::now();
    let mut tx = state.db.begin().await?;
    // Nothing changed since the checks: the order's version and the reservations are locked.
    let still: Option<i32> =
        sqlx::query_scalar("select version from \"order\" where id = $1 for update")
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await?;
    if still != Some(version) {
        return Ok(None);
    }
    for d in &draws {
        let same: Option<String> = sqlx::query_scalar(
            "select quantity::text from reservation_item where id = $1 and deleted_at is null \
             for update",
        )
        .bind(&d.reservation_id)
        .fetch_optional(&mut *tx)
        .await?;
        if same.as_deref().and_then(quantity) != Some(d.reservation_quantity) {
            return Ok(None);
        }
    }

    // The fulfillment module.
    let address_id = {
        let id = new_id("fuladdr");
        let copied = sqlx::query(
            "insert into fulfillment_address (id, company, first_name, last_name, address_1, \
               address_2, city, country_code, province, postal_code, phone, metadata, created_at, \
               updated_at) \
             select $1, company, first_name, last_name, address_1, address_2, city, country_code, \
               province, postal_code, phone, metadata, created_at, updated_at \
             from order_address where id = $2 and deleted_at is null",
        )
        .bind(&id)
        .bind(&address_id)
        .execute(&mut *tx)
        .await?;
        if copied.rows_affected() != 1 {
            return Ok(None);
        }
        id
    };
    let fulfillment_id = new_id("ful");
    sqlx::query(
        "insert into fulfillment (id, location_id, packed_at, data, provider_id, \
           shipping_option_id, delivery_address_id, created_at, updated_at, created_by, \
           requires_shipping) values ($1, $2, $3, '{}'::jsonb, $4, $5, $6, $3, $3, $7, true)",
    )
    .bind(&fulfillment_id)
    .bind(&location)
    .bind(at)
    .bind(MANUAL)
    .bind(&option_id)
    .bind(&address_id)
    .bind(&p.actor)
    .execute(&mut *tx)
    .await?;
    let mut fulfillment_items = Vec::new();
    for d in &draws {
        let item = &current.items[d.item];
        let id = new_id("fulit");
        let n = d.quantity.to_string();
        sqlx::query(
            "insert into fulfillment_item (id, title, sku, barcode, quantity, raw_quantity, \
               line_item_id, inventory_item_id, fulfillment_id, created_at, updated_at) \
             values ($1, $2, $3, $4, $5::numeric, $6, $7, $8, $9, $10, $10)",
        )
        .bind(&id)
        .bind(&d.title)
        .bind(&d.sku)
        .bind(item.variant_barcode.clone().unwrap_or_default())
        .bind(&n)
        .bind(raw(&n))
        .bind(&item.line_item_id)
        .bind(&d.inventory_item_id)
        .bind(&fulfillment_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        fulfillment_items.push(id);
    }
    let link_id = new_id("ordful");
    sqlx::query("insert into order_fulfillment (id, order_id, fulfillment_id) values ($1, $2, $3)")
        .bind(&link_id)
        .bind(order_id)
        .bind(&fulfillment_id)
        .execute(&mut *tx)
        .await?;

    // The inventory: the stock goes down, then each reservation (and the level's reserved
    // quantity) by what was fulfilled.
    let mut updated_reservations = Vec::new();
    let mut deleted_reservations = Vec::new();
    for d in &draws {
        let stocked = (d.stocked - d.quantity).to_string();
        let reserved = (d.reserved - d.quantity).to_string();
        sqlx::query(
            "update inventory_level set stocked_quantity = $2::numeric, raw_stocked_quantity = $3, \
               reserved_quantity = $4::numeric, raw_reserved_quantity = $5, updated_at = $6 \
             where id = $1",
        )
        .bind(&d.level_id)
        .bind(&stocked)
        .bind(raw(&stocked))
        .bind(&reserved)
        .bind(raw(&reserved))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        let left = d.reservation_quantity - d.quantity;
        if left == 0 {
            sqlx::query(
                "update reservation_item set deleted_at = $2, updated_at = $2 where id = $1",
            )
            .bind(&d.reservation_id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            deleted_reservations.push(d.reservation_id.clone());
        } else {
            let left = left.to_string();
            sqlx::query(
                "update reservation_item set quantity = $2::numeric, raw_quantity = $3, \
                   updated_at = $4 where id = $1",
            )
            .bind(&d.reservation_id)
            .bind(&left)
            .bind(raw(&left))
            .bind(at)
            .execute(&mut *tx)
            .await?;
            updated_reservations.push(d.reservation_id.clone());
        }
    }

    // The order module: the change and the new version.
    let changes: Vec<(String, i64, Value)> = draws
        .iter()
        .map(|d| {
            (
                current.items[d.item].line_item_id.clone(),
                d.quantity,
                json!(d.quantity),
            )
        })
        .collect();
    let (change_id, action_ids) = apply_new_version(
        &mut tx,
        order_id,
        &current,
        Some(&p.actor),
        ("fulfillment", &fulfillment_id),
        ("FULFILL_ITEM", Counter::Fulfilled),
        &changes,
        at,
    )
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    let mut created = json!({ "order_id": order_id, "fulfillment_id": fulfillment_id });
    if let Some(flag) = no_notification {
        created["no_notification"] = flag.into();
    }
    events.workflow("order.fulfillment_created", order_id);
    if let Some(last) = events.events.last_mut() {
        last.data = created;
    }
    for d in &draws {
        workflow_event(&mut events, "inventory-level.updated", &d.level_id, order_id);
    }
    for id in &updated_reservations {
        workflow_event(&mut events, "reservation-item.updated", id, order_id);
    }
    for id in &deleted_reservations {
        workflow_event(&mut events, "reservation-item.deleted", id, order_id);
    }
    events.module(
        "fulfillment.fulfillment-address.created",
        ("fulfillment", "fulfillment_address", "created"),
        &address_id,
    );
    events.module(
        "fulfillment.fulfillment.created",
        ("fulfillment", "fulfillment", "created"),
        &fulfillment_id,
    );
    for id in &fulfillment_items {
        events.module(
            "fulfillment.fulfillment-item.created",
            ("fulfillment", "fulfillment_item", "created"),
            id,
        );
    }
    // The level is updated twice: once for the stock, once for the reservation.
    for d in &draws {
        for _ in 0..2 {
            events.module(
                "inventory.inventory-level.updated",
                ("inventory", "inventory_level", "updated"),
                &d.level_id,
            );
        }
    }
    for id in &updated_reservations {
        events.module(
            "inventory.reservation-item.updated",
            ("inventory", "reservation_item", "updated"),
            id,
        );
    }
    for id in &deleted_reservations {
        events.module(
            "inventory.reservation-item.deleted",
            ("inventory", "reservation_item", "deleted"),
            id,
        );
    }
    events.link(
        &ORDER_FULFILLMENT,
        "attached",
        ORDER_FULFILLMENT.attached,
        std::slice::from_ref(&link_id),
    );
    change_events(&mut events, &change_id, &action_ids);
    events
        .publish(p.events, &format!("fulfillment {fulfillment_id} created"))
        .await;
    Ok(Some(answer(state, order_id, &p.node).await))
}

/// A workflow's event that names the order too (`inventory-level.updated`).
fn workflow_event(events: &mut Published, name: &'static str, id: &str, order_id: &str) {
    events.workflow(name, id);
    if let Some(last) = events.events.last_mut() {
        last.data = json!({ "id": id, "order_id": order_id });
    }
}

/// The order-fulfillment link (`defineLink(Order, Fulfillment)`).
const ORDER_FULFILLMENT: writes::Link = writes::Link {
    table: "order_fulfillment",
    prefix: "ordful",
    source: "OrderOrderFulfillmentFulfillmentLink",
    object: "LinkOrderFulfillment",
    attached: "LinkOrderFulfillment.attached",
    detached: "LinkOrderFulfillment.detached",
};

/// The order answered by the route: a plain `remoteQuery` with the request's `fields`.
async fn graph_order(state: &Shared, id: &str, node: &Node) -> Result<Option<Value>, sqlx::Error> {
    let Some(shape) = Shape::of(node, &orders::defaults(super::orders::RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    Ok(orders::read(&state.db, id, shape, Mode::Graph, true)
        .await?
        .map(Value::Object))
}

async fn answer(state: &Shared, id: &str, node: &Node) -> Response {
    let found = graph_order(state, id, node).await;
    match found {
        Ok(Some(order)) => {
            if let Some(res) = reply(StatusCode::OK, json!({ "order": order })) {
                return res;
            }
            eprintln!("rustdusa: order {id} fulfilled, but its answer has numbers not ported");
        }
        Ok(None) => eprintln!("rustdusa: order {id} fulfilled, but its answer was declined"),
        Err(err) => eprintln!("rustdusa: order {id} fulfilled, but its answer failed: {err}"),
    }
    writes::error(500, "unknown_error", "An unknown error occurred.".to_owned())
}

/// `POST /admin/orders/:id/fulfillments/:fulfillment_id/shipments`:
/// `createOrderShipmentWorkflow`. The fulfillment module's `createShipment` (refused when the
/// fulfillment is shipped, canceled or has no shipping option) sets `shipped_at` and
/// `marked_shipped_by` and creates the labels; `registerShipment` makes a `SHIP_ITEM` version
/// whose quantities are the fulfillment's items (the body's `items` are only checked to be in the
/// order), divided by the inventory item's required quantity: a big number, written as a string
/// in the action. Events: `shipment.created`, the order change's, the labels' and
/// `fulfillment.fulfillment.updated`.
///
/// Answered for a body of `items` (in the order), at least one label (`tracking_number`,
/// `tracking_url`, `label_url`) and `no_notification`, on a fulfillment of this order with one
/// item per line item, each of a live variant with one inventory item (required quantity 1), and
/// an order [`versioned`] takes.
pub async fn create_shipment(
    State(state): State<Shared>,
    Path((id, fulfillment_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "admin order shipment", |s, p, b| async move {
        ship(&s, &p, &b, &id, &fulfillment_id).await
    })
    .await
}

/// `safeHttpUrl` for the URLs taken here: empty, `#`, or a plain `http(s)://host/path`.
pub(crate) fn safe_url(s: &str) -> bool {
    if s.is_empty() || s == "#" {
        return true;
    }
    let Some(rest) = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
    else {
        return false;
    };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    !host.is_empty()
        && host
            .split('.')
            .all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~/?=&+".contains(&b))
}

struct Label {
    tracking_number: String,
    tracking_url: String,
    label_url: String,
}

fn parse_shipment(parts: &Parts, body: &[u8]) -> Option<(Vec<String>, Vec<Label>, Option<bool>)> {
    let input = object_body(parts, body)?;
    let (mut items, mut labels, mut no_notification) = (None, None, None);
    for (k, v) in &input {
        match k.as_str() {
            "items" => {
                let mut ids = Vec::new();
                for item in v.as_array()? {
                    let item = item.as_object()?;
                    if item.len() != 2 || !item.get("quantity")?.is_number() {
                        return None;
                    }
                    let id = writes::string(item.get("id")?)?;
                    if !is_id(&id) {
                        return None;
                    }
                    ids.push(id);
                }
                items = Some(ids);
            }
            "labels" => {
                let mut list = Vec::new();
                for label in v.as_array()? {
                    let label = label.as_object()?;
                    if label.len() != 3 {
                        return None;
                    }
                    let field = |k: &str| writes::string(label.get(k)?);
                    let (tracking_number, tracking_url, label_url) =
                        (field("tracking_number")?, field("tracking_url")?, field("label_url")?);
                    if !safe_url(&tracking_url) || !safe_url(&label_url) {
                        return None;
                    }
                    list.push(Label {
                        tracking_number,
                        tracking_url,
                        label_url,
                    });
                }
                labels = Some(list);
            }
            "no_notification" => no_notification = Some(v.as_bool()?),
            _ => return None,
        }
    }
    let (items, labels) = (items?, labels?);
    (!items.is_empty() && !labels.is_empty()).then_some((items, labels, no_notification))
}

async fn ship(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    order_id: &str,
    fulfillment_id: &str,
) -> Answer {
    if !is_id(order_id) || !is_id(fulfillment_id) {
        return Ok(None);
    }
    let Some((items, labels, no_notification)) = parse_shipment(parts, body) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, super::orders::RETRIEVE_CONFIG).await else {
        return Ok(None);
    };
    let db = &state.db;
    let Some(order) = sqlx::query(
        "select status::text as status, version from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    let status: String = order.get("status");
    let version: i32 = order.get("version");
    if status == "canceled" || status == "draft" {
        return Ok(None);
    }
    let Some(fulfillment) = sqlx::query(
        "select f.shipped_at is null and f.canceled_at is null and f.shipping_option_id is not null \
           as open \
         from fulfillment f join order_fulfillment l on l.fulfillment_id = f.id \
           and l.order_id = $2 and l.deleted_at is null \
         where f.id = $1 and f.deleted_at is null",
    )
    .bind(fulfillment_id)
    .bind(order_id)
    .fetch_optional(db)
    .await?
    else {
        return Ok(None);
    };
    if !fulfillment.get::<bool, _>("open") {
        return Ok(None);
    }
    let Some(current) = versioned(state, order_id, version).await? else {
        return Ok(None);
    };
    if items
        .iter()
        .any(|id| !current.items.iter().any(|i| i.line_item_id == *id))
        || graph_order(state, order_id, &p.node).await?.is_none()
    {
        return Ok(None);
    }
    // The fulfillment's items: one per line item, of a variant with one inventory item.
    let fitems = sqlx::query(
        "select fi.line_item_id, fi.inventory_item_id, fi.quantity::text as q, \
           (select array_agg(i.inventory_item_id || ':' || i.required_quantity) \
              from order_line_item li \
              join product_variant v on v.id = li.variant_id and v.deleted_at is null \
              join product_variant_inventory_item i on i.variant_id = v.id and i.deleted_at is null \
              where li.id = fi.line_item_id) as inventory \
         from fulfillment_item fi where fi.fulfillment_id = $1 and fi.deleted_at is null",
    )
    .bind(fulfillment_id)
    .fetch_all(db)
    .await?;
    if fitems.is_empty() {
        return Ok(None);
    }
    let mut changes: Vec<(String, i64, Value)> = Vec::new();
    for f in &fitems {
        let Some(line_item_id) = f.get::<Option<String>, _>("line_item_id") else {
            return Ok(None);
        };
        let Some(n) = quantity(&f.get::<String, _>("q")) else {
            return Ok(None);
        };
        let inventory: Option<Vec<String>> = f.get("inventory");
        let expected = f
            .get::<Option<String>, _>("inventory_item_id")
            .map(|i| vec![format!("{i}:1")]);
        let Some(item) = current.items.iter().find(|i| i.line_item_id == line_item_id) else {
            return Ok(None);
        };
        if expected.is_none()
            || inventory != expected
            || changes.iter().any(|(id, _, _)| *id == line_item_id)
            || n == 0
            || n > item.fulfilled - item.shipped
        {
            return Ok(None);
        }
        changes.push((line_item_id, n, json!(n.to_string())));
    }

    let at = writes::now();
    let mut tx = state.db.begin().await?;
    let still: Option<i32> =
        sqlx::query_scalar("select version from \"order\" where id = $1 for update")
            .bind(order_id)
            .fetch_optional(&mut *tx)
            .await?;
    let shipped = sqlx::query(
        "update fulfillment set shipped_at = $2, marked_shipped_by = $3, updated_at = $2 \
         where id = $1 and shipped_at is null and canceled_at is null",
    )
    .bind(fulfillment_id)
    .bind(at)
    .bind(&p.actor)
    .execute(&mut *tx)
    .await?;
    if still != Some(version) || shipped.rows_affected() != 1 {
        return Ok(None);
    }
    let mut label_ids = Vec::new();
    for label in &labels {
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
        .execute(&mut *tx)
        .await?;
        label_ids.push(id);
    }
    let (change_id, action_ids) = apply_new_version(
        &mut tx,
        order_id,
        &current,
        Some(&p.actor),
        ("fulfillment", fulfillment_id),
        ("SHIP_ITEM", Counter::Shipped),
        &changes,
        at,
    )
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    events.workflow("shipment.created", fulfillment_id);
    if let (Some(flag), Some(last)) = (no_notification, events.events.last_mut()) {
        last.data["no_notification"] = flag.into();
    }
    change_events(&mut events, &change_id, &action_ids);
    for id in &label_ids {
        events.module(
            "fulfillment.fulfillment-label.created",
            ("fulfillment", "fulfillment_label", "created"),
            id,
        );
    }
    events.module(
        "fulfillment.fulfillment.updated",
        ("fulfillment", "fulfillment", "updated"),
        fulfillment_id,
    );
    events
        .publish(p.events, &format!("fulfillment {fulfillment_id} shipped"))
        .await;
    Ok(Some(answer(state, order_id, &p.node).await))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_as_medusa_writes_them() {
        assert_eq!(quantity("12"), Some(12));
        assert_eq!(quantity("1.5"), None);
        assert!(plain_price("10") && plain_price("22.75") && plain_price("0.5"));
        assert!(!plain_price("10.50") && !plain_price("010") && !plain_price("1."));
        assert_eq!(js_number(&json!(40)), Some("40".into()));
        assert_eq!(js_number(&json!(22.75)), Some("22.75".into()));
        assert_eq!(js_number(&json!(-1)), None);
        assert_eq!(whole(&json!(2)), Some(2));
        assert_eq!(whole(&json!(2.0)), Some(2));
        assert_eq!(whole(&json!(0)), None);
        assert_eq!(whole(&json!(1.5)), None);
    }

    #[test]
    fn urls_safe_http_url_takes() {
        assert!(safe_url("") && safe_url("#") && safe_url("https://track.example.com/1?n=2"));
        assert!(!safe_url("javascript:alert(1)") && !safe_url("https://") && !safe_url("ftp://x.y"));
        assert!(!safe_url("https://a b.c") && !safe_url("https://x.y/%zz"));
    }
}
