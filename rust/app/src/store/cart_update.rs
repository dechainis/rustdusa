//! `POST /store/carts/:id`, as Medusa 2.23 answers it: `updateCartWorkflow`
//! (`@medusajs/core-flows`), for the two changes a storefront makes on a plain cart. See
//! `rust/research/cart-update.md` for the whole workflow and what is left to Medusa.
//!
//! Answered here: an anonymous request whose body is `{ metadata }`, `{ email }` or both, on an
//! open cart with no customer, no addresses, no locale, no shipping method, no payment
//! collection, no promotion and no adjustment or tax line on its items, in a store with no
//! automatic promotion, whose region and sales channel are live (the channel enabled) and whose
//! currency is its region's. Then Medusa's workflow comes down to:
//! - `email`: no customer has it yet (`findOrCreateCustomerStep`), so a guest customer is
//!   created with it in lower case, and the cart takes that customer and its email;
//! - `metadata`: merged into the cart's (`mergeMetadata`: a key set to `""` is removed);
//! - one `UPDATE` of the cart, with `cart.cart.updated` (the module's) and `cart.updated`;
//!
//! and the refresh of the cart (`refreshCartItemsWorkflow`, not forced) writes nothing. That is
//! what this writes, in one transaction that locks the cart row.
//!
//! Everything else goes to Medusa: a region, addresses, a sales channel, promo codes, a locale,
//! `additional_data`, `null` for a field, a metadata that would not change the row or holds a
//! value JavaScript could write differently, an email some customer already has, or a cart with
//! a customer (Medusa then looks the customer up, and a cart with an email and no customer would
//! get a guest customer created for its old email even on a metadata change).

use super::{answerable, carts, is_id, new_id, or_forward, plain_query, take_fields};
use crate::{Shared, events::Event, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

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
    let answer = update_cart(&state, &cart_id, &parts.headers, parts.uri.query(), &bytes).await;
    let req = Request::from_parts(parts, Body::from(bytes));
    or_forward(&state, req, "update cart", answer).await
}

/// What the body asks for, when this route understands all of it.
struct Change {
    /// The email as the customer is created with it (`validateEmail`: lower case).
    email: Option<String>,
    metadata: Option<Map<String, Value>>,
}

fn change(body: &[u8]) -> Option<Change> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let body = value.as_object()?;
    if body.is_empty() || body.keys().any(|k| k != "email" && k != "metadata") {
        return None;
    }
    let email = match body.get("email") {
        None => None,
        Some(v) => Some(plain_email(v.as_str()?)?.to_lowercase()),
    };
    let metadata = match body.get("metadata") {
        None => None,
        // `{}` and `null` go to Medusa: `{}` is not merged but assigned (a no-op there), `null`
        // clears the column.
        Some(Value::Object(m)) if !m.is_empty() && plain_object(m) => Some(m.clone()),
        Some(_) => return None,
    };
    Some(Change { email, metadata })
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
/// and objects and arrays of those. No `__proto__` key (the merge would set the prototype).
fn plain_object(m: &Map<String, Value>) -> bool {
    m.iter()
        .all(|(k, v)| k != "__proto__" && !k.contains('\0') && plain_value(v))
}

fn plain_value(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(_) => true,
        Value::String(s) => !s.contains('\0'),
        Value::Number(n) => n.as_i64().is_some_and(|i| i.unsigned_abs() < 1 << 53),
        Value::Array(a) => a.iter().all(plain_value),
        Value::Object(m) => plain_object(m),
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
    let anonymous =
        !headers.contains_key(header::AUTHORIZATION) && !headers.contains_key(header::COOKIE);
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
    // The cart, locked for this transaction. Whatever makes the workflow read or write more
    // than the cart row (and the customer) sends the request to Medusa.
    let cart = sqlx::query(
        "select c.email, c.metadata, \
           c.completed_at is not null or c.customer_id is not null \
           or c.shipping_address_id is not null or c.billing_address_id is not null \
           or c.locale is not null \
           or not exists(select 1 from region r where r.id = c.region_id and r.deleted_at is null \
                         and lower(r.currency_code) = c.currency_code) \
           or not exists(select 1 from sales_channel s where s.id = c.sales_channel_id \
                         and s.deleted_at is null and not s.is_disabled) \
           or exists(select 1 from cart_shipping_method m where m.cart_id = c.id and m.deleted_at is null) \
           or exists(select 1 from cart_payment_collection l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from cart_promotion l where l.cart_id = c.id and l.deleted_at is null) \
           or exists(select 1 from promotion p where p.is_automatic and p.deleted_at is null) \
           or exists(select 1 from cart_line_item i join cart_line_item_adjustment a \
                       on a.item_id = i.id and a.deleted_at is null \
                     where i.cart_id = c.id and i.deleted_at is null) \
           or exists(select 1 from cart_line_item i join cart_line_item_tax_line t \
                       on t.item_id = i.id and t.deleted_at is null \
                     where i.cart_id = c.id and i.deleted_at is null) as more \
         from cart c where c.id = $1 and c.deleted_at is null for update of c",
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
    // Without a new email, `findOrCreateCustomerStep` looks for the cart's own email and would
    // create a customer for it.
    if change.email.is_none() && cart.get::<Option<String>, _>("email").is_some() {
        return Ok(None);
    }

    // The merged metadata. What the cart holds must also come back from JavaScript unchanged,
    // and a merge that changes nothing is left to Medusa (no UPDATE, no module event there).
    let metadata = match &change.metadata {
        None => None,
        Some(new) => {
            let base = match cart.get::<Option<Value>, _>("metadata") {
                None => Map::new(),
                Some(Value::Object(m)) if plain_object(&m) => m,
                Some(_) => return Ok(None),
            };
            let merged = merge(&base, new);
            if change.email.is_none() && merged == base {
                return Ok(None);
            }
            Some(Value::Object(merged))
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

    // `updateCartsStep`: the columns that change, and `updated_at`.
    sqlx::query(
        "update cart set \
           email = case when $2 then $3 else email end, \
           customer_id = case when $2 then $4 else customer_id end, \
           metadata = case when $5 then $6::jsonb else metadata end, \
           updated_at = $7 \
         where id = $1",
    )
    .bind(cart_id)
    .bind(change.email.is_some())
    .bind(&change.email)
    .bind(&customer)
    .bind(metadata.is_some())
    .bind(&metadata)
    .bind(now)
    .execute(&mut *tx)
    .await?;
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
    published.push(Event {
        name: "cart.cart.updated",
        data: json!({ "id": cart_id }),
        metadata: module("cart", "cart", "updated"),
        internal: true,
    });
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
        assert!(change(br#"{"metadata":{"a":1,"b":[true,null,"x"]}}"#).is_some());
        for bad in [
            &br#"{}"#[..],
            br#"{"email":null}"#,
            br#"{"metadata":null}"#,
            br#"{"metadata":{}}"#,
            br#"{"metadata":{"a":1.5}}"#,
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
    fn merge_as_medusa() {
        let base = json!({"a": 1, "b": "x"});
        let new = json!({"b": "", "c": true, "a": 2});
        let merged = merge(base.as_object().unwrap(), new.as_object().unwrap());
        assert_eq!(Value::Object(merged), json!({"a": 2, "c": true}));
    }
}
