//! The line items of a cart, as Medusa 2.23 changes them (`@medusajs/core-flows`), for the case a
//! storefront starts with. See `rust/research/add-to-cart.md` for the workflows and what is left
//! to Medusa, and `rust/research/cart-depth.md` for the metadata and the refusals.
//!
//! - `POST /store/carts/:id/line-items` (`addToCartWorkflow`): an anonymous request (or one with
//!   a customer's token, which the route does not read) with a body of `{ variant_id, quantity }`
//!   (a whole quantity above zero) and optionally `metadata` ([`item_metadata`]), on a plain cart
//!   (see [`lock_cart`]); for a variant of a published product with one plain price in the
//!   cart's currency and, when it manages inventory, enough stock at the sales channel's
//!   locations. With no item of that variant to merge into, Medusa's workflow comes down to one
//!   new `cart_line_item` row (its metadata the body's, or `{}`) and two events; with exactly one
//!   (`findMatchingLineItem`: equal metadata or none on both, no custom price) whose price stays
//!   the same, to that item's `quantity` and `updated_at`, and `cart.line-item.updated` and
//!   `cart.updated`.
//! - The items of `POST /store/carts` (`createCartWorkflow`), for `carts.rs`: [`create_items`]
//!   and [`insert_items`].
//! - `POST /store/carts/:id/line-items/:line_id` (`updateLineItemInCartWorkflow`): a body of
//!   `{ quantity }` (one or more; a fraction is stored rounded, see [`update_quantity`]),
//!   optionally with a non-empty `metadata` for an item that has none, on a plain cart, for an
//!   item without a custom price, compare-at price, tax lines or adjustments, whose variant still
//!   has the one plain price the item carries and, when managed, the stock for the new quantity.
//!   Then the workflow comes down to the item's `quantity` (and `metadata`) and `updated_at`, and
//!   `cart.line-item.updated` and `cart.updated`; with the same whole quantity and no metadata,
//!   to `cart.updated` alone (MikroORM writes nothing).
//! - `DELETE /store/carts/:id/line-items/:line_id` (`deleteLineItemsWorkflow`): no body, on a
//!   plain cart, for an item with no tax lines or adjustments. Then it comes down to the item's
//!   `deleted_at` and `updated_at`, and `cart.line-item.deleted` and `cart.updated`; the answer is
//!   `{ id, object: "line-item", deleted: true, parent: <cart> }`.
//!
//! Each write is one transaction that locks the cart row. Quantity 0 on the update (Medusa then
//! runs the delete workflow inside the update) and everything else goes to Medusa; the
//! refusals are [`super::cart_depth`]'s.

use super::payment_refresh::{self, Refreshed};
use super::{answerable, carts, is_id, new_id, plain_query, take_fields};
use crate::{Shared, decimal::Dec, events::Event, fields::Node, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

pub async fn add(
    State(state): State<Shared>,
    Path(cart_id): Path<String>,
    req: Request<Body>,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return unreadable();
    };
    let work = add_item(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes);
    let answer = crate::locking::hold(&state.locking, &cart_id, crate::locking::CART, work).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::AddItem,
        req,
        "add line item",
        answer,
    )
    .await
}

/// `POST` and `DELETE /store/carts/:id/line-items/:line_id`; any other method goes to Medusa.
pub async fn line_item(
    State(state): State<Shared>,
    Path((cart_id, item_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method != Method::POST && method != Method::DELETE {
        return state.upstream.forward(req).await;
    }
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return unreadable();
    };
    let (headers, query) = (&parts.headers, parts.uri.query());
    let (locking, wait) = (&state.locking, crate::locking::CART);
    let answer = if method == Method::POST {
        let work = update_item(&state, &cart_id, &item_id, headers, query, &bytes);
        crate::locking::hold(locking, &cart_id, wait, work).await
    } else {
        let work = delete_item(&state, &cart_id, &item_id, headers, query, &bytes);
        crate::locking::hold(locking, &cart_id, wait, work).await
    };
    let req = Request::from_parts(parts, Body::from(bytes));
    let what = if method == Method::POST {
        "update line item"
    } else {
        "delete line item"
    };
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::LineItem,
        req,
        what,
        answer,
    )
    .await
}

