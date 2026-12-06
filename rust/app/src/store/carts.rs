//! `GET /store/carts/:id` and `POST /store/carts`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/carts`), with any `fields` the route allows.
//!
//! The cart, its items, shipping methods, addresses and credit lines are the cart module's; the
//! customer, the region, each item's product, the promotions and the payment collection live in
//! other modules and are reached through Medusa's links, all by the generic reader
//! ([`crate::graph`]).
//!
//! What is specific to this route, read from the cart module's source and kept on purpose:
//! - when `fields` names at least one of the totals the cart module looks for (`total`,
//!   `subtotal`, `item_total`...), it computes every total of the cart, its items and its
//!   shipping methods ([`crate::totals`]), from the live items, tax lines, adjustments, shipping
//!   methods and credit lines; with none of them, no total is written at all;
//! - a total is a JavaScript number, 0 when within 0.0001 of zero;
//! - an unknown id answers `404 Cart with id '<id>' not found`.
//!
//! `raw_*` totals (the decimal behind each number) go to Medusa.
//!
//! Creating a cart is Medusa's `createCartWorkflow`, for the request a storefront starts with: a
//! body of `{ "region_id": ... }`, optionally with `items` (see `cart_items::create_items`),
//! anonymous or with a customer's token (the cart then takes the customer's id and email, see
//! [`super::cart_actor`]). It inserts the cart (the region's currency, the publishable key's sales channel) and
//! its items, publishes `cart.cart.created`, a `cart.line-item.created` per item and
//! `cart.created` on Medusa's bus ([`crate::events`]), and answers the cart as a read would.
//! Anything more in the body (an email, addresses, promotions), a customer gone, a key with
//! several sales channels, or a region with a single country (Medusa then creates a shipping
//! address) goes to Medusa.

use super::{answerable, is_id, new_id, or_forward, plain_query, reply, take_fields};
use crate::{
    Shared,
    decimal::Dec,
    events::Event,
    fields::Node,
    graph::Graph,
    medusa_http,
    totals::{self, Line},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::collections::HashMap;

pub const CONFIG: &str = "store/carts#retrieveTransformQueryConfig";

/// The fields that make the cart module compute totals (`shouldIncludeTotals`).
const TOTAL_FIELDS: [&str; 20] = [
    "*",
    "total",
    "subtotal",
    "tax_total",
    "discount_total",
    "discount_tax_total",
    "original_total",
    "original_tax_total",
    "item_total",
    "item_subtotal",
    "item_tax_total",
    "original_item_total",
    "original_item_subtotal",
    "original_item_tax_total",
    "shipping_total",
    "shipping_subtotal",
    "shipping_tax_total",
    "original_shipping_tax_total",
    "original_shipping_subtotal",
    "original_shipping_total",
];

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, CONFIG);
        (q.is_empty() && !asks_for_raw(&node)).then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()).await => cart(&state.db, id, &node).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "cart", answer).await
}

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 2 << 20).await else {
        return medusa_http::json(
            StatusCode::BAD_REQUEST,
            &json!({ "type": "invalid_data", "message": "request body could not be read" }),
        );
    };
    let answer = create_cart(&state, &parts.headers, parts.uri.query(), &bytes).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::Create,
        req,
        "create cart",
        answer,
    )
    .await
}

