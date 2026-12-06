//! `POST /store/carts/:id`, as Medusa 2.23 answers it: `updateCartWorkflow`
//! (`@medusajs/core-flows`), for the changes a storefront makes on a plain cart up to checkout.
//! See `rust/research/cart-update.md` for the whole workflow and what is left to Medusa, and
//! `rust/research/taxes.md` for the tax lines a new shipping address recomputes.
//!
//! Answered here: an anonymous request (or one with a customer's token, which the route does not
//! read: see [`super::cart_actor`]) whose body holds `metadata`, `email`, `shipping_address`
//! and `billing_address` (any of them), on an open cart with no locale, no shipping method, no
//! promotion and no adjustment on its items, in a store with
//! no automatic promotion, whose region and sales channel are live (the channel enabled) and
//! whose currency is its region's. Then Medusa's workflow comes down to:
//! - `email`: no customer has it yet (`findOrCreateCustomerStep`), so a guest customer is
//!   created with it in lower case, and the cart takes that customer and its email; a cart that
//!   already has a customer goes to Medusa;
//! - without `email`, the cart's customer is looked up and kept: answered when the cart has no
//!   email, or its customer is registered or a guest with the cart's email (otherwise Medusa
//!   would create a guest customer for the cart's email);
//! - `metadata`: merged into the cart's (`mergeMetadata`: a key set to `""` is removed);
//! - each address: a new `cart_address` row with the fields given (an address is never updated
//!   in place without an `id`: the old row stays, unlinked), and `cart.address.created`; a
//!   shipping country must be one of the region's (compared as given: `DE` is Medusa's 400);
//! - one `UPDATE` of the cart, with `cart.cart.updated` (the module's) and `cart.updated`;
//!
//! then the refresh of the cart (`refreshCartItemsWorkflow`). It is forced when the shipping
//! address changes what taxes depend on (its country, province, postal code or city): every item
//! is priced again and the tax lines are recomputed. Answered only when the items do not change:
//! each item gets back exactly the price and the product data it has (see [`items_unchanged`]).
//! The tax lines are then those of the tax module for the new address ([`crate::taxes`]: none
//! when the region does not compute taxes by itself or the address has no country), written as
//! new rows, every live tax line the items had soft-deleted. Not forced, it writes nothing on
//! such a cart (its tax lines stay). That is what this writes, in one transaction that locks the
//! cart row.
//!
//! An update that changes nothing (a metadata merge that gives the same object, `metadata: {}`
//! alone, the cart's guest customer's own email again, the cart's own `region_id` on a cart
//! without shipping address or tax lines whose items the forced refresh gives back unchanged,
//! `promo_codes: []` on a cart without promotions) writes nothing: MikroORM sees no change, and
//! only `cart.updated` is published (recorded). Metadata may hold fractions that JavaScript
//! prints as this port does.
//!
//! Everything else goes to Medusa: another region, a sales channel, promo codes, a locale,
//! `additional_data`, `null` for a field, an address with an `id` or unknown keys, an empty
//! address, an empty country, a shipping address without a country in a region of one country
//! (Medusa then fills it in), a metadata value JavaScript could write differently, an email
//! some customer already has, and the tax setups [`crate::taxes`] declines; its refusals are
//! [`super::cart_depth`]'s.

use super::payment_refresh;
use super::{answerable, cart_items, cart_taxes, carts, is_id, new_id, plain_query, take_fields};
use crate::{Shared, events::Event, medusa_http, taxes};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

pub async fn update(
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
    let work = update_cart(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes);
    let answer = crate::locking::hold(&state.locking, &cart_id, crate::locking::CART, work).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    super::cart_depth::or_refuse(
        &state,
        super::cart_depth::Route::Update,
        req,
        "update cart",
        answer,
    )
    .await
}

