//! The cart of a logged-in customer, as Medusa 2.23 treats it. See
//! `rust/research/customer-carts.md`.
//!
//! Every `/store` route runs `authenticate("customer", ["bearer", "session"],
//! { allowUnauthenticated: true })` (`@medusajs/framework` `router.js`). Of the cart routes only
//! two read the actor it sets: `POST /store/carts` (the new cart's `customer_id`) and
//! `POST /store/carts/:id/customer` (the cart's new owner). The others (`GET` and `POST
//! /store/carts/:id`, line items, shipping methods) never look at it, so a customer's token
//! changes nothing in what they do: [`anonymous_or_customer`] lets them answer it as they answer
//! an anonymous request.
//!
//! `POST /store/carts/:id/customer` is `transferCartCustomerWorkflow`: [`transfer`].

use super::{answerable, cart_taxes, cart_update, carts, is_id, plain_query, take_fields};
use crate::{Shared, auth, events::Event, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

/// Who a cart route is asked by, when this port understands the credentials.
pub enum Actor {
    /// No `Authorization` header and no cookie.
    Anonymous,
    /// A plain, valid bearer token of a registered customer ([`auth::bearer`]): its `actor_id`.
    Customer(String),
}

/// The request's actor as the `/store` routes' `authenticate` middleware would set it, or `None`
/// for credentials this port leaves to Medusa: a cookie (a session, whose store express-session
/// writes back on every request), another scheme, a token that is invalid, expired, of another
/// actor type, without an actor or with MFA. Medusa treats a bad token on these routes as no
/// token at all; forwarding it keeps that its own.
pub fn actor(headers: &HeaderMap, secret: Option<&str>) -> Option<Actor> {
    if headers.contains_key(header::COOKIE) {
        return None;
    }
    if !headers.contains_key(header::AUTHORIZATION) || not_a_token(headers) {
        return Some(Actor::Anonymous);
    }
    auth::bearer(headers, secret, "customer").map(|c| Actor::Customer(c.actor_id))
}

/// Whether the `Authorization` header can never give an auth context to
/// `getAuthContextFromJwtToken`: no `<scheme> <token>` pair (`/(\S+)\s+(\S+)/`), a scheme other
/// than `bearer`, or a token `jsonwebtoken` refuses as malformed before any key is tried (not
/// three dot-separated parts). With `allowUnauthenticated`, the `/store` routes then go on as
/// for no header at all.
fn not_a_token(headers: &HeaderMap) -> bool {
    let Some(Ok(value)) = headers.get(header::AUTHORIZATION).map(|v| v.to_str()) else {
        return false;
    };
    let mut words = value.split_whitespace();
    match (words.next(), words.next()) {
        (Some(scheme), Some(token)) => {
            !scheme.eq_ignore_ascii_case("bearer") || token.matches('.').count() != 2
        }
        _ => true,
    }
}

/// For the cart routes that never read the actor: true for an anonymous request or one with a
/// valid customer token ([`actor`]). The secret is `JWT_SECRET`, read as `main` reads it
/// (`AppState::jwt_secret`), so that routes without the state at hand can ask.
pub fn anonymous_or_customer(headers: &HeaderMap) -> bool {
    static SECRET: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let secret = SECRET.get_or_init(|| std::env::var("JWT_SECRET").ok().filter(|s| !s.is_empty()));
    actor(headers, secret.as_deref()).is_some()
}

/// The live customer a new cart is created for: its id and email (`findOrCreateCustomerStep`
/// with a customer id and no email: `retrieveCustomer`, a 404 when it is gone, left to Medusa).
pub async fn customer_of(
    db: &sqlx::PgPool,
    customer_id: &str,
) -> Result<Option<(String, Option<String>)>, sqlx::Error> {
    sqlx::query_as("select id, email from customer where id = $1 and deleted_at is null")
        .bind(customer_id)
        .fetch_optional(db)
        .await
}

pub async fn transfer(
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
    let work = transfer_cart(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes);
    let answer = crate::locking::hold(&state.locking, &cart_id, crate::locking::CART, work).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::Customer,
        req,
        "transfer cart",
        answer,
    )
    .await
}