fn unreadable() -> Response {
    medusa_http::json(
        StatusCode::BAD_REQUEST,
        &json!({ "type": "invalid_data", "message": "request body could not be read" }),
    )
}

/// What every route here needs of the request: no credentials or a customer's token
/// ([`super::cart_actor::anonymous_or_customer`]), a JSON body when there
/// is one, a query of only `fields` (no raw totals), and the bus to publish on. The field tree of
/// the answer, or `None`.
pub(super) fn plain_request(
    headers: &HeaderMap,
    query: Option<&str>,
    has_body: bool,
) -> Option<Node> {
    // These routes never read the actor: a customer's token is answered as no token.
    let anonymous = super::cart_actor::anonymous_or_customer(headers);
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let node = plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, carts::CONFIG);
        (q.is_empty() && !carts::asks_for_raw(&node)).then_some(node)
    })?;
    (anonymous && (is_json || !has_body)).then_some(node)
}

/// A whole quantity written as one (`2`, not `2.0` or `"2"`), from 1 to a billion (the
/// `integer` column holds the sum of two).
fn quantity(v: &Value) -> Option<i64> {
    v.as_i64().filter(|q| (1..=1_000_000_000).contains(q))
}

/// The quantity of a line item update: what the `integer` column stores, what it is priced for,
/// and the fraction when it is not whole.
struct UpdateQuantity {
    stored: i64,
    priced: i64,
    fraction: Option<f64>,
}

/// A quantity of one or more (0 deletes the item: Medusa's other workflow; a fraction below one
/// would be stored as 0 or 1 and is left to Medusa), up to a billion. A fraction is stored rounded by Postgres; one ending in exactly `.5` above an even number is
/// left to Medusa (rounding half away from zero and half to even disagree there, and which one
/// applies depends on how the driver sends it).
fn update_quantity(v: &Value) -> Option<UpdateQuantity> {
    if let Some(q) = quantity(v) {
        return Some(UpdateQuantity {
            stored: q,
            priced: q,
            fraction: None,
        });
    }
    let f = v.as_f64().filter(|f| *f >= 1.0 && *f <= 1_000_000_000.0)?;
    let floor = f.floor();
    if f - floor == 0.5 && (floor as i64) % 2 == 0 {
        return None;
    }
    Some(UpdateQuantity {
        stored: f.round() as i64,
        priced: f.ceil() as i64,
        fraction: Some(f),
    })
}

/// An item's `metadata` as `prepareLineItemData` and `findMatchingLineItem` treat it: `None`
/// when absent, `null` or `{}` (not `isPresent`: stored as `{}`, matching items without any),
/// the object otherwise. Only objects whose `deepEqualObj` is `jsonb` equality are taken: the
/// values of [`super::cart_update::plain_object`] without arrays (an array and an object with
/// the same indices are equal to `deepEqualObj`).
fn item_metadata(v: Option<&Value>) -> Option<Option<Map<String, Value>>> {
    fn no_arrays(v: &Value) -> bool {
        match v {
            Value::Array(_) => false,
            Value::Object(m) => m.values().all(no_arrays),
            _ => true,
        }
    }
    match v {
        None | Some(Value::Null) => Some(None),
        Some(Value::Object(m)) if m.is_empty() => Some(None),
        Some(Value::Object(m))
            if super::cart_update::plain_object(m) && m.values().all(no_arrays) =>
        {
            Some(Some(m.clone()))
        }
        Some(_) => None,
    }
}

/// An item of an add-to-cart or create-cart body: its variant, quantity and metadata.
pub(super) type NewItem = (String, i64, Option<Map<String, Value>>);

