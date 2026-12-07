//! The refusals of the Store API reads and of a few store writes, as Medusa 2.23 answers them:
//! what a route answers when the request fails before the route's own work. See
//! `rust/research/store-depth.md`.
//!
//! The routes answer their own success cases (`orders.rs`, `variants.rs`, `products.rs`, ...).
//! When one of them declines, [`or_refuse`] (reads) or one of the write helpers asks this module
//! whether Medusa would refuse the request, in Medusa's own middleware order
//! (`@medusajs/framework/dist/http/router.js`):
//!
//! 1. `ensurePublishableApiKeyMiddleware` on every `/store` route: no `x-publishable-api-key`
//!    (or an empty one) is `400 not_allowed`; a key this port does not find live and linked goes
//!    to Medusa;
//! 2. the `/store` routes' `authenticate` (`allowUnauthenticated`), then the route's own
//!    `authenticate` when it has one (`GET /store/orders`, `/store/customers/me`): credentials
//!    this port does not read go to Medusa, and the strict 401s are `auth_answers::gate`'s;
//! 3. `validateAndTransformBody` (the zod schemas of [`crate::validation`]), then
//!    `validateAndTransformQuery` with the route's query schema ([`check_query`]);
//! 4. the route's middlewares and handler: the pricing context of the product routes
//!    (`normalizeDataForContext`, `setPricingContext`), a missing order or variant (404), the
//!    payment providers' empty region, an order status Postgres refuses (500), the customer
//!    account checks.
//!
//! Each refusal answers only what was read in Medusa's source and recorded; anything else
//! (several values this port cannot print as zod would, a store with several rows, a cart's
//! pricing context) goes to Medusa as before.

use super::{cart_actor, is_id, or_forward, valid_publishable_key};
use crate::{Shared, auth, fields, medusa_http, model, query_filters, validation};
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode, Uri, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

