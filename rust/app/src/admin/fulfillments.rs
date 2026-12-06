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
use sqlx::{Postgres, Row, Transaction};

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

/// A whole quantity as Postgres prints a `numeric` Medusa wrote from a JavaScript number.
pub(crate) fn quantity(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with("00"))
        .then(|| text.parse().ok())
        .flatten()
}

/// A price as Medusa writes it (no trailing zeros): kept as its text.
fn plain_price(text: &str) -> bool {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && (int == "0" || !int.starts_with('0'))
        && (frac.is_empty() && !text.contains('.')
            || !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && !frac.ends_with('0'))
}

fn raw(text: &str) -> Value {
    json!({ "value": text, "precision": 20 })
}

/// An order item of the current version, with what the version copy and the fulfillment need.
pub(crate) struct Item {
    pub line_item_id: String,
    pub quantity: i64,
    pub fulfilled: i64,
    pub shipped: i64,
    pub delivered: i64,
    pub return_requested: i64,
    pub return_received: i64,
    pub return_dismissed: i64,
    pub written_off: i64,
    pub unit_price: String,
    pub metadata: Option<Value>,
    variant_id: Option<String>,
    product_id: Option<String>,
    title: String,
    variant_title: Option<String>,
    variant_sku: Option<String>,
    variant_barcode: Option<String>,
    requires_shipping: bool,
}

/// What a new order version is made from: the order's current items and shipping rows, and its
/// total (`T`), when the order holds nothing the copy here was not checked against.
pub(crate) struct Versioned {
    pub version: i32,
    pub items: Vec<Item>,
    pub(crate) shipping: Vec<sqlx::postgres::PgRow>,
    pub(crate) total: String,
}

/// The order's current version, for `applyChangesToOrder` with actions that change no total
/// (fulfill, ship, deliver). `None` for anything not checked.
pub(crate) async fn versioned(
    state: &Shared,
    order_id: &str,
    version: i32,
) -> Result<Option<Versioned>, sqlx::Error> {
    versioned_with(state, order_id, version, None).await
}

