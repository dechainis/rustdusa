//! Admin API writes of products, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/products`, `createProductsWorkflow`,
//! `createProductVariantsWorkflow`, `updateProductsWorkflow`, `updateProductVariantsWorkflow`, and
//! the product, pricing, inventory and link modules). See `rust/research/admin-product-writes.md`.
//!
//! - `POST /admin/products`, the simple product: its own options (each a title and its values),
//!   variants that name a value of every option, prices in currencies without rules or
//!   quantities, sales channels and a shipping profile. Written as the workflow writes it:
//!   - the product (`handle` from `toHandle(title)` when none is given, `status` `draft` when
//!     none), its options (`is_exclusive: true`, as every option created with a product), their
//!     values (`rank` null), and the product's pivots to both (`product_product_option`,
//!     `product_product_option_value`);
//!   - one link row per sales channel (`product_sales_channel`) and the shipping profile's
//!     (`product_shipping_profile`); Medusa checks neither id, nor does this port;
//!   - each variant (`variant_rank` 0) and its option values (`product_variant_option`); a
//!     variant that manages its inventory (the default) gets a default inventory item (`sku`,
//!     `title` and `description` from the variant, `requires_shipping`) linked with
//!     `required_quantity` 1; each variant gets a price set with its prices (`raw_amount` is
//!     `{ value: String(amount), precision: 20 }`) and the link to it;
//!   - the events: the product module's `product.product.created`, `.product-option.created`,
//!     `.product-option-value.created`, `.product-product-option.created`,
//!     `.product-product-option-value.created`; the links' `Link<...>.attached` (one per link
//!     step, `{ id: [...] }` when the step made several); `product.product-variant.created`;
//!     `inventory.inventory-item.created` and `inventory-item.created`;
//!     `pricing.price-set.created`, `pricing.price.created`;
//!     `product-variant.created`; `product.created`. Link rows take the database's dates, module
//!     rows the ORM's;
//! - `POST /admin/products/:id`: `title`, `subtitle`, `description` and `status` of a live
//!   product (`product.product.updated`, `product.updated`); the handle stays;
//! - `POST /admin/products/:id/variants/:variant_id`: a live variant's `title`
//!   (`product.product-variant.updated`, `product-variant.updated`), answered with its product.
//!
//! Every answer is the product read again with the request's `fields`, as
//! [`super::products::retrieve`] writes it (`remapProductResponse`).
//!
//! Left to Medusa: a session cookie or any credential other than an admin bearer token; a query
//! other than `fields`, or `fields` the product read leaves to Medusa; every other key or value
//! (images, tags, categories, type, collection, metadata, dimensions, codes, `is_giftcard`,
//! `discountable`, `external_id`, `additional_data`, options linked by id, option ranks, a
//! variant's `inventory_items`, a price's rules or quantities, a currency code not in lower case, an
//! amount JavaScript would print in exponent form or with more than 15 digits, a negative one); a
//! title that is not plain ASCII when the handle comes from it, or that gives an empty handle; a
//! handle that is not lower case ASCII letters and digits joined by single dashes; every error
//! the workflow raises (a handle or SKU taken, no options, a variant missing an option or naming
//! an unknown value, two variants with the same values); a product without variants; repeated
//! option titles, values, currencies or sales channels; an update that changes nothing, or of a
//! product or variant that is not live. Adding and deleting variants and the option routes are in
//! [`super::variant_writes`] and [`super::product_options`]; deleting products and the batch routes
//! in [`super::product_batches`]; the categories stay Medusa's. This assumes the plain workflows:
//! no hook handlers (`productsCreated`, `productVariantsCreated`...).

