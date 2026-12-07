//! The product, inventory item and order exports, as Medusa 2.23.1 runs them
//! (`@medusajs/medusa/dist/api/admin/{products,inventory-items,orders}/export/route.js`, the
//! workflows `exportProductsWorkflow`, `exportInventoryItemsWorkflow`, `exportOrdersWorkflow` and
//! their steps in `@medusajs/core-flows`). Notes: `rust/research/exports.md`.
//!
//! Each route starts its workflow and answers `202 { transaction_id: "auto-<ULID>" }`; the
//! workflow's first step is asynchronous (`backgroundExecution`): it reads the rows, writes a CSV
//! file through the file module, then a `feed` notification tells the admin user who asked where
//! the file is. rustdusa does the reads before answering (so anything it has not checked is
//! forwarded before anything is written) and the file, the notification and its events after,
//! in the background ([`background::finish_export`]).
//!
//! Answered for a plain admin bearer token, no query string (no filter, the route's default
//! fields), no body or a JSON object, with `RUSTDUSA_FILE_DIR`, the event bus and one `feed`
//! provider:
//!
//! - **Products** (`exportProductsStep`): every product not deleted, by `id`, read with
//!   `["id", "handle", ...]` and the list route's default fields remapped
//!   (`remapKeysForProduct`); one row per variant (`normalizeForExport`: `Product <Field>` and
//!   `Variant <Field>` columns, images, tags, sales channels, categories, prices per currency,
//!   option names and values), the header being every key of every row
//!   (`appendProductExportKeys`). Dates are written by `Date.prototype.toString()`
//!   ([`background::js_date_string`]). What the admin product reader declines (a price with rules
//!   or of a price list, ...) declines the export.
//! - **Inventory items** (`exportInventoryItemsStep`): every item not deleted, by `id`, pages of
//!   50 each with its own header (`json2csv` without `keys`); one row per linked live variant
//!   (one at most here) with `Item <Field>` columns, the variant's id, title and codes, and per
//!   stock location (sorted by name) its stocked, reserved and available quantities.
//! - **Orders** (`exportOrdersStep`): every order not deleted whose status is not `draft`, by
//!   `id`, pages of 50; the row of `normalizeOrderForExport` (customer, shipping address,
//!   statuses, totals; `undefined` values dropped by its JSON round trip). The order itself is
//!   read by the order reader ([`crate::store::orders`]), which declines what it has not been
//!   checked against (a fulfillment, several payment collections, tax lines, ...).
//!
//! Left to Medusa: filters, `fields` and any other query, the RBAC module, other file providers,
//! a time zone [`background::js_date_string`] does not write, and every case a reader declines.

use crate::{
    Shared,
    admin::admin_user,
    admin_catalog,
    auth_mfa::json_object,
    auth_routes::with_body,
    background::{self, LocalFiles, PlannedExport},
    fields, medusa_http, model,
    store::orders::{self as order_reader, Mode, Shape},
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::collections::HashMap;

/// The workflows' page size (`DEFAULT_BATCH_SIZE`; the routes pass no `batch_size`).
const PAGE: usize = 50;

pub async fn products(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "product export",
        |state, parts, body| async move { export(&state, &parts, &body, Kind::Products).await },
    )
    .await
}

pub async fn inventory_items(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "inventory export", |state, parts, body| async move {
        export(&state, &parts, &body, Kind::InventoryItems).await
    })
    .await
}

pub async fn orders(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "order export",
        |state, parts, body| async move { export(&state, &parts, &body, Kind::Orders).await },
    )
    .await
}

#[derive(Clone, Copy)]
enum Kind {
    Products,
    InventoryItems,
    Orders,
}

impl Kind {
    /// The notification's title and the file name after `<Date.now()>-`.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Kind::Products => ("Product export", "product-exports.csv"),
            Kind::InventoryItems => ("Inventory export", "inventory-item-exports.csv"),
            Kind::Orders => ("Order export", "order-exports.csv"),
        }
    }
}

