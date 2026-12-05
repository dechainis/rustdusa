//! The tax lines of a cart, as Medusa 2.23 computes them (`updateTaxLinesWorkflow` in
//! `@medusajs/core-flows`, `getTaxLines` in `@medusajs/tax`), for the case where they come out
//! empty. See `rust/research/taxes.md` for the whole model (tax regions, rates, rules,
//! provinces) and what is left to Medusa.
//!
//! `POST /store/carts/:id/taxes` runs the workflow with `force_tax_calculation` and
//! `force_refresh_payment_collection`: it asks the tax module for the lines of every item and
//! shipping method of the cart, for its shipping address, replaces the cart's tax lines with
//! them (new rows, the old ones soft-deleted, even when they are the same) and refreshes the
//! payment collection. Answered here: an anonymous request with no body (or `{}`) and a query of
//! only `fields`, on an open cart whose shipping address has a country where the tax module has
//! no rate at all (see [`no_tax_lines`]), with no tax line yet, no payment collection and no
//! locale. Then the workflow writes nothing and publishes nothing, and the answer is the cart as
//! a read gives it.
//!
//! Everything else goes to Medusa: a cart without a country (its 400), a country with any rate,
//! a cart with tax lines or a payment collection, an unknown or completed cart (Medusa's 404 and
//! 400), a body with `fields` (Medusa accepts and ignores it).

use super::{answerable, carts, is_id, or_forward, plain_query, take_fields};
use crate::{Shared, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};

pub async fn calculate(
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
    let answer = calculate_taxes(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    or_forward(&state, req, "cart taxes", answer).await
}

/// Whether the tax module gives no tax line at all for a cart shipped to `country` (lower case,
/// as the module normalizes it): `getTaxLines` finds the tax regions of the country (the one
/// without a province, and the one of the address's province), returns nothing when there is no
/// region without a province, and otherwise hands each item the rates that apply to it (a
/// default rate, or one whose rules name the item's product, product type or shipping option)
/// for the region's provider to turn into lines. With no rate in any region of the country and
/// the built-in `tp_system` provider (which makes one line per rate), every item gets none.
/// False for anything else, which goes to Medusa.
pub async fn no_tax_lines(
    tx: &mut Transaction<'_, Postgres>,
    country: &str,
) -> Result<bool, sqlx::Error> {
    if country.is_empty() || country != country.to_lowercase() {
        return Ok(false);
    }
    sqlx::query_scalar(
        "select not exists(select 1 from tax_rate r \
             join tax_region g on g.id = r.tax_region_id and g.deleted_at is null \
             where r.deleted_at is null and g.country_code = $1) \
           and coalesce((select g.provider_id = 'tp_system' from tax_region g \
             where g.country_code = $1 and g.province_code is null and g.deleted_at is null), true)",
    )
    .bind(country)
    .fetch_one(&mut **tx)
    .await
}

/// Whether the cart holds a live tax line, on any of its items or shipping methods (deleted ones
/// included): `setLineItemTaxLines` and `setShippingMethodTaxLines` would soft-delete it.
pub async fn has_tax_lines(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from cart_line_item_tax_line t \
             join cart_line_item i on i.id = t.item_id \
             where i.cart_id = $1 and t.deleted_at is null) \
           or exists(select 1 from cart_shipping_method_tax_line t \
             join cart_shipping_method m on m.id = t.shipping_method_id \
             where m.cart_id = $1 and t.deleted_at is null)",
    )
    .bind(cart_id)
    .fetch_one(&mut **tx)
    .await
}

async fn calculate_taxes(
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
    // No body, or an empty JSON object (`StoreCalculateCartTaxes` is `{ fields? }`).
    let plain_body = body.is_empty()
        || is_json
            && serde_json::from_slice::<Value>(body)
                .ok()
                .and_then(|v| v.as_object().map(|m| m.is_empty()))
                .unwrap_or(false);
    let node = plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, carts::CONFIG);
        (q.is_empty() && !carts::asks_for_raw(&node)).then_some(node)
    });
    let (Some(node), true, true, true) = (node, anonymous, plain_body, is_id(cart_id)) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    // The cart, locked as Medusa's lock would hold it, with the address the tax module reads.
    let cart = sqlx::query(
        "select a.country_code, \
           c.completed_at is not null or c.locale is not null \
           or (c.shipping_address_id is not null and a.id is null) \
           or exists(select 1 from cart_payment_collection l where l.cart_id = c.id \
                     and l.deleted_at is null) as more \
         from cart c \
         left join cart_address a on a.id = c.shipping_address_id and a.deleted_at is null \
         where c.id = $1 and c.deleted_at is null for update of c",
    )
    .bind(cart_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(cart) = cart else {
        return Ok(None);
    };
    let (Some(country), false) = (
        cart.get::<Option<String>, _>("country_code"),
        cart.get::<bool, _>("more"),
    ) else {
        return Ok(None);
    };
    if has_tax_lines(&mut tx, cart_id).await? || !no_tax_lines(&mut tx, &country).await? {
        return Ok(None);
    }
    tx.commit().await?;
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}