/// `POST /store/carts/:id/customer`: `authenticate("customer", ["session", "bearer"])` (no
/// token is Medusa's 401), a body of `StoreUpdateCartCustomer` (`{}`, strict), then
/// `transferCartCustomerWorkflow` with the token's customer:
/// 1. reads the cart (404 when missing) and the customer (404 when missing);
/// 2. when the cart's customer (through the link: a gone customer is none) is that customer,
///    nothing at all: no lock, no check, no event, the cart is read back (a completed cart too);
/// 3. otherwise, under the cart's lock: `updateCartsStep` with `customer_id` and the customer's
///    `email` (even when the cart had another customer: Medusa does not check whose cart it is),
///    then `refreshCartItemsWorkflow` forced: `validateCartStep` (a completed cart is a 400 after
///    the update, which is compensated), every item priced again and written when it changes,
///    the tax lines recomputed, the promotions replaced, the payment collection refreshed; then
///    `cart.customer_transferred` with `{ id, customer_id: customer.customer_id }` (undefined, so
///    only `id` reaches the bus).
///
/// Answered here: the same customer (2), and a transfer (3) on an open cart without a locale,
/// shipping method, payment collection, promotion, item adjustment or tax line, in a store with
/// no automatic promotion, whose region and sales channel are live and whose currency is its
/// region's, with no shipping country or one with no tax rate, and whose items the forced
/// refresh gives back unchanged ([`cart_update::items_unchanged`]). Then the transfer is one
/// `UPDATE` of the cart (`customer_id`, `email`, `updated_at`) and the events `cart.cart.updated`
/// and `cart.customer_transferred`, in one transaction that locks the cart row.
async fn transfer_cart(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    // `{}` as JSON, or no body at all (the body parser then gives `{}` too).
    let empty_body = match content_type {
        Some(t) if t.starts_with("application/json") => {
            serde_json::from_slice::<Value>(body).is_ok_and(|v| v == json!({}))
        }
        None => body.is_empty(),
        Some(_) => false,
    };
    let node = plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, carts::CONFIG);
        (q.is_empty() && !carts::asks_for_raw(&node)).then_some(node)
    });
    let customer = match actor(headers, state.jwt_secret.as_deref()) {
        Some(Actor::Customer(id)) => Some(id),
        _ => None,
    };
    let (Some(events), Some(node), Some(customer_id), true, true) = (
        state.events.as_ref(),
        node,
        customer,
        empty_body,
        is_id(cart_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    let Some((customer_id, email)) = customer_of(&state.db, &customer_id).await? else {
        return Ok(None);
    };
    // The cart, locked for this transaction, with what the forced refresh would write or check.
    let cart = sqlx::query(
        "select c.customer_id, cu.id is not null as has_customer, c.currency_code, \
           a.id is not null as has_shipping, a.country_code, \
           c.completed_at is not null or c.locale is not null \
           or (c.customer_id is not null and cu.id is null) \
           or (c.shipping_address_id is not null and a.id is null) \
           or not exists(select 1 from region r where r.id = c.region_id and r.deleted_at is null \
                         and lower(r.currency_code) = c.currency_code) \
           or not exists(select 1 from sales_channel s where s.id = c.sales_channel_id \
                         and s.deleted_at is null and not s.is_disabled) \
           or exists(select 1 from cart_shipping_method m where m.cart_id = c.id and m.deleted_at is null) \
           or exists(select 1 from cart_payment_collection l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from cart_promotion l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null) \
           or exists(select 1 from cart_line_item i join cart_line_item_adjustment j \
                       on j.item_id = i.id and j.deleted_at is null \
                     where i.cart_id = c.id and i.deleted_at is null) as more \
         from cart c \
         left join customer cu on cu.id = c.customer_id and cu.deleted_at is null \
         left join cart_address a on a.id = c.shipping_address_id and a.deleted_at is null \
         where c.id = $1 and c.deleted_at is null for update of c",
    )
    .bind(cart_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(cart) = cart else {
        return Ok(None);
    };

    // `shouldTransfer`: `cart.customer?.id !== customer.id`.
    let same = cart.get::<bool, _>("has_customer")
        && cart.get::<Option<String>, _>("customer_id").as_deref() == Some(customer_id.as_str());
    if same {
        drop(tx);
        return carts::answer_cart(state, cart_id, &node, headers, query)
            .await
            .map(Some);
    }

    if cart.get::<bool, _>("more") || cart_taxes::has_tax_lines(&mut tx, cart_id).await? {
        return Ok(None);
    }
    // `updateTaxLinesWorkflow`: no line without a shipping country, none for a country without
    // a rate ([`cart_taxes::no_tax_lines`]).
    if cart.get::<bool, _>("has_shipping")
        && let Some(country) = cart.get::<Option<String>, _>("country_code")
        && !cart_taxes::no_tax_lines(&mut tx, &country.to_lowercase()).await?
    {
        return Ok(None);
    }
    let currency: String = cart.get("currency_code");
    if !cart_update::items_unchanged(&mut tx, cart_id, &currency).await? {
        return Ok(None);
    }

    // `updateCartsStep`: the cart takes the customer and its email.
    let now = super::cart_items::now();
    sqlx::query("update cart set customer_id = $2, email = $3, updated_at = $4 where id = $1")
        .bind(cart_id)
        .bind(&customer_id)
        .bind(&email)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let group = ulid::Ulid::new().to_string();
    let module: Map<String, Value> = [
        ("source", "cart"),
        ("object", "cart"),
        ("action", "updated"),
        ("eventGroupId", group.as_str()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.into()))
    .collect();
    let published = events
        .emit(vec![
            Event {
                name: "cart.cart.updated",
                data: json!({ "id": cart_id }),
                metadata: module,
                internal: true,
            },
            Event {
                name: "cart.customer_transferred",
                data: json!({ "id": cart_id }),
                metadata: [("eventGroupId".to_owned(), group.as_str().into())]
                    .into_iter()
                    .collect(),
                internal: false,
            },
        ])
        .await;
    if let Err(err) = published {
        eprintln!("rustdusa: cart {cart_id} transferred, but its events were not published: {err}");
    }
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_no_credentials_or_a_customer_token() {
        let mut h = HeaderMap::new();
        assert!(matches!(actor(&h, Some("s")), Some(Actor::Anonymous)));
        h.insert(header::AUTHORIZATION, "Bearer nope".parse().unwrap());
        assert!(
            matches!(actor(&h, Some("s")), Some(Actor::Anonymous)),
            "a malformed token is no token"
        );
        h.insert(header::AUTHORIZATION, "Bearer a.b.c".parse().unwrap());
        assert!(actor(&h, Some("s")).is_none(), "a bad token goes to Medusa");
        let mut c = HeaderMap::new();
        c.insert(header::COOKIE, "connect.sid=x".parse().unwrap());
        assert!(actor(&c, Some("s")).is_none(), "a session goes to Medusa");
    }
}