async fn create_cart(
    state: &Shared,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    // What this route understands: an anonymous request or one with a customer's token
    // (`customer_id: req.auth_context?.actor_id`), with a JSON body of a region and, optionally,
    // items.
    let actor = super::cart_actor::actor(headers, state.jwt_secret.as_deref());
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    // `items`, when given: see `cart_items::create_items`.
    let body = serde_json::from_slice::<Value>(body).ok().and_then(|v| {
        let body = v.as_object()?;
        let region = body.get("region_id")?.as_str()?;
        let items = match body.get("items") {
            None => Vec::new(),
            Some(items) => super::cart_items::create_items(items)?,
        };
        (body.len() == 1 + usize::from(body.contains_key("items")) && is_id(region))
            .then(|| (region.to_owned(), items))
    });
    let node = plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, CONFIG);
        (q.is_empty() && !asks_for_raw(&node)).then_some(node)
    });
    let (Some(events), Some((region_id, items)), Some(node), Some(actor), true) =
        (state.events.as_ref(), body, node, actor, is_json)
    else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }
    let db = &state.db;
    let token = headers
        .get("x-publishable-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();

    // `ensurePublishableKeyAndSalesChannelMatch`, `findSalesChannelStep`, `findOneOrAnyRegionStep`.
    let channels = sqlx::query_scalar::<_, String>(
        "select s.id from api_key a \
         join publishable_api_key_sales_channel l \
           on l.publishable_key_id = a.id and l.deleted_at is null \
         left join sales_channel s on s.id = l.sales_channel_id and s.deleted_at is null \
         where a.token = $1 and a.type = 'publishable' and a.deleted_at is null",
    )
    .bind(token)
    .fetch_all(db);
    let region = sqlx::query_as::<_, (String, i64)>(
        "select r.currency_code, (select count(*) from region_country c \
           where c.region_id = r.id and c.deleted_at is null) \
         from region r where r.id = $1 and r.deleted_at is null",
    )
    .bind(&region_id)
    .fetch_optional(db);
    let (channels, region) = tokio::try_join!(channels, region)?;
    let ([channel], Some((currency, countries))) = (channels.as_slice(), region) else {
        return Ok(None);
    };
    // With one country, Medusa starts the cart with a shipping address for it.
    if countries == 1 {
        return Ok(None);
    }
    // `findOrCreateCustomerStep` with the token's customer and no email, then
    // `prepareCartToCreateStep`: the cart takes the customer's id and email.
    let (customer_id, email) = match actor {
        super::cart_actor::Actor::Anonymous => (None, None),
        super::cart_actor::Actor::Customer(id) => {
            match super::cart_actor::customer_of(db, &id).await? {
                Some((id, email)) => (Some(id), email),
                None => return Ok(None),
            }
        }
    };

    // `createCartsStep`.
    let id = new_id("cart");
    let now = chrono::Utc::now();
    let now =
        now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000));
    let mut tx = db.begin().await?;
    sqlx::query(
        "insert into cart (id, region_id, sales_channel_id, currency_code, customer_id, email, \
           created_at, updated_at) values ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(&id)
    .bind(&region_id)
    .bind(channel)
    .bind(&currency)
    .bind(&customer_id)
    .bind(&email)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let items = super::cart_items::insert_items(&mut tx, &id, &items, &currency, channel).await?;
    let Some(items) = items else {
        return Ok(None);
    };
    tx.commit().await?;

    // The module's own event, then the workflow's, in one group as Medusa releases them.
    let group = ulid::Ulid::new().to_string();
    let module: Map<String, Value> = [
        ("source", "cart"),
        ("object", "cart"),
        ("action", "created"),
        ("eventGroupId", group.as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.into()))
    .collect();
    let workflow: Map<String, Value> = [("eventGroupId".to_owned(), group.as_str().into())]
        .into_iter()
        .collect();
    let mut published = vec![Event {
        name: "cart.cart.created",
        data: json!({ "id": id }),
        metadata: module,
        internal: true,
    }];
    published.extend(
        items
            .iter()
            .map(|item| super::cart_items::line_item_event(item, "created", &group)),
    );
    published.push(Event {
        name: "cart.created",
        data: json!({ "id": id }),
        metadata: workflow,
        internal: false,
    });
    let published = events.emit(published).await;
    if let Err(err) = published {
        eprintln!("rustdusa: cart {id} created, but its events were not published: {err}");
    }

    answer_cart(state, &id, &node, headers, query)
        .await
        .map(Some)
}

/// The answer of a write on a cart: the cart as a read gives it. The write is done, so a read
/// this route declines is asked of Medusa instead of forwarding the write again.
pub async fn answer_cart(
    state: &Shared,
    id: &str,
    node: &Node,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Response, sqlx::Error> {
    if let Some(response) = cart(&state.db, id.to_owned(), node).await? {
        return Ok(response);
    }
    Ok(medusa_read(state, id, headers, query).await)
}

/// Like [`answer_cart`], with the cart placed in the body by `wrap` (a deleted line item's answer
/// has it as `parent`). When the read is declined here, Medusa's read gives the cart.
pub async fn answer_cart_as(
    state: &Shared,
    id: &str,
    node: &Node,
    headers: &HeaderMap,
    query: Option<&str>,
    wrap: &(dyn Fn(Value) -> Value + Sync),
) -> Result<Response, sqlx::Error> {
    if let Some(response) = cart_as(&state.db, id.to_owned(), node, wrap).await? {
        return Ok(response);
    }
    let read = medusa_read(state, id, headers, query).await;
    if read.status() != StatusCode::OK {
        return Ok(read);
    }
    let bytes = axum::body::to_bytes(read.into_body(), 64 << 20)
        .await
        .unwrap_or_default();
    let cart = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|mut v| v.get_mut("cart").map(Value::take));
    Ok(cart
        .and_then(|cart| reply(StatusCode::OK, wrap(cart)))
        .unwrap_or_else(|| {
            medusa_http::json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "type": "unknown_error", "message": "An unknown error occurred." }),
            )
        }))
}

