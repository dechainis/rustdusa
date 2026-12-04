//! `GET /store/carts/:id`, as Medusa 2.23 answers it (`@medusajs/medusa/dist/api/store/carts`),
//! with any `fields` the route allows.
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

use super::{answerable, or_forward, plain_query, reply, take_fields};
use crate::{
    Shared,
    decimal::Dec,
    fields::Node,
    graph::Graph,
    medusa_http,
    totals::{self, Line},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;
use sqlx::{PgPool, Row};
use std::collections::HashMap;

const CONFIG: &str = "store/carts#retrieveTransformQueryConfig";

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

/// Whether any level asks for a `raw_*` field: the totals' raw twins are not written here.
fn asks_for_raw(node: &Node) -> bool {
    node.fields.iter().any(|f| f.starts_with("raw_"))
        || node.children.iter().any(|(_, child)| asks_for_raw(child))
}

async fn cart(db: &PgPool, id: String, node: &Node) -> Result<Option<Response>, sqlx::Error> {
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
        .and_then(|cart| reply(StatusCode::OK, json!({ "cart": cart }))))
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
async fn totals_input(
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