/// [`versioned`] for the confirmation of the order's one active change, `confirming`.
pub(crate) async fn versioned_with(
    state: &Shared,
    order_id: &str,
    version: i32,
    confirming: Option<&str>,
) -> Result<Option<Versioned>, sqlx::Error> {
    let db = &state.db;
    let blockers: i64 = sqlx::query_scalar(
        "select (select count(*) from order_transaction where order_id = $1 and deleted_at is null) \
           + (select count(*) from order_credit_line where order_id = $1 and deleted_at is null) \
           + (select count(*) from order_change where order_id = $1 and deleted_at is null \
                and status in ('pending', 'requested') and id is distinct from $3) \
           + (select count(*) from order_line_item_adjustment a join order_item i \
                on i.item_id = a.item_id where i.order_id = $1 and a.deleted_at is null) \
           + (select count(*) from order_shipping_method_adjustment a join order_shipping s \
                on s.shipping_method_id = a.shipping_method_id \
                where s.order_id = $1 and a.deleted_at is null) \
           + (select count(*) - 1 from order_summary where order_id = $1 and version = $2 \
                and deleted_at is null)",
    )
    .bind(order_id)
    .bind(version)
    .bind(confirming)
    .fetch_one(db)
    .await?;
    if blockers != 0 {
        return Ok(None);
    }
    let rows = sqlx::query(
        "select oi.item_id, oi.quantity::text as q, oi.fulfilled_quantity::text as f, \
           oi.shipped_quantity::text as s, oi.delivered_quantity::text as d, \
           oi.return_requested_quantity::text as rr, oi.return_received_quantity::text as rc, \
           oi.return_dismissed_quantity::text as rd, oi.written_off_quantity::text as wo, \
           oi.metadata, coalesce(oi.unit_price, li.unit_price)::text as unit_price, \
           oi.compare_at_unit_price is null and li.compare_at_unit_price is null as no_compare, \
           li.variant_id, li.product_id, li.title, li.variant_title, li.variant_sku, \
           li.variant_barcode, li.requires_shipping \
         from order_item oi join order_line_item li on li.id = oi.item_id and li.deleted_at is null \
         where oi.order_id = $1 and oi.version = $2 and oi.deleted_at is null order by oi.id",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for r in &rows {
        let q = |c: &str| quantity(&r.get::<String, _>(c));
        let (
            Some(quantity),
            Some(fulfilled),
            Some(shipped),
            Some(delivered),
            Some(rr),
            Some(rc),
            Some(rd),
            Some(wo),
        ) = (q("q"), q("f"), q("s"), q("d"), q("rr"), q("rc"), q("rd"), q("wo"))
        else {
            return Ok(None);
        };
        let unit_price: Option<String> = r.get("unit_price");
        let Some(unit_price) = unit_price.filter(|p| plain_price(p)) else {
            return Ok(None);
        };
        if quantity == 0 || !r.get::<bool, _>("no_compare") {
            return Ok(None);
        }
        items.push(Item {
            line_item_id: r.get("item_id"),
            quantity,
            fulfilled,
            shipped,
            delivered,
            return_requested: rr,
            return_received: rc,
            return_dismissed: rd,
            written_off: wo,
            unit_price,
            metadata: r
                .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
                .map(|j| j.0),
            variant_id: r.get("variant_id"),
            product_id: r.get("product_id"),
            title: r.get("title"),
            variant_title: r.get("variant_title"),
            variant_sku: r.get("variant_sku"),
            variant_barcode: r.get("variant_barcode"),
            requires_shipping: r.get("requires_shipping"),
        });
    }
    let shipping = sqlx::query(
        "select shipping_method_id, created_at, updated_at, return_id, claim_id, exchange_id \
         from order_shipping where order_id = $1 and version = $2 and deleted_at is null \
         order by id",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    if shipping.iter().any(|s| {
        s.get::<Option<String>, _>("return_id").is_some()
            || s.get::<Option<String>, _>("claim_id").is_some()
            || s.get::<Option<String>, _>("exchange_id").is_some()
    }) {
        return Ok(None);
    }
    // The order's total, as the module computes it for the new summary.
    let node = Node {
        fields: vec!["total".to_owned()],
        children: Vec::new(),
    };
    let Some(shape) = Shape::of(&node, &orders::defaults(super::orders::RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    let Some(order) = orders::read(db, order_id, shape, Mode::Graph, true).await? else {
        return Ok(None);
    };
    let Some(total) = order.get("total").and_then(js_number) else {
        return Ok(None);
    };
    Ok(Some(Versioned {
        version,
        items,
        shipping,
        total,
    }))
}

/// A number as JavaScript prints it, for the ones Rust prints the same way: whole numbers and
/// decimals between 1e-6 and 1e15, not negative.
fn js_number(v: &Value) -> Option<String> {
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    let f = v.as_f64()?;
    (f.is_finite() && f >= 0.0 && (f == 0.0 || (1e-6..1e15).contains(&f)))
        .then(|| f.to_string())
        .filter(|s| !s.contains('e'))
}

/// Which quantity of an order item an action adds to.
#[derive(Clone, Copy)]
pub(crate) enum Counter {
    Fulfilled,
    Shipped,
    Delivered,
    /// A fulfillment canceled: its quantity taken off the fulfilled one.
    Unfulfilled,
}

/// `createOrderChange_` + `confirmOrderChange_` for actions that change no total: the change
/// (confirmed), its actions (applied), the order's items and shipping rows copied to the new
/// version with the action's quantities added, the new summary, the order's version. Returns the
/// change id and the action ids, for their events.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_new_version(
    tx: &mut Transaction<'_, Postgres>,
    order_id: &str,
    current: &Versioned,
    created_by: Option<&str>,
    (reference, reference_id): (&str, &str),
    (action, counter): (&str, Counter),
    changes: &[(String, i64, Value)],
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(String, Vec<String>), sqlx::Error> {
    let version = current.version + 1;
    let change_id = new_id("ordch");
    sqlx::query(
        "insert into order_change (id, order_id, version, status, created_by, confirmed_at, \
           created_at, updated_at) values ($1, $2, $3, 'confirmed', $4, $5, $5, $5)",
    )
    .bind(&change_id)
    .bind(order_id)
    .bind(version)
    .bind(created_by)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    let mut action_ids = Vec::new();
    for (line_item_id, _, quantity) in changes {
        let id = new_id("ordchact");
        sqlx::query(
            "insert into order_change_action (id, order_id, version, order_change_id, reference, \
               reference_id, action, details, applied, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, true, $9, $9)",
        )
        .bind(&id)
        .bind(order_id)
        .bind(version)
        .bind(&change_id)
        .bind(reference)
        .bind(reference_id)
        .bind(action)
        .bind(json!({ "reference_id": line_item_id, "quantity": quantity }))
        .bind(at)
        .execute(&mut **tx)
        .await?;
        action_ids.push(id);
    }
    for item in &current.items {
        let added: i64 = changes
            .iter()
            .filter(|(id, _, _)| *id == item.line_item_id)
            .map(|(_, n, _)| n)
            .sum();
        let (fulfilled, shipped, delivered) = match counter {
            Counter::Fulfilled => (item.fulfilled + added, item.shipped, item.delivered),
            Counter::Shipped => (item.fulfilled, item.shipped + added, item.delivered),
            Counter::Delivered => (item.fulfilled, item.shipped, item.delivered + added),
            Counter::Unfulfilled => (item.fulfilled - added, item.shipped, item.delivered),
        };
        let n = |v: i64| v.to_string();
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
        .bind(new_id("orditem"))
        .bind(order_id)
        .bind(version)
        .bind(&item.line_item_id)
        .bind(n(item.quantity))
        .bind(raw(&n(item.quantity)))
        .bind(n(fulfilled))
        .bind(raw(&n(fulfilled)))
        .bind(n(shipped))
        .bind(raw(&n(shipped)))
        .bind(n(item.return_requested))
        .bind(raw(&n(item.return_requested)))
        .bind(n(item.return_received))
        .bind(raw(&n(item.return_received)))
        .bind(n(item.return_dismissed))
        .bind(raw(&n(item.return_dismissed)))
        .bind(n(item.written_off))
        .bind(raw(&n(item.written_off)))
        .bind(item.metadata.clone())
        .bind(at)
        .bind(n(delivered))
        .bind(raw(&n(delivered)))
        .bind(&item.unit_price)
        .bind(raw(&item.unit_price))
        .execute(&mut **tx)
        .await?;
    }
    for s in &current.shipping {
        // The copy keeps the row's own dates (`{ ...detail, version }` without its id).
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(new_id("ordspmv"))
        .bind(order_id)
        .bind(version)
        .bind(s.get::<String, _>("shipping_method_id"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("created_at"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("updated_at"))
        .execute(&mut **tx)
        .await?;
    }
    // `getSummaryFromOrder` with no transaction and no credit line.
    let t = &current.total;
    let totals = format!(
        "{{\"paid_total\": 0, \"raw_paid_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"refunded_total\": 0, \"raw_refunded_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"accounting_total\": {t}, \"raw_accounting_total\": {{\"value\": \"{t}\", \"precision\": 20}}, \
         \"credit_line_total\": 0, \"raw_credit_line_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"transaction_total\": 0, \"raw_transaction_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"pending_difference\": {t}, \"raw_pending_difference\": {{\"value\": \"{t}\", \"precision\": 20}}, \
         \"current_order_total\": {t}, \"raw_current_order_total\": {{\"value\": \"{t}\", \"precision\": 20}}, \
         \"original_order_total\": {t}, \"raw_original_order_total\": {{\"value\": \"{t}\", \"precision\": 20}}}}"
    );
    sqlx::query(
        "insert into order_summary (id, order_id, version, totals, created_at, updated_at) \
         values ($1, $2, $3, $4::jsonb, $5, $5)",
    )
    .bind(new_id("ordsum"))
    .bind(order_id)
    .bind(version)
    .bind(totals)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    sqlx::query("update \"order\" set version = $2, updated_at = $3 where id = $1")
        .bind(order_id)
        .bind(version)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok((change_id, action_ids))
}

/// The events of a confirmed order change made by the module.
pub(crate) fn change_events(events: &mut Published, change_id: &str, action_ids: &[String]) {
    events.module(
        "order.order-change.created",
        ("order", "order_change", "created"),
        change_id,
    );
    for id in action_ids {
        events.module(
            "order.order-change-action.created",
            ("order", "order_change_action", "created"),
            id,
        );
    }
    events.module(
        "order.order-change.updated",
        ("order", "order_change", "updated"),
        change_id,
    );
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
