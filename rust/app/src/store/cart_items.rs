//! `POST /store/carts/:id/line-items`, as Medusa 2.23 answers it: `addToCartWorkflow`
//! (`@medusajs/core-flows`), for the case a storefront starts with. See
//! `rust/research/add-to-cart.md` for the whole workflow and what is left to Medusa.
//!
//! Answered here: an anonymous request with a body of exactly `{ variant_id, quantity }` (a
//! whole quantity above zero), on an open cart with no shipping address, shipping method,
//! payment collection, promotion or locale and no line item of that variant yet, in a store with
//! no automatic promotion; for a variant of a published product with one plain price in the
//! cart's currency and, when it manages inventory, enough stock at the sales channel's
//! locations. Then Medusa's workflow comes down to one `cart_line_item` row and two events, and
//! that is what this writes, in one transaction that locks the cart row.

use super::{answerable, carts, is_id, new_id, or_forward, plain_query, take_fields};
use crate::{Shared, decimal::Dec, events::Event, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

pub async fn add(
    State(state): State<Shared>,
    Path(cart_id): Path<String>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    let answer = add_item(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    or_forward(&state, req, "add line item", answer).await
}

async fn add_item(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let anonymous =
        !headers.contains_key(header::AUTHORIZATION) && !headers.contains_key(header::COOKIE);
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let item = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        let body = v.as_object()?;
        let variant = body.get("variant_id")?.as_str()?;
        // A whole number written as one: `2`, not `2.0` or `"2"`.
        let quantity = body
            .get("quantity")?
            .as_i64()
            .filter(|q| (1..=1_000_000).contains(q))?;
        (body.len() == 2 && is_id(variant)).then(|| (variant.to_owned(), quantity))
    });
    let node = plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, carts::CONFIG);
        (q.is_empty() && !carts::asks_for_raw(&node)).then_some(node)
    });
    let (Some(events), Some((variant_id, quantity)), Some(node), true, true, true) = (
        state.events.as_ref(),
        item,
        node,
        anonymous,
        is_json,
        is_id(cart_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    // The cart, locked for this transaction. What makes the workflow do more than insert a row
    // is checked here, and sends the request to Medusa.
    let cart = sqlx::query(
        "select c.region_id, c.currency_code, c.sales_channel_id, \
           c.completed_at is not null or c.shipping_address_id is not null or c.locale is not null \
           or exists(select 1 from cart_shipping_method m where m.cart_id = c.id and m.deleted_at is null) \
           or exists(select 1 from cart_payment_collection l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from cart_promotion l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null) \
           or exists(select 1 from cart_line_item i where i.cart_id = c.id and i.variant_id = $2 \
                     and i.deleted_at is null) as more \
         from cart c where c.id = $1 and c.deleted_at is null for update of c",
    )
    .bind(cart_id)
    .bind(&variant_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(cart) = cart else {
        return Ok(None);
    };
    let (Some(_region), currency, Some(channel), false) = (
        cart.get::<Option<String>, _>("region_id"),
        cart.get::<String, _>("currency_code"),
        cart.get::<Option<String>, _>("sales_channel_id"),
        cart.get::<bool, _>("more"),
    ) else {
        return Ok(None);
    };

    // The variant with its product, as `prepareLineItemData` reads them.
    let variant = sqlx::query(
        "select v.title as variant_title, v.sku, v.barcode, v.thumbnail as variant_thumbnail, \
           v.manage_inventory, v.allow_backorder, p.id as product_id, p.title, p.description, \
           p.subtitle, p.thumbnail, p.handle, p.discountable, p.is_giftcard, p.status, \
           t.id as type_id, t.value as type_value, col.title as collection_title, \
           exists(select 1 from product_shipping_profile l where l.product_id = p.id \
                  and l.deleted_at is null) \
           or exists(select 1 from product_variant_inventory_item l \
                     join inventory_item i on i.id = l.inventory_item_id and i.deleted_at is null \
                     where l.variant_id = v.id and l.deleted_at is null and i.requires_shipping) \
             as requires_shipping \
         from product_variant v \
         join product p on p.id = v.product_id and p.deleted_at is null \
         left join product_type t on t.id = p.type_id and t.deleted_at is null \
         left join product_collection col on col.id = p.collection_id and col.deleted_at is null \
         where v.id = $1 and v.deleted_at is null",
    )
    .bind(&variant_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(variant) = variant.filter(|v| v.get::<String, _>("status") == "published") else {
        return Ok(None);
    };

    // The one plain price of the cart's currency (see `rust/research/pricing-and-inventory.md`).
    let prices = sqlx::query(
        "select p.amount::text as amount, p.price_list_id is null and p.rules_count = 0 \
           and p.min_quantity is null and p.max_quantity is null as plain \
         from product_variant_price_set l \
         join price_set s on s.id = l.price_set_id and s.deleted_at is null \
         join price p on p.price_set_id = l.price_set_id and p.currency_code = $2 \
           and p.deleted_at is null and (p.min_quantity <= $3 or p.min_quantity is null) \
         where l.deleted_at is null and l.variant_id = $1",
    )
    .bind(&variant_id)
    .bind(currency.to_lowercase())
    .bind(quantity)
    .fetch_all(&mut *tx)
    .await?;
    let [price] = prices.as_slice() else {
        return Ok(None);
    };
    // The amount goes through a JavaScript number in Medusa: only what a number holds exactly.
    let amount: String = price.get("amount");
    let (true, Some(unit_price)) = (
        price.get::<bool, _>("plain") && amount.trim_matches(['0', '.', '-']).len() <= 15,
        Dec::parse(&amount).and_then(|d| d.to_raw()),
    ) else {
        return Ok(None);
    };
    let tax_inclusive: bool = sqlx::query_scalar(
        "select is_tax_inclusive from price_preference where deleted_at is null \
         and attribute = 'currency_code' and value = $1 order by id asc limit 1",
    )
    .bind(currency.to_lowercase())
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or(false);

    // `confirmVariantInventoryWorkflow`: every inventory item of a managed variant must have the
    // stock, at the sales channel's locations.
    if variant.get::<bool, _>("manage_inventory") {
        if variant.get::<bool, _>("allow_backorder") {
            return Ok(None);
        }
        let stock = sqlx::query(
            "select coalesce((select sum(lv.stocked_quantity - lv.reserved_quantity) \
               from inventory_item i join inventory_level lv \
                 on lv.inventory_item_id = i.id and lv.deleted_at is null \
               where i.id = l.inventory_item_id and i.deleted_at is null \
                 and lv.location_id in (select stock_location_id from sales_channel_stock_location \
                   where sales_channel_id = $2 and deleted_at is null)), 0) \
               >= l.required_quantity * $3 as enough \
             from product_variant_inventory_item l \
             where l.deleted_at is null and l.variant_id = $1",
        )
        .bind(&variant_id)
        .bind(&channel)
        .bind(quantity)
        .fetch_all(&mut *tx)
        .await?;
        if stock.is_empty() || stock.iter().any(|s| !s.get::<bool, _>("enough")) {
            return Ok(None);
        }
    }

    // `createLineItemsStep`.
    let item_id = new_id("cali");
    let now = chrono::Utc::now();
    let now =
        now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000));
    sqlx::query(
        "insert into cart_line_item (id, cart_id, title, subtitle, thumbnail, quantity, variant_id, \
           product_id, product_title, product_description, product_subtitle, product_type, \
           product_collection, product_handle, variant_sku, variant_barcode, variant_title, \
           requires_shipping, is_discountable, is_tax_inclusive, unit_price, raw_unit_price, \
           metadata, created_at, updated_at, product_type_id, is_custom_price, is_giftcard) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $3, $9, $10, $11, $12, $13, $14, $15, $4, $16, \
           $17, $18, $19::numeric, $20, '{}'::jsonb, $21, $21, $22, false, $23)",
    )
    .bind(&item_id)
    .bind(cart_id)
    .bind(variant.get::<String, _>("title"))
    .bind(variant.get::<String, _>("variant_title"))
    .bind(
        variant
            .get::<Option<String>, _>("variant_thumbnail")
            .or(variant.get::<Option<String>, _>("thumbnail")),
    )
    .bind(quantity as i32)
    .bind(&variant_id)
    .bind(variant.get::<String, _>("product_id"))
    .bind(variant.get::<Option<String>, _>("description"))
    .bind(variant.get::<Option<String>, _>("subtitle"))
    .bind(variant.get::<Option<String>, _>("type_value"))
    .bind(variant.get::<Option<String>, _>("collection_title"))
    .bind(variant.get::<Option<String>, _>("handle"))
    .bind(variant.get::<Option<String>, _>("sku"))
    .bind(variant.get::<Option<String>, _>("barcode"))
    .bind(variant.get::<bool, _>("requires_shipping"))
    .bind(variant.get::<bool, _>("discountable"))
    .bind(tax_inclusive)
    .bind(&unit_price)
    .bind(json!({ "value": unit_price, "precision": 20 }))
    .bind(now)
    .bind(variant.get::<Option<String>, _>("type_id"))
    .bind(variant.get::<bool, _>("is_giftcard"))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let group = ulid::Ulid::new().to_string();
    let metadata = |pairs: &[(&str, &str)]| -> Map<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).into()))
            .collect()
    };
    let published = events
        .emit(vec![
            Event {
                name: "cart.line-item.created",
                data: json!({ "id": item_id }),
                metadata: metadata(&[
                    ("source", "cart"),
                    ("object", "line-item"),
                    ("action", "created"),
                    ("eventGroupId", &group),
                ]),
                internal: true,
            },
            Event {
                name: "cart.updated",
                data: json!({ "id": cart_id }),
                metadata: metadata(&[("eventGroupId", &group)]),
                internal: false,
            },
        ])
        .await;
    if let Err(err) = published {
        eprintln!("rustdusa: item {item_id} added, but its events were not published: {err}");
    }
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}
