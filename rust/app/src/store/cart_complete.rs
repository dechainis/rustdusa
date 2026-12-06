//! `POST /store/carts/:id/complete`, as Medusa 2.23 runs it (`completeCartWorkflow` in
//! `@medusajs/core-flows`), for the plainest checkout: see `rust/research/complete-cart.md`.
//!
//! The workflow builds an order from the cart (the order module's `createOrders`: addresses
//! copied from the cart's, the order, its summary, its shipping methods and their version rows,
//! its line items and their version rows), links it to the cart and the payment collection,
//! marks the cart completed, reserves the inventory of the items (`reservation_item`, and the
//! levels' `reserved_quantity`), emits `order.placed` and `reservation-item.created`, and then
//! authorizes the payment session with the system provider (`authorizePaymentSession`: the
//! session `authorized`, a `payment` row, the collection `authorized`). The answer is
//! `{ type: "order", order }`, read with the request's `fields`.
//!
//! Answered here, all in one transaction, for a request with no credentials or a customer's token
//! (the route does not read the actor), no body or a JSON one (the route does not read it), and
//! only `fields`, on an open cart that:
//! - has items, every one with a live variant and product, no tax line, adjustment, custom or
//!   compare-at price, tax-exclusive, with a plain unit price and a whole quantity;
//! - has shipping methods without tax lines or adjustments, of live options whose shipping
//!   profiles cover the items that require shipping;
//! - has no credit line, no promotion, and a total above zero that a JavaScript number holds;
//! - has one payment collection, `not_paid`, with one `pending` session of `pp_system_default`
//!   (enabled in the cart's region) for the collection's whole amount, and no payment yet;
//! - reserves, for each item whose variant manages inventory, one inventory item (no backorder)
//!   at the one stock location of the cart's sales channel, which has the stock.
//!
//! The answer is the order read by [`super::orders::read`] (a plain `query.graph`), which takes
//! the default fields (totals, items, addresses, shipping methods, payment collections) and the
//! order's own columns, summary and totals ([`super::orders::Shape`]). Other fields, once the
//! write is done, send the request to Medusa as it came: the workflow finds the order linked to
//! the cart, skips the creation and answers it, writing nothing but its own bookkeeping. That
//! second run is also answered here
//! for a cart that already has its order ([`already_placed`]). Everything else (errors, a
//! logged-in customer, taxes, promotions, other providers) goes to Medusa untouched.
//!
//! **Known gap:** Medusa locks the cart with its locking module; rustdusa locks the cart, the
//! collection and the inventory levels' rows.

use super::{answerable, carts, is_id, js_number, new_id, orders, plain_query, reply};
use crate::{
    Shared,
    decimal::Dec,
    events::{Event, PRIORITY_CRITICAL},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Row, postgres::PgRow, types::Json};

const SYSTEM_PROVIDER: &str = "pp_system_default";

pub async fn complete(
    State(state): State<Shared>,
    Path(cart_id): Path<String>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return crate::medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    let answer = if ignored_body(&parts.headers, &bytes) {
        let work = complete_cart(&state, &cart_id, &parts.headers, parts.uri.query());
        crate::locking::hold(
            &state.locking,
            &cart_id,
            crate::locking::COMPLETE_CART,
            work,
        )
        .await
    } else {
        Ok(None)
    };
    let answer = match answer {
        Ok(Some(Outcome::Answer(res))) => return res,
        Ok(Some(Outcome::Written)) => {
            // The order is written: Medusa's route reads it, nothing to refuse.
            let req = Request::from_parts(parts, Body::from(bytes));
            return super::or_forward(&state, req, "complete cart", Ok(None)).await;
        }
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    };
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::Complete,
        req,
        "complete cart",
        answer,
    )
    .await
}

/// The route has no body validator and never reads the body: no body, or a JSON object the body
/// parser takes, changes nothing.
fn ignored_body(headers: &HeaderMap, body: &[u8]) -> bool {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    body.is_empty() || json && serde_json::from_slice::<Value>(body).is_ok_and(|v| v.is_object())
}

enum Outcome {
    /// The order was created here and its answer written here.
    Answer(Response),
    /// The order was created here; Medusa's route answers it (it finds the order linked to the
    /// cart and writes nothing).
    Written,
}

/// One item of the cart as the order copies it.
struct Item {
    row: PgRow,
    quantity: i64,
    price: String,
    /// The product's `is_giftcard` (the order takes it from the product, not from the item).
    giftcard: bool,
    /// The variant's inventory to reserve: inventory item, level, location, its quantity and
    /// the level's reserved quantity before.
    reserve: Option<(String, String, String, Dec, Dec)>,
}