/// `GET /store/carts/:id` asked of Medusa, with the write's query and publishable key.
async fn medusa_read(
    state: &Shared,
    id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Response {
    let uri = match query {
        Some(q) => format!("/store/carts/{id}?{q}"),
        None => format!("/store/carts/{id}"),
    };
    let mut read = Request::new(Body::empty());
    *read.uri_mut() = uri.parse().expect("an id and the request's own query");
    if let Some(key) = headers.get("x-publishable-api-key") {
        read.headers_mut()
            .insert("x-publishable-api-key", key.clone());
    }
    state.upstream.forward(read).await
}

/// Whether any level asks for a `raw_*` field: the totals' raw twins are not written here.
pub fn asks_for_raw(node: &Node) -> bool {
    node.fields.iter().any(|f| f.starts_with("raw_"))
        || node.children.iter().any(|(_, child)| asks_for_raw(child))
}

async fn cart(db: &PgPool, id: String, node: &Node) -> Result<Option<Response>, sqlx::Error> {
    cart_as(db, id, node, &|cart| json!({ "cart": cart })).await
}

async fn cart_as(
    db: &PgPool,
    id: String,
    node: &Node,
    wrap: &(dyn Fn(Value) -> Value + Sync),
) -> Result<Option<Response>, sqlx::Error> {
    let found: Option<(String, String)> =
        sqlx::query_as("select id, currency_code from cart where deleted_at is null and id = $1")
            .bind(&id)
            .fetch_optional(db)
            .await?;
    let Some((cart_id, currency)) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Cart with id '{id}' not found"
        ))));
    };

    let mut graph = Graph::new(db, "cart");
    let mut node = node.clone();
    if node
        .fields
        .iter()
        .any(|f| TOTAL_FIELDS.contains(&f.as_str()))
    {
        // A cart asked for whole (`*`) was never compared.
        if node.star() {
            return Ok(None);
        }
        let Some(input) = totals_input(db, &cart_id, &currency).await? else {
            return Ok(None);
        };
        let Some(totals) = totals::cart_totals(&input) else {
            return Ok(None);
        };
        // Each total becomes a value the reader writes where `fields` asks for it.
        for (name, value) in &totals.cart {
            let Some(number) = value.to_json() else {
                return Ok(None);
            };
            graph = graph.with_computed("Cart", name, HashMap::from([(cart_id.clone(), number)]));
        }
        // The cart module computes on the items and shipping methods it loaded whole, with
        // their tax lines and adjustments: a level asked for with `*` shows those two lists and,
        // after its own properties, each total and then each total's raw decimal.
        for (entity, relation, lines, inputs) in [
            ("LineItem", "items", &totals.items, &input.items),
            (
                "ShippingMethod",
                "shipping_methods",
                &totals.shipping_methods,
                &input.shipping_methods,
            ),
        ] {
            if let Some(level) = node.children.iter_mut().find(|(n, _)| n == relation)
                && level.1.star()
            {
                // The totals Medusa writes on a tax line or an adjustment were never compared.
                if inputs
                    .iter()
                    .any(|l| !l.rates.is_empty() || !l.adjustments.is_empty())
                {
                    return Ok(None);
                }
                for forced in ["adjustments", "tax_lines"] {
                    if level.1.child(forced).is_none() {
                        level.1.child_mut(forced).fields.push("*".to_owned());
                    }
                }
            }
            // A tax line level asked for with `*` shows what `calculateTaxTotal` set on each
            // line: `total` (the rate applied to the line's subtotal less its discounts) and
            // `subtotal` (applied to the subtotal), then their raw decimals.
            if node
                .children
                .iter()
                .find(|(n, _)| n == relation)
                .and_then(|(_, level)| level.child("tax_lines"))
                .is_some_and(|level| level.star())
            {
                let (table, owner, parent) = match entity {
                    "LineItem" => ("cart_line_item_tax_line", "item_id", "cart_line_item"),
                    _ => (
                        "cart_shipping_method_tax_line",
                        "shipping_method_id",
                        "cart_shipping_method",
                    ),
                };
                let rows = sqlx::query(&format!(
                    "select t.id, t.{owner} as owner, t.rate::text as rate from {table} t \
                     join {parent} o on o.id = t.{owner} and o.deleted_at is null \
                     where o.cart_id = $1 and t.deleted_at is null"
                ))
                .bind(&cart_id)
                .fetch_all(db)
                .await?;
                let tax_entity = match entity {
                    "LineItem" => "LineItemTaxLine",
                    _ => "ShippingMethodTaxLine",
                };
                let mut written: [HashMap<String, Value>; 4] = Default::default();
                for row in &rows {
                    let owner: String = row.get("owner");
                    let (Some(rate), Some((_, named))) = (
                        Dec::parse(&row.get::<String, _>("rate")),
                        lines.iter().find(|(key, _)| *key == owner),
                    ) else {
                        return Ok(None);
                    };
                    let get = |name: &str| named.iter().find(|(n, _)| *n == name).map(|(_, v)| v);
                    let (Some(subtotal), Some(discount), Some(rate)) = (
                        get("subtotal"),
                        get("discount_subtotal"),
                        rate.div(&Dec::from(100)),
                    ) else {
                        return Ok(None);
                    };
                    let total = subtotal.sub(discount).mul(&rate);
                    let subtotal = subtotal.mul(&rate);
                    let id: String = row.get("id");
                    for (i, value) in [&total, &subtotal].into_iter().enumerate() {
                        let (Some(number), Some(raw)) = (value.to_json(), value.to_raw()) else {
                            return Ok(None);
                        };
                        written[i].insert(id.clone(), number);
                        written[i + 2].insert(id.clone(), json!({ "value": raw, "precision": 20 }));
                    }
                }
                for (name, values) in ["total", "subtotal", "raw_total", "raw_subtotal"]
                    .into_iter()
                    .zip(written)
                {
                    graph = graph.with_on_row(tax_entity, name, values);
                }
            }
            let names: Vec<&'static str> = lines
                .first()
                .map(|(_, named)| {
                    named
                        .iter()
                        .map(|(n, _)| *n)
                        .filter(|n| *n != "amount")
                        .collect()
                })
                .unwrap_or_default();
            for raw in [false, true] {
                for name in &names {
                    let mut values = HashMap::new();
                    for (key, named) in lines {
                        let value = &named
                            .iter()
                            .find(|(n, _)| n == name)
                            .expect("same totals")
                            .1;
                        let written = if raw {
                            value
                                .to_raw()
                                .map(|v| json!({ "value": v, "precision": 20 }))
                        } else {
                            value.to_json()
                        };
                        let Some(written) = written else {
                            return Ok(None);
                        };
                        values.insert(key.clone(), written);
                    }
                    let name = if raw { raw_name(name) } else { name };
                    graph = graph.with_on_row(entity, name, values);
                }
            }
        }
    }

    let Some(mut carts) = graph.fetch("Cart", &[cart_id], &node).await? else {
        return Ok(None);
    };
    Ok(carts
        .pop()
        .and_then(|cart| reply(StatusCode::OK, wrap(cart))))
}