/// What the body asks for, when this route understands all of it.
struct Change {
    /// The email as the customer is created with it (`validateEmail`: lower case).
    email: Option<String>,
    metadata: Option<Map<String, Value>>,
    shipping: Option<Map<String, Value>>,
    billing: Option<Map<String, Value>>,
    /// `region_id`, answered only when it is the cart's own (alone, or with an empty
    /// `promo_codes`).
    region: Option<String>,
}

/// The keys of an address (`AddressPayload`) other than `metadata`, in the order of the
/// `cart_address` columns they are written to.
const ADDRESS_TEXT: [&str; 10] = [
    "company",
    "first_name",
    "last_name",
    "address_1",
    "address_2",
    "city",
    "country_code",
    "province",
    "postal_code",
    "phone",
];

/// An address as `StoreCartUpsertAddress` accepts it and the cart module stores it unchanged:
/// some of the keys of [`ADDRESS_TEXT`], each a string (without NUL) or `null`, and `metadata`
/// as an object [`plain_object`] accepts or `null`. Not empty, no `id` (an update in place), no
/// empty country (Medusa treats it as none but stores it).
fn address(v: &Value) -> Option<Map<String, Value>> {
    let m = v.as_object()?;
    let fine = !m.is_empty()
        && m.iter().all(|(k, v)| match (k.as_str(), v) {
            ("metadata", Value::Null) => true,
            ("metadata", Value::Object(o)) => plain_object(o),
            ("country_code", Value::String(s)) if s.is_empty() => false,
            (k, Value::Null) => ADDRESS_TEXT.contains(&k),
            (k, Value::String(s)) => ADDRESS_TEXT.contains(&k) && !s.contains('\0'),
            _ => false,
        });
    fine.then(|| m.clone())
}

fn change(body: &[u8]) -> Option<Change> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = value.as_object()?;
    if body.is_empty()
        || body.keys().any(|k| {
            !matches!(
                k.as_str(),
                "email"
                    | "metadata"
                    | "shipping_address"
                    | "billing_address"
                    | "region_id"
                    | "promo_codes"
            )
        })
    {
        return None;
    }
    // A region or promo codes change what the refresh does: taken only alone (together), when
    // they change nothing (see `update_cart`).
    let region = match body.get("region_id") {
        None => None,
        Some(v) => Some(v.as_str().filter(|r| is_id(r))?.to_owned()),
    };
    // `promo_codes: []`: the refresh replaces the cart's promotions with none (the cart has none:
    // `update_cart` takes no cart with promotions).
    let no_promo_codes = match body.get("promo_codes") {
        None => false,
        Some(Value::Array(a)) if a.is_empty() => true,
        Some(_) => return None,
    };
    if (region.is_some() || no_promo_codes)
        && body.keys().any(|k| k != "region_id" && k != "promo_codes")
    {
        return None;
    }
    let shipping = match body.get("shipping_address") {
        None => None,
        Some(v) => Some(address(v)?),
    };
    let billing = match body.get("billing_address") {
        None => None,
        Some(v) => Some(address(v)?),
    };
    let email = match body.get("email") {
        None => None,
        Some(v) => Some(plain_email(v.as_str()?)?.to_lowercase()),
    };
    let metadata = match body.get("metadata") {
        None => None,
        // `{}` is not merged but assigned, a no-op there (recorded): taken alone. `null` clears
        // the column: left to Medusa.
        Some(Value::Object(m)) if m.is_empty() && body.len() == 1 => Some(m.clone()),
        Some(Value::Object(m)) if !m.is_empty() && js_object(m) => Some(m.clone()),
        Some(_) => return None,
    };
    Some(Change {
        email,
        metadata,
        shipping,
        billing,
        region,
    })
}

/// A text field of an address in the body: `None` when the key is absent (JavaScript's
/// `undefined`), `Some(None)` for `null`.
fn field<'a>(address: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
    address.get(key).map(Value::as_str)
}