async fn complete_cart(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Option<Outcome>, sqlx::Error> {
    let anonymous = super::cart_actor::anonymous_or_customer(headers);
    let node = plain_query(query).and_then(|mut q| {
        let node = super::take_fields(&mut q, orders::RETRIEVE_CONFIG);
        q.is_empty().then_some(node)
    });
    let (Some(node), true, true, Some(_)) =
        (node, anonymous, is_id(cart_id), state.events.as_ref())
    else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }
    let db = &state.db;

    // A cart already linked to an order: the workflow validates again and answers that order.
    let placed = sqlx::query_scalar::<_, String>(
        "select order_id from order_cart where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db)
    .await?;
    match placed.as_slice() {
        [] => {}
        [order_id] => return already_placed(db, cart_id, order_id, &node).await,
        _ => return Ok(None),
    }

    let mut tx = db.begin().await?;

    // The cart (`completeCartFields`), open and not yet linked to an order.
    let cart = sqlx::query(
        "select c.region_id, c.customer_id, c.sales_channel_id, c.email, c.currency_code, \
           c.shipping_address_id, c.billing_address_id, c.metadata, c.locale, \
           r.id is not null as region_live, \
           c.customer_id is null or exists(select 1 from customer u \
             where u.id = c.customer_id and u.deleted_at is null) as customer_ok, \
           exists(select 1 from order_cart o where o.cart_id = c.id and o.deleted_at is null) \
             as ordered, \
           exists(select 1 from cart_promotion p where p.cart_id = c.id and p.deleted_at is null) \
             as promoted, \
           exists(select 1 from credit_line l where l.cart_id = c.id and l.deleted_at is null) \
             as credited \
         from cart c left join region r on r.id = c.region_id and r.deleted_at is null \
         where c.id = $1 and c.deleted_at is null and c.completed_at is null for update of c",
    )
    .bind(cart_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(cart) = cart else {
        return Ok(None);
    };
    let plain_cart = cart.get::<bool, _>("region_live")
        && cart.get::<bool, _>("customer_ok")
        && !cart.get::<bool, _>("ordered")
        && !cart.get::<bool, _>("promoted")
        && !cart.get::<bool, _>("credited");
    let (Some(region), Some(channel), true) = (
        cart.get::<Option<String>, _>("region_id"),
        cart.get::<Option<String>, _>("sales_channel_id"),
        plain_cart,
    ) else {
        return Ok(None);
    };
    let currency = cart.get::<String, _>("currency_code");

    // `validateCartItemsStep` and what `prepareLineItemData` reads of each item.
    let rows = sqlx::query(
        "select i.id, i.title, i.subtitle, i.thumbnail, i.quantity, i.variant_id, \
           i.product_title, i.product_description, i.product_subtitle, i.product_type, \
           i.product_type_id, i.product_collection, i.product_handle, i.variant_sku, \
           i.variant_barcode, i.variant_title, i.variant_option_values, i.requires_shipping, \
           i.is_discountable, i.metadata, \
           coalesce(i.raw_unit_price->>'value', i.unit_price::text) as price, \
           i.unit_price::text as unit_price, \
           v.product_id as variant_product, v.manage_inventory, v.allow_backorder, \
           p.is_giftcard as product_giftcard, \
           (select string_agg(s.shipping_profile_id, ',') from product_shipping_profile s \
              where s.product_id = p.id and s.deleted_at is null) as profile, \
           i.requires_shipping is not null and i.is_discountable is not null \
           and not i.is_tax_inclusive and not i.is_custom_price \
           and i.compare_at_unit_price is null and i.raw_compare_at_unit_price is null \
           and v.id is not null and p.id is not null \
           and not exists(select 1 from cart_line_item_tax_line t \
                          where t.item_id = i.id and t.deleted_at is null) \
           and not exists(select 1 from cart_line_item_adjustment a \
                          where a.item_id = i.id and a.deleted_at is null) as plain \
         from cart_line_item i \
         left join product_variant v on v.id = i.variant_id and v.deleted_at is null \
         left join product p on p.id = v.product_id and p.deleted_at is null \
         where i.cart_id = $1 and i.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() || rows.iter().any(|r| !r.get::<bool, _>("plain")) {
        return Ok(None);
    }

    // The shipping methods, and `validateShippingStep`: every item that requires shipping has a
    // method of an option of its product's shipping profile.
    let methods = sqlx::query(
        "select m.id, m.name, m.description, m.is_tax_inclusive, m.shipping_option_id, m.data, \
           m.metadata, coalesce(m.raw_amount->>'value', m.amount::text) as amount, \
           m.amount::text as amount_column, o.shipping_profile_id, \
           o.id is not null \
           and not exists(select 1 from cart_shipping_method_tax_line t \
                          where t.shipping_method_id = m.id and t.deleted_at is null) \
           and not exists(select 1 from cart_shipping_method_adjustment a \
                          where a.shipping_method_id = m.id and a.deleted_at is null) as plain \
         from cart_shipping_method m \
         left join shipping_option o on o.id = m.shipping_option_id and o.deleted_at is null \
         where m.cart_id = $1 and m.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut *tx)
    .await?;
    if methods.iter().any(|m| {
        !m.get::<bool, _>("plain")
            || !prints_same(&m.get::<String, _>("amount"), m.get("amount_column"))
    }) {
        return Ok(None);
    }
    let profiles: Vec<Option<String>> = methods
        .iter()
        .map(|m| m.get("shipping_profile_id"))
        .collect();
    for r in &rows {
        if !r.get::<bool, _>("requires_shipping") {
            continue;
        }
        // One profile per product, as the link is defined.
        let profile = r.get::<Option<String>, _>("profile");
        if profile.as_ref().is_some_and(|p| p.contains(','))
            || !profiles.iter().any(|p| p.is_some() && *p == profile)
        {
            return Ok(None);
        }
    }

    // The addresses, copied to the order as they are (`{ ...cart.shipping_address }` without
    // its id: its dates too).
    let address = |id: Option<String>| async move {
        let Some(id) = id else {
            return Ok::<_, sqlx::Error>(Some(None));
        };
        let row = sqlx::query(
            "select customer_id, company, first_name, last_name, address_1, address_2, city, \
               country_code, province, postal_code, phone, metadata, created_at, updated_at \
             from cart_address where id = $1 and deleted_at is null",
        )
        .bind(id)
        .fetch_optional(db)
        .await?;
        Ok(row.map(Some))
    };
    let (Some(billing), Some(shipping)) = (
        address(cart.get("billing_address_id")).await?,
        address(cart.get("shipping_address_id")).await?,
    ) else {
        return Ok(None);
    };
    // `validateCartTaxCountryStep` fails a shipping address without a country: left to Medusa.
    if shipping
        .as_ref()
        .is_some_and(|a| a.get::<Option<String>, _>("country_code").is_none())
    {
        return Ok(None);
    }

    // The total, as the cart module computes it (no taxes, adjustments or credit lines here).
    let Some(input) = carts::totals_input(db, cart_id, &currency).await? else {
        return Ok(None);
    };
    let total = crate::totals::cart_totals(&input)
        .and_then(|t| t.cart.into_iter().find(|(n, _)| *n == "total"))
        .map(|(_, total)| total);
    let Some((total_raw, total_json)) = total.and_then(|t| {
        let raw = t.to_raw()?;
        let json = exact(&raw)?;
        (!t.le(&Dec::zero())).then_some((raw, json))
    }) else {
        return Ok(None);
    };

    // `validateCartPaymentsStep` and what `authorizePaymentSession` works on: one collection,
    // one pending session of the system provider for its whole amount.
    let collections = sqlx::query(
        "select p.id, p.status = 'not_paid' as open, p.currency_code, \
           p.amount::text as amount, p.raw_amount->>'value' as raw \
         from cart_payment_collection l \
         join payment_collection p on p.id = l.payment_collection_id and p.deleted_at is null \
         where l.cart_id = $1 and l.deleted_at is null for update of p",
    )
    .bind(cart_id)
    .fetch_all(&mut *tx)
    .await?;
    let [collection] = collections.as_slice() else {
        return Ok(None);
    };
    let collection_id: String = collection.get("id");
    let (Some(amount), Some(raw)) = (
        collection.get::<Option<String>, _>("amount"),
        collection.get::<Option<String>, _>("raw"),
    ) else {
        return Ok(None);
    };
    if !collection.get::<bool, _>("open") || !prints_same(&raw, Some(amount)) {
        return Ok(None);
    }
    let sessions = sqlx::query(
        "select s.id, s.currency_code, s.raw_amount->>'value' as raw, s.amount::text as amount, \
           s.provider_id = $2 and s.status = 'pending' and s.authorized_at is null \
           and not exists(select 1 from payment y where y.payment_session_id = s.id) as plain \
         from payment_session s where s.payment_collection_id = $1 and s.deleted_at is null",
    )
    .bind(&collection_id)
    .bind(SYSTEM_PROVIDER)
    .fetch_all(&mut *tx)
    .await?;
    let [session] = sessions.as_slice() else {
        return Ok(None);
    };
    let payments: i64 = sqlx::query_scalar(
        "select count(*) from payment where payment_collection_id = $1 and deleted_at is null",
    )
    .bind(&collection_id)
    .fetch_one(&mut *tx)
    .await?;
    let session_raw = session.get::<Option<String>, _>("raw");
    if !session.get::<bool, _>("plain")
        || payments > 0
        || session_raw.as_deref() != Some(raw.as_str())
        || !prints_same(&raw, session.get("amount"))
    {
        return Ok(None);
    }
    let session_id: String = session.get("id");
    let session_currency = session.get::<String, _>("currency_code").to_lowercase();
    let enabled: bool = sqlx::query_scalar(
        "select exists(select 1 from region_payment_provider r \
           join payment_provider p on p.id = r.payment_provider_id and p.deleted_at is null \
             and p.is_enabled \
           where r.region_id = $1 and r.payment_provider_id = $2 and r.deleted_at is null)",
    )
    .bind(&region)
    .bind(SYSTEM_PROVIDER)
    .fetch_one(&mut *tx)
    .await?;
    if !enabled {
        return Ok(None);
    }

    // `prepareConfirmInventoryInput` and `reserveInventoryStep` for the variants that manage
    // inventory: one inventory item each, at the one location of the sales channel.
    let locations = sqlx::query_scalar::<_, String>(
        "select l.stock_location_id from sales_channel_stock_location l \
         join stock_location s on s.id = l.stock_location_id and s.deleted_at is null \
         where l.sales_channel_id = $1 and l.deleted_at is null",
    )
    .bind(&channel)
    .fetch_all(&mut *tx)
    .await?;
    let mut items = Vec::with_capacity(rows.len());
    let mut reserved_items: Vec<String> = Vec::new();
    for row in rows {
        let quantity = i64::from(row.get::<i32, _>("quantity"));
        let price: String = row.get("price");
        if quantity <= 0 || !prints_same(&price, row.get("unit_price")) {
            return Ok(None);
        }
        let reserve = if row.get::<bool, _>("manage_inventory") {
            let [location] = locations.as_slice() else {
                return Ok(None);
            };
            if row.get::<bool, _>("allow_backorder") {
                return Ok(None);
            }
            let links = sqlx::query(
                "select l.inventory_item_id, l.required_quantity::text as required, \
                   (select lv.id from inventory_level lv where lv.inventory_item_id = i.id \
                      and lv.location_id = $2 and lv.deleted_at is null) as level \
                 from product_variant_inventory_item l \
                 join inventory_item i on i.id = l.inventory_item_id and i.deleted_at is null \
                 where l.variant_id = $1 and l.deleted_at is null",
            )
            .bind(row.get::<String, _>("variant_id"))
            .bind(location)
            .fetch_all(&mut *tx)
            .await?;
            let [link] = links.as_slice() else {
                return Ok(None);
            };
            let inventory_item: String = link.get("inventory_item_id");
            let needed = Dec::parse(&link.get::<String, _>("required"))
                .map(|r| r.mul(&Dec::from(quantity)))
                .and_then(|n| n.to_raw());
            let (Some(level), Some(needed)) = (link.get::<Option<String>, _>("level"), needed)
            else {
                return Ok(None);
            };
            // `ensureInventoryLevels` checks each reservation against the level's available
            // quantity (stocked less reserved).
            let found = sqlx::query(
                "select raw_reserved_quantity->>'value' as reserved, \
                   reserved_quantity::text as reserved_column, \
                   stocked_quantity - reserved_quantity >= $2::numeric as enough \
                 from inventory_level where id = $1 for update",
            )
            .bind(&level)
            .bind(&needed)
            .fetch_one(&mut *tx)
            .await?;
            let reserved = found.get::<Option<String>, _>("reserved");
            let reserved = reserved
                .filter(|r| prints_same(r, found.get("reserved_column")))
                .and_then(|r| Dec::parse(&r));
            let (Some(reserved), Some(needed), Some(true)) = (
                reserved,
                Dec::parse(&needed),
                found.get::<Option<bool>, _>("enough"),
            ) else {
                return Ok(None);
            };
            if reserved_items.contains(&inventory_item) {
                return Ok(None);
            }
            reserved_items.push(inventory_item.clone());
            Some((inventory_item, level, location.clone(), needed, reserved))
        } else {
            None
        };
        let giftcard = row.get::<bool, _>("product_giftcard");
        items.push(Item {
            row,
            quantity,
            price,
            giftcard,
            reserve,
        });
    }

    // The writes, in the order the workflow makes them.
    let now = super::cart_items::now();
    let order_id = new_id("order");
    let group = ulid::Ulid::new().to_string();
    let mut module_events: Vec<Event> = Vec::new();
    let module = |name: &'static str, id: &str, source: &str, object: &str, action: &str| {
        module_event(name, id, (source, object, action), &group)
    };

    // `createOrderAddresses_`: the billing address first, then the shipping one.
    let mut address_ids = [None, None];
    for (slot, found) in [&billing, &shipping].into_iter().enumerate() {
        let Some(a) = found else { continue };
        let id = new_id("ordaddr");
        sqlx::query(
            "insert into order_address (id, customer_id, company, first_name, last_name, \
               address_1, address_2, city, country_code, province, postal_code, phone, metadata, \
               created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(&id)
        .bind(a.get::<Option<String>, _>("customer_id"))
        .bind(a.get::<Option<String>, _>("company"))
        .bind(a.get::<Option<String>, _>("first_name"))
        .bind(a.get::<Option<String>, _>("last_name"))
        .bind(a.get::<Option<String>, _>("address_1"))
        .bind(a.get::<Option<String>, _>("address_2"))
        .bind(a.get::<Option<String>, _>("city"))
        .bind(a.get::<Option<String>, _>("country_code"))
        .bind(a.get::<Option<String>, _>("province"))
        .bind(a.get::<Option<String>, _>("postal_code"))
        .bind(a.get::<Option<String>, _>("phone"))
        .bind(a.get::<Option<Json<Value>>, _>("metadata"))
        .bind(a.get::<chrono::DateTime<chrono::Utc>, _>("created_at"))
        .bind(a.get::<chrono::DateTime<chrono::Utc>, _>("updated_at"))
        .execute(&mut *tx)
        .await?;
        module_events.push(module(
            "order.order-address.created",
            &id,
            "order",
            "order_address",
            "created",
        ));
        address_ids[slot] = Some(id);
    }
    let [billing_id, shipping_id] = address_ids;

    // The order (`display_id` from its sequence), its summary and its shipping methods.
    sqlx::query(
        "insert into \"order\" (id, region_id, customer_id, version, sales_channel_id, status, \
           is_draft_order, email, currency_code, shipping_address_id, billing_address_id, \
           no_notification, metadata, created_at, updated_at, locale) \
         values ($1, $2, $3, 1, $4, 'pending', false, $5, $6, $7, $8, false, $9, $10, $10, $11)",
    )
    .bind(&order_id)
    .bind(&region)
    .bind(cart.get::<Option<String>, _>("customer_id"))
    .bind(&channel)
    .bind(cart.get::<Option<String>, _>("email"))
    .bind(currency.to_lowercase())
    .bind(&shipping_id)
    .bind(&billing_id)
    .bind(cart.get::<Option<Json<Value>>, _>("metadata"))
    .bind(now)
    .bind(cart.get::<Option<String>, _>("locale"))
    .execute(&mut *tx)
    .await?;
    module_events.push(module(
        "order.order.created",
        &order_id,
        "order",
        "order",
        "created",
    ));

    let summary_id = new_id("ordsum");
    sqlx::query(
        "insert into order_summary (id, order_id, version, totals, created_at, updated_at) \
         values ($1, $2, 1, $3, $4, $4)",
    )
    .bind(&summary_id)
    .bind(&order_id)
    .bind(summary(&total_raw, &total_json))
    .bind(now)
    .execute(&mut *tx)
    .await?;
    module_events.push(module(
        "order.order-summary.created",
        &summary_id,
        "order",
        "order_summary",
        "created",
    ));

    for m in &methods {
        let method_id = new_id("ordsm");
        let amount: String = m.get("amount");
        sqlx::query(
            "insert into order_shipping_method (id, name, description, amount, raw_amount, \
               is_tax_inclusive, shipping_option_id, data, metadata, created_at, updated_at) \
             values ($1, $2, $3, $4::numeric, $5, $6, $7, $8, $9, $10, $10)",
        )
        .bind(&method_id)
        .bind(m.get::<String, _>("name"))
        .bind(m.get::<Option<Json<Value>>, _>("description"))
        .bind(&amount)
        .bind(json!({ "value": amount, "precision": 20 }))
        .bind(m.get::<bool, _>("is_tax_inclusive"))
        .bind(m.get::<Option<String>, _>("shipping_option_id"))
        .bind(m.get::<Option<Json<Value>>, _>("data"))
        .bind(m.get::<Option<Json<Value>>, _>("metadata"))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let shipping_id = new_id("ordspmv");
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, 1, $3, $4, $4)",
        )
        .bind(&shipping_id)
        .bind(&order_id)
        .bind(&method_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        module_events.push(module(
            "order.order-shipping-method.created",
            &method_id,
            "order",
            "order_shipping_method",
            "created",
        ));
        module_events.push(module(
            "order.order-shipping.created",
            &shipping_id,
            "order",
            "order_shipping",
            "created",
        ));
    }

    // `createOrderLineItemsBulk_`: the line items, then their version rows.
    let mut line_ids = Vec::with_capacity(items.len());
    for item in &items {
        let r = &item.row;
        let id = new_id("ordli");
        let metadata = r
            .get::<Option<Json<Value>>, _>("metadata")
            .map(|j| j.0)
            .filter(|v| !v.is_null())
            .unwrap_or_else(|| json!({}));
        sqlx::query(
            "insert into order_line_item (id, title, subtitle, thumbnail, variant_id, product_id, \
               product_title, product_description, product_subtitle, product_type, \
               product_collection, product_handle, variant_sku, variant_barcode, variant_title, \
               variant_option_values, requires_shipping, is_discountable, is_tax_inclusive, \
               unit_price, raw_unit_price, metadata, created_at, updated_at, product_type_id, \
               is_giftcard) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, \
               $18, false, $19::numeric, $20, $21, $22, $22, $23, $24)",
        )
        .bind(&id)
        .bind(r.get::<Option<String>, _>("title"))
        .bind(r.get::<Option<String>, _>("subtitle"))
        .bind(r.get::<Option<String>, _>("thumbnail"))
        .bind(r.get::<Option<String>, _>("variant_id"))
        .bind(r.get::<Option<String>, _>("variant_product"))
        .bind(r.get::<Option<String>, _>("product_title"))
        .bind(r.get::<Option<String>, _>("product_description"))
        .bind(r.get::<Option<String>, _>("product_subtitle"))
        .bind(r.get::<Option<String>, _>("product_type"))
        .bind(r.get::<Option<String>, _>("product_collection"))
        .bind(r.get::<Option<String>, _>("product_handle"))
        .bind(r.get::<Option<String>, _>("variant_sku"))
        .bind(r.get::<Option<String>, _>("variant_barcode"))
        .bind(r.get::<Option<String>, _>("variant_title"))
        .bind(r.get::<Option<Json<Value>>, _>("variant_option_values"))
        .bind(r.get::<bool, _>("requires_shipping"))
        .bind(r.get::<bool, _>("is_discountable"))
        .bind(&item.price)
        .bind(json!({ "value": item.price, "precision": 20 }))
        .bind(Json(metadata.clone()))
        .bind(now)
        .bind(r.get::<Option<String>, _>("product_type_id"))
        .bind(item.giftcard)
        .execute(&mut *tx)
        .await?;
        module_events.push(module(
            "order.order-line-item.created",
            &id,
            "order",
            "order_line_item",
            "created",
        ));
        line_ids.push((id, metadata));
    }
    for (item, (line_id, metadata)) in items.iter().zip(&line_ids) {
        let id = new_id("orditem");
        let zero = json!({ "value": "0", "precision": 20 });
        sqlx::query(
            "insert into order_item (id, order_id, version, item_id, quantity, raw_quantity, \
               fulfilled_quantity, raw_fulfilled_quantity, shipped_quantity, raw_shipped_quantity, \
               return_requested_quantity, raw_return_requested_quantity, \
               return_received_quantity, raw_return_received_quantity, \
               return_dismissed_quantity, raw_return_dismissed_quantity, \
               written_off_quantity, raw_written_off_quantity, metadata, created_at, updated_at, \
               delivered_quantity, raw_delivered_quantity) \
             values ($1, $2, 1, $3, $4, $5, 0, $6, 0, $6, 0, $6, 0, $6, 0, $6, 0, $6, $7, $8, $8, \
               0, $6)",
        )
        .bind(&id)
        .bind(&order_id)
        .bind(line_id)
        .bind(item.quantity)
        .bind(json!({ "value": item.quantity.to_string(), "precision": 20 }))
        .bind(&zero)
        .bind(Json(metadata.clone()))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        module_events.push(module(
            "order.order-item.created",
            &id,
            "order",
            "order_item",
            "created",
        ));
    }

    // `updateCartsStep`, the links, the reservations (in parallel in the workflow).
    sqlx::query("update cart set completed_at = $2, updated_at = $2 where id = $1")
        .bind(cart_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    module_events.push(module(
        "cart.cart.updated",
        cart_id,
        "cart",
        "cart",
        "updated",
    ));
    let order_cart = new_id("ordercart");
    sqlx::query("insert into order_cart (id, order_id, cart_id) values ($1, $2, $3)")
        .bind(&order_cart)
        .bind(&order_id)
        .bind(cart_id)
        .execute(&mut *tx)
        .await?;
    module_events.push(module(
        "LinkOrderCart.attached",
        &order_cart,
        "OrderOrderCartCartLink",
        "LinkOrderCart",
        "attached",
    ));
    let order_collection = new_id("ordpay");
    sqlx::query(
        "insert into order_payment_collection (id, order_id, payment_collection_id) \
         values ($1, $2, $3)",
    )
    .bind(&order_collection)
    .bind(&order_id)
    .bind(&collection_id)
    .execute(&mut *tx)
    .await?;
    module_events.push(module(
        "LinkOrderPaymentCollection.attached",
        &order_collection,
        "OrderOrderPaymentPaymentCollectionLink",
        "LinkOrderPaymentCollection",
        "attached",
    ));

    let mut reservations = Vec::new();
    let mut levels = Vec::new();
    for (item, (line_id, _)) in items.iter().zip(&line_ids) {
        let Some((inventory_item, level, location, quantity, reserved)) = &item.reserve else {
            continue;
        };
        let (Some(quantity_raw), Some(new_reserved)) =
            (quantity.to_raw(), reserved.add(quantity).to_raw())
        else {
            return Ok(None);
        };
        let id = new_id("resitem");
        sqlx::query(
            "insert into reservation_item (id, created_at, updated_at, line_item_id, location_id, \
               quantity, inventory_item_id, allow_backorder, raw_quantity) \
             values ($1, $2, $2, $3, $4, $5::numeric, $6, false, $7)",
        )
        .bind(&id)
        .bind(now)
        .bind(line_id)
        .bind(location)
        .bind(&quantity_raw)
        .bind(inventory_item)
        .bind(json!({ "value": quantity_raw, "precision": 20 }))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update inventory_level set reserved_quantity = $2::numeric, \
               raw_reserved_quantity = $3, updated_at = $4 where id = $1",
        )
        .bind(level)
        .bind(&new_reserved)
        .bind(json!({ "value": new_reserved, "precision": 20 }))
        .bind(now)
        .execute(&mut *tx)
        .await?;
        reservations.push(id);
        levels.push(level.clone());
    }
    for id in &reservations {
        module_events.push(module(
            "inventory.reservation-item.created",
            id,
            "inventory",
            "reservation_item",
            "created",
        ));
    }
    for level in &levels {
        module_events.push(module(
            "inventory.inventory-level.updated",
            level,
            "inventory",
            "inventory_level",
            "updated",
        ));
    }

    // `authorizePaymentSessionStep`: the system provider answers `{ data: {}, status:
    // "authorized" }`; the session takes them, a payment is created for its amount, and
    // `maybeUpdatePaymentCollection_` sets what is authorized (nothing is captured).
    sqlx::query(
        "update payment_session set data = '{}'::jsonb, status = 'authorized', \
           authorized_at = $2, updated_at = $2 where id = $1",
    )
    .bind(&session_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let payment_id = new_id("pay");
    sqlx::query(
        "insert into payment (id, amount, raw_amount, currency_code, provider_id, data, \
           created_at, updated_at, payment_collection_id, payment_session_id) \
         values ($1, $2::numeric, $3, $4, $5, '{}'::jsonb, $6, $6, $7, $8)",
    )
    .bind(&payment_id)
    .bind(&raw)
    .bind(json!({ "value": raw, "precision": 20 }))
    .bind(&session_currency)
    .bind(SYSTEM_PROVIDER)
    .bind(now)
    .bind(&collection_id)
    .bind(&session_id)
    .execute(&mut *tx)
    .await?;
    let zero = json!({ "value": "0", "precision": 20 });
    sqlx::query(
        "update payment_collection set status = 'authorized', authorized_amount = $2::numeric, \
           raw_authorized_amount = $3, captured_amount = 0, raw_captured_amount = $4, \
           refunded_amount = 0, raw_refunded_amount = $4, updated_at = $5 where id = $1",
    )
    .bind(&collection_id)
    .bind(&raw)
    .bind(json!({ "value": raw, "precision": 20 }))
    .bind(&zero)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    module_events.push(module(
        "payment.payment.created",
        &payment_id,
        "payment",
        "payment",
        "created",
    ));
    module_events.push(module(
        "payment.payment-session.updated",
        &session_id,
        "payment",
        "payment_session",
        "updated",
    ));
    module_events.push(module(
        "payment.payment-collection.updated",
        &collection_id,
        "payment",
        "payment_collection",
        "updated",
    ));
    tx.commit().await?;

    // The workflow's own events: `order.placed` (critical priority) and one
    // `reservation-item.created` per reservation; then the modules' events, one group.
    let workflow = |name: &'static str, data: Value| Event {
        name,
        data,
        metadata: [("eventGroupId".to_owned(), Value::from(group.as_str()))]
            .into_iter()
            .collect(),
        internal: false,
    };
    let mut events = vec![(
        workflow("order.placed", json!({ "id": order_id })),
        Some(PRIORITY_CRITICAL),
    )];
    for id in &reservations {
        events.push((
            workflow(
                "reservation-item.created",
                json!({ "id": id, "order_id": order_id }),
            ),
            None,
        ));
    }
    events.extend(module_events.into_iter().map(|e| (e, None)));
    if let Some(bus) = state.events.as_ref()
        && let Err(err) = bus.emit_prioritized(events).await
    {
        eprintln!("rustdusa: order {order_id} placed, but its events were not published: {err}");
    }

    // The answer: the order read with the request's fields (`query.graph`), when they are ones
    // the reader takes.
    if let Some(shape) = orders::Shape::of(&node, &orders::defaults(orders::RETRIEVE_CONFIG))
        && let Some(order) = orders::read(db, &order_id, shape, orders::Mode::Graph, true).await?
        && let Some(res) = reply(StatusCode::OK, json!({ "type": "order", "order": order }))
    {
        return Ok(Some(Outcome::Answer(res)));
    }
    Ok(Some(Outcome::Written))
}

/// Payment session statuses `validateCartPaymentsStep` lets through.
const PROCESSABLE: [&str; 5] = [
    "pending",
    "requires_more",
    "authorized",
    "captured",
    "pending_authorization",
];

/// The workflow run again on a cart that has its order (`orderId` found): it validates the
/// items and the payment as on the first run, skips the creation and answers the linked order.
/// Nothing is written but Medusa's own bookkeeping. Answered for a plain total above zero (no
/// tax line, adjustment or credit line), one collection with a processable session, every such
/// session's provider enabled in the cart's region, and fields [`orders::order_fields`] takes.
async fn already_placed(
    db: &sqlx::PgPool,
    cart_id: &str,
    order_id: &str,
    node: &crate::fields::Node,
) -> Result<Option<Outcome>, sqlx::Error> {
    let Some(shape) = orders::Shape::of(node, &orders::defaults(orders::RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    let cart = sqlx::query(
        "select region_id, currency_code, \
           exists(select 1 from cart_line_item i where i.cart_id = c.id and i.deleted_at is null) \
             as has_items \
         from cart c where id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_optional(db)
    .await?;
    let Some(cart) = cart.filter(|c| c.get::<bool, _>("has_items")) else {
        return Ok(None);
    };
    let Some(region) = cart.get::<Option<String>, _>("region_id") else {
        return Ok(None);
    };
    let Some(input) =
        carts::totals_input(db, cart_id, &cart.get::<String, _>("currency_code")).await?
    else {
        return Ok(None);
    };
    let plain = |lines: &[crate::totals::Line]| {
        lines
            .iter()
            .all(|l| l.rates.is_empty() && l.adjustments.is_empty())
    };
    let above_zero = crate::totals::cart_totals(&input)
        .and_then(|t| t.cart.into_iter().find(|(n, _)| *n == "total"))
        .is_some_and(|(_, total)| !total.le(&Dec::zero()));
    if !plain(&input.items)
        || !plain(&input.shipping_methods)
        || !input.credit_lines.is_empty()
        || !above_zero
    {
        return Ok(None);
    }
    let collections = sqlx::query_scalar::<_, String>(
        "select p.id from cart_payment_collection l \
         join payment_collection p on p.id = l.payment_collection_id and p.deleted_at is null \
         where l.cart_id = $1 and l.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db)
    .await?;
    let [collection] = collections.as_slice() else {
        return Ok(None);
    };
    let usable: Vec<bool> = sqlx::query_scalar(
        "select exists(select 1 from region_payment_provider r \
           join payment_provider p on p.id = r.payment_provider_id and p.deleted_at is null \
             and p.is_enabled \
           where r.region_id = $2 and r.payment_provider_id = s.provider_id \
             and r.deleted_at is null) \
         from payment_session s \
         where s.payment_collection_id = $1 and s.deleted_at is null and s.status::text = any($3)",
    )
    .bind(collection)
    .bind(&region)
    .bind(&PROCESSABLE[..])
    .fetch_all(db)
    .await?;
    if usable.is_empty() || usable.iter().any(|ok| !ok) {
        return Ok(None);
    }
    let Some(order) = orders::read(db, order_id, shape, orders::Mode::Graph, true).await? else {
        return Ok(None);
    };
    Ok(reply(StatusCode::OK, json!({ "type": "order", "order": order })).map(Outcome::Answer))
}

/// A module's own event, as Medusa's bus stages it: internal, with `source`, `object` and
/// `action` in its metadata.
fn module_event(
    name: &'static str,
    id: &str,
    (source, object, action): (&str, &str, &str),
    group: &str,
) -> Event {
    let metadata: Map<String, Value> = [
        ("source", source),
        ("object", object),
        ("action", action),
        ("eventGroupId", group),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.into()))
    .collect();
    Event {
        name,
        data: json!({ "id": id }),
        metadata,
        internal: true,
    }
}

/// An amount as Medusa writes it from a JavaScript number: the number, when the raw value
/// prints back the same through one (`22.75`), and is not negative.
fn exact(raw: &str) -> Option<Value> {
    let n = js_number(raw)?;
    let printed = n.to_string();
    (printed == raw && !raw.starts_with('-')).then_some(n)
}

/// Whether a raw value and its `numeric` column agree as JavaScript numbers.
fn prints_same(raw: &str, column: Option<String>) -> bool {
    match (exact(raw), column.as_deref().and_then(js_number)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The order's first summary (`calculateOrderChange` with no action and no transaction):
/// everything is the cart's total, nothing is paid. Postgres orders the `jsonb` keys itself.
fn summary(raw: &str, number: &Value) -> Json<Value> {
    let raw_of = |v: &str| json!({ "value": v, "precision": 20 });
    let mut totals = Map::new();
    for (name, is_total) in [
        ("transaction_total", false),
        ("original_order_total", true),
        ("current_order_total", true),
        ("pending_difference", true),
        ("paid_total", false),
        ("refunded_total", false),
        ("credit_line_total", false),
        ("accounting_total", true),
    ] {
        let (value, raw_value) = if is_total {
            (number.clone(), raw_of(raw))
        } else {
            (json!(0), raw_of("0"))
        };
        totals.insert(name.to_owned(), value);
        totals.insert(format!("raw_{name}"), raw_value);
    }
    Json(Value::Object(totals))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_through_a_number() {
        assert_eq!(exact("40"), Some(json!(40)));
        assert_eq!(exact("22.75"), Some(json!(22.75)));
        assert!(exact("0.33333333333333333333").is_none());
        assert!(exact("-1").is_none());
        assert!(prints_same("10", Some("10.00".to_owned())));
        assert!(!prints_same("10", Some("11".to_owned())));
    }

    #[test]
    fn summary_of_a_new_order() {
        let s = summary("40", &json!(40)).0;
        assert_eq!(s["current_order_total"], json!(40));
        assert_eq!(s["raw_pending_difference"]["value"], "40");
        assert_eq!(s["paid_total"], json!(0));
        assert_eq!(s.as_object().unwrap().len(), 16);
    }
}