/// The read route a refusal is asked for, with its path id.
#[derive(Clone, Copy, Debug)]
pub enum Read<'a> {
    /// `GET /store/orders/:id`.
    Order(&'a str),
    /// `GET /store/orders`.
    Orders,
    /// `GET /store/shipping-options`.
    ShippingOptions,
    /// `GET /store/payment-providers`.
    PaymentProviders,
    /// `GET /store/return-reasons`.
    ReturnReasons,
    /// `GET /store/product-variants`.
    Variants,
    /// `GET /store/product-variants/:id`.
    Variant(&'a str),
    /// `GET /store/products/:id`.
    Product(&'a str),
}

/// Sends the route's answer; when the route declined (`Ok(None)`), Medusa's refusal of the
/// request when this module knows it, or else the request forwarded to Medusa.
pub async fn or_refuse(
    state: &Shared,
    route: Read<'_>,
    req: Request<Body>,
    what: &str,
    answer: Result<Option<Response>, sqlx::Error>,
) -> Response {
    match answer {
        Ok(Some(res)) => res,
        Ok(None) => match read_refusal(state, route, req.uri(), req.headers()).await {
            Ok(Some(res)) => res,
            Ok(None) => state.upstream.forward(req).await,
            Err(err) => or_forward(state, req, &format!("{what} (refusal)"), Err(err)).await,
        },
        // A route whose query failed in the database (an `order_status_enum` cast Medusa's query
        // also fails on): the refusal reads what it needs itself, so it decides as above.
        Err(err) => match read_refusal(state, route, req.uri(), req.headers()).await {
            Ok(Some(res)) => res,
            _ => or_forward(state, req, what, Err(err)).await,
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Answers.

fn error(status: StatusCode, kind: &str, message: &str) -> Response {
    medusa_http::json(status, &json!({ "type": kind, "message": message }))
}

fn invalid(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_data", message)
}

fn not_allowed(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, "not_allowed", message)
}

/// Medusa's answer to an error that is not a `MedusaError` (a database error).
fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({
            "code": "unknown_error",
            "type": "unknown_error",
            "message": "An unknown error occurred."
        }),
    )
}

// ---------------------------------------------------------------------------------------------
// The middlewares every `/store` route runs.

/// Steps 1 of the module doc, and what this port needs to judge a request at all: ported routes
/// on, no header only Medusa handles, no cookie (a session). `Err(Some(answer))` is Medusa's
/// answer (no publishable key); `Err(None)` sends the request to Medusa.
async fn preflight(state: &Shared, headers: &HeaderMap) -> Result<(), Option<Response>> {
    if !state.ported || medusa_http::needs_medusa(headers) || headers.contains_key(header::COOKIE) {
        return Err(None);
    }
    // `ensurePublishableApiKeyMiddleware`: `isPresent` of the header.
    match headers
        .get("x-publishable-api-key")
        .map(|v| v.to_str().map(str::is_empty))
    {
        None | Some(Ok(true)) => {
            return Err(Some(not_allowed(
                "Publishable API key required in the request header: x-publishable-api-key. \
                 You can manage your keys in settings in the dashboard.",
            )));
        }
        Some(Err(_)) => return Err(None),
        Some(Ok(false)) => {}
    }
    if !valid_publishable_key(&state.db, headers).await {
        return Err(None);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// `validateAndTransformQuery`.

/// How a route's query schema takes a key, for the values a query string gives (strings).
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Q {
    /// `z.string().optional()`, a union with a string first, or `createOperatorMap()`: any
    /// single string passes.
    Text,
    /// `z.string()`: required.
    Required,
    /// `createFindParams`' `offset` and `limit`: `parseInt` of a non-empty string, then
    /// `z.number()`.
    Number,
    /// `createFindParams`' `with_deleted`: `"true"` or `"false"` become booleans.
    WithDeleted,
    /// `booleanString()`: `true` or `false` in any case; anything else is the refinement's
    /// `Invalid input`.
    BoolString,
    /// A shape this port does not judge (`$and`, `options`): present, the request goes to Medusa.
    Opaque,
}

/// A route's query schema: its keys in shape order, and whether keys outside it are zod's
/// `Unrecognized fields` (`strict`) or left to Medusa (a schema only partly listed here).
pub(crate) struct QuerySchema {
    pub keys: &'static [(&'static str, Q)],
    pub strict: bool,
}

const SELECT: &[(&str, Q)] = &[("fields", Q::Text)];

/// `createFindParams()`'s keys, after `createSelectParams()`'s `fields`.
macro_rules! find_keys {
    ($($rest:tt)*) => {
        &[
            ("fields", Q::Text),
            ("offset", Q::Number),
            ("limit", Q::Number),
            ("order", Q::Text),
            ("with_deleted", Q::WithDeleted),
            $($rest)*
        ]
    };
}

/// `createSelectParams()` (`StoreGetOrderParams`, `StoreGetCustomerParams`).
pub(crate) const SELECT_PARAMS: QuerySchema = QuerySchema {
    keys: SELECT,
    strict: true,
};

/// `createFindParams()` (`StoreReturnReasonsParams`).
const FIND_PARAMS: QuerySchema = QuerySchema {
    keys: find_keys!(),
    strict: true,
};

/// `StoreGetOrdersParams`.
const ORDERS_PARAMS: QuerySchema = QuerySchema {
    keys: find_keys!(
        ("id", Q::Text),
        ("status", Q::Text),
        ("$and", Q::Opaque),
        ("$or", Q::Opaque),
    ),
    strict: true,
};

/// `StoreGetShippingOptions`.
const SHIPPING_OPTIONS_PARAMS: QuerySchema = QuerySchema {
    keys: find_keys!(
        ("cart_id", Q::Required),
        ("is_return", Q::BoolString),
        ("$and", Q::Opaque),
        ("$or", Q::Opaque),
    ),
    strict: true,
};

/// `StoreGetPaymentProvidersParams`.
const PAYMENT_PROVIDERS_PARAMS: QuerySchema = QuerySchema {
    keys: find_keys!(("region_id", Q::Required),),
    strict: true,
};

/// `StoreProductVariantListParams` (`StoreProductVariantContextFields`, then
/// `StoreProductVariantFilterFields`).
const VARIANTS_PARAMS: QuerySchema = QuerySchema {
    keys: find_keys!(
        ("region_id", Q::Text),
        ("country_code", Q::Text),
        ("province", Q::Text),
        ("cart_id", Q::Text),
        ("sales_channel_id", Q::Text),
        ("q", Q::Text),
        ("id", Q::Text),
        ("sku", Q::Text),
        ("product_id", Q::Text),
        ("options", Q::Opaque),
        ("allow_backorder", Q::BoolString),
        ("manage_inventory", Q::BoolString),
        ("created_at", Q::Text),
        ("updated_at", Q::Text),
        ("deleted_at", Q::Text),
        ("$and", Q::Opaque),
        ("$or", Q::Opaque),
    ),
    strict: true,
};

/// `StoreProductVariantParams`.
const VARIANT_PARAMS: QuerySchema = QuerySchema {
    keys: &[
        ("fields", Q::Text),
        ("region_id", Q::Text),
        ("country_code", Q::Text),
        ("province", Q::Text),
        ("cart_id", Q::Text),
        ("sales_channel_id", Q::Text),
    ],
    strict: true,
};

/// `StoreGetProductsParams`, as far as listed here: its many product filters are not, so any
/// other key goes to Medusa.
const PRODUCT_PARAMS: QuerySchema = QuerySchema {
    keys: find_keys!(
        ("region_id", Q::Text),
        ("country_code", Q::Text),
        ("province", Q::Text),
        ("cart_id", Q::Text),
    ),
    strict: false,
};

/// `StorePostReturnsReqSchema`'s route query, `ReturnsParams`.
pub(crate) const RETURNS_PARAMS: QuerySchema = QuerySchema {
    keys: find_keys!(
        ("id", Q::Text),
        ("order_id", Q::Text),
        ("$and", Q::Opaque),
        ("$or", Q::Opaque),
    ),
    strict: true,
};

/// The query as `qs` hands it to the validator, for plain `key=value` pairs only: keys in the
/// order they first appear. `None` for repeated keys (arrays), brackets, dots in a key, or
/// anything that does not decode.
fn plain_pairs(raw: Option<&str>) -> Option<Vec<(String, String)>> {
    query_filters::parse(raw)?
        .into_iter()
        .map(|(k, v)| match v {
            Value::String(s) if !k.contains('.') => Some((k, s)),
            _ => None,
        })
        .collect()
}

/// `parseInt(s)` is `NaN` for these (letters only): `z.number()` then refuses it.
fn nan_for_parse_int(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic())
}

/// `zodValidator(schema, query)`: `Ok(())` when it passes, `Err(Some(400))` with Medusa's message
/// (at most three issues, in shape order then the unknown keys), `Err(None)` for what this port
/// does not judge.
pub(crate) fn check_query(raw: Option<&str>, schema: &QuerySchema) -> Result<(), Option<Response>> {
    let pairs = plain_pairs(raw).ok_or(None)?;
    let get = |key: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };
    let mut issues = Vec::new();
    for (key, kind) in schema.keys {
        let value = get(key);
        match (kind, value) {
            (_, None) if *kind != Q::Required => {}
            (Q::Required, None) => issues.push(format!("Field '{key}' is required")),
            (Q::Text | Q::Required, Some(_)) => {}
            (Q::Number, Some(v)) => {
                if super::digits(v).is_some() {
                } else if nan_for_parse_int(v) {
                    issues.push(format!(
                        "Expected type: 'number' for field '{key}', got: '{v}'"
                    ));
                } else {
                    return Err(None);
                }
            }
            (Q::WithDeleted, Some(v)) if v == "true" || v == "false" => {}
            (Q::BoolString, Some(v)) => {
                let lower = v.to_lowercase();
                if lower != "true" && lower != "false" {
                    issues.push("Invalid input".to_owned());
                }
            }
            _ => return Err(None),
        }
    }
    let unknown: Vec<&str> = pairs
        .iter()
        .map(|(k, _)| k.as_str())
        .filter(|k| !schema.keys.iter().any(|(name, _)| name == k))
        .collect();
    if !unknown.is_empty() {
        if !schema.strict || unknown.iter().any(|k| PROTOTYPE.contains(k)) {
            return Err(None);
        }
        issues.push(format!("Unrecognized fields: '{}'", unknown.join(", ")));
    }
    if issues.is_empty() {
        return Ok(());
    }
    issues.truncate(3);
    Err(Some(invalid(&format!(
        "Invalid request: {}",
        issues.join("; ")
    ))))
}