use super::catalog_writes::{
    Published, already_exists, now, nullable, object_body, prelude, string, validated,
};
use super::products::{PRODUCT, parse_one, product_tree, products};
use crate::store::{is_id, new_id, reply};
use crate::validation::schemas::{PRODUCT_CREATE, PRODUCT_UPDATE, Q_PRODUCT};
use crate::{Shared, auth_routes, fields::Node, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

/// `ProductStatus`.
const STATUSES: [&str; 4] = ["draft", "proposed", "published", "rejected"];

/// The link services, as the link module names their events' `source` and `object`.
const SALES_CHANNEL_LINK: (&str, &str, &str) = (
    "LinkProductSalesChannel.attached",
    "ProductProductSalesChannelSalesChannelLink",
    "LinkProductSalesChannel",
);
const SHIPPING_PROFILE_LINK: (&str, &str, &str) = (
    "LinkProductShippingProfile.attached",
    "ProductProductFulfillmentShippingProfileLink",
    "LinkProductShippingProfile",
);
const INVENTORY_LINK: (&str, &str, &str) = (
    "LinkProductVariantInventoryItem.attached",
    "ProductVariantInventoryInventoryItemLink",
    "LinkProductVariantInventoryItem",
);
const PRICE_SET_LINK: (&str, &str, &str) = (
    "LinkProductVariantPriceSet.attached",
    "ProductVariantPricingPriceSetLink",
    "LinkProductVariantPriceSet",
);

// ---------------------------------------------------------------------------------------------
// Routes

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create product",
        |state, parts, body| async move { create_product(&state, &parts, &body).await },
    )
    .await
}