/// The name of a total's raw decimal (`createRawPropertiesFromBigNumber`).
fn raw_name(total: &str) -> &'static str {
    match total {
        "subtotal" => "raw_subtotal",
        "total" => "raw_total",
        "original_subtotal" => "raw_original_subtotal",
        "original_total" => "raw_original_total",
        "discount_subtotal" => "raw_discount_subtotal",
        "discount_tax_total" => "raw_discount_tax_total",
        "discount_total" => "raw_discount_total",
        "tax_total" => "raw_tax_total",
        "original_tax_total" => "raw_original_tax_total",
        _ => "raw_unknown",
    }
}

/// What the totals are computed from: the cart's live items and shipping methods with their tax
/// lines and adjustments, and its credit lines. `None` when an amount is not a plain decimal.
pub async fn totals_input(
    db: &PgPool,
    cart_id: &str,
    currency: &str,
) -> Result<Option<totals::Cart>, sqlx::Error> {
    let items = sqlx::query(
        "select id, coalesce(raw_unit_price->>'value', unit_price::text) as price, \
         quantity::text as quantity, is_tax_inclusive \
         from cart_line_item where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db);
    let item_taxes = sqlx::query(
        "select t.item_id as owner, t.rate::text as rate from cart_line_item_tax_line t \
         join cart_line_item i on i.id = t.item_id and i.deleted_at is null \
         where i.cart_id = $1 and t.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db);
    let item_adjustments = sqlx::query(
        "select a.item_id as owner, coalesce(a.raw_amount->>'value', a.amount::text) as amount, \
         coalesce(a.is_tax_inclusive, false) as is_tax_inclusive \
         from cart_line_item_adjustment a \
         join cart_line_item i on i.id = a.item_id and i.deleted_at is null \
         where i.cart_id = $1 and a.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db);
    let methods = sqlx::query(
        "select id, coalesce(raw_amount->>'value', amount::text) as price, is_tax_inclusive \
         from cart_shipping_method where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db);
    let method_taxes = sqlx::query(
        "select t.shipping_method_id as owner, t.rate::text as rate \
         from cart_shipping_method_tax_line t \
         join cart_shipping_method m on m.id = t.shipping_method_id and m.deleted_at is null \
         where m.cart_id = $1 and t.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db);
    let method_adjustments = sqlx::query(
        "select a.shipping_method_id as owner, \
         coalesce(a.raw_amount->>'value', a.amount::text) as amount, false as is_tax_inclusive \
         from cart_shipping_method_adjustment a \
         join cart_shipping_method m on m.id = a.shipping_method_id and m.deleted_at is null \
         where m.cart_id = $1 and a.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db);
    let credit_lines = sqlx::query_scalar::<_, String>(
        "select coalesce(raw_amount->>'value', amount::text) from credit_line \
         where cart_id = $1 and deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(db);
    let digits = sqlx::query_scalar::<_, i32>(
        "select decimal_digits from currency where code = lower($1) and deleted_at is null",
    )
    .bind(currency)
    .fetch_optional(db);
    let (
        items,
        item_taxes,
        item_adjustments,
        methods,
        method_taxes,
        method_adjustments,
        credit_lines,
        digits,
    ) = tokio::try_join!(
        items,
        item_taxes,
        item_adjustments,
        methods,
        method_taxes,
        method_adjustments,
        credit_lines,
        digits
    )?;

    let lines = |rows: &[sqlx::postgres::PgRow],
                 taxes: &[sqlx::postgres::PgRow],
                 adjustments: &[sqlx::postgres::PgRow],
                 with_quantity: bool|
     -> Option<Vec<Line>> {
        rows.iter()
            .map(|r| {
                let key: String = r.get("id");
                Some(Line {
                    price: Dec::parse(&r.get::<String, _>("price"))?,
                    quantity: match with_quantity {
                        true => Some(Dec::parse(&r.get::<String, _>("quantity"))?),
                        false => None,
                    },
                    tax_inclusive: r.get("is_tax_inclusive"),
                    rates: taxes
                        .iter()
                        .filter(|t| t.get::<String, _>("owner") == key)
                        .map(|t| Dec::parse(&t.get::<String, _>("rate")))
                        .collect::<Option<_>>()?,
                    adjustments: adjustments
                        .iter()
                        .filter(|a| a.get::<String, _>("owner") == key)
                        .map(|a| {
                            Some((
                                Dec::parse(&a.get::<String, _>("amount"))?,
                                a.get::<bool, _>("is_tax_inclusive"),
                            ))
                        })
                        .collect::<Option<_>>()?,
                    key,
                })
            })
            .collect()
    };
    let (Some(items), Some(shipping_methods)) = (
        lines(&items, &item_taxes, &item_adjustments, true),
        lines(&methods, &method_taxes, &method_adjustments, false),
    ) else {
        return Ok(None);
    };
    let Some(credit_lines) = credit_lines
        .iter()
        .map(|a| Dec::parse(a))
        .collect::<Option<_>>()
    else {
        return Ok(None);
    };
    Ok(Some(totals::Cart {
        items,
        shipping_methods,
        credit_lines,
        currency_digits: digits.and_then(|d| u32::try_from(d).ok()),
    }))
}
