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
//! cart without a locale, promotion or item adjustment, in a store without
//! automatic promotions, whose region is live, for an option of the manual provider that the
//! listing returns with a flat price; the cart's earlier shipping method (at most one) must be
//! replaced (live option, same profile or none) and carry no adjustment. Taxes: none when the
//! region does not compute them automatically or the address has no country; else the country
//! must have no tax region, or one plain region (system provider, no province) with no rate or
//! exactly one default rate without rules ([`tax_rate`]), which gives one tax line. Then the
//! refresh writes nothing more but the payment collection's ([`payment_refresh::refresh`]), and
//! this is one transaction that locks the cart row.
//!
//! Left to Medusa: an array of options, `data`, `additional_data`, any error (unknown cart or
//! option, completed cart, an option without price), calculated options, other providers, any
//! other tax setup (provinces, several rates, rules), promotions, a payment collection the
//! refresh does not know exactly, methods of
//! other shipping profiles kept beside the new one.

use super::payment_refresh::{self, Refreshed};
use super::{
    answerable, cart_items, carts, is_id, js_number, new_id, or_forward, shipping_options,
};
use crate::{Shared, decimal::Dec, events::Event, medusa_http};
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
/// The tax provider every tax region of a plain Medusa uses (`tp_system`).
const SYSTEM_TAX_PROVIDER: &str = "tp_system";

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
    let answer = add_method(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    or_forward(&state, req, "add shipping method", answer).await
}

/// The chosen option's id, when the body is exactly `{ "option_id": "<id>" }`.
fn option_id(body: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = value.as_object()?;
    let id = body.get("option_id")?.as_str()?;
    (body.len() == 1 && is_id(id)).then(|| id.to_owned())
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
    let (Some(events), Some(option_id), Some(node), true) = (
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
    // (promotions, adjustments; a payment collection is [`payment_refresh::refresh`]) or the listing translate (a locale) sends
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
    // taxes or the address has no country; otherwise what the tax module gives (see
    // [`tax_rate`]).
    let rate = match (automatic_taxes, &listed.address.country_code) {
        (true, Some(country)) => match tax_rate(&mut tx, country).await? {
            Some(rate) => rate,
            None => return Ok(None),
        },
        _ => None,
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
         values ($1, $2, $3, $4::numeric, $5, $6, $7, '{}'::jsonb, $8, $8)",
    )
    .bind(&method_id)
    .bind(cart_id)
    .bind(option.get::<String, _>("name"))
    .bind(&amount)
    .bind(json!({ "value": amount, "precision": 20 }))
    .bind(tax_inclusive)
    .bind(&option_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update cart_shipping_method set deleted_at = $2, updated_at = $2 where id = any($1)",
    )
    .bind(&removed)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // `upsertTaxLinesForItemsStep`: the system provider's line for the one rate.
    let tax_line = match &rate {
        None => None,
        Some(rate_id) => {
            let id = new_id("casmtxl");
            sqlx::query(
                "insert into cart_shipping_method_tax_line (id, description, tax_rate_id, code, \
                   rate, provider_id, created_at, updated_at, shipping_method_id) \
                 select $1, name, id, code, coalesce(rate, 0), 'system', $3, $3, $2 \
                 from tax_rate where id = $4",
            )
            .bind(&id)
            .bind(&method_id)
            .bind(now)
            .bind(rate_id)
            .execute(&mut *tx)
            .await?;
            Some(id)
        }
    };
    let Some(refreshed) = payment_refresh::refresh(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    tx.commit().await?;

    publish(
        events,
        cart_id,
        &method_id,
        &removed,
        tax_line.as_deref(),
        &refreshed,
    )
    .await;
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
    tax_line: Option<&str>,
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
    if let Some(id) = tax_line {
        published.push(Event {
            name: "cart.shipping-method-tax-line.created",
            data: json!({ "id": id }),
            metadata: module("shipping_method_tax_line", "created"),
            internal: true,
        });
    }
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

/// The tax rate `getTaxLines` gives the new method for the address's country, as far as it is
/// known here: `Some(None)` for no tax line (no tax region for the country, or its region has no
/// rate), `Some(Some(rate id))` when the country has one live region (no province, no parent,
/// the system provider) with exactly one rate, live, default and without rules; `None` (left to
/// Medusa) for anything else (provinces, several rates, rules, other providers, deleted rows).
async fn tax_rate(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    country: &str,
) -> Result<Option<Option<String>>, sqlx::Error> {
    let regions = sqlx::query(
        "select id, deleted_at is null and province_code is null and parent_id is null \
           and provider_id = $2 and country_code = lower($1) as plain \
         from tax_region where lower(country_code) = lower($1)",
    )
    .bind(country)
    .bind(SYSTEM_TAX_PROVIDER)
    .fetch_all(&mut **tx)
    .await?;
    let region = match regions.as_slice() {
        [] => return Ok(Some(None)),
        [region] if region.get::<bool, _>("plain") => region.get::<String, _>("id"),
        _ => return Ok(None),
    };
    let rates = sqlx::query(
        "select t.id, t.deleted_at is null and t.is_default \
           and not exists(select 1 from tax_rate_rule r where r.tax_rate_id = t.id) as plain \
         from tax_rate t where t.tax_region_id = $1",
    )
    .bind(&region)
    .fetch_all(&mut **tx)
    .await?;
    Ok(match rates.as_slice() {
        [] => Some(None),
        [rate] if rate.get::<bool, _>("plain") => Some(Some(rate.get("id"))),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies_understood() {
        assert_eq!(
            option_id(br#"{"option_id":"so_1"}"#).as_deref(),
            Some("so_1")
        );
        for bad in [
            &br#"{}"#[..],
            br#"[{"option_id":"so_1"}]"#,
            br#"{"option_id":"so_1","data":{}}"#,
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