/// `/admin/products/:id`: the read in [`super::products::retrieve`], the update here, the delete
/// in [`super::product_batches::delete`].
pub async fn product(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::products::retrieve(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update product",
            |state, parts, body| async move { update_product(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return super::product_batches::delete(state, id, req).await;
    }
    state.upstream.forward(req).await
}

/// `/admin/products/:id/variants/:variant_id`: the read in
/// [`super::products::product_variant`], the update here, the delete in
/// [`super::variant_writes::delete`].
pub async fn variant(
    State(state): State<Shared>,
    Path((product, id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::products::product_variant(State(state), Path((product, id)), req).await;
    }
    if method == Method::DELETE {
        return super::variant_writes::delete(state, product, id, req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update variant",
            |state, parts, body| async move {
                update_variant(&state, &parts, &body, &product, &id).await
            },
        )
        .await;
    }
    state.upstream.forward(req).await
}

// ---------------------------------------------------------------------------------------------
// The body of a creation

pub(super) struct NewOption {
    pub(super) title: String,
    pub(super) values: Vec<String>,
}

pub(super) struct NewVariant {
    title: String,
    pub(super) sku: Option<String>,
    pub(super) manage_inventory: bool,
    allow_backorder: bool,
    /// The index of its value in each option, in the options' order.
    pub(super) values: Vec<usize>,
    /// `(currency_code, amount as JavaScript prints it)`.
    prices: Vec<(String, String)>,
}

pub(super) struct NewProduct {
    title: String,
    subtitle: Option<String>,
    description: Option<String>,
    handle: String,
    status: String,
    options: Vec<NewOption>,
    variants: Vec<NewVariant>,
    sales_channels: Vec<String>,
    shipping_profile: Option<String>,
}

/// `toHandle` of `@medusajs/utils` for plain ASCII: lower case, everything but letters, digits,
/// spaces, `_` and `-` dropped, runs of spaces and `_` to one dash, runs of dashes to one, no dash
/// at either end. `None` for anything else, and when nothing is left (Medusa then makes a random
/// handle).
pub(super) fn to_handle(title: &str) -> Option<String> {
    if !title.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        return None;
    }
    let kept: String = title
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '_' || *c == '-')
        .map(|c| if c == ' ' || c == '_' { '-' } else { c })
        .collect();
    let mut out = String::new();
    for c in kept.chars() {
        if !(c == '-' && out.ends_with('-')) {
            out.push(c);
        }
    }
    let out = out.strip_prefix('-').unwrap_or(&out);
    let out = out.strip_suffix('-').unwrap_or(out);
    (!out.is_empty()).then(|| out.to_owned())
}

/// `isValidHandle`, for ASCII: lower case letters and digits in groups joined by single dashes.
fn valid_handle(h: &str) -> bool {
    !h.is_empty()
        && h.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// An amount as `new BigNumber(amount).toString()` writes it: the JavaScript number's own text.
/// `None` for a negative number, one JavaScript prints with an exponent, or more than 15
/// significant digits.
pub(crate) fn amount_text(v: &Value) -> Option<String> {
    let Value::Number(n) = v else { return None };
    let text = if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        let f = n.as_f64()?;
        if !f.is_finite() || f.is_sign_negative() || !(1e-6..1e15).contains(&f) {
            return None;
        }
        format!("{f}")
    };
    let digits = text.trim_start_matches(['0', '.']).replace('.', "");
    (digits.len() <= 15 && !text.contains(['e', 'E'])).then_some(text)
}

fn boolean(v: &Value) -> Option<bool> {
    v.as_bool()
}

fn option(v: &Value) -> Option<NewOption> {
    let Value::Object(m) = v else { return None };
    if m.len() != 2 {
        return None;
    }
    let title = string(m.get("title")?)?;
    let Value::Array(list) = m.get("values")? else {
        return None;
    };
    let values: Vec<String> = list.iter().map(string).collect::<Option<_>>()?;
    let distinct: HashSet<&String> = values.iter().collect();
    (!values.is_empty() && distinct.len() == values.len()).then_some(NewOption { title, values })
}

fn price(v: &Value) -> Option<(String, String)> {
    let Value::Object(m) = v else { return None };
    if m.len() != 2 {
        return None;
    }
    let code = string(m.get("currency_code")?)?;
    let ok = code.len() == 3 && code.bytes().all(|b| b.is_ascii_lowercase());
    ok.then_some(())?;
    Some((code, amount_text(m.get("amount")?)?))
}

pub(super) fn variant_input(v: &Value, options: &[NewOption]) -> Option<NewVariant> {
    let Value::Object(m) = v else { return None };
    let mut out = NewVariant {
        title: String::new(),
        sku: None,
        manage_inventory: true,
        allow_backorder: false,
        values: Vec::new(),
        prices: Vec::new(),
    };
    let mut title = None;
    let mut chosen = None;
    let mut prices = None;
    for (k, v) in m {
        match k.as_str() {
            "title" => title = Some(string(v)?),
            "sku" => out.sku = nullable(v)?,
            "manage_inventory" => out.manage_inventory = boolean(v)?,
            "allow_backorder" => out.allow_backorder = boolean(v)?,
            "options" => match v {
                Value::Object(o) => chosen = Some(o),
                _ => return None,
            },
            "prices" => match v {
                Value::Array(list) => {
                    prices = Some(list.iter().map(price).collect::<Option<Vec<_>>>()?)
                }
                _ => return None,
            },
            _ => return None,
        }
    }
    out.title = title?;
    out.prices = prices?;
    let currencies: HashSet<&String> = out.prices.iter().map(|(c, _)| c).collect();
    if out.prices.is_empty() || currencies.len() != out.prices.len() {
        return None;
    }
    if out.sku.as_deref() == Some("") {
        return None;
    }
    // A value for every option and nothing else, each one of the option's values.
    let chosen = chosen?;
    if chosen.len() != options.len() {
        return None;
    }
    for o in options {
        let value = string(chosen.get(&o.title)?)?;
        out.values.push(o.values.iter().position(|x| *x == value)?);
    }
    Some(out)
}

pub(super) fn product_input(body: &Map<String, Value>) -> Option<NewProduct> {
    let mut title = None;
    let mut subtitle = None;
    let mut description = None;
    let mut handle = None;
    let mut status = "draft".to_owned();
    let mut options_raw = None;
    let mut variants_raw = None;
    let mut sales_channels = Vec::new();
    let mut shipping_profile = None;
    for (k, v) in body {
        match k.as_str() {
            "title" => title = Some(string(v)?),
            "subtitle" => subtitle = nullable(v)?,
            "description" => description = nullable(v)?,
            "handle" => handle = Some(string(v)?),
            "status" => {
                status = string(v)?;
                STATUSES.contains(&status.as_str()).then_some(())?;
            }
            "options" => options_raw = Some(v.as_array()?),
            "variants" => variants_raw = Some(v.as_array()?),
            "sales_channels" => {
                for sc in v.as_array()? {
                    let Value::Object(m) = sc else { return None };
                    let id = string(m.get("id")?)?;
                    if m.len() != 1 || !is_id(&id) || sales_channels.contains(&id) {
                        return None;
                    }
                    sales_channels.push(id);
                }
            }
            "shipping_profile_id" => {
                let id = string(v)?;
                is_id(&id).then_some(())?;
                shipping_profile = Some(id);
            }
            _ => return None,
        }
    }
    let title = title.filter(|t| !t.is_empty())?;
    // `normalizeCreateProductInput`: an empty handle counts as none.
    let handle = match handle.filter(|h| !h.is_empty()) {
        Some(h) => valid_handle(&h).then_some(h)?,
        None => to_handle(&title)?,
    };
    let options: Vec<NewOption> = options_raw?.iter().map(option).collect::<Option<_>>()?;
    let titles: HashSet<&String> = options.iter().map(|o| &o.title).collect();
    if options.is_empty() || titles.len() != options.len() {
        return None;
    }
    let variants: Vec<NewVariant> = variants_raw?
        .iter()
        .map(|v| variant_input(v, &options))
        .collect::<Option<_>>()?;
    let combos: HashSet<&Vec<usize>> = variants.iter().map(|v| &v.values).collect();
    let skus: Vec<&String> = variants.iter().filter_map(|v| v.sku.as_ref()).collect();
    let distinct_skus: HashSet<&&String> = skus.iter().collect();
    if variants.is_empty() || combos.len() != variants.len() || distinct_skus.len() != skus.len() {
        return None;
    }
    Some(NewProduct {
        title,
        subtitle,
        description,
        handle,
        status,
        options,
        variants,
        sales_channels,
        shipping_profile,
    })
}

// ---------------------------------------------------------------------------------------------
// Writing

/// The answer's tree, when the query holds only `fields` the product read answers.
pub(super) fn answer_node(parts: &Parts) -> Option<Node> {
    parse_one(parts.uri.query(), PRODUCT, product_tree)
}

/// The product shaped by `node` once it is written: the request cannot be forwarded any more,
/// so a read the reader declines (it was checked on the same fields before) is a 500.
pub(super) async fn answer(
    state: &Shared,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let found = products(&state.db, &[id.to_owned()], node).await?;
    Ok(Some(
        found
            .and_then(|mut p| p.pop())
            .and_then(|p| reply(StatusCode::OK, json!({ "product": p })))
            .unwrap_or_else(|| {
                medusa_http::json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "code": "unknown_error", "type": "unknown_error",
                             "message": "An unknown error occurred." }),
                )
            }),
    ))
}