/// `taxRelevantAddressChanged`: whether the new shipping address differs from the cart's
/// current one (`prev`, `None` when there is none) in a field taxes depend on. A field counts
/// only when given (`null` included) and different; the country is compared in lower case, and
/// a `null` country counts as not given (`null?.toLowerCase()` is `undefined`).
fn tax_relevant_change(next: &Map<String, Value>, prev: Option<&[Option<String>; 4]>) -> bool {
    let country = field(next, "country_code").flatten().is_some_and(|c| {
        let prev = prev.and_then(|p| p[0].as_deref()).map(str::to_lowercase);
        prev.as_deref() != Some(c.to_lowercase().as_str())
    });
    country
        || ["province", "postal_code", "city"]
            .iter()
            .enumerate()
            .any(|(i, key)| match field(next, key) {
                None => false,
                Some(value) => prev.is_none_or(|p| p[i + 1].as_deref() != value),
            })
}

/// `getVariantsAndItemsWithPrices` and `updateLineItemsStep`, on a forced refresh: whether
/// pricing every live item of the cart again and preparing it from its variant
/// (`prepareLineItemData`) gives back exactly the row it is, so that nothing is written. The
/// item's own fields win over the variant's (`item.title ?? product.title`), so a field can
/// only change where the item holds `null` and the variant has a value; besides, the product id
/// and gift card flag come from the product, `metadata` becomes `{}` when `null`, and the price
/// and tax inclusion from pricing: here the variant's one plain price
/// ([`cart_items::plain_price`]). An item with a custom or compare-at price, without a live
/// variant of a published product (Medusa's 400), or with anything else goes to Medusa.
pub(super) async fn items_unchanged(
    tx: &mut Transaction<'_, Postgres>,
    cart_id: &str,
    currency: &str,
) -> Result<bool, sqlx::Error> {
    let items = sqlx::query(
        "select i.variant_id, i.quantity, i.unit_price::text as unit_price, i.raw_unit_price, \
           i.is_tax_inclusive, coalesce(not i.is_custom_price \
             and i.compare_at_unit_price is null and i.raw_compare_at_unit_price is null \
             and i.metadata is not null and i.variant_id is not null and v.id is not null \
             and p.status = 'published' and i.product_id is not distinct from p.id \
             and i.is_giftcard = p.is_giftcard \
             and (i.subtitle is not null or v.title is null) \
             and (i.thumbnail is not null or coalesce(v.thumbnail, p.thumbnail) is null) \
             and (i.product_title is not null or p.title is null) \
             and (i.product_description is not null or p.description is null) \
             and (i.product_subtitle is not null or p.subtitle is null) \
             and (i.product_type is not null or t.value is null) \
             and (i.product_type_id is not null or t.id is null) \
             and (i.product_collection is not null or col.title is null) \
             and (i.product_handle is not null or p.handle is null) \
             and (i.variant_sku is not null or v.sku is null) \
             and (i.variant_barcode is not null or v.barcode is null) \
             and (i.variant_title is not null or v.title is null), false) as same \
         from cart_line_item i \
         left join product_variant v on v.id = i.variant_id and v.deleted_at is null \
         left join product p on p.id = v.product_id and p.deleted_at is null \
         left join product_type t on t.id = p.type_id and t.deleted_at is null \
         left join product_collection col on col.id = p.collection_id and col.deleted_at is null \
         where i.cart_id = $1 and i.deleted_at is null",
    )
    .bind(cart_id)
    .fetch_all(&mut **tx)
    .await?;
    for item in &items {
        let Some(variant_id) = item
            .get::<Option<String>, _>("variant_id")
            .filter(|_| item.get::<bool, _>("same"))
        else {
            return Ok(false);
        };
        let quantity = i64::from(item.get::<i32, _>("quantity"));
        let Some((unit_price, tax_inclusive)) =
            cart_items::plain_price(tx, &variant_id, currency, quantity).await?
        else {
            return Ok(false);
        };
        if item.get::<String, _>("unit_price") != unit_price
            || item.get::<Value, _>("raw_unit_price")
                != json!({ "value": unit_price, "precision": 20 })
            || item.get::<bool, _>("is_tax_inclusive") != tax_inclusive
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `createAddresses` through the cart's relation: a new `cart_address` row with the fields
/// given, the rest `null`.
async fn insert_address(
    tx: &mut Transaction<'_, Postgres>,
    address: &Map<String, Value>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<String, sqlx::Error> {
    let id = new_id("caaddr");
    let mut insert = sqlx::query(
        "insert into cart_address (id, company, first_name, last_name, address_1, address_2, \
           city, country_code, province, postal_code, phone, metadata, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)",
    )
    .bind(&id);
    for key in ADDRESS_TEXT {
        insert = insert.bind(field(address, key).flatten());
    }
    insert
        .bind(address.get("metadata").filter(|v| !v.is_null()))
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(id)
}

/// An address every validator on the way accepts the same: zod's `email()`, Medusa's
/// `EMAIL_REGEX`. Words of letters and digits joined by `.`, `_`, `+` or `-` before the `@`; a
/// domain of labels (letters, digits, inner hyphens) and a final label of two letters or more.
pub(crate) fn plain_email(s: &str) -> Option<&str> {
    let (local, domain) = s.split_once('@')?;
    let words = |part: &str, joins: &[u8]| {
        !part.is_empty()
            && part
                .split(|c: char| c.is_ascii() && joins.contains(&(c as u8)))
                .all(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric()))
    };
    let labels: Vec<&str> = domain.split('.').collect();
    let tld = labels.last()?;
    (s.len() <= 254
        && words(local, b"._+-")
        && labels.len() >= 2
        && labels.iter().all(|l| words(l, b"-"))
        && tld.len() >= 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic()))
    .then_some(s)
}

/// A metadata object whose values go through `JSON.parse`, the merge and back to Postgres
/// unchanged: strings without NUL, booleans, `null`, whole numbers JavaScript holds exactly,
/// and objects and arrays of those (no `null` directly in an array). No `__proto__` key (the
/// merge would set the prototype).
pub fn plain_object(m: &Map<String, Value>) -> bool {
    m.iter()
        .all(|(k, v)| k != "__proto__" && !k.contains('\0') && plain_value(v))
}

fn plain_value(v: &Value) -> bool {
    value_with(v, false)
}

/// [`plain_object`], with fractions too: a number that is not whole, between `1e-6` and `1e21`,
/// prints the same in JavaScript and here (the shortest form that reads back the same double),
/// so `JSON.stringify` writes what this port writes. A whole number written as a float (`2.0`)
/// is still refused (JavaScript writes `2`).
fn js_object(m: &Map<String, Value>) -> bool {
    m.iter()
        .all(|(k, v)| k != "__proto__" && !k.contains('\0') && value_with(v, true))
}

fn value_with(v: &Value, fractions: bool) -> bool {
    match v {
        Value::Null | Value::Bool(_) => true,
        Value::String(s) => !s.contains('\0'),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.unsigned_abs() < 1 << 53,
            None => {
                fractions
                    && n.as_f64().is_some_and(|f| {
                        f.fract() != 0.0 && (1e-6..1e21).contains(&f.abs()) && n.as_u64().is_none()
                    })
            }
        },
        // `updateCartsStep` walks the update for its selects (`getSelectsAndRelationsFromObjectArray`)
        // and throws on a `null` inside an array: Medusa answers 500.
        Value::Array(a) => a.iter().all(|e| !e.is_null() && value_with(e, fractions)),
        Value::Object(m) => m
            .iter()
            .all(|(k, v)| k != "__proto__" && !k.contains('\0') && value_with(v, fractions)),
    }
}