async fn export(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    kind: Kind,
) -> Result<Option<Response>, sqlx::Error> {
    if parts.uri.query().is_some() || json_object(parts, body).is_none() {
        return Ok(None);
    }
    let Some(admin) = admin_user(state, &parts.headers).await else {
        return Ok(None);
    };
    let (Some(files), Some(_)) = (LocalFiles::get(), state.events.as_ref()) else {
        return Ok(None);
    };
    let db = &state.db;
    let Some(provider) = background::feed_provider(db).await? else {
        return Ok(None);
    };
    let content = match kind {
        Kind::Products => product_csv(db).await?,
        Kind::InventoryItems => inventory_csv(db).await?,
        Kind::Orders => order_csv(db).await?,
    };
    let Some(content) = content else {
        return Ok(None);
    };
    let (title, file) = kind.names();
    background::finish_export(
        state.clone(),
        PlannedExport {
            content,
            file: file.to_owned(),
            mime: "text/csv",
            title,
            to: admin.actor_id,
            provider,
        },
        files,
    );
    Ok(Some(medusa_http::json(
        StatusCode::ACCEPTED,
        &json!({ "transaction_id": format!("auto-{}", ulid::Ulid::new()) }),
    )))
}

/// With `RUSTDUSA_DEBUG=1`, says on stderr why an export is left to Medusa.
fn declined<T>(why: &str) -> Option<T> {
    if std::env::var("RUSTDUSA_DEBUG").as_deref() == Ok("1") {
        eprintln!("rustdusa: export declined: {why}");
    }
    None
}