/// The 400s `createProductsWorkflow` raises before it writes, for a body its validators let
/// through, in its order: `validateProductInputStep` (no options), then the product module's
/// `createProducts_` (an invalid handle given, a variant missing an option, a variant naming a
/// value its option does not have). `Some(None)` when the body raises none of them; `None` for
/// what this port does not judge (options linked by id or with other keys, option keys
/// JavaScript would order differently, a variant naming an option the product does not have,
/// which Medusa answers with a `TypeError`).
fn create_refusal(body: &Map<String, Value>) -> Option<Option<Response>> {
    let title = body.get("title")?.as_str()?;
    let options: &[Value] = match body.get("options") {
        None => &[],
        Some(Value::Array(a)) => a,
        Some(_) => return None,
    };
    if options.is_empty() {
        return Some(Some(crate::validation::invalid(&format!(
            "Product options are not provided for: [{title}]."
        ))));
    }
    // `validateProductPayload`: `isValidHandle` reads ASCII as `valid_handle` does.
    if let Some(Value::String(h)) = body.get("handle")
        && !h.is_empty()
        && h.is_ascii()
        && !valid_handle(h)
    {
        return Some(Some(crate::validation::invalid(&format!(
            "Invalid product handle '{h}'. It must contain URL safe characters"
        ))));
    }
    let mut parsed: Vec<(&str, Vec<&str>)> = Vec::new();
    for o in options {
        let Value::Object(m) = o else { return None };
        if m.len() != 2 {
            return None;
        }
        let t = m.get("title")?.as_str()?;
        let values = m
            .get("values")?
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?;
        parsed.push((t, values));
    }
    let variants: &[Value] = match body.get("variants") {
        None => &[],
        Some(Value::Array(a)) => a,
        Some(_) => return None,
    };
    // `validateProductCreatePayload`: every variant names a value (a non-empty string) for every
    // option.
    let mut missing: Vec<&str> = Vec::new();
    for v in variants {
        let Value::Object(v) = v else { return None };
        let chosen = match v.get("options") {
            None => None,
            Some(Value::Object(o)) => Some(o),
            Some(_) => return None,
        };
        for (t, _) in &parsed {
            let given = chosen.and_then(|c| c.get(*t));
            let truthy = match given {
                None | Some(Value::Null) => false,
                Some(Value::String(s)) => !s.is_empty(),
                Some(_) => return None,
            };
            if !truthy {
                missing.push(v.get("title")?.as_str()?);
            }
        }
    }
    if !missing.is_empty() {
        return Some(Some(crate::validation::invalid(&format!(
            "Product \"{title}\" has variants with missing options: [{}]",
            missing.join(", ")
        ))));
    }
    // Each variant's options in `Object.entries` order: a value its option does not have.
    for v in variants {
        let Some(Value::Object(chosen)) = v.get("options") else {
            continue;
        };
        for (key, value) in chosen {
            if !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let (_, values) = parsed.iter().find(|(t, _)| t == key)?;
            let value = value.as_str()?;
            if !values.contains(&value) {
                return Some(Some(crate::validation::invalid(&format!(
                    "Option value {value} does not exist for option {key}"
                ))));
            }
        }
    }
    Some(None)
}