/// The cart's currency and sales channel, with the cart row locked for the transaction; `None`
/// (the request goes to Medusa) when the cart is missing or anything would make the workflow do
/// more than touch its line items: completed, a shipping address (tax lines), a locale
/// (translations), a shipping method, a promotion, an automatic promotion in the store, no
/// region or sales channel. A payment collection is refreshed by the caller
/// ([`payment_refresh::refresh`]) before it commits.
async fn lock_cart(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let cart = sqlx::query(
        "select c.region_id, c.currency_code, c.sales_channel_id, \
           c.completed_at is not null or c.shipping_address_id is not null or c.locale is not null \
           or exists(select 1 from cart_shipping_method m where m.cart_id = c.id and m.deleted_at is null) \
           or exists(select 1 from cart_promotion l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null) as more \
         from cart c where c.id = $1 and c.deleted_at is null for update of c",
    )
    .bind(cart_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(cart) = cart else {
        return Ok(None);
    };
    Ok(
        match (
            cart.get::<Option<String>, _>("region_id"),
            cart.get::<String, _>("currency_code"),
            cart.get::<Option<String>, _>("sales_channel_id"),
            cart.get::<bool, _>("more"),
        ) {
            (Some(_region), currency, Some(channel), false) => Some((currency, channel)),
            _ => None,
        },
    )
}

/// The variant's price for the cart: its one plain price in the cart's currency (see
/// `rust/research/pricing-and-inventory.md`) as the raw decimal Medusa stores, and whether the
/// currency's prices include tax. `None` for anything else (price lists, rules, tiers, several
/// prices, an amount a JavaScript number does not hold exactly).
pub(super) async fn plain_price(
    tx: &mut Transaction<'_, Postgres>,
    variant_id: &str,
    currency: &str,
    quantity: i64,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    let prices = sqlx::query(
        "select p.amount::text as amount, p.price_list_id is null and p.rules_count = 0 \
           and p.min_quantity is null and p.max_quantity is null as plain \
         from product_variant_price_set l \
         join price_set s on s.id = l.price_set_id and s.deleted_at is null \
         join price p on p.price_set_id = l.price_set_id and p.currency_code = $2 \
           and p.deleted_at is null and (p.min_quantity <= $3 or p.min_quantity is null) \
         where l.deleted_at is null and l.variant_id = $1",
    )
    .bind(variant_id)
    .bind(currency.to_lowercase())
    .bind(quantity)
    .fetch_all(&mut **tx)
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
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(false);
    Ok(Some((unit_price, tax_inclusive)))
}

/// `confirmVariantInventoryWorkflow` for a variant that manages inventory: every inventory item
/// must have the stock for `quantity`, at the sales channel's locations. False (the request goes
/// to Medusa) also when backorders are allowed or the variant has no inventory item.
async fn enough_stock(
    tx: &mut Transaction<'_, Postgres>,
    variant_id: &str,
    channel: &str,
    quantity: i64,
) -> Result<bool, sqlx::Error> {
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
    .bind(variant_id)
    .bind(channel)
    .bind(quantity)
    .fetch_all(&mut **tx)
    .await?;
    Ok(!stock.is_empty() && stock.iter().all(|s| s.get::<bool, _>("enough")))
}

/// Now, as Medusa writes it: JavaScript dates hold milliseconds.
pub(crate) fn now() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

/// The cart module's own event on a line item, `cart.line-item.<action>`, in the event group
/// `group`.
pub(super) fn line_item_event(item_id: &str, action: &'static str, group: &str) -> Event {
    let name = match action {
        "created" => "cart.line-item.created",
        "updated" => "cart.line-item.updated",
        _ => "cart.line-item.deleted",
    };
    let metadata: Map<String, Value> = [
        ("source", "cart"),
        ("object", "line_item"),
        ("action", action),
        ("eventGroupId", group),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.into()))
    .collect();
    Event {
        name,
        data: json!({ "id": item_id }),
        metadata,
        internal: true,
    }
}

/// The cart module's event on a line item (`cart.line-item.<action>`), the payment module's of
/// the refresh, then the workflow's `cart.updated`, in one group as Medusa releases them.
async fn publish(
    state: &Shared,
    cart_id: &str,
    item_id: &str,
    action: &'static str,
    refreshed: &Refreshed,
) {
    publish_some(state, cart_id, item_id, Some(action), refreshed).await;
}