/// `beautifyKey`: each `_`-separated word with its first letter upper-cased, joined by spaces.
fn beautify(key: &str) -> String {
    key.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `prefixFields(obj, prefix)` with the dates the step's objects hold as `Date` written by
/// `toString()`. `None` when a date cannot be written.
fn prefixed(obj: &Map<String, Value>, prefix: &str, out: &mut Map<String, Value>) -> Option<()> {
    for (k, v) in obj {
        let value = match (k.as_str(), v) {
            ("created_at" | "updated_at" | "deleted_at", Value::String(iso)) => {
                Value::String(background::js_date_string(iso)?)
            }
            _ => v.clone(),
        };
        out.insert(beautify(&format!("{prefix}_{k}")), value);
    }
    Some(())
}

/// The items of a relation list, or nothing when the key is missing (`?.reduce` of `undefined`).
fn list<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a Vec<Value>> {
    match obj.get(key) {
        Some(Value::Array(a)) => Some(a),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Products

async fn product_csv(db: &PgPool) -> Result<Option<String>, sqlx::Error> {
    // `deduplicate(["id", "handle", ...input.select])`, the select being the list route's
    // default fields (`req.queryConfig.fields`) remapped by `remapKeysForProduct`.
    let mut list = vec!["id".to_owned(), "handle".to_owned()];
    for f in fields::select(None, model::route("admin/products#listProductQueryConfig")) {
        if !list.contains(&f) {
            list.push(f);
        }
    }
    let Some(node) = admin_catalog::products::product_tree_of(list) else {
        return Ok(None);
    };
    let ids: Vec<String> =
        sqlx::query_scalar("select id from product where deleted_at is null order by id asc")
            .fetch_all(db)
            .await?;
    let mut rows: Vec<Value> = Vec::new();
    for page in ids.chunks(PAGE) {
        let Some(products) = admin_catalog::products::products(db, page, &node).await? else {
            return Ok(declined("the product reader declined"));
        };
        if products.len() != page.len() {
            return Ok(None);
        }
        for mut product in products {
            if !crate::store::js_numbers(&mut product) {
                return Ok(declined("a product number"));
            }
            let Value::Object(product) = product else {
                return Ok(None);
            };
            let Some(normalized) = normalize_product(&product) else {
                return Ok(declined("a product row"));
            };
            rows.extend(normalized.into_iter().map(Value::Object));
        }
    }
    // `appendProductExportKeys` over every page, then one `json2csv` per page with those keys:
    // the same text as one call over every row.
    let Some(keys) = background::export_keys(&rows) else {
        return Ok(None);
    };
    if rows.is_empty() {
        return Ok(Some(String::new()));
    }
    Ok(background::json2csv(&rows, true, Some(&keys)))
}

/// `normalizeForExport` of one product: one row per variant, or one row without variants.
fn normalize_product(product: &Map<String, Value>) -> Option<Vec<Map<String, Value>>> {
    let mut base = Map::new();
    prefixed(product, "product", &mut base)?;
    let flatten = |key: &str, column: &str, field: &str, base: &mut Map<String, Value>| {
        if let Some(items) = list(product, key) {
            for (i, item) in items.iter().enumerate() {
                let value = item.get(field).cloned().unwrap_or(Value::Null);
                base.insert(beautify(&format!("{column}_{}", i + 1)), value);
            }
        }
    };
    flatten("images", "product_image", "url", &mut base);
    flatten("tags", "product_tag", "value", &mut base);
    flatten("sales_channels", "product_sales_channel", "id", &mut base);
    flatten("categories", "product_category", "id", &mut base);
    for gone in [
        "Product Images",
        "Product Tags",
        "Product Sales Channels",
        "Product Categories",
        "Product Metadata",
        "Product Type",
        "Product Collection",
        "Product Options",
    ] {
        base.shift_remove(gone);
    }
    let variants = list(product, "variants")
        .map(Vec::as_slice)
        .unwrap_or_default();
    if variants.is_empty() {
        return Some(vec![base]);
    }
    let options = list(product, "options")
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut rows = Vec::with_capacity(variants.len());
    for variant in variants {
        let Value::Object(variant) = variant else {
            return None;
        };
        let mut row = base.clone();
        for (k, v) in normalize_variant(variant, options)? {
            row.insert(k, v);
        }
        row.shift_remove("Product Variants");
        rows.push(row);
    }
    Some(rows)
}

/// `normalizeVariantForExport`: the variant's own fields, its prices by currency (the reader's
/// `prices`, which are the price set's prices without rules), its options and its images.
fn normalize_variant(
    variant: &Map<String, Value>,
    options: &[Value],
) -> Option<Map<String, Value>> {
    // The step reads `price_set.prices`; the reader rebuilt them as `prices`. Both keys are
    // deleted from the row, so the variant is written without it.
    let mut own = variant.clone();
    let prices = own.shift_remove("prices");
    let mut out = Map::new();
    prefixed(&own, "variant", &mut out)?;
    if let Some(Value::Array(prices)) = prices {
        // `sort((a, b) => b.currency_code.localeCompare(a.currency_code))`: plain lower-case
        // codes, compared as ICU compares them (alphabetically); a code twice is not checked.
        let mut sorted: Vec<(&str, &Value)> = Vec::with_capacity(prices.len());
        for p in &prices {
            let code = p.get("currency_code")?.as_str()?;
            if code.is_empty() || !code.bytes().all(|b| b.is_ascii_lowercase()) {
                return None;
            }
            if sorted.iter().any(|(c, _)| *c == code) {
                return None;
            }
            if p.get("rules")
                .is_some_and(|r| r.as_object().is_none_or(|m| !m.is_empty()))
            {
                return None;
            }
            sorted.push((code, p.get("amount")?));
        }
        sorted.sort_by(|a, b| b.0.cmp(a.0));
        for (code, amount) in sorted {
            out.insert(
                beautify(&format!("variant_price_{}", code.to_ascii_uppercase())),
                amount.clone(),
            );
        }
    }
    if let Some(values) = list(variant, "options") {
        for (i, value) in values.iter().enumerate() {
            let option_id = value.get("option_id");
            let found = options
                .iter()
                .find(|o| option_id.is_some() && o.get("id") == option_id);
            let n = i + 1;
            let field = |f: &str| found.and_then(|o| o.get(f)).cloned().unwrap_or(Value::Null);
            out.insert(beautify(&format!("variant_option_{n}_id")), field("id"));
            out.insert(
                beautify(&format!("variant_option_{n}_name")),
                field("title"),
            );
            out.insert(
                beautify(&format!("variant_option_{n}_value")),
                value.get("value").cloned().unwrap_or(Value::Null),
            );
        }
    }
    if let Some(images) = list(variant, "images") {
        for (i, image) in images.iter().enumerate() {
            out.insert(
                beautify(&format!("variant_image_{}", i + 1)),
                image.get("url").cloned().unwrap_or(Value::Null),
            );
        }
    }
    for gone in ["Variant Price Set", "Variant Options", "Variant Images"] {
        out.shift_remove(gone);
    }
    Some(out)
}

// ---------------------------------------------------------------------------------------------
// Inventory items

async fn inventory_csv(db: &PgPool) -> Result<Option<String>, sqlx::Error> {
    // `listStockLocations` with `id` and `name`, sorted by `name.localeCompare`.
    let mut locations: Vec<(String, String)> = sqlx::query_as(
        "select id, name from stock_location where deleted_at is null order by id asc",
    )
    .fetch_all(db)
    .await?;
    let Some(locations) = sorted_locations(&mut locations) else {
        return Ok(None);
    };
    // The step's fields: `id`, `sku`, the variant's, then the list route's defaults (which
    // already hold `*location_levels`). The variants are read below.
    let node = fields::tree(&fields::select(
        None,
        model::route("admin/inventory-items#listTransformQueryConfig"),
    ));
    if !admin_catalog::inventory::checked(&node) {
        return Ok(None);
    }
    let ids: Vec<String> = sqlx::query_scalar(
        "select id from inventory_item where deleted_at is null order by id asc",
    )
    .fetch_all(db)
    .await?;
    let mut content = String::new();
    for (n, page) in ids.chunks(PAGE).enumerate() {
        let Some(items) = admin_catalog::inventory::items(db, page, &node).await? else {
            return Ok(None);
        };
        if items.len() != page.len() {
            return Ok(None);
        }
        let Some(variants) = item_variants(db, page).await? else {
            return Ok(None);
        };
        let mut rows = Vec::new();
        for mut item in items {
            if !crate::store::js_numbers(&mut item) {
                return Ok(None);
            }
            let Value::Object(item) = item else {
                return Ok(None);
            };
            let Some(row) = normalize_item(&item, &variants, locations) else {
                return Ok(None);
            };
            rows.push(Value::Object(row));
        }
        let Some(csv) = background::json2csv(&rows, n == 0, None) else {
            return Ok(None);
        };
        if n > 0 {
            content.push('\n');
        }
        content.push_str(&csv);
    }
    Ok(Some(content))
}

/// The locations sorted as `a.name.localeCompare(b.name)` sorts them, for names of ASCII
/// letters, digits and spaces (ICU's root collation: space, digits, then letters ignoring case,
/// lower case first on a tie). Other names, or two locations with one name, are not checked.
fn sorted_locations(locations: &mut [(String, String)]) -> Option<&[(String, String)]> {
    for (i, (_, name)) in locations.iter().enumerate() {
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b' ')
            || locations[..i].iter().any(|(_, other)| other == name)
        {
            return None;
        }
    }
    let tie = |a: &str, b: &str| {
        for (x, y) in a.bytes().zip(b.bytes()) {
            if x != y {
                // Lower case before upper case.
                return y.cmp(&x);
            }
        }
        std::cmp::Ordering::Equal
    };
    locations.sort_by(|(_, a), (_, b)| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| tie(a, b))
    });
    Some(locations)
}