async fn create_product(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    let valid = validated(parts, &object, &PRODUCT_CREATE, &Q_PRODUCT);
    if valid {
        match create_refusal(&object) {
            Some(Some(refusal)) => return Ok(Some(refusal)),
            Some(None) => {}
            None => return Ok(None),
        }
    }
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let Some(p) = product_input(&object) else {
        return Ok(None);
    };
    if valid {
        // The unique indexes, at the flush: the product's handle first, then its variants' SKUs
        // (only when exactly one is taken: the first refused row is Postgres's choice).
        let handle_taken: bool = sqlx::query_scalar(
            "select exists(select 1 from product where deleted_at is null and handle = $1)",
        )
        .bind(&p.handle)
        .fetch_one(&state.db)
        .await?;
        if handle_taken {
            return Ok(already_exists("product", "handle", &p.handle));
        }
        let skus: Vec<String> = p.variants.iter().filter_map(|v| v.sku.clone()).collect();
        let taken: Vec<String> = sqlx::query_scalar(
            "select sku from product_variant where deleted_at is null and sku = any($1)",
        )
        .bind(&skus)
        .fetch_all(&state.db)
        .await?;
        if let [sku] = taken.as_slice() {
            return Ok(already_exists("product_variant", "sku", sku));
        }
    }
    let Some(product_id) = write_product(state, events, &p).await? else {
        return Ok(None);
    };
    answer(state, &product_id, &node).await
}