/// [`publish`], without the line item's event when the module changed nothing (`None`).
async fn publish_some(
    state: &Shared,
    cart_id: &str,
    item_id: &str,
    action: Option<&'static str>,
    refreshed: &Refreshed,
) {
    let Some(events) = state.events.as_ref() else {
        return;
    };
    let group = ulid::Ulid::new().to_string();
    let action_name = action.unwrap_or("updated");
    let mut published: Vec<Event> = action
        .map(|action| line_item_event(item_id, action, &group))
        .into_iter()
        .collect();
    published.extend(refreshed.events(&group));
    published.push(Event {
        name: "cart.updated",
        data: json!({ "id": cart_id }),
        metadata: [("eventGroupId".to_owned(), group.as_str().into())]
            .into_iter()
            .collect(),
        internal: false,
    });
    if let Err(err) = events.emit(published).await {
        eprintln!(
            "rustdusa: item {item_id} {action_name}, but its events were not published: {err}"
        );
    }
}

async fn add_item(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let item = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| new_item(&v));
    let (Some(_), Some((variant_id, quantity, metadata)), Some(node), true) = (
        state.events.as_ref(),
        item,
        plain_request(headers, query, true),
        is_id(cart_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    let Some((currency, channel)) = lock_cart(&mut tx, cart_id).await? else {
        return Ok(None);
    };

    // `getLineItemPricingQuantitiesStep` and `getLineItemActionsStep`: the cart's live items of
    // the variant (`lineItemFieldsForMerging`), and the one `findMatchingLineItem` picks for an
    // item without a custom price (the body cannot set one): no custom price, and either no
    // metadata on both (`null` or `{}`, both absent to `isPresent`) or equal metadata
    // (`deepEqualObj`, `jsonb` equality for the metadata [`item_metadata`] takes). Medusa takes
    // the first match in the order the rows come, with no ORDER BY: two matches go to Medusa.
    let existing = sqlx::query(
        "select i.id, i.quantity, i.unit_price::text as unit_price, i.raw_unit_price, \
           i.is_tax_inclusive, \
           not i.is_custom_price and case when $3::jsonb is null then (i.metadata is null \
             or i.metadata = '{}'::jsonb or i.metadata = 'null'::jsonb) \
             else coalesce(i.metadata = $3::jsonb, false) end as matches, \
           i.compare_at_unit_price is null and i.raw_compare_at_unit_price is null \
           and not exists(select 1 from cart_line_item_tax_line t \
                          where t.item_id = i.id and t.deleted_at is null) \
           and not exists(select 1 from cart_line_item_adjustment a \
                          where a.item_id = i.id and a.deleted_at is null) as plain \
         from cart_line_item i \
         where i.cart_id = $1 and i.variant_id = $2 and i.deleted_at is null",
    )
    .bind(cart_id)
    .bind(&variant_id)
    .bind(metadata.clone().map(Value::Object))
    .fetch_all(&mut *tx)
    .await?;
    let matching: Vec<_> = existing
        .iter()
        .filter(|i| i.get::<bool, _>("matches"))
        .collect();
    let (item_id, action) = match matching.as_slice() {
        // `createLineItemsStep`.
        [] => {
            let item = (variant_id.clone(), quantity, metadata.clone());
            match insert_item(&mut tx, cart_id, &item, &currency, &channel).await? {
                Some(id) => (id, "created"),
                None => return Ok(None),
            }
        }
        // `updateLineItemsStep`.
        [item] => {
            let total = i64::from(item.get::<i32, _>("quantity")) + quantity;
            if !item.get::<bool, _>("plain")
                || total > i64::from(i32::MAX)
                || !merge_item(&mut tx, item, &variant_id, total, &currency, &channel).await?
            {
                return Ok(None);
            }
            (item.get::<String, _>("id"), "updated")
        }
        _ => return Ok(None),
    };
    let Some(refreshed) = payment_refresh::refresh(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    tx.commit().await?;

    publish(state, cart_id, &item_id, action, &refreshed).await;
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}

/// An item of an add-to-cart or create-cart body this port takes: `{ variant_id, quantity }`, a
/// whole quantity from 1 to a billion, and optionally `metadata` ([`item_metadata`]).
pub(super) fn new_item(v: &Value) -> Option<NewItem> {
    let body = v.as_object()?;
    let variant = body.get("variant_id")?.as_str()?;
    let quantity = quantity(body.get("quantity")?)?;
    let metadata = item_metadata(body.get("metadata"))?;
    (body.len() == 2 + usize::from(body.contains_key("metadata")) && is_id(variant))
        .then(|| (variant.to_owned(), quantity, metadata))
}

/// The `items` of a `POST /store/carts` body this port takes: up to twenty items of
/// [`new_item`], each of its own variant (an empty list is no items). `createCartWorkflow` does
/// not merge items (two of one variant make two line items, each priced and stock-checked for
/// its own quantity); that goes to Medusa.
pub(super) fn create_items(items: &Value) -> Option<Vec<NewItem>> {
    let items = items
        .as_array()
        .filter(|items| items.len() <= 20)?
        .iter()
        .map(new_item)
        .collect::<Option<Vec<_>>>()?;
    let distinct = items
        .iter()
        .enumerate()
        .all(|(i, (variant, ..))| items[..i].iter().all(|(other, ..)| other != variant));
    distinct.then_some(items)
}

/// The line items `createCartWorkflow` creates with a new cart (`createCartsStep`), in the
/// order of the body: their ids, or `None` (the request goes to Medusa, and the caller drops its
/// transaction with the cart in it) when one is not [`insert_item`]'s case or the store has an
/// automatic promotion (`updateCartPromotionsWorkflow` would apply it to the items).
pub(super) async fn insert_items(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
    items: &[NewItem],
    currency: &str,
    channel: &str,
) -> Result<Option<Vec<String>>, sqlx::Error> {
    if items.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let automatic: bool = sqlx::query_scalar(
        "select exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null)",
    )
    .fetch_one(&mut **tx)
    .await?;
    if automatic {
        return Ok(None);
    }
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        match insert_item(tx, cart_id, item, currency, channel).await? {
            Some(id) => ids.push(id),
            None => return Ok(None),
        }
    }
    Ok(Some(ids))
}

/// The merge of `getLineItemActionsStep`: the matching item gets the summed quantity, and
/// `updateLineItemsStep` also writes the variant's price for that quantity, its
/// `is_tax_inclusive`, and the item's own compare-at price. Done here only when that price is
/// the one the item already has (one plain price, no compare-at price), so only `quantity` and
/// `updated_at` change; `confirmVariantInventoryWorkflow` checks the stock for the whole new
/// quantity. False (the request goes to Medusa) for anything else.
async fn merge_item(
    tx: &mut Transaction<'_, Postgres>,
    item: &sqlx::postgres::PgRow,
    variant_id: &str,
    total: i64,
    currency: &str,
    channel: &str,
) -> Result<bool, sqlx::Error> {
    let variant = sqlx::query(
        "select v.manage_inventory, v.allow_backorder from product_variant v \
         join product p on p.id = v.product_id and p.deleted_at is null \
         where v.id = $1 and v.deleted_at is null and p.status = 'published'",
    )
    .bind(variant_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(variant) = variant else {
        return Ok(false);
    };
    // `getVariantsAndItemsWithPrices` prices the variant for the summed quantity.
    let Some((unit_price, tax_inclusive)) = plain_price(tx, variant_id, currency, total).await?
    else {
        return Ok(false);
    };
    let same_price = item.get::<String, _>("unit_price") == unit_price
        && item.get::<Value, _>("raw_unit_price")
            == json!({ "value": unit_price, "precision": 20 })
        && item.get::<bool, _>("is_tax_inclusive") == tax_inclusive;
    if !same_price
        || variant.get::<bool, _>("manage_inventory")
            && (variant.get::<bool, _>("allow_backorder")
                || !enough_stock(tx, variant_id, channel, total).await?)
    {
        return Ok(false);
    }
    sqlx::query("update cart_line_item set quantity = $2, updated_at = $3 where id = $1")
        .bind(item.get::<String, _>("id"))
        .bind(total as i32)
        .bind(now())
        .execute(&mut **tx)
        .await?;
    Ok(true)
}

/// A new line item of `variant_id` in the cart, as `prepareLineItemData` builds it and the cart
/// module inserts it (`createLineItemsStep`, or the items of `createCartsStep`): for a variant of
/// a published product with one plain price in `currency` and, when it manages inventory, the
/// stock for `quantity` at the locations of `channel` (no backorders). Its id, or `None` (the
/// request goes to Medusa, and the caller drops its transaction) for anything else.
pub(super) async fn insert_item(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
    (variant_id, quantity, metadata): &NewItem,
    currency: &str,
    channel: &str,
) -> Result<Option<String>, sqlx::Error> {
    let (variant_id, quantity) = (variant_id.as_str(), *quantity);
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
    .bind(variant_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(variant) = variant.filter(|v| v.get::<String, _>("status") == "published") else {
        return Ok(None);
    };
    let Some((unit_price, tax_inclusive)) = plain_price(tx, variant_id, currency, quantity).await?
    else {
        return Ok(None);
    };
    if variant.get::<bool, _>("manage_inventory")
        && (variant.get::<bool, _>("allow_backorder")
            || !enough_stock(tx, variant_id, channel, quantity).await?)
    {
        return Ok(None);
    }

    let item_id = new_id("cali");
    sqlx::query(
        "insert into cart_line_item (id, cart_id, title, subtitle, thumbnail, quantity, variant_id, \
           product_id, product_title, product_description, product_subtitle, product_type, \
           product_collection, product_handle, variant_sku, variant_barcode, variant_title, \
           requires_shipping, is_discountable, is_tax_inclusive, unit_price, raw_unit_price, \
           metadata, created_at, updated_at, product_type_id, is_custom_price, is_giftcard) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $3, $9, $10, $11, $12, $13, $14, $15, $4, $16, \
           $17, $18, $19::numeric, $20, $24, $21, $21, $22, false, $23)",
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
    .bind(variant_id)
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
    .bind(now())
    .bind(variant.get::<Option<String>, _>("type_id"))
    .bind(variant.get::<bool, _>("is_giftcard"))
    // `prepareLineItemData`: `metadata: item.metadata ?? {}`.
    .bind(Value::Object(metadata.clone().unwrap_or_default()))
    .execute(&mut **tx)
    .await?;
    Ok(Some(item_id))
}

/// The live line item `item_id` of the cart, when it has no tax line or adjustment (whose rows
/// Medusa would also touch): its quantity, variant, and whether its price is the plain one a
/// re-pricing would give back unchanged (no custom price, no compare-at price).
async fn plain_item(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
    item_id: &str,
) -> Result<Option<sqlx::postgres::PgRow>, sqlx::Error> {
    let item = sqlx::query(
        "select i.quantity, i.variant_id, i.unit_price::text as unit_price, i.raw_unit_price, \
           i.metadata, i.is_tax_inclusive, not i.is_custom_price and i.compare_at_unit_price is null \
             and i.raw_compare_at_unit_price is null as plain_price \
         from cart_line_item i \
         where i.id = $1 and i.cart_id = $2 and i.deleted_at is null \
           and not exists(select 1 from cart_line_item_tax_line t \
                          where t.item_id = i.id and t.deleted_at is null) \
           and not exists(select 1 from cart_line_item_adjustment a \
                          where a.item_id = i.id and a.deleted_at is null)",
    )
    .bind(item_id)
    .bind(cart_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(item)
}

async fn update_item(
    state: &Shared,
    cart_id: &str,
    item_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    // `{ quantity }`, optionally with `metadata`: a non-empty object (see [`item_metadata`]),
    // written over an item without metadata, where replacing and merging agree.
    let wanted = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        let body = v.as_object()?;
        let metadata = match body.get("metadata") {
            None => None,
            Some(m) => Some(item_metadata(Some(m))??),
        };
        (body.len() == 1 + usize::from(metadata.is_some())).then_some(())?;
        Some((update_quantity(body.get("quantity")?)?, metadata))
    });
    let (Some(_), Some((wanted, metadata)), Some(node), true, true) = (
        state.events.as_ref(),
        wanted,
        plain_request(headers, query, true),
        is_id(cart_id),
        is_id(item_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    let Some((currency, channel)) = lock_cart(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    let Some(item) = plain_item(&mut tx, cart_id, item_id).await? else {
        return Ok(None);
    };
    let (Some(variant_id), true) = (
        item.get::<Option<String>, _>("variant_id"),
        item.get::<bool, _>("plain_price"),
    ) else {
        return Ok(None);
    };
    // MikroORM writes the row only when a value differs from the loaded one (a fraction always
    // does: the number is not the `integer` read back): otherwise nothing is written and the
    // module publishes no event.
    let current = i64::from(item.get::<i32, _>("quantity"));
    let same_quantity = wanted.fraction.is_none() && wanted.stored == current;
    let empty_metadata = match item.get::<Option<Value>, _>("metadata") {
        None | Some(Value::Null) => true,
        Some(Value::Object(m)) => m.is_empty(),
        Some(_) => false,
    };
    if metadata.is_some() && !empty_metadata {
        return Ok(None);
    }
    let changed = !same_quantity || metadata.is_some();

    // `prepareLineItemUpdateStep` prices the variant again: answered here only when that gives
    // the price the item already has, so only the quantity changes.
    let variant = sqlx::query(
        "select v.manage_inventory, v.allow_backorder from product_variant v \
         join product p on p.id = v.product_id and p.deleted_at is null \
         where v.id = $1 and v.deleted_at is null and p.status = 'published'",
    )
    .bind(&variant_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(variant) = variant else {
        return Ok(None);
    };
    // A fraction is priced here for the next whole number: one plain price (no tier) is the same
    // for both.
    let Some((unit_price, tax_inclusive)) =
        plain_price(&mut tx, &variant_id, &currency, wanted.priced).await?
    else {
        return Ok(None);
    };
    let same_price = item.get::<String, _>("unit_price") == unit_price
        && item.get::<Value, _>("raw_unit_price")
            == json!({ "value": unit_price, "precision": 20 })
        && item.get::<bool, _>("is_tax_inclusive") == tax_inclusive;
    if !same_price
        || variant.get::<bool, _>("manage_inventory")
            && (variant.get::<bool, _>("allow_backorder")
                || wanted.fraction.is_some()
                || !enough_stock(&mut tx, &variant_id, &channel, wanted.stored).await?)
    {
        return Ok(None);
    }

    // `updateLineItemsStepWithSelector`: the `integer` column takes a fraction rounded.
    if changed {
        sqlx::query(
            "update cart_line_item set quantity = $2, metadata = coalesce($4, metadata), \
             updated_at = $3 where id = $1",
        )
        .bind(item_id)
        .bind(wanted.stored as i32)
        .bind(now())
        .bind(metadata.map(Value::Object))
        .execute(&mut *tx)
        .await?;
    }
    let Some(refreshed) = payment_refresh::refresh(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    tx.commit().await?;

    let action = changed.then_some("updated");
    publish_some(state, cart_id, item_id, action, &refreshed).await;
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}

async fn delete_item(
    state: &Shared,
    cart_id: &str,
    item_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let (Some(_), Some(node), true, true, true) = (
        state.events.as_ref(),
        plain_request(headers, query, false),
        body.is_empty(),
        is_id(cart_id),
        is_id(item_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    if lock_cart(&mut tx, cart_id).await?.is_none()
        || plain_item(&mut tx, cart_id, item_id).await?.is_none()
    {
        return Ok(None);
    }
    // `deleteLineItemsStep`: the cart module's soft delete.
    let at = now();
    sqlx::query("update cart_line_item set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(item_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    let Some(refreshed) = payment_refresh::refresh(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    tx.commit().await?;

    publish(state, cart_id, item_id, "deleted", &refreshed).await;
    let id = item_id.to_owned();
    let wrap = move |cart: Value| json!({ "id": id, "object": "line-item", "deleted": true, "parent": cart });
    carts::answer_cart_as(state, cart_id, &node, headers, query, &wrap)
        .await
        .map(Some)
}