/// Each item's live linked variant (`variants.id`, `title`, `barcode`, `ean`, `upc` through the
/// `product_variant_inventory_item` link). `None` when an item has several (their order is not
/// checked).
async fn item_variants(
    db: &PgPool,
    ids: &[String],
) -> Result<Option<HashMap<String, Value>>, sqlx::Error> {
    let found = sqlx::query(
        "select l.inventory_item_id, v.id, v.title, v.barcode, v.ean, v.upc \
         from product_variant_inventory_item l \
         join product_variant v on v.id = l.variant_id and v.deleted_at is null \
         where l.deleted_at is null and l.inventory_item_id = any($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    let mut out = HashMap::new();
    for r in found {
        let variant = json!({
            "id": r.get::<String, _>("id"),
            "title": r.get::<Option<String>, _>("title"),
            "barcode": r.get::<Option<String>, _>("barcode"),
            "ean": r.get::<Option<String>, _>("ean"),
            "upc": r.get::<Option<String>, _>("upc"),
        });
        if out
            .insert(r.get::<String, _>("inventory_item_id"), variant)
            .is_some()
        {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

/// `normalizeForExport` of one item with at most one variant.
fn normalize_item(
    item: &Map<String, Value>,
    variants: &HashMap<String, Value>,
    locations: &[(String, String)],
) -> Option<Map<String, Value>> {
    let mut row = Map::new();
    prefixed(item, "item", &mut row)?;
    for gone in ["Item Location Levels", "Item Metadata", "Item Variants"] {
        row.shift_remove(gone);
    }
    let variant = variants.get(item.get("id")?.as_str()?);
    // `variant?.<field> ?? ""`.
    for (column, field) in [
        ("Variant Id", "id"),
        ("Variant Title", "title"),
        ("Variant Barcode", "barcode"),
        ("Variant Ean", "ean"),
        ("Variant Upc", "upc"),
    ] {
        let value = variant
            .and_then(|v| v.get(field))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::from(""));
        row.insert(column.to_owned(), value);
    }
    let levels = list(item, "location_levels")?;
    for (location, name) in locations {
        let level = levels
            .iter()
            .find(|l| l.get("location_id").and_then(Value::as_str) == Some(location));
        for field in [
            "stocked_quantity",
            "reserved_quantity",
            "available_quantity",
        ] {
            // `normalizeQuantity`: `""` for none, else `new BigNumber(value).numeric`.
            let value = match level.and_then(|l| l.get(field)) {
                None | Some(Value::Null) => Value::from(""),
                Some(v @ Value::Number(_)) => v.clone(),
                Some(_) => return None,
            };
            row.insert(format!("Location [{name}] {}", beautify(field)), value);
        }
    }
    Some(row)
}

// ---------------------------------------------------------------------------------------------
// Orders

/// The order fields the export's row uses (`normalizeOrderForExport`), as the order reader
/// writes them. `gift_card_total` is an allowed field nothing sets (the row drops it).
const ORDER_FIELDS: [&str; 13] = [
    "id",
    "display_id",
    "status",
    "created_at",
    "currency_code",
    "region_id",
    "subtotal",
    "tax_total",
    "shipping_total",
    "discount_total",
    "gift_card_total",
    "total",
    "customer_id",
];

async fn order_csv(db: &PgPool) -> Result<Option<String>, sqlx::Error> {
    // `filters: { status: { $ne: "draft" } }`, pages with the module's default order (`id`).
    let ids: Vec<String> = sqlx::query_scalar(
        "select id from \"order\" where deleted_at is null and status <> 'draft' order by id asc",
    )
    .fetch_all(db)
    .await?;
    let node = fields::tree(&ORDER_FIELDS.map(str::to_owned));
    let mut content = String::new();
    for (n, page) in ids.chunks(PAGE).enumerate() {
        let mut rows = Vec::with_capacity(page.len());
        for id in page {
            let Some(shape) = Shape::of(&node, &node) else {
                return Ok(None);
            };
            // The list workflow's mode: the statuses from the payment collections and
            // fulfillments, as `getLastPaymentStatus` and `getLastFulfillmentStatus` set them.
            let Some(order) = order_reader::read(db, id, shape, Mode::List, true).await? else {
                return Ok(None);
            };
            let Some(row) = normalize_order(db, &order).await? else {
                return Ok(None);
            };
            rows.push(row);
        }
        let Some(csv) = background::json2csv(&rows, n == 0, None) else {
            return Ok(None);
        };
        if n > 0 {
            content.push('\n');
        }
        content.push_str(&csv);
    }
    Ok(Some(content))
}

/// `normalizeOrderForExport`: `JSON.parse(JSON.stringify({...}))`, so a value the order does not
/// have is dropped (`gift_card_total`, `refunded_total`) and a `null` kept.
async fn normalize_order(
    db: &PgPool,
    order: &Map<String, Value>,
) -> Result<Option<Value>, sqlx::Error> {
    let get = |k: &str| order.get(k).cloned();
    let customer = match order.get("customer_id").and_then(Value::as_str) {
        Some(id) => sqlx::query(
            "select id, first_name, last_name, email from customer \
             where id = $1 and deleted_at is null",
        )
        .bind(id)
        .fetch_optional(db)
        .await?
        .map(|r| {
            [
                ("first_name", r.get::<Option<String>, _>("first_name")),
                ("last_name", r.get::<Option<String>, _>("last_name")),
                ("email", r.get::<Option<String>, _>("email")),
                ("id", Some(r.get::<String, _>("id"))),
            ]
        }),
        None => None,
    };
    let address = sqlx::query(
        "select a.address_1, a.address_2, a.country_code, a.city, a.postal_code \
         from \"order\" o join order_address a on a.id = o.shipping_address_id \
           and a.deleted_at is null \
         where o.id = $1",
    )
    .bind(order.get("id").and_then(Value::as_str))
    .fetch_optional(db)
    .await?;
    // `x || ""`.
    let or_empty = |v: Option<String>| Value::from(v.filter(|s| !s.is_empty()).unwrap_or_default());
    let customer_field = |f: &str| {
        or_empty(
            customer
                .as_ref()
                .and_then(|c| c.iter().find(|(k, _)| *k == f).and_then(|(_, v)| v.clone())),
        )
    };
    let address_field =
        |f: &str| or_empty(address.as_ref().and_then(|a| a.get::<Option<String>, _>(f)));
    let mut row = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            row.insert(k.to_owned(), v);
        }
    };
    put("Order_ID", get("id"));
    put("Display_ID", get("display_id"));
    put("Order status", get("status"));
    put("Date", get("created_at"));
    put("Customer First name", Some(customer_field("first_name")));
    put("Customer Last name", Some(customer_field("last_name")));
    put("Customer Email", Some(customer_field("email")));
    put("Customer ID", Some(customer_field("id")));
    put("Shipping Address 1", Some(address_field("address_1")));
    put("Shipping Address 2", Some(address_field("address_2")));
    put("Shipping Country Code", Some(address_field("country_code")));
    put("Shipping City", Some(address_field("city")));
    put("Shipping Postal Code", Some(address_field("postal_code")));
    put("Shipping Region ID", get("region_id"));
    put("Fulfillment Status", get("fulfillment_status"));
    put("Payment Status", get("payment_status"));
    put("Subtotal", get("subtotal"));
    put("Shipping Total", get("shipping_total"));
    put("Discount Total", get("discount_total"));
    put("Gift Card Total", get("gift_card_total"));
    put("Tax Total", get("tax_total"));
    put("Total", get("total"));
    put("Currency Code", get("currency_code"));
    let mut row = Value::Object(row);
    if !crate::store::js_numbers(&mut row) {
        return Ok(None);
    }
    Ok(Some(row))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_beautified() {
        assert_eq!(beautify("product_hs_code"), "Product Hs Code");
        assert_eq!(beautify("variant_variant_rank"), "Variant Variant Rank");
        assert_eq!(beautify("variant_price_EUR"), "Variant Price EUR");
        assert_eq!(beautify("item_id"), "Item Id");
    }

    #[test]
    fn locations_sort_like_icu() {
        let mut l = vec![
            ("b".to_owned(), "Warehouse 2".to_owned()),
            ("a".to_owned(), "american".to_owned()),
            ("c".to_owned(), "Berlin".to_owned()),
            ("d".to_owned(), "American".to_owned()),
        ];
        let names: Vec<&str> = sorted_locations(&mut l)
            .unwrap()
            .iter()
            .map(|(_, n)| n.as_str())
            .collect();
        assert_eq!(names, ["american", "American", "Berlin", "Warehouse 2"]);
        let mut odd = vec![("a".to_owned(), "Zürich".to_owned())];
        assert!(sorted_locations(&mut odd).is_none());
    }
}