/// `createProductsWorkflow` for one product: every row and event of a creation. Returns the new
/// product's id, or `None` (nothing written) when its handle or a SKU is taken.
pub(super) async fn write_product(
    state: &Shared,
    events: &crate::events::Events,
    p: &NewProduct,
) -> Result<Option<String>, sqlx::Error> {
    let skus: Vec<String> = p.variants.iter().filter_map(|v| v.sku.clone()).collect();
    let managed_skus: Vec<String> = p
        .variants
        .iter()
        .filter(|v| v.manage_inventory)
        .filter_map(|v| v.sku.clone())
        .collect();

    let mut tx = state.db.begin().await?;
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from product where deleted_at is null and handle = $1) \
         or exists(select 1 from product_variant where deleted_at is null and sku = any($2)) \
         or exists(select 1 from inventory_item where deleted_at is null and sku = any($3))",
    )
    .bind(&p.handle)
    .bind(&skus)
    .bind(&managed_skus)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Ok(None);
    }

    let mut published = Published::new();
    let product_id = new_id("prod");
    let at = now();
    sqlx::query(
        "insert into product (id, title, handle, subtitle, description, is_giftcard, status, \
           discountable, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, false, $6, true, $7, $7)",
    )
    .bind(&product_id)
    .bind(&p.title)
    .bind(&p.handle)
    .bind(&p.subtitle)
    .bind(&p.description)
    .bind(&p.status)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    published.module(
        "product.product.created",
        "product",
        "product",
        "created",
        &product_id,
    );

    // The options and their values, then the product's pivots to them.
    let mut value_ids: Vec<Vec<String>> = Vec::new();
    let mut option_ids = Vec::new();
    for o in &p.options {
        let option_id = new_id("opt");
        sqlx::query(
            "insert into product_option (id, title, is_exclusive, created_at, updated_at) \
             values ($1, $2, true, $3, $3)",
        )
        .bind(&option_id)
        .bind(&o.title)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "product.product-option.created",
            "product",
            "product_option",
            "created",
            &option_id,
        );
        let mut ids = Vec::new();
        for value in &o.values {
            let value_id = new_id("optval");
            sqlx::query(
                "insert into product_option_value (id, value, option_id, created_at, updated_at) \
                 values ($1, $2, $3, $4, $4)",
            )
            .bind(&value_id)
            .bind(value)
            .bind(&option_id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            published.module(
                "product.product-option-value.created",
                "product",
                "product_option_value",
                "created",
                &value_id,
            );
            ids.push(value_id);
        }
        option_ids.push(option_id);
        value_ids.push(ids);
    }
    let pivot_at = now();
    for (option_id, ids) in option_ids.iter().zip(&value_ids) {
        let pivot = new_id("prodopt");
        sqlx::query(
            "insert into product_product_option \
               (id, product_id, product_option_id, created_at, updated_at) \
             values ($1, $2, $3, $4, $4)",
        )
        .bind(&pivot)
        .bind(&product_id)
        .bind(option_id)
        .bind(pivot_at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "product.product-product-option.created",
            "product",
            "product_product_option",
            "created",
            &pivot,
        );
        for value_id in ids {
            let pivot_value = new_id("prodoptval");
            sqlx::query(
                "insert into product_product_option_value \
                   (id, product_product_option_id, product_option_value_id, created_at, \
                    updated_at) \
                 values ($1, $2, $3, $4, $4)",
            )
            .bind(&pivot_value)
            .bind(&pivot)
            .bind(value_id)
            .bind(pivot_at)
            .execute(&mut *tx)
            .await?;
            published.module(
                "product.product-product-option-value.created",
                "product",
                "product_product_option_value",
                "created",
                &pivot_value,
            );
        }
    }

    // The links to the sales channels and the shipping profile (the database's dates), one
    // event per link step.
    let mut links = Vec::new();
    for sc in &p.sales_channels {
        let link = new_id("prodsc");
        sqlx::query(
            "insert into product_sales_channel (id, product_id, sales_channel_id) \
             values ($1, $2, $3)",
        )
        .bind(&link)
        .bind(&product_id)
        .bind(sc)
        .execute(&mut *tx)
        .await?;
        links.push(link);
    }
    link_event(&mut published, SALES_CHANNEL_LINK, &links);
    if let Some(sp) = &p.shipping_profile {
        let link = new_id("prodsp");
        sqlx::query(
            "insert into product_shipping_profile (id, product_id, shipping_profile_id) \
             values ($1, $2, $3)",
        )
        .bind(&link)
        .bind(&product_id)
        .bind(sp)
        .execute(&mut *tx)
        .await?;
        link_event(&mut published, SHIPPING_PROFILE_LINK, &[link]);
    }

    let chosen: Vec<Vec<String>> = p
        .variants
        .iter()
        .map(|v| {
            v.values
                .iter()
                .enumerate()
                .map(|(o, &i)| value_ids[o][i].clone())
                .collect()
        })
        .collect();
    let variant_ids =
        write_variants(&mut tx, &mut published, &product_id, &p.variants, &chosen).await?;
    tx.commit().await?;
    for variant_id in &variant_ids {
        published.workflow("product-variant.created", variant_id);
    }
    published.workflow("product.created", &product_id);
    published.emit(events, "product created").await;
    Ok(Some(product_id))
}