/// Keys JavaScript resolves on every object: left to Medusa.
const PROTOTYPE: [&str; 3] = ["__proto__", "constructor", "prototype"];

/// The value of `key` in a plain query (after [`check_query`] passed).
fn query_value(raw: Option<&str>, key: &str) -> Option<String> {
    plain_pairs(raw)?
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

// ---------------------------------------------------------------------------------------------
// The reads.

async fn read_refusal(
    state: &Shared,
    route: Read<'_>,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = preflight(state, headers).await {
        return Ok(answer);
    }
    // The `/store` routes' `authenticate` with `allowUnauthenticated`: credentials this port
    // reads (none, or a customer's plain token) or Medusa's.
    if cart_actor::actor(headers, state.jwt_secret.as_deref()).is_none() {
        return Ok(None);
    }
    let query = uri.query();
    let schema = match route {
        Read::Order(_) => &SELECT_PARAMS,
        Read::Orders => {
            // `authenticate("customer", ["session", "bearer"])`: a customer's token, or Medusa's.
            if auth::bearer(headers, state.jwt_secret.as_deref(), "customer").is_none() {
                return Ok(None);
            }
            &ORDERS_PARAMS
        }
        Read::ShippingOptions => &SHIPPING_OPTIONS_PARAMS,
        Read::PaymentProviders => &PAYMENT_PROVIDERS_PARAMS,
        Read::ReturnReasons => &FIND_PARAMS,
        Read::Variants => &VARIANTS_PARAMS,
        Read::Variant(_) => &VARIANT_PARAMS,
        Read::Product(_) => &PRODUCT_PARAMS,
    };
    if let Err(answer) = check_query(query, schema) {
        return Ok(answer);
    }
    // `filterByValidSalesChannels` with a `sales_channel_id` of the request: its own checks, left
    // to Medusa.
    if matches!(route, Read::Variants | Read::Variant(_) | Read::Product(_))
        && query_value(query, "sales_channel_id").is_some()
    {
        return Ok(None);
    }
    // What `prepareListQuery` / `prepareRetrieveQuery` and `validateRelationsLimit` refuse after
    // zod (an `order` not in the allowed fields, fields deeper than the store's relations limit)
    // is left to Medusa: the answers below come after them.
    let config = match route {
        Read::Order(_) => super::orders::RETRIEVE_CONFIG,
        Read::Orders => super::orders::LIST_CONFIG,
        Read::ShippingOptions | Read::ReturnReasons => return Ok(None),
        Read::PaymentProviders => {
            "store/payment-providers#listTransformPaymentProvidersQueryConfig"
        }
        Read::Variants => VARIANTS_CONFIG,
        Read::Variant(_) => VARIANT_CONFIG,
        Read::Product(_) => PRODUCT_CONFIG,
    };
    if query_value(query, "order").is_some() || too_deep(query, config) {
        return Ok(None);
    }
    let db = &state.db;
    let (price_path, missing) = match route {
        Read::Order(id) => return order_missing(db, id).await,
        Read::Orders => return orders_status(db, query).await,
        // The route: `if (!req.filterableFields.region_id)`.
        Read::PaymentProviders => {
            return Ok(query_value(query, "region_id")
                .is_some_and(|r| r.is_empty())
                .then(|| not_allowed("You must provide the region_id to list payment providers")));
        }
        Read::Variants => ("calculated_price", None),
        Read::Variant(id) => ("calculated_price", Some(Missing::Variant(id))),
        Read::Product(id) => ("variants.calculated_price", Some(Missing::Product(id))),
        Read::ShippingOptions | Read::ReturnReasons => return Ok(None),
    };
    match pricing_context(db, query, config, price_path).await? {
        Pricing::Refused(answer) => Ok(Some(answer)),
        // Prices with a region: the tax context runs next (`setTaxContext`), left to Medusa.
        Pricing::Context => Ok(None),
        Pricing::None => match missing {
            Some(Missing::Variant(id)) => variant_missing(db, headers, id).await,
            Some(Missing::Product(id)) => product_missing(db, headers, id).await,
            None => Ok(None),
        },
    }
}

