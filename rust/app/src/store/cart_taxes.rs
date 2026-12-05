//! `POST /store/carts/:id/taxes`, as Medusa 2.23 answers it: `updateTaxLinesWorkflow`
//! (`@medusajs/core-flows`) with `force_tax_calculation` and `force_refresh_payment_collection`.
//! See `rust/research/taxes.md` for the whole model (tax regions, rates, rules, provinces) and
//! what is left to Medusa.
//!
//! The workflow asks the tax module for the lines of every item and shipping method of the
//! cart, for its shipping address ([`crate::taxes`]), replaces the cart's tax lines with them
//! (new rows, the old ones soft-deleted, even when they are the same), with the cart module's
//! events for each, and refreshes the payment collection. Answered here: an anonymous request
//! with no body (or `{}`) and a query of only `fields`, on an open cart whose shipping address
//! has a country, with no payment collection and no locale, for the tax setups
//! [`crate::taxes`] understands. The answer is the cart as a read gives it.
//!
//! Everything else goes to Medusa: a cart without a country (its 400), a cart with a payment
//! collection (refreshed) or a locale (translated lines), an unknown or completed cart (Medusa's
//! 404 and 400), a body with `fields` (Medusa accepts and ignores it).

use super::{answerable, carts, is_id, or_forward, plain_query, take_fields};
use crate::{Shared, medusa_http, taxes};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use sqlx::Row;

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
    let (Some(events), Some(node), true, true, true) = (
        state.events.as_ref(),
        node,
        anonymous,
        plain_body,
        is_id(cart_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    // The cart, locked as Medusa's lock would hold it, with the address the tax module reads.
    let cart = sqlx::query(
        "select a.country_code, a.province, \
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
    if cart.get::<bool, _>("more") {
        return Ok(None);
    }
    // `normalizeTaxModuleContext`, forced: without a country, Medusa's 400.
    let Some(Some(ctx)) = taxes::context(
        false,
        true,
        cart.get::<Option<String>, _>("country_code").as_deref(),
        cart.get::<Option<String>, _>("province").as_deref(),
    ) else {
        return Ok(None);
    };
    // `getItemTaxLinesStep`: the lines of the items, then of the shipping methods.
    let Some(items) = taxes::cart_items(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    let methods = taxes::cart_methods(&mut tx, cart_id).await?;
    let (Some(item_lines), Some(method_lines)) = (
        taxes::lines(&mut tx, &ctx, &items).await?,
        taxes::lines(&mut tx, &ctx, &methods).await?,
    ) else {
        return Ok(None);
    };
    // `setTaxLinesForItemsStep`.
    let now = super::cart_items::now();
    let written = taxes::set(&mut tx, cart_id, &item_lines, &method_lines, now).await?;
    tx.commit().await?;
    let published = written.events(&ulid::Ulid::new().to_string());
    if !published.is_empty()
        && let Err(err) = events.emit(published).await
    {
        eprintln!("rustdusa: cart {cart_id} taxes set, but their events were not published: {err}");
    }
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}