/// `createProductVariantsWorkflow` for variants of one product, inside the caller's transaction:
/// each variant (`variant_rank` 0) and its option values (`chosen`, value ids), a default
/// inventory item and its link for each variant that manages inventory, a price set with its
/// prices and its link; the module and link events. The workflow's `product-variant.created`
/// is the caller's, after the commit. Returns the variants' ids.
pub(super) async fn write_variants(
    tx: &mut sqlx::PgConnection,
    published: &mut Published,
    product_id: &str,
    variants: &[NewVariant],
    chosen: &[Vec<String>],
) -> Result<Vec<String>, sqlx::Error> {
    let variant_at = now();
    let mut variant_ids = Vec::new();
    for (v, values) in variants.iter().zip(chosen) {
        let variant_id = new_id("variant");
        sqlx::query(
            "insert into product_variant (id, title, sku, allow_backorder, manage_inventory, \
               variant_rank, product_id, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, 0, $6, $7, $7)",
        )
        .bind(&variant_id)
        .bind(&v.title)
        .bind(&v.sku)
        .bind(v.allow_backorder)
        .bind(v.manage_inventory)
        .bind(product_id)
        .bind(variant_at)
        .execute(&mut *tx)
        .await?;
        for value_id in values {
            sqlx::query(
                "insert into product_variant_option (variant_id, option_value_id) values ($1, $2)",
            )
            .bind(&variant_id)
            .bind(value_id)
            .execute(&mut *tx)
            .await?;
        }
        published.module(
            "product.product-variant.created",
            "product",
            "product_variant",
            "created",
            &variant_id,
        );
        variant_ids.push(variant_id);
    }
    let item_at = now();
    let mut item_links = Vec::new();
    for (v, variant_id) in variants.iter().zip(&variant_ids) {
        if !v.manage_inventory {
            continue;
        }
        let item_id = new_id("iitem");
        sqlx::query(
            "insert into inventory_item (id, sku, title, description, requires_shipping, \
               created_at, updated_at) \
             values ($1, $2, $3, $3, true, $4, $4)",
        )
        .bind(&item_id)
        .bind(&v.sku)
        .bind(&v.title)
        .bind(item_at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "inventory.inventory-item.created",
            "inventory",
            "inventory_item",
            "created",
            &item_id,
        );
        item_links.push((variant_id, item_id));
    }
    for (_, item_id) in &item_links {
        published.workflow("inventory-item.created", item_id);
    }
    let mut links = Vec::new();
    for (variant_id, item_id) in &item_links {
        let link = new_id("pvitem");
        sqlx::query(
            "insert into product_variant_inventory_item \
               (id, variant_id, inventory_item_id, required_quantity) values ($1, $2, $3, 1)",
        )
        .bind(&link)
        .bind(variant_id)
        .bind(item_id)
        .execute(&mut *tx)
        .await?;
        links.push(link);
    }
    link_event(published, INVENTORY_LINK, &links);
    let price_at = now();
    let mut sets = Vec::new();
    let mut price_events = Vec::new();
    for v in variants {
        let set_id = new_id("pset");
        sqlx::query("insert into price_set (id, created_at, updated_at) values ($1, $2, $2)")
            .bind(&set_id)
            .bind(price_at)
            .execute(&mut *tx)
            .await?;
        for (currency, amount) in &v.prices {
            let price_id = new_id("price");
            sqlx::query(
                "insert into price (id, price_set_id, currency_code, raw_amount, rules_count, \
                   amount, created_at, updated_at) \
                 values ($1, $2, $3, $4, 0, $5::numeric, $6, $6)",
            )
            .bind(&price_id)
            .bind(&set_id)
            .bind(currency)
            .bind(json!({ "value": amount, "precision": 20 }))
            .bind(amount)
            .bind(price_at)
            .execute(&mut *tx)
            .await?;
            price_events.push(price_id);
        }
        sets.push(set_id);
    }
    for set_id in &sets {
        published.module(
            "pricing.price-set.created",
            "pricing",
            "price_set",
            "created",
            set_id,
        );
    }
    for price_id in &price_events {
        published.module(
            "pricing.price.created",
            "pricing",
            "price",
            "created",
            price_id,
        );
    }
    let mut links = Vec::new();
    for (variant_id, set_id) in variant_ids.iter().zip(&sets) {
        let link = new_id("pvps");
        sqlx::query(
            "insert into product_variant_price_set (id, variant_id, price_set_id) \
             values ($1, $2, $3)",
        )
        .bind(&link)
        .bind(variant_id)
        .bind(set_id)
        .execute(&mut *tx)
        .await?;
        links.push(link);
    }
    link_event(published, PRICE_SET_LINK, &links);
    Ok(variant_ids)
}