const VARIANTS_CONFIG: &str = "store/product-variants#listProductVariantConfig";
const VARIANT_CONFIG: &str = "store/product-variants#retrieveProductVariantConfig";
const PRODUCT_CONFIG: &str = "store/products#retrieveProductQueryConfig";

/// The route's 404, after the middlewares.
enum Missing<'a> {
    Variant(&'a str),
    Product(&'a str),
}

/// Whether a field of the final list expands more relations than `storeRelationsLimit` (3 by
/// default, `@medusajs/framework/dist/config/config.js`; `getRelationsDepth`: the segments of a
/// star field, one less for a plain one).
fn too_deep(query: Option<&str>, config: &str) -> bool {
    const LIMIT: usize = 3;
    let requested = query_value(query, "fields");
    fields::select(requested.as_deref(), model::route(config))
        .iter()
        .any(|f| {
            let star = f.starts_with('*') || f.ends_with(".*");
            let name = f
                .strip_prefix('*')
                .or_else(|| f.strip_suffix(".*"))
                .unwrap_or(f);
            let segments = name.split('.').count();
            (if star { segments } else { segments - 1 }) > LIMIT
        })
}

/// The key's sales channels, or none.
async fn channels_of(db: &PgPool, headers: &HeaderMap) -> Result<Vec<String>, sqlx::Error> {
    let token = headers
        .get("x-publishable-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    super::products::key_channels(db, token).await
}

/// The product route's `404 Product with id: <id> was not found`: not deleted, published and
/// linked to one of the key's sales channels (as [`super::products`] reads it).
async fn product_missing(
    db: &PgPool,
    headers: &HeaderMap,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let channels = channels_of(db, headers).await?;
    if channels.is_empty() {
        return Ok(None);
    }
    let found: Option<i32> = sqlx::query_scalar(
        "select 1 from product p where p.id = $1 and p.deleted_at is null \
         and p.status = 'published' and exists (select 1 from product_sales_channel l \
           where l.product_id = p.id and l.deleted_at is null and l.sales_channel_id = any($2))",
    )
    .bind(id)
    .bind(&channels)
    .fetch_optional(db)
    .await?;
    Ok(found
        .is_none()
        .then(|| medusa_http::not_found(format!("Product with id: {id} was not found"))))
}

/// `getOrderDetailWorkflow`'s `useQueryGraphStep` (`throwIfKeyNotFound`, filtered
/// `is_draft_order: false`): `404 Order id not found: <id>` for an order that is not there.
async fn order_missing(db: &PgPool, id: &str) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let found: Option<i32> = sqlx::query_scalar(
        "select 1 from \"order\" where id = $1 and deleted_at is null and is_draft_order = false",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(found
        .is_none()
        .then(|| medusa_http::not_found(format!("Order id not found: {id}"))))
}

/// `getOrdersListWorkflow` with a `status` that is not a value of Postgres's `order_status_enum`:
/// the query fails in the database and Medusa answers its generic 500.
async fn orders_status(db: &PgPool, query: Option<&str>) -> Result<Option<Response>, sqlx::Error> {
    let Some(status) = query_value(query, "status") else {
        return Ok(None);
    };
    let known: bool = sqlx::query_scalar(
        "select exists(select 1 from pg_enum e join pg_type t on t.oid = e.enumtypid \
         where t.typname = 'order_status_enum' and e.enumlabel = $1)",
    )
    .bind(&status)
    .fetch_one(db)
    .await?;
    Ok((!known).then(unknown_error))
}

/// What the pricing middlewares do with a request.
enum Pricing {
    /// No price asked: they do nothing.
    None,
    /// Their 400.
    Refused(Response),
    /// A pricing context is set (or left to Medusa to work out).
    Context,
}

/// `normalizeDataForContext` and `setPricingContext` with `price_path` (`calculated_price` on the
/// variants, `variants.calculated_price` on the products): when the fields ask for prices (or a
/// `region_id` adds them), a request without a region and a store without a default region is
/// `Missing required pricing context to calculate prices - region_id`, and an unknown region is
/// `Region with id <id> not found when populating the pricing context`. A `cart_id` (the cart's
/// region) and a store with several rows are left to Medusa ([`Pricing::Context`]).
async fn pricing_context(
    db: &PgPool,
    query: Option<&str>,
    config: &str,
    price_path: &str,
) -> Result<Pricing, sqlx::Error> {
    let requested = query_value(query, "fields");
    let region = query_value(query, "region_id");
    let list = fields::select(requested.as_deref(), model::route(config));
    let nested = format!("{price_path}.");
    let mut priced = list
        .iter()
        .any(|f| f == price_path || f.starts_with(&nested));
    if !priced && region.as_deref().is_some_and(|r| !r.is_empty()) {
        priced = true;
    }
    if !priced {
        return Ok(Pricing::None);
    }
    if query_value(query, "cart_id").is_some_and(|c| !c.is_empty()) {
        return Ok(Pricing::Context);
    }
    let region = match region.filter(|r| !r.is_empty()) {
        Some(region) => region,
        None => {
            let stores: Vec<Option<String>> = sqlx::query_scalar(
                "select default_region_id from store where deleted_at is null limit 2",
            )
            .fetch_all(db)
            .await?;
            match stores.as_slice() {
                [None] => {
                    return Ok(Pricing::Refused(invalid(
                        "Missing required pricing context to calculate prices - region_id",
                    )));
                }
                [Some(id)] => id.clone(),
                _ => return Ok(Pricing::Context),
            }
        }
    };
    let found: Option<i32> =
        sqlx::query_scalar("select 1 from region where id = $1 and deleted_at is null")
            .bind(&region)
            .fetch_optional(db)
            .await?;
    Ok(match found {
        Some(_) => Pricing::Context,
        None => Pricing::Refused(invalid(&format!(
            "Region with id {region} not found when populating the pricing context"
        ))),
    })
}

/// The variant route's `404 Product variant with id: <id> was not found`: not deleted, of a
/// published product linked to one of the key's sales channels ([`super::variants::VISIBLE`]).
async fn variant_missing(
    db: &PgPool,
    headers: &HeaderMap,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let channels = channels_of(db, headers).await?;
    if channels.is_empty() {
        return Ok(None);
    }
    let found: Option<i32> = sqlx::query_scalar(&format!(
        "select 1 from product_variant v where {} and v.id = $2",
        super::variants::VISIBLE
    ))
    .bind(&channels)
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(found
        .is_none()
        .then(|| medusa_http::not_found(format!("Product variant with id: {id} was not found"))))
}

// ---------------------------------------------------------------------------------------------
// The writes.

/// A JSON object body as Express's parser leaves it for a JSON request: `None` for anything this
/// port does not judge (another content type, invalid JSON, not an object).
fn object_body(headers: &HeaderMap, body: &[u8]) -> Option<Map<String, Value>> {
    if !crate::auth_routes::is_json(headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// `validateAndTransformBody(schema)` then `validateAndTransformQuery(query)`: `Ok(())` when both
/// pass, `Err(Some(400))`, or `Err(None)` for what this port does not judge.
fn body_then_query(
    parts: &Parts,
    body: &[u8],
    schema: &'static validation::Object,
    query: &QuerySchema,
) -> Result<(), Option<Response>> {
    let body = object_body(&parts.headers, body).ok_or(None)?;
    match validation::check(&body, schema) {
        validation::Outcome::Valid => {}
        validation::Outcome::Invalid(answer) => return Err(Some(answer)),
        validation::Outcome::Unknown => return Err(None),
    }
    check_query(parts.uri.query(), query)
}

/// What `POST /store/returns` refuses before its workflow: no publishable key, the body's zod
/// errors, the query's. `Ok(())` lets the route go on to the workflow's checks.
pub async fn return_prelude(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<(), Option<Response>> {
    preflight(state, &parts.headers).await?;
    if cart_actor::actor(&parts.headers, state.jwt_secret.as_deref()).is_none() {
        return Err(None);
    }
    body_then_query(
        parts,
        body,
        &validation::schemas::STORE_RETURN_CREATE,
        &RETURNS_PARAMS,
    )
}

/// `POST /store/customers` when the route declined: no publishable key; `authenticate` with
/// `allowUnregistered` (a customer's plain token, else Medusa's); the body's and the query's zod
/// errors; then the route's `Request already authenticated as a customer.` for a token with an
/// actor.
pub async fn customer_create_refusal(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = preflight(state, &parts.headers).await {
        return Ok(answer);
    }
    // A verified customer token without MFA, with an identity: with an actor (a registered
    // customer) or without one (a registration).
    let Some(claims) =
        crate::auth_routes::bearer_claims(&parts.headers, state.jwt_secret.as_deref())
    else {
        return Ok(None);
    };
    let customer = claims.get("actor_type").and_then(Value::as_str) == Some("customer");
    let no_mfa = claims
        .get("mfa_enabled")
        .is_none_or(|v| v.is_null() || v == &Value::Bool(false));
    let identity = claims
        .get("auth_identity_id")
        .and_then(Value::as_str)
        .is_some_and(|i| !i.is_empty());
    let actor = match claims.get("actor_id") {
        None => Some(false),
        Some(Value::String(a)) => Some(!a.is_empty()),
        Some(_) => None,
    };
    let (true, true, true, Some(has_actor)) = (customer, no_mfa, identity, actor) else {
        return Ok(None);
    };
    if let Err(answer) = body_then_query(
        parts,
        body,
        &validation::schemas::STORE_CUSTOMER_CREATE,
        &SELECT_PARAMS,
    ) {
        return Ok(answer);
    }
    // The route's own check; a registration that passes is the workflow's, left to Medusa.
    Ok(has_actor.then(|| invalid("Request already authenticated as a customer.")))
}

/// `POST /store/customers/me` when the route declined: no publishable key, then (for a customer's
/// plain token) the body's and the query's zod errors.
pub async fn customer_update_refusal(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    if let Err(answer) = preflight(state, &parts.headers).await {
        return Ok(answer);
    }
    if auth::bearer(&parts.headers, state.jwt_secret.as_deref(), "customer").is_none() {
        return Ok(None);
    }
    Ok(body_then_query(
        parts,
        body,
        &validation::schemas::STORE_CUSTOMER_UPDATE,
        &SELECT_PARAMS,
    )
    .err()
    .flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(raw: &str, schema: &QuerySchema) -> Option<Option<String>> {
        match check_query(Some(raw), schema) {
            Ok(()) => Some(None),
            Err(None) => None,
            Err(Some(_)) => Some(Some(String::new())),
        }
    }

    #[test]
    fn query_checks() {
        assert_eq!(message("fields=id", &SELECT_PARAMS), Some(None));
        assert_eq!(
            message("fields=id&limit=1", &SELECT_PARAMS),
            Some(Some(String::new()))
        );
        assert_eq!(
            message("value=damaged", &FIND_PARAMS),
            Some(Some(String::new()))
        );
        assert_eq!(
            message("limit=0&order=-created_at", &FIND_PARAMS),
            Some(None)
        );
        assert_eq!(
            message("limit=abc", &PRODUCT_PARAMS),
            Some(Some(String::new()))
        );
        assert_eq!(message("limit=1x", &PRODUCT_PARAMS), None);
        assert_eq!(message("handle=x", &PRODUCT_PARAMS), None);
        assert_eq!(message("$and=x", &ORDERS_PARAMS), None);
        assert_eq!(message("a=1&a=2", &SELECT_PARAMS), None);
        assert_eq!(
            message("", &SHIPPING_OPTIONS_PARAMS),
            Some(Some(String::new()))
        );
        assert_eq!(
            message("cart_id=c&is_return=TRUE", &SHIPPING_OPTIONS_PARAMS),
            Some(None)
        );
        assert_eq!(
            message("cart_id=c&is_return=yes", &SHIPPING_OPTIONS_PARAMS),
            Some(Some(String::new()))
        );
        assert_eq!(
            message("fields=id&allow_backorder=maybe", &VARIANTS_PARAMS),
            Some(Some(String::new()))
        );
    }

    #[test]
    fn nan_only_for_letters() {
        assert!(nan_for_parse_int("abc"));
        assert!(!nan_for_parse_int("1a"));
        assert!(!nan_for_parse_int(""));
        assert!(!nan_for_parse_int(" 1"));
    }
}
