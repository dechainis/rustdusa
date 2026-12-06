//! `POST /store/carts/:id/shipping-methods`, as Medusa 2.23 answers it:
//! `addShippingMethodToCartWorkflow` (`@medusajs/core-flows`), for a storefront choosing one
//! flat-rate option on a plain cart. See `rust/research/shipping-methods.md` for the whole
//! workflow and what is left to Medusa.
//!
//! What the workflow does, and this port with it:
//! - lists the cart's shipping options with their prices
//!   (`listShippingOptionsForCartWithPricingWorkflow`, filtered to the chosen id): the same zones,
//!   rules and flat prices as `GET /store/shipping-options`, so it is the code of
//!   [`super::shipping_options`];
//! - asks the option's fulfillment provider to validate the method's data (the manual provider
//!   gives back what it got: `{}` without `data` in the body);
//! - soft-deletes the cart's shipping methods whose option has no shipping profile or the chosen
//!   option's profile (the method only: its tax lines stay live, a quirk kept), and creates the
//!   new one (`name`, `amount`, `raw_amount`, `is_tax_inclusive`, `shipping_option_id`,
//!   `data: {}`);
//! - refreshes the cart (`refreshCartItemsWorkflow` with the new method): the new method's tax
//!   lines (the tax module), the promotions, the shipping methods again, the payment collection;
//! - publishes `cart.shipping-method.created`, `cart.shipping-method.deleted` for each method
//!   removed, `cart.shipping-method-tax-line.created` for a tax line (the module's) and
//!   `cart.updated`, and answers the cart as a read would.
//!
//! Answered here: an anonymous JSON request whose body is exactly `{ "option_id" }`, on an open
//! cart without a locale, payment collection, promotion or item adjustment, in a store without
//! automatic promotions, whose region is live, for an option of the manual provider that the
//! listing returns with a flat price; the cart's earlier shipping method (at most one) must be
//! replaced (live option, same profile or none) and carry no adjustment. Taxes
//! (`upsertTaxLinesWorkflow` for the new method only): none when the region does not compute
//! them automatically or the address has no country; else the tax module's lines for the
//! method ([`crate::taxes`]), inserted beside the cart's other tax lines, which stay as they
//! are. Then the refresh writes nothing more, and this is one transaction that locks the cart
//! row.
//!
//! Also answered: a list of one option, and `data` (the manual provider gives it back; the
//! method stores it). Left to Medusa: a list of several options, `additional_data`, the errors
//! [`super::cart_depth`] does not answer (an option without price), calculated options, other providers, the
//! tax setups [`crate::taxes`] declines, promotions, a payment collection the refresh does not know
//! exactly ([`payment_refresh::refresh`]), methods of other
//! shipping profiles kept beside the new one.

use super::payment_refresh::{self, Refreshed};
use super::{answerable, cart_items, carts, is_id, js_number, new_id, shipping_options};
use crate::{Shared, decimal::Dec, events::Event, medusa_http, taxes};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

/// The only fulfillment provider whose `validateFulfillmentData` is known here: it gives back the
/// method's data as it came.
const MANUAL_PROVIDER: &str = "manual_manual";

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
    let work = add_method(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes);
    let answer = crate::locking::hold(&state.locking, &cart_id, crate::locking::CART, work).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::ShippingMethods,
        req,
        "add shipping method",
        answer,
    )
    .await
}

/// The chosen option's id and the method's `data`, when the body is `{ "option_id": "<id>" }`,
/// optionally with `data` (an object [`super::cart_update::plain_object`] takes: the manual
/// provider's `validateFulfillmentData` gives it back as it came, and it is stored as is), or a
/// list of exactly one such option (the route normalizes both to a list). Without `data` the
/// method's is `{}`.
fn option_id(body: &[u8]) -> Option<(String, Value)> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = match &value {
        Value::Array(options) => match options.as_slice() {
            [one] => one.as_object()?,
            _ => return None,
        },
        other => other.as_object()?,
    };
    let id = body.get("option_id")?.as_str()?;
    let data = match body.get("data") {
        None => Value::Object(Map::new()),
        Some(Value::Object(m)) if super::cart_update::plain_object(m) => Value::Object(m.clone()),
        Some(_) => return None,
    };
    (body.len() == 1 + usize::from(body.contains_key("data")) && is_id(id))
        .then(|| (id.to_owned(), data))
}