/// `mergeMetadata`: the cart's keys, then the new ones; a value of `""` removes its key.
pub(crate) fn merge(base: &Map<String, Value>, new: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = base.clone();
    for (key, value) in new {
        if value.as_str() == Some("") {
            merged.shift_remove(key);
        } else {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged
}

async fn update_cart(
    state: &Shared,
    cart_id: &str,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    // The route never reads the actor: a customer's token is answered as no token.
    let anonymous = super::cart_actor::anonymous_or_customer(headers);
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let node = plain_query(query).and_then(|mut q| {
        let node = take_fields(&mut q, carts::CONFIG);
        (q.is_empty() && !carts::asks_for_raw(&node)).then_some(node)
    });
    let (Some(events), Some(change), Some(node), true, true, true) = (
        state.events.as_ref(),
        change(body),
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
    // The cart, locked for this transaction, with its customer and current shipping address.
    // Whatever makes the workflow read or write more than the cart, its customer, its addresses
    // and (on a forced refresh) its items sends the request to Medusa.
    let cart = sqlx::query(
        "select c.email, c.metadata, c.currency_code, c.region_id, c.customer_id, \
           cu.email as customer_email, cu.has_account, \
           a.id is not null as has_shipping, a.country_code, a.province, a.postal_code, a.city, \
           (select count(*) from region_country rc where rc.region_id = c.region_id \
              and rc.deleted_at is null) as countries, \
           coalesce((select r.automatic_taxes from region r where r.id = c.region_id), false) \
             as automatic_taxes, \
           c.completed_at is not null or c.locale is not null \
           or (c.customer_id is not null and cu.id is null) \
           or (c.shipping_address_id is not null and a.id is null) \
           or not exists(select 1 from region r where r.id = c.region_id and r.deleted_at is null \
                         and lower(r.currency_code) = c.currency_code) \
           or not exists(select 1 from sales_channel s where s.id = c.sales_channel_id \
                         and s.deleted_at is null and not s.is_disabled) \
           or exists(select 1 from cart_shipping_method m where m.cart_id = c.id and m.deleted_at is null) \
           or exists(select 1 from cart_promotion l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null) \
           or exists(select 1 from cart_line_item i join cart_line_item_adjustment a \
                       on a.item_id = i.id and a.deleted_at is null \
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
    if cart.get::<bool, _>("more") {
        return Ok(None);
    }
    let cart_email = cart.get::<Option<String>, _>("email");
    let mut change = change;
    // `findOrCreateCustomerStep` with the cart's customer and an email: a guest customer whose
    // email it already is stays the cart's customer, and `prepareCartToUpdateStep` writes back
    // the customer's email and id: nothing changes (recorded: only `cart.updated`).
    if let (Some(_), Some(email), Some(Some(customer_email)), Some(false)) = (
        cart.get::<Option<String>, _>("customer_id"),
        &change.email,
        Some(cart.get::<Option<String>, _>("customer_email")),
        cart.get::<Option<bool>, _>("has_account"),
    ) && *email == customer_email
        && cart_email.as_deref() == Some(customer_email.as_str())
    {
        change.email = None;
    }
    // A region: answered only when it is the cart's own, which makes the refresh forced:
    // nothing to reprice ([`items_unchanged`]) and no tax line to set or remove (no shipping
    // address, no tax line).
    if let Some(region) = &change.region {
        let currency: String = cart.get("currency_code");
        if cart.get::<Option<String>, _>("region_id").as_deref() != Some(region.as_str())
            || cart.get::<bool, _>("has_shipping")
            || cart_taxes::has_tax_lines(&mut tx, cart_id).await?
            || !items_unchanged(&mut tx, cart_id, &currency).await?
        {
            return Ok(None);
        }
    }
    // The tax lines a forced refresh sets, when there is one.
    let mut refreshed_lines = None;
    match (
        cart.get::<Option<String>, _>("customer_id"),
        &change.email,
        &cart_email,
    ) {
        // An email in the body, on a cart that has a customer: Medusa links that customer or
        // another one.
        (Some(_), Some(_), _) => return Ok(None),
        // Without a new email, `findOrCreateCustomerStep` looks for the cart's own email and
        // would create a customer for it.
        (None, None, Some(_)) => return Ok(None),
        // The cart's customer is kept when it is registered or a guest with the cart's email
        // (`validateEmail`: lower case); otherwise a guest would be created.
        (Some(_), None, Some(email)) => {
            let kept = plain_email(email).is_some()
                && (cart.get::<Option<bool>, _>("has_account") == Some(true)
                    || cart.get::<Option<String>, _>("customer_email").as_deref()
                        == Some(email.to_lowercase().as_str()));
            if !kept {
                return Ok(None);
            }
        }
        _ => {}
    }

    // `prepareCartToUpdateStep`: a shipping country must be one of the region's, as given; with
    // none, a region of one country would fill it in.
    if let Some(shipping) = &change.shipping {
        match field(shipping, "country_code").flatten() {
            Some(country) => {
                let in_region: bool = sqlx::query_scalar(
                    "select exists(select 1 from region_country where region_id = $1 \
                     and iso_2 = $2 and deleted_at is null)",
                )
                .bind(cart.get::<Option<String>, _>("region_id"))
                .bind(country)
                .fetch_one(&mut *tx)
                .await?;
                if !in_region {
                    return Ok(None);
                }
            }
            None if cart.get::<i64, _>("countries") == 1 => return Ok(None),
            None => {}
        }
        // A forced refresh: answered only when no item changes; the tax lines are those of the
        // new address (the new row holds only the fields given).
        let prev = cart
            .get::<bool, _>("has_shipping")
            .then(|| ["country_code", "province", "postal_code", "city"].map(|c| cart.get(c)));
        if tax_relevant_change(shipping, prev.as_ref()) {
            let currency: String = cart.get("currency_code");
            if !items_unchanged(&mut tx, cart_id, &currency).await? {
                return Ok(None);
            }
            let Some(ctx) = taxes::context(
                cart.get("automatic_taxes"),
                false,
                field(shipping, "country_code").flatten(),
                field(shipping, "province").flatten(),
            ) else {
                return Ok(None);
            };
            // `getItemTaxLinesStep`: no context, no line; the shipping methods are none here.
            let lines = match ctx {
                None => Vec::new(),
                Some(ctx) => {
                    let Some(items) = taxes::cart_items(&mut tx, cart_id).await? else {
                        return Ok(None);
                    };
                    match taxes::lines(&mut tx, &ctx, &items).await? {
                        Some(lines) => lines,
                        None => return Ok(None),
                    }
                }
            };
            refreshed_lines = Some(lines);
        }
    }

    // The merged metadata. What the cart holds must also come back from JavaScript unchanged,
    // and a merge that changes nothing is left to Medusa (no UPDATE, no module event there).
    let metadata = match &change.metadata {
        None => None,
        Some(new) => {
            let base = match cart.get::<Option<Value>, _>("metadata") {
                None => Map::new(),
                Some(Value::Object(m)) if js_object(&m) => m,
                Some(_) => return Ok(None),
            };
            let merged = merge(&base, new);
            // A merge that changes nothing writes nothing (MikroORM sees no change).
            (merged != base).then_some(Value::Object(merged))
        }
    };

    let now = chrono::Utc::now();
    let now =
        now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000));

    // `findOrCreateCustomerStep`: only an email no customer has yet, so a guest is created.
    let customer = match &change.email {
        None => None,
        Some(email) => {
            let taken: bool = sqlx::query_scalar(
                "select exists(select 1 from customer where lower(email) = $1 \
                 and deleted_at is null)",
            )
            .bind(email)
            .fetch_one(&mut *tx)
            .await?;
            if taken {
                return Ok(None);
            }
            let id = new_id("cus");
            sqlx::query(
                "insert into customer (id, email, has_account, created_at, updated_at) \
                 values ($1, $2, false, $3, $3)",
            )
            .bind(&id)
            .bind(email)
            .bind(now)
            .execute(&mut *tx)
            .await?;
            Some(id)
        }
    };

    // Nothing to write: no row changes, and only the workflow's `cart.updated` (and what the
    // payment refresh does) is published.
    if customer.is_none()
        && metadata.is_none()
        && change.email.is_none()
        && change.shipping.is_none()
        && change.billing.is_none()
    {
        let Some(refreshed) = payment_refresh::refresh(&mut tx, cart_id).await? else {
            return Ok(None);
        };
        tx.commit().await?;
        let group = ulid::Ulid::new().to_string();
        let mut published = refreshed.events(&group);
        published.push(Event {
            name: "cart.updated",
            data: json!({ "id": cart_id }),
            metadata: [("eventGroupId".to_owned(), group.as_str().into())]
                .into_iter()
                .collect(),
            internal: false,
        });
        if let Err(err) = events.emit(published).await {
            eprintln!("rustdusa: cart {cart_id} updated, but its events were not published: {err}");
        }
        return carts::answer_cart(state, cart_id, &node, headers, query)
            .await
            .map(Some);
    }

    // The cart's new addresses, as the ORM creates them with the cart's update.
    let billing = match &change.billing {
        Some(address) => Some(insert_address(&mut tx, address, now).await?),
        None => None,
    };
    let shipping = match &change.shipping {
        Some(address) => Some(insert_address(&mut tx, address, now).await?),
        None => None,
    };

    // `updateCartsStep`: the columns that change, and `updated_at`.
    sqlx::query(
        "update cart set \
           email = case when $2 then $3 else email end, \
           customer_id = case when $2 then $4 else customer_id end, \
           metadata = case when $5 then $6::jsonb else metadata end, \
           shipping_address_id = coalesce($7, shipping_address_id), \
           billing_address_id = coalesce($8, billing_address_id), \
           updated_at = $9 \
         where id = $1",
    )
    .bind(cart_id)
    .bind(change.email.is_some())
    .bind(&change.email)
    .bind(&customer)
    .bind(metadata.is_some())
    .bind(&metadata)
    .bind(&shipping)
    .bind(&billing)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // `setTaxLinesForItemsStep` of the forced refresh.
    let written = match &refreshed_lines {
        None => taxes::Written::default(),
        Some(lines) => taxes::set(&mut tx, cart_id, lines, &[], now).await?,
    };
    // `refreshPaymentCollectionForCartWorkflow`, the refresh's last step.
    let Some(refreshed) = payment_refresh::refresh(&mut tx, cart_id).await? else {
        return Ok(None);
    };
    tx.commit().await?;

    let group = ulid::Ulid::new().to_string();
    let module = |source: &str, object: &str, action: &str| -> Map<String, Value> {
        [
            ("source", source),
            ("object", object),
            ("action", action),
            ("eventGroupId", group.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect()
    };
    let mut published = Vec::new();
    if let Some(id) = &customer {
        published.push(Event {
            name: "customer.customer.created",
            data: json!({ "id": id }),
            metadata: module("customer", "customer", "created"),
            internal: true,
        });
    }
    for id in billing.iter().chain(&shipping) {
        published.push(Event {
            name: "cart.address.created",
            data: json!({ "id": id }),
            metadata: module("cart", "address", "created"),
            internal: true,
        });
    }
    published.extend(written.events(&group));
    published.push(Event {
        name: "cart.cart.updated",
        data: json!({ "id": cart_id }),
        metadata: module("cart", "cart", "updated"),
        internal: true,
    });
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
        eprintln!("rustdusa: cart {cart_id} updated, but its events were not published: {err}");
    }
    carts::answer_cart(state, cart_id, &node, headers, query)
        .await
        .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emails_every_validator_accepts() {
        assert!(plain_email("shopper@example.com").is_some());
        assert!(plain_email("Ana.Paz+web@mail.example.de").is_some());
        assert!(plain_email("a-b_c@x-y.io").is_some());
        for bad in [
            "",
            "plain",
            "@example.com",
            "a@b",
            "a@b.c",
            "a..b@example.com",
            ".a@example.com",
            "a.@example.com",
            "a@-x.com",
            "a@x-.com",
            "a@x.c0m",
            "a b@example.com",
            "\"q\"@example.com",
            "a@[127.0.0.1]",
            "ä@example.com",
        ] {
            assert!(plain_email(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn bodies_understood() {
        assert!(change(br#"{"email":"A@B.co"}"#).unwrap().email.as_deref() == Some("a@b.co"));
        assert!(change(br#"{"metadata":{"a":1,"b":[true,"x",{"c":null}]}}"#).is_some());
        assert!(change(br#"{"metadata":{"ratio":1.5}}"#).is_some());
        assert!(change(br#"{"metadata":{}}"#).is_some());
        assert!(change(br#"{"region_id":"reg_1","promo_codes":[]}"#).is_some());
        for bad in [
            &br#"{}"#[..],
            br#"{"email":null}"#,
            br#"{"metadata":null}"#,
            br#"{"metadata":{},"email":"a@b.co"}"#,
            br#"{"region_id":"reg_1","metadata":{"a":1}}"#,
            br#"{"promo_codes":["X"]}"#,
            br#"{"metadata":{"b":[true,null]}}"#,
            br#"{"metadata":{"b":[[{"c":[null]}]]}}"#,
            br#"{"metadata":{"a":2.0}}"#,
            br#"{"metadata":{"a":9007199254740993}}"#,
            br#"{"metadata":{"__proto__":{"x":1}}}"#,
            br#"{"metadata":{"a":"\u0000"}}"#,
            br#"{"email":"a@b.co","region_id":"reg_1"}"#,
            br#"{"additional_data":{}}"#,
            br#"[]"#,
        ] {
            assert!(change(bad).is_none(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn addresses_understood() {
        let c = change(
            br#"{"email":"a@b.co","shipping_address":{"first_name":"Ana","country_code":"de",
                "province":null,"metadata":{}},"billing_address":{"company":"","metadata":null}}"#,
        )
        .unwrap();
        assert!(c.shipping.is_some() && c.billing.is_some());
        for bad in [
            &br#"{"shipping_address":{}}"#[..],
            br#"{"shipping_address":null}"#,
            br#"{"shipping_address":"caaddr_1"}"#,
            br#"{"shipping_address":{"id":"caaddr_1","city":"X"}}"#,
            br#"{"shipping_address":{"country_code":""}}"#,
            br#"{"shipping_address":{"city":1}}"#,
            br#"{"shipping_address":{"street":"x"}}"#,
            br#"{"billing_address":{"metadata":{"a":1.5}}}"#,
            br#"{"billing_address":{"city":"a\u0000b"}}"#,
        ] {
            assert!(change(bad).is_none(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn tax_relevant_changes_as_medusa() {
        let next = |v: Value| v.as_object().unwrap().clone();
        let prev = [Some("de".to_owned()), None, Some("10115".to_owned()), None];
        // No address yet: any given field counts, `null` included, but not a `null` country.
        assert!(tax_relevant_change(&next(json!({"city": null})), None));
        assert!(!tax_relevant_change(
            &next(json!({"country_code": null})),
            None
        ));
        assert!(!tax_relevant_change(
            &next(json!({"first_name": "Ana"})),
            None
        ));
        // Against the current address: the country in any case, the rest as written.
        assert!(!tax_relevant_change(
            &next(json!({"country_code": "DE", "postal_code": "10115", "province": null})),
            Some(&prev)
        ));
        assert!(tax_relevant_change(
            &next(json!({"country_code": "fr"})),
            Some(&prev)
        ));
        assert!(tax_relevant_change(
            &next(json!({"city": "Berlin"})),
            Some(&prev)
        ));
        assert!(tax_relevant_change(
            &next(json!({"postal_code": null})),
            Some(&prev)
        ));
    }

    #[test]
    fn merge_as_medusa() {
        let base = json!({"a": 1, "b": "x"});
        let new = json!({"b": "", "c": true, "a": 2});
        let merged = merge(base.as_object().unwrap(), new.as_object().unwrap());
        assert_eq!(Value::Object(merged), json!({"a": 2, "c": true}));
    }
}