/// The link module's event for the links one step created.
fn link_event(published: &mut Published, link: (&'static str, &str, &str), ids: &[String]) {
    published.module_rows(link.0, link.1, link.2, "attached", ids);
}

/// The columns of a product update: only `title`, `subtitle`, `description` and `status`.
#[derive(Default)]
pub(super) struct ProductUpdate {
    title: Option<String>,
    subtitle: Option<Option<String>>,
    description: Option<Option<String>>,
    status: Option<String>,
}

pub(super) fn product_update(body: &Map<String, Value>) -> Option<ProductUpdate> {
    let mut u = ProductUpdate::default();
    for (k, v) in body {
        match k.as_str() {
            "title" => u.title = Some(string(v)?),
            "subtitle" => u.subtitle = Some(nullable(v)?),
            "description" => u.description = Some(nullable(v)?),
            "status" => {
                let s = string(v)?;
                STATUSES.contains(&s.as_str()).then_some(())?;
                u.status = Some(s);
            }
            _ => return None,
        }
    }
    Some(u)
}

async fn update_product(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    // The route's `refetchEntity(id)` before the workflow.
    if validated(parts, &object, &PRODUCT_UPDATE, &Q_PRODUCT) {
        let live: bool = sqlx::query_scalar(
            "select exists(select 1 from product where id = $1 and deleted_at is null)",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await?;
        if !live {
            return Ok(Some(medusa_http::not_found(format!(
                "Product with id \"{id}\" not found"
            ))));
        }
    }
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let Some(u) = product_update(&object) else {
        return Ok(None);
    };
    if !update_product_row(state, id, &u).await? {
        return Ok(None);
    }
    let mut published = Published::new();
    published.module(
        "product.product.updated",
        "product",
        "product",
        "updated",
        id,
    );
    published.workflow("product.updated", id);
    published.emit(events, "product updated").await;
    answer(state, id, &node).await
}

/// The product row's update (`updated_at` with it), committed; false (nothing written) when the
/// product is not live or nothing would change. The events are the caller's: the route's
/// `updateProductsWorkflow` with a selector publishes the module's `product.product.updated`,
/// the batch's (a list of products) does not.
pub(super) async fn update_product_row(
    state: &Shared,
    id: &str,
    u: &ProductUpdate,
) -> Result<bool, sqlx::Error> {
    let mut tx = state.db.begin().await?;
    let row: Option<(String, Option<String>, Option<String>, String)> = sqlx::query_as(
        "select title, subtitle, description, status from product \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((title, subtitle, description, status)) = row else {
        return Ok(false);
    };
    let changes = u.title.as_ref().is_some_and(|t| *t != title)
        || u.subtitle.as_ref().is_some_and(|s| *s != subtitle)
        || u.description.as_ref().is_some_and(|d| *d != description)
        || u.status.as_ref().is_some_and(|s| *s != status);
    if !changes {
        return Ok(false);
    }
    sqlx::query(
        "update product set title = coalesce($2, title), \
           subtitle = case when $3 then $4 else subtitle end, \
           description = case when $5 then $6 else description end, \
           status = coalesce($7, status), updated_at = $8 \
         where id = $1",
    )
    .bind(id)
    .bind(&u.title)
    .bind(u.subtitle.is_some())
    .bind(u.subtitle.clone().flatten())
    .bind(u.description.is_some())
    .bind(u.description.clone().flatten())
    .bind(&u.status)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

async fn update_variant(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    product_id: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) || !is_id(product_id) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let Some(title) = object_body(parts, body).and_then(|b| match (b.len(), b.get("title")) {
        (1, Some(t)) => string(t),
        _ => None,
    }) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let current: Option<String> = sqlx::query_scalar(
        "select v.title from product_variant v join product p on p.id = v.product_id \
         where v.id = $1 and v.product_id = $2 and v.deleted_at is null \
           and p.deleted_at is null for update of v",
    )
    .bind(id)
    .bind(product_id)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none_or(|t| t == title) {
        return Ok(None);
    }
    sqlx::query("update product_variant set title = $2, updated_at = $3 where id = $1")
        .bind(id)
        .bind(&title)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "product.product-variant.updated",
        "product",
        "product_variant",
        "updated",
        id,
    );
    published.workflow("product-variant.updated", id);
    published.emit(events, "variant updated").await;
    answer(state, product_id, &node).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_as_medusa() {
        assert_eq!(to_handle("Lab Mug").unwrap(), "lab-mug");
        assert_eq!(
            to_handle("Lab  Plain_Thing -- 2!").unwrap(),
            "lab-plain-thing-2"
        );
        assert_eq!(to_handle("-a-").unwrap(), "a");
        assert!(to_handle("!!!").is_none());
        assert!(to_handle("Café").is_none());
        assert!(valid_handle("lab-hat-2"));
        assert!(!valid_handle("Lab"));
        assert!(!valid_handle("a--b"));
        assert!(!valid_handle("-a"));
    }

    #[test]
    fn amounts_as_javascript() {
        assert_eq!(amount_text(&json!(12)).unwrap(), "12");
        assert_eq!(amount_text(&json!(12.0)).unwrap(), "12");
        assert_eq!(amount_text(&json!(5.5)).unwrap(), "5.5");
        assert_eq!(amount_text(&json!(12.25)).unwrap(), "12.25");
        assert_eq!(amount_text(&json!(0.1)).unwrap(), "0.1");
        assert_eq!(amount_text(&json!(0)).unwrap(), "0");
        assert!(amount_text(&json!(-1)).is_none());
        assert!(amount_text(&json!(1e-7)).is_none());
        assert!(amount_text(&json!(1e21)).is_none());
        assert!(amount_text(&json!("12")).is_none());
    }
}