/// The amount as the cart module stores it: the calculated amount (a JavaScript number) and its
/// raw decimal. `None` for a number a JavaScript number may not hold exactly.
fn amount(calculated: &Value) -> Option<String> {
    let text = calculated.as_f64().filter(|f| *f >= 0.0)?.to_string();
    let text = js_number(&text)?.to_string();
    if text.trim_matches(['0', '.']).len() > 15 {
        return None;
    }
    Dec::parse(&text)?.to_raw()
}

async fn add_method(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let (Some(events), Some((option_id, data)), Some(node), true) = (
        state.events.as_ref(),
        option_id(body),
        cart_items::plain_request(headers, query, true),
        is_id(cart_id),
    ) else {
        return Ok(None);
    };
    if !answerable(state, headers).await {
        return Ok(None);
    }

    let mut tx = state.db.begin().await?;
    // The cart, locked for this transaction. What would make the workflow's refresh write
    // (promotions, adjustments, a payment collection) or the listing translate (a locale) sends
    // the request to Medusa, as does a completed cart (Medusa's 400).
    let cart = sqlx::query(
        "select r.automatic_taxes, \
           c.completed_at is not null or c.locale is not null or r.id is null \
           or exists(select 1 from cart_promotion l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null) \
           or exists(select 1 from cart_line_item i join cart_line_item_adjustment a \
                       on a.item_id = i.id and a.deleted_at is null \
                     where i.cart_id = c.id and i.deleted_at is null) as more \
         from cart c left join region r on r.id = c.region_id and r.deleted_at is null \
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
    let automatic_taxes = cart.get::<Option<bool>, _>("automatic_taxes") == Some(true);

    // `listShippingOptionsForCartWithPricingWorkflow`: the chosen option must be listed for the
    // cart and have a flat price.
    let db = &state.db;
    let Some(Some(listed)) = shipping_options::cart(db, cart_id).await? else {
        return Ok(None);
    };
    let Some(sets) = shipping_options::fulfillment_sets(db, &listed.sales_channel_id).await? else {
        return Ok(None);
    };
    let Some(options) = shipping_options::options(db, &sets, &listed.address, false).await? else {
        return Ok(None);
    };
    if !options.contains(&option_id) {
        return Ok(None);
    }
    let chosen = std::slice::from_ref(&option_id);
    let Some((calculated, set_of)) = shipping_options::prices(db, chosen, &listed).await? else {
        return Ok(None);
    };
    let price = &calculated[&set_of[&option_id]];
    let Some(amount) = amount(&price["calculated_amount"]) else {
        return Ok(None);
    };
    let tax_inclusive = price["is_calculated_price_tax_inclusive"] == true;

    let option = sqlx::query(
        "select name, provider_id, shipping_profile_id from shipping_option \
         where id = $1 and deleted_at is null",
    )
    .bind(&option_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(option) = option else {
        return Ok(None);
    };
    if option.get::<Option<String>, _>("provider_id").as_deref() != Some(MANUAL_PROVIDER) {
        return Ok(None);
    }
    let profile: Option<String> = option.get("shipping_profile_id");

    // `upsertTaxLinesWorkflow` for the new method: no tax line when the region does not compute
    // taxes or the address has no country; otherwise what the tax module gives.
    let Some(ctx) = taxes::context(
        automatic_taxes,
        false,
        listed.address.country_code.as_deref(),
        listed.address.province_code.as_deref(),
    ) else {
        return Ok(None);
    };

    // The cart's shipping methods. Medusa removes those whose option has no profile or the
    // chosen option's (a soft delete of the method alone: its tax lines stay as they are); one it
    // would keep (another profile) is refreshed with the new one, and one with adjustments was
    // not checked: both left to Medusa.
    let previous = sqlx::query(
        "select m.id, so.id is not null and so.deleted_at is null as live, \
           so.shipping_profile_id, \
           exists(select 1 from cart_shipping_method_adjustment a \
                  where a.shipping_method_id = m.id) as attached \
         from cart_shipping_method m left join shipping_option so on so.id = m.shipping_option_id \
         where m.cart_id = $1 and m.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut *tx)
    .await?;
    if previous.len() > 1 {
        return Ok(None);
    }
    let mut removed = Vec::new();
    for m in &previous {
        let other: Option<String> = m.get("shipping_profile_id");
        let replaced = other.is_none() || (profile.is_some() && other == profile);
        if !m.get::<bool, _>("live") || m.get::<bool, _>("attached") || !replaced {
            return Ok(None);
        }
        removed.push(m.get::<String, _>("id"));
    }

    // `addShippingMethodToCartStep` and `removeShippingMethodFromCartStep`.
    let now = cart_items::now();
    let method_id = new_id("casm");
    sqlx::query(
        "insert into cart_shipping_method (id, cart_id, name, amount, raw_amount, \
           is_tax_inclusive, shipping_option_id, data, created_at, updated_at) \
         values ($1, $2, $3, $4::numeric, $5, $6, $7, $9, $8, $8)",
    )
    .bind(&method_id)
    .bind(cart_id)
    .bind(option.get::<String, _>("name"))
    .bind(&amount)
    .bind(json!({ "value": amount, "precision": 20 }))
    .bind(tax_inclusive)
    .bind(&option_id)
    .bind(now)
    .bind(&data)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update cart_shipping_method set deleted_at = $2, updated_at = $2 where id = any($1)",
    )
    .bind(&removed)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // `upsertTaxLinesForItemsStep`: the new method's lines (it has none to update).
    let lines = match &ctx {
        None => Vec::new(),
        Some(ctx) => {
            let method = taxes::Target::Method {
                id: method_id.clone(),
                shipping_option_id: Some(option_id.clone()),
            };
            match taxes::lines(&mut tx, ctx, &[method]).await? {
                Some(lines) => lines,
                None => return Ok(None),
            }
        }
    };
    let written = taxes::add(&mut tx, &[], &lines, now).await?;
    // `refreshPaymentCollectionForCartWorkflow`, the refresh's last step.
    let Some(refreshed) = payment_refresh::refresh(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    tx.commit().await?;

    publish(events, cart_id, &method_id, &removed, &written, &refreshed).await;
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}

/// The cart module's events on the shipping methods, then the workflow's `cart.updated`, in one
/// group as Medusa releases them.
async fn publish(
    events: &crate::events::Events,
    cart_id: &str,
    created: &str,
    removed: &[String],
    taxes: &taxes::Written,
    refreshed: &Refreshed,
) {
    let group = ulid::Ulid::new().to_string();
    let module = |object: &str, action: &str| -> Map<String, Value> {
        [
            ("source", "cart"),
            ("object", object),
            ("action", action),
            ("eventGroupId", group.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect()
    };
    let mut published = vec![Event {
        name: "cart.shipping-method.created",
        data: json!({ "id": created }),
        metadata: module("shipping_method", "created"),
        internal: true,
    }];
    for id in removed {
        published.push(Event {
            name: "cart.shipping-method.deleted",
            data: json!({ "id": id }),
            metadata: module("shipping_method", "deleted"),
            internal: true,
        });
    }
    published.extend(taxes.events(&group));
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
            "rustdusa: cart {cart_id} shipping method added, but its events were not published: {err}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_understood() {
        assert_eq!(
            option_id(br#"{"option_id":"so_1"}"#),
            Some(("so_1".to_owned(), json!({})))
        );
        assert_eq!(
            option_id(br#"[{"option_id":"so_1"}]"#),
            Some(("so_1".to_owned(), json!({})))
        );
        assert_eq!(
            option_id(br#"{"option_id":"so_1","data":{"door":"back"}}"#),
            Some(("so_1".to_owned(), json!({"door": "back"})))
        );
        for bad in [
            &br#"{}"#[..],
            br#"[{"option_id":"so_1"},{"option_id":"so_2"}]"#,
            br#"{"option_id":"so_1","data":[]}"#,
            br#"{"option_id":"so_1","data":{"x":1.5}}"#,
            br#"{"option_id":"so_1","additional_data":{}}"#,
            br#"{"option_id":1}"#,
            br#"{"option_id":""}"#,
            br#"{"option_id":"so 1"}"#,
        ] {
            assert!(option_id(bad).is_none(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn amounts_as_the_cart_module_stores_them() {
        assert_eq!(amount(&json!(10)).as_deref(), Some("10"));
        assert_eq!(amount(&json!(4.99)).as_deref(), Some("4.99"));
        assert_eq!(amount(&json!(0)).as_deref(), Some("0"));
        assert!(amount(&json!(-1)).is_none());
        assert!(amount(&json!(0.1 + 0.2)).is_none());
        assert!(amount(&json!("10")).is_none());
    }
}
