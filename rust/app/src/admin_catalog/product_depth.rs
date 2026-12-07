//! The deeper successful writes of the Admin product routes, as Medusa 2.23 answers them
//! (`createProductsWorkflow`, `updateProductsWorkflow` with a selector,
//! `updateProductVariantsWorkflow` with a selector, the product module's `deepUpdate` and
//! `mergeMetadata`, the pricing module's `updatePriceSets`, the link module's `create` and
//! `dismiss`). See `rust/research/catalog-writes-depth.md`.
//!
//! - `POST /admin/products`: on top of [`super::product_writes`], the product's own columns
//!   (`thumbnail`, `is_giftcard`, `discountable`, `external_id`, `type_id`, `collection_id`, whole
//!   dimensions, the codes, `metadata`), its `tags`, `categories` and `images`, and each variant's
//!   codes, dimensions, `metadata` and `variant_rank`. A gift card is never discountable; without a
//!   thumbnail the first image's URL is the thumbnail; images are ranked in their order. Each tag
//!   is loaded as an entity and the ORM rewrites the ones with metadata (`updated_at` and
//!   `product.product-tag.updated`); categories go by id and are not touched. A variant's default
//!   inventory item copies its SKU, codes, origin country, material and dimensions.
//! - `POST /admin/products/:id`, what [`super::product_writes`] leaves: the columns above and
//!   `handle`; `metadata` merged into the stored one (`mergeMetadata`: a key set to `""` is removed,
//!   `null` clears it); `tags` and `categories` replaced (no row of the product written, only
//!   `product.updated`; the product's tags or categories **before** the update that have metadata
//!   are rewritten by the ORM, with their module event); `sales_channels` and
//!   `shipping_profile_id`: the product's live links dismissed (soft deleted,
//!   `Link...detached`), then the new ones created by the link module's upsert (a dismissed link
//!   of the same pair gets a new id and is live again, its dates kept; `Link...attached`); `images`
//!   replaced: a listed image is rewritten when its URL or rank (its position) changes, a new one
//!   is created, an unlisted one is **hard** deleted, each with its module event.
//! - `POST /admin/products/:id/variants/:variant_id`: the variant's columns (`metadata` merged),
//!   `manage_inventory` (`false` dismisses its inventory link, `true` gives a variant without one a
//!   default inventory item and its link), and `prices`: the price set's prices are replaced, a
//!   price named by `id` updated in place, a new one created, an unnamed one hard deleted; the
//!   variant's `updated_at` is written even when only the prices change.
//!
//! Left to Medusa: everything [`super::product_writes`] leaves and is not listed here, and also
//! fractional dimensions, `{}` as an update's metadata, an unknown or deleted type, collection,
//! tag or category (Medusa's 404s), a handle, SKU, EAN, UPC or barcode taken, an update that
//! changes nothing (except a `tags` or `categories` list equal to the current one, which only
//! publishes `product.updated`), an unchanged tag or category list holding one with metadata,
//! more than one tag or category with metadata, links to dismiss that are not exactly one (or a
//! shipping profile set while none is linked), images with metadata or assigned to variants,
//! nested `variants`, `option_ids`, a variant's `options` or `variant_rank` in an update, prices of
//! a price set that has rules, quantities or price list prices, and a price named by `id` whose
//! amount and currency do not change.

use super::catalog_writes::{Published, now, nullable, string};
use super::product_writes::{
    INVENTORY_LINK, SALES_CHANNEL_LINK, SHIPPING_PROFILE_LINK, STATUSES, amount_text, answer,
    valid_handle,
};
use crate::Shared;
use crate::events::Events;
use crate::fields::Node;
use crate::store::{is_id, new_id};
use axum::response::Response;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use std::collections::HashSet;

// ---------------------------------------------------------------------------------------------
// Values

/// A text column that may be cleared.
fn text_or_null(v: &Value) -> Option<Value> {
    nullable(v).map(|s| s.map_or(Value::Null, Value::String))
}

/// A dimension: `null` or a whole number Postgres keeps exactly in a `real` (and an inventory
/// item's `integer`).
fn dimension(v: &Value) -> Option<Value> {
    match v {
        Value::Null => Some(Value::Null),
        Value::Number(n) => n
            .as_i64()
            .filter(|i| i.abs() <= 1_000_000)
            .map(|i| json!(i)),
        _ => None,
    }
}

/// JSON Postgres stores as given in a `jsonb`: no NUL in any string or key.
fn storable(v: &Value) -> bool {
    match v {
        Value::String(s) => !s.contains('\0'),
        Value::Array(a) => a.iter().all(storable),
        Value::Object(m) => m.iter().all(|(k, v)| !k.contains('\0') && storable(v)),
        _ => true,
    }
}

/// `metadata` of a creation: `null` or an object, stored as given.
fn metadata(v: &Value) -> Option<Value> {
    match v {
        Value::Null => Some(Value::Null),
        Value::Object(_) if storable(v) => Some(v.clone()),
        _ => None,
    }
}

/// `[{ id }]`, each a distinct id.
fn id_list(v: &Value) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for e in v.as_array()? {
        let Value::Object(m) = e else { return None };
        let id = string(m.get("id")?)?;
        if m.len() != 1 || !is_id(&id) || out.contains(&id) {
            return None;
        }
        out.push(id);
    }
    Some(out)
}

/// `mergeMetadata(stored ?? {}, update)` when the update `isPresent`: the update's keys win, a key
/// set to `""` is removed. `null` clears it. `{}` is left to Medusa.
fn merged_metadata(stored: &Value, update: &Value) -> Option<Value> {
    match update {
        Value::Null => Some(Value::Null),
        Value::Object(u) if !u.is_empty() && storable(update) => {
            let mut out = stored.as_object().cloned().unwrap_or_default();
            for (k, v) in u {
                if v.as_str() == Some("") {
                    out.remove(k);
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
            Some(Value::Object(out))
        }
        _ => None,
    }
}

/// Whether two column values are the same (a `real` read back as `7` or `7.0`).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

/// Writes `columns` (names from this module's lists only) on the row `id` of `table`, through
/// `jsonb_populate_record` so that each value takes its column's type.
async fn set_columns(
    tx: &mut PgConnection,
    table: &str,
    id: &str,
    columns: &Map<String, Value>,
    updated_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<(), sqlx::Error> {
    if columns.is_empty() && updated_at.is_none() {
        return Ok(());
    }
    let mut names: Vec<String> = columns.keys().map(|k| format!("\"{k}\"")).collect();
    let mut values: Vec<String> = columns.keys().map(|k| format!("r.\"{k}\"")).collect();
    if updated_at.is_some() {
        names.push("updated_at".into());
        values.push("$3".into());
    }
    // `set (a, b) = (select ...)`; one column takes the plain form.
    let (names, values) = if names.len() == 1 {
        (names[0].clone(), values[0].clone())
    } else {
        (format!("({})", names.join(", ")), values.join(", "))
    };
    let sql = format!(
        "update \"{table}\" t set {names} = (select {values} \
         from jsonb_populate_record(null::\"{table}\", $2) r) where t.id = $1"
    );
    sqlx::query(&sql)
        .bind(id)
        .bind(Value::Object(columns.clone()))
        .bind(updated_at)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Creating: the product's and the variants' own columns, tags, categories, images

const PRODUCT_TEXT: [&str; 6] = [
    "thumbnail",
    "external_id",
    "hs_code",
    "mid_code",
    "origin_country",
    "material",
];
const DIMENSIONS: [&str; 4] = ["weight", "length", "height", "width"];
const VARIANT_TEXT: [&str; 7] = [
    "ean",
    "upc",
    "barcode",
    "hs_code",
    "mid_code",
    "origin_country",
    "material",
];
/// What `createDefaultInventoryItem` copies from the variant besides its SKU and title.
const ITEM_COPIES: [&str; 8] = [
    "origin_country",
    "mid_code",
    "material",
    "weight",
    "length",
    "height",
    "width",
    "hs_code",
];

/// The keys of a product creation beyond the simple product.
#[derive(Default)]
pub(super) struct ProductExtras {
    columns: Map<String, Value>,
    tags: Vec<String>,
    categories: Vec<String>,
    images: Vec<String>,
}

impl ProductExtras {
    /// One key of the body; `None` for a key or value left to Medusa.
    pub(super) fn take(&mut self, key: &str, v: &Value) -> Option<()> {
        let value = match key {
            k if PRODUCT_TEXT.contains(&k) => text_or_null(v)?,
            k if DIMENSIONS.contains(&k) => dimension(v)?,
            "type_id" | "collection_id" => match nullable(v)? {
                None => Value::Null,
                Some(id) => is_id(&id).then_some(Value::String(id))?,
            },
            "is_giftcard" | "discountable" => Value::Bool(v.as_bool()?),
            "metadata" => metadata(v)?,
            "tags" => {
                self.tags = id_list(v)?;
                return Some(());
            }
            "categories" => {
                self.categories = id_list(v)?;
                return Some(());
            }
            "images" => {
                for e in v.as_array()? {
                    let Value::Object(m) = e else { return None };
                    if m.len() != 1 {
                        return None;
                    }
                    self.images.push(string(m.get("url")?)?);
                }
                return Some(());
            }
            _ => return None,
        };
        self.columns.insert(key.to_owned(), value);
        Some(())
    }

    /// `normalizeCreateProductInput` / `normalizeUpdateProductInput`: a gift card is not
    /// discountable; with images and no thumbnail, the first image is the thumbnail.
    pub(super) fn finish(&mut self) {
        if self.columns.get("is_giftcard") == Some(&Value::Bool(true)) {
            self.columns
                .insert("discountable".into(), Value::Bool(false));
        }
        let no_thumbnail = match self.columns.get("thumbnail") {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty(),
            _ => false,
        };
        if no_thumbnail && let Some(first) = self.images.first() {
            self.columns
                .insert("thumbnail".into(), Value::String(first.clone()));
        }
    }

    /// The type, collection, tags and categories it names are live rows (Medusa answers 404s or
    /// fails on a foreign key otherwise).
    pub(super) async fn live(&self, tx: &mut PgConnection) -> Result<bool, sqlx::Error> {
        for (key, table) in [
            ("type_id", "product_type"),
            ("collection_id", "product_collection"),
        ] {
            if let Some(Value::String(id)) = self.columns.get(key)
                && !live_ids(tx, table, std::slice::from_ref(id)).await?
            {
                return Ok(false);
            }
        }
        Ok(live_ids(tx, "product_tag", &self.tags).await?
            && live_ids(tx, "product_category", &self.categories).await?)
    }

    /// Writes them on the new product inside the creation's transaction, with their events.
    pub(super) async fn write(
        &self,
        tx: &mut PgConnection,
        published: &mut Published,
        product_id: &str,
        at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), sqlx::Error> {
        set_columns(tx, "product", product_id, &self.columns, None).await?;
        for (rank, url) in self.images.iter().enumerate() {
            let image_id = new_id("img");
            insert_image(tx, &image_id, product_id, url, rank, at).await?;
            published.module(
                "product.product-image.created",
                "product",
                "product_image",
                "created",
                &image_id,
            );
        }
        for tag in &self.tags {
            sqlx::query("insert into product_tags (product_id, product_tag_id) values ($1, $2)")
                .bind(product_id)
                .bind(tag)
                .execute(&mut *tx)
                .await?;
        }
        rewrite_with_metadata(tx, published, Kind::Tag, &self.tags).await?;
        for category in &self.categories {
            sqlx::query(
                "insert into product_category_product (product_id, product_category_id) \
                 values ($1, $2)",
            )
            .bind(product_id)
            .bind(category)
            .execute(&mut *tx)
            .await?;
        }
        Ok(())
    }
}

/// Every id in `ids` is a live row of `table`.
async fn live_ids(tx: &mut PgConnection, table: &str, ids: &[String]) -> Result<bool, sqlx::Error> {
    if ids.is_empty() {
        return Ok(true);
    }
    let n: i64 = sqlx::query_scalar(&format!(
        "select count(*) from \"{table}\" where id = any($1) and deleted_at is null"
    ))
    .bind(ids)
    .fetch_one(&mut *tx)
    .await?;
    Ok(n == ids.len() as i64)
}

async fn insert_image(
    tx: &mut PgConnection,
    id: &str,
    product_id: &str,
    url: &str,
    rank: usize,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into image (id, url, rank, product_id, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(id)
    .bind(url)
    .bind(rank as i32)
    .bind(product_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum Kind {
    Tag,
    Category,
}

impl Kind {
    fn table(self) -> &'static str {
        match self {
            Kind::Tag => "product_tag",
            Kind::Category => "product_category",
        }
    }
    fn pivot(self) -> (&'static str, &'static str) {
        match self {
            Kind::Tag => ("product_tags", "product_tag_id"),
            Kind::Category => ("product_category_product", "product_category_id"),
        }
    }
    fn event(self) -> (&'static str, &'static str) {
        match self {
            Kind::Tag => ("product.product-tag.updated", "product_tag"),
            Kind::Category => ("product.product-category.updated", "product_category"),
        }
    }
}

/// The ORM's flush of loaded tags or categories: those of `ids` with metadata get a new
/// `updated_at` and their module event.
async fn rewrite_with_metadata(
    tx: &mut PgConnection,
    published: &mut Published,
    kind: Kind,
    ids: &[String],
) -> Result<(), sqlx::Error> {
    let with: Vec<String> = with_metadata(tx, kind, ids).await?;
    if with.is_empty() {
        return Ok(());
    }
    sqlx::query(&format!(
        "update \"{}\" set updated_at = $2 where id = any($1)",
        kind.table()
    ))
    .bind(&with)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    let (name, object) = kind.event();
    for id in ids.iter().filter(|id| with.contains(id)) {
        published.module(name, "product", object, "updated", id);
    }
    Ok(())
}

async fn with_metadata(
    tx: &mut PgConnection,
    kind: Kind,
    ids: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(&format!(
        "select id from \"{}\" where id = any($1) and metadata is not null",
        kind.table()
    ))
    .bind(ids)
    .fetch_all(&mut *tx)
    .await
}

/// The keys of a variant creation beyond the simple variant.
#[derive(Default)]
pub(super) struct VariantExtras {
    columns: Map<String, Value>,
}

impl VariantExtras {
    pub(super) fn take(&mut self, key: &str, v: &Value) -> Option<()> {
        let value = match key {
            k if VARIANT_TEXT.contains(&k) => text_or_null(v)?,
            k if DIMENSIONS.contains(&k) => dimension(v)?,
            "metadata" => metadata(v)?,
            "variant_rank" => json!(v.as_i64().filter(|r| (0..=1_000_000).contains(r))?),
            _ => return None,
        };
        self.columns.insert(key.to_owned(), value);
        Some(())
    }

    /// The unique codes it sets (EAN, UPC, barcode), as `(column, value)`.
    pub(super) fn codes(&self) -> Vec<(&'static str, String)> {
        ["ean", "upc", "barcode"]
            .into_iter()
            .filter_map(|c| match self.columns.get(c) {
                Some(Value::String(s)) => Some((c, s.clone())),
                _ => None,
            })
            .collect()
    }

    pub(super) async fn write(
        &self,
        tx: &mut PgConnection,
        variant_id: &str,
    ) -> Result<(), sqlx::Error> {
        set_columns(tx, "product_variant", variant_id, &self.columns, None).await
    }

    /// The columns its default inventory item copies.
    pub(super) async fn write_item(
        &self,
        tx: &mut PgConnection,
        item_id: &str,
    ) -> Result<(), sqlx::Error> {
        let copies: Map<String, Value> = self
            .columns
            .iter()
            .filter(|(k, _)| ITEM_COPIES.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        set_columns(tx, "inventory_item", item_id, &copies, None).await
    }
}

/// None of the variants' codes is taken by a live variant, nor twice among them.
pub(super) async fn codes_free(
    tx: &mut PgConnection,
    codes: &[(&'static str, String)],
) -> Result<bool, sqlx::Error> {
    let distinct: HashSet<&(&str, String)> = codes.iter().collect();
    if distinct.len() != codes.len() {
        return Ok(false);
    }
    for (column, value) in codes {
        let taken: bool = sqlx::query_scalar(&format!(
            "select exists(select 1 from product_variant where deleted_at is null and {column} = $1)"
        ))
        .bind(value)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Ok(false);
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Updating a product

const UPDATE_TEXT: [&str; 6] = [
    "thumbnail",
    "external_id",
    "hs_code",
    "mid_code",
    "origin_country",
    "material",
];

#[derive(Default)]
struct ProductChange {
    /// Column values as given (metadata merged later).
    columns: Map<String, Value>,
    tags: Option<Vec<String>>,
    categories: Option<Vec<String>>,
    sales_channels: Option<Vec<String>>,
    /// `Some(None)` dismisses the link.
    shipping_profile: Option<Option<String>>,
    /// `(id when given, url)`.
    images: Option<Vec<(Option<String>, String)>>,
}

fn product_change(body: &Map<String, Value>) -> Option<ProductChange> {
    let mut c = ProductChange::default();
    for (k, v) in body {
        let value = match k.as_str() {
            "title" => Value::String(string(v)?),
            "subtitle" | "description" => text_or_null(v)?,
            "status" => {
                let s = string(v)?;
                STATUSES.contains(&s.as_str()).then_some(Value::String(s))?
            }
            "handle" => {
                let h = string(v)?;
                valid_handle(&h).then_some(Value::String(h))?
            }
            k if UPDATE_TEXT.contains(&k) => text_or_null(v)?,
            k if DIMENSIONS.contains(&k) => dimension(v)?,
            "type_id" | "collection_id" => match nullable(v)? {
                None => Value::Null,
                Some(id) => is_id(&id).then_some(Value::String(id))?,
            },
            "is_giftcard" | "discountable" => Value::Bool(v.as_bool()?),
            "metadata" => match v {
                Value::Null => Value::Null,
                Value::Object(m) if !m.is_empty() && storable(v) => v.clone(),
                _ => return None,
            },
            "tags" => {
                c.tags = Some(id_list(v)?);
                continue;
            }
            "categories" => {
                c.categories = Some(id_list(v)?);
                continue;
            }
            "sales_channels" => {
                c.sales_channels = Some(id_list(v)?);
                continue;
            }
            "shipping_profile_id" => {
                c.shipping_profile = Some(match nullable(v)? {
                    None => None,
                    Some(id) => Some(is_id(&id).then_some(id)?),
                });
                continue;
            }
            "images" => {
                let mut list = Vec::new();
                let mut ids = HashSet::new();
                for e in v.as_array()? {
                    let Value::Object(m) = e else { return None };
                    let url = string(m.get("url")?)?;
                    let id = match m.get("id") {
                        None => None,
                        Some(id) => {
                            let id = string(id)?;
                            (is_id(&id) && ids.insert(id.clone())).then_some(id)
                        }
                    };
                    if m.len() != 1 + usize::from(id.is_some()) {
                        return None;
                    }
                    list.push((id, url));
                }
                c.images = Some(list);
                continue;
            }
            _ => return None,
        };
        c.columns.insert(k.clone(), value);
    }
    (!body.is_empty()).then_some(c)
}

/// `updateProductsWorkflow` with the route's selector, for what [`product_change`] reads. The
/// product exists and is live (the route checked it). `Ok(None)` (nothing written) for anything
/// left to Medusa.
pub(super) async fn update_product(
    state: &Shared,
    events: &Events,
    body: &Map<String, Value>,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(mut change) = product_change(body) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "select to_jsonb(p) from product p where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Value::Object(current)) = row else {
        return Ok(None);
    };
    let mut published = Published::new();
    let at = now();

    // The product's columns.
    if change.columns.get("is_giftcard") == Some(&Value::Bool(true)) {
        change
            .columns
            .insert("discountable".into(), Value::Bool(false));
    }
    if let Some(m) = change.columns.get("metadata").cloned() {
        let stored = current.get("metadata").cloned().unwrap_or(Value::Null);
        let Some(merged) = merged_metadata(&stored, &m) else {
            return Ok(None);
        };
        change.columns.insert("metadata".into(), merged);
    }
    let row_changes = change
        .columns
        .iter()
        .any(|(k, v)| !same(current.get(k).unwrap_or(&Value::Null), v));
    if !change.columns.is_empty() && !row_changes {
        return Ok(None);
    }
    for (key, table) in [
        ("type_id", "product_type"),
        ("collection_id", "product_collection"),
    ] {
        if let Some(Value::String(t)) = change.columns.get(key)
            && !live_ids(&mut tx, table, std::slice::from_ref(t)).await?
        {
            return Ok(None);
        }
    }
    if let Some(Value::String(h)) = change.columns.get("handle") {
        let taken: bool = sqlx::query_scalar(
            "select exists(select 1 from product where deleted_at is null and handle = $1 \
             and id <> $2)",
        )
        .bind(h)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Ok(None);
        }
    }

    // Tags and categories: the pivots replaced; the ones loaded before with metadata rewritten.
    let mut any_write = row_changes;
    for (kind, wanted) in [
        (Kind::Tag, &change.tags),
        (Kind::Category, &change.categories),
    ] {
        let Some(wanted) = wanted else { continue };
        if !live_ids(&mut tx, kind.table(), wanted).await? {
            return Ok(None);
        }
        let (pivot, column) = kind.pivot();
        let before: Vec<String> = sqlx::query_scalar(&format!(
            "select {column} from {pivot} where product_id = $1 order by {column}"
        ))
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let loaded = with_metadata(&mut tx, kind, &before).await?;
        let unchanged = before.len() == wanted.len() && wanted.iter().all(|w| before.contains(w));
        if loaded.len() > 1 || (unchanged && !loaded.is_empty()) {
            return Ok(None);
        }
        for gone in before.iter().filter(|b| !wanted.contains(b)) {
            sqlx::query(&format!(
                "delete from {pivot} where product_id = $1 and {column} = $2"
            ))
            .bind(id)
            .bind(gone)
            .execute(&mut *tx)
            .await?;
        }
        for new in wanted.iter().filter(|w| !before.contains(w)) {
            sqlx::query(&format!(
                "insert into {pivot} (product_id, {column}) values ($1, $2)"
            ))
            .bind(id)
            .bind(new)
            .execute(&mut *tx)
            .await?;
        }
        rewrite_with_metadata(&mut tx, &mut published, kind, &loaded).await?;
    }

    // Images.
    if let Some(images) = &change.images {
        let stored: Vec<(String, String, Option<i32>, bool, bool)> = sqlx::query_as(
            "select i.id, i.url, i.rank, i.metadata is not null, \
               exists(select 1 from product_variant_product_image v where v.image_id = i.id) \
             from image i where i.product_id = $1 and i.deleted_at is null order by i.rank, i.id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        if stored.iter().any(|s| s.3 || s.4) {
            return Ok(None);
        }
        let mut changed = false;
        let mut created = Vec::new();
        for (rank, (given, url)) in images.iter().enumerate() {
            match given {
                Some(image_id) => {
                    let Some(s) = stored.iter().find(|s| s.0 == *image_id) else {
                        return Ok(None);
                    };
                    if s.1 != *url || s.2 != Some(rank as i32) {
                        sqlx::query(
                            "update image set url = $2, rank = $3, updated_at = $4 where id = $1",
                        )
                        .bind(image_id)
                        .bind(url)
                        .bind(rank as i32)
                        .bind(at)
                        .execute(&mut *tx)
                        .await?;
                        published.module(
                            "product.product-image.updated",
                            "product",
                            "product_image",
                            "updated",
                            image_id,
                        );
                        changed = true;
                    }
                }
                None => {
                    let image_id = new_id("img");
                    insert_image(&mut tx, &image_id, id, url, rank, at).await?;
                    created.push(image_id);
                }
            }
        }
        for image_id in &created {
            published.module(
                "product.product-image.created",
                "product",
                "product_image",
                "created",
                image_id,
            );
        }
        for s in &stored {
            if images
                .iter()
                .any(|(g, _)| g.as_deref() == Some(s.0.as_str()))
            {
                continue;
            }
            sqlx::query("delete from image where id = $1")
                .bind(&s.0)
                .execute(&mut *tx)
                .await?;
            published.module(
                "product.product-image.deleted",
                "product",
                "product_image",
                "deleted",
                &s.0,
            );
            changed = true;
        }
        if !changed && created.is_empty() {
            return Ok(None);
        }
        any_write = true;
    }

    // The product row.
    if row_changes {
        set_columns(&mut tx, "product", id, &change.columns, Some(at)).await?;
        published.module(
            "product.product.updated",
            "product",
            "product",
            "updated",
            id,
        );
    }

    // Links: dismiss the live ones, then create (upsert) the new ones.
    if let Some(channels) = &change.sales_channels {
        if !relink(
            &mut tx,
            &mut published,
            Link::SALES_CHANNEL,
            id,
            channels,
            at,
        )
        .await?
        {
            return Ok(None);
        }
        any_write = true;
    }
    if let Some(profile) = &change.shipping_profile {
        let wanted: Vec<String> = profile.iter().cloned().collect();
        if !relink(
            &mut tx,
            &mut published,
            Link::SHIPPING_PROFILE,
            id,
            &wanted,
            at,
        )
        .await?
        {
            return Ok(None);
        }
        any_write = true;
    }
    let only_lists = change.columns.is_empty()
        && change.images.is_none()
        && change.sales_channels.is_none()
        && change.shipping_profile.is_none();
    if !any_write && !only_lists {
        return Ok(None);
    }
    tx.commit().await?;
    published.workflow("product.updated", id);
    published.emit(events, "product updated").await;
    answer(state, id, node).await
}

/// A product link table, as the link module writes it.
struct Link {
    table: &'static str,
    column: &'static str,
    prefix: &'static str,
    event: (&'static str, &'static str, &'static str),
}

impl Link {
    const SALES_CHANNEL: Link = Link {
        table: "product_sales_channel",
        column: "sales_channel_id",
        prefix: "prodsc",
        event: SALES_CHANNEL_LINK,
    };
    const SHIPPING_PROFILE: Link = Link {
        table: "product_shipping_profile",
        column: "shipping_profile_id",
        prefix: "prodsp",
        event: SHIPPING_PROFILE_LINK,
    };
}

/// `dismissRemoteLinkStep` of the product's live links (exactly one, else `false` and nothing
/// written), then `createRemoteLinkStep` of `wanted`: the link module's upsert on the pair (a new
/// id, `deleted_at` cleared, the dates kept) or a new row.
async fn relink(
    tx: &mut PgConnection,
    published: &mut Published,
    link: Link,
    product_id: &str,
    wanted: &[String],
    at: chrono::DateTime<chrono::Utc>,
) -> Result<bool, sqlx::Error> {
    let live: Vec<String> = sqlx::query_scalar(&format!(
        "select id from {} where product_id = $1 and deleted_at is null",
        link.table
    ))
    .bind(product_id)
    .fetch_all(&mut *tx)
    .await?;
    if live.len() != 1 {
        return Ok(false);
    }
    sqlx::query(&format!(
        "update {} set deleted_at = $2, updated_at = $2 where id = $1",
        link.table
    ))
    .bind(&live[0])
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let (attached, source, object) = link.event;
    let detached: &'static str = if link.prefix == "prodsc" {
        "LinkProductSalesChannel.detached"
    } else {
        "LinkProductShippingProfile.detached"
    };
    published.module_rows(detached, source, object, "detached", &live);
    let mut created = Vec::new();
    for other in wanted {
        let new = new_id(link.prefix);
        let revived = sqlx::query(&format!(
            "update {} set id = $3, deleted_at = null where product_id = $1 and {} = $2",
            link.table, link.column
        ))
        .bind(product_id)
        .bind(other)
        .bind(&new)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if revived == 0 {
            sqlx::query(&format!(
                "insert into {} (id, product_id, {}) values ($1, $2, $3)",
                link.table, link.column
            ))
            .bind(&new)
            .bind(product_id)
            .bind(other)
            .execute(&mut *tx)
            .await?;
        }
        created.push(new);
    }
    published.module_rows(attached, source, object, "attached", &created);
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Updating a variant

const VARIANT_UPDATE_TEXT: [&str; 9] = [
    "title",
    "ean",
    "upc",
    "barcode",
    "hs_code",
    "mid_code",
    "thumbnail",
    "origin_country",
    "material",
];

/// A price of the update: `(id, currency_code, amount)`.
type NewPrice = (Option<String>, Option<String>, String);

fn price_entry(v: &Value) -> Option<NewPrice> {
    let Value::Object(m) = v else { return None };
    let mut id = None;
    let mut currency = None;
    let mut amount = None;
    for (k, v) in m {
        match k.as_str() {
            "id" => id = Some(string(v)?).filter(|i| is_id(i)),
            "currency_code" => {
                let c = string(v)?;
                (c.len() == 3 && c.bytes().all(|b| b.is_ascii_lowercase())).then_some(())?;
                currency = Some(c);
            }
            "amount" => amount = Some(amount_text(v)?),
            _ => return None,
        }
    }
    let amount = amount?;
    if id.is_none() {
        currency.as_ref()?;
    }
    if m.contains_key("id") && id.is_none() {
        return None;
    }
    Some((id, currency, amount))
}

/// `updateProductVariantsWorkflow` with the route's selector `{ id, product_id }`, for a body
/// other than a lone `title` ([`super::product_writes`]). `Ok(None)` (nothing written) for
/// anything left to Medusa.
pub(super) async fn update_variant(
    state: &Shared,
    events: &Events,
    body: &Map<String, Value>,
    product_id: &str,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let Some((mut columns, manage, prices)) = variant_change(body) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<Value> = sqlx::query_scalar(
        "select to_jsonb(v) from product_variant v join product p on p.id = v.product_id \
         where v.id = $1 and v.product_id = $2 and v.deleted_at is null and p.deleted_at is null \
         for update of v",
    )
    .bind(id)
    .bind(product_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Value::Object(current)) = row else {
        return Ok(None);
    };
    if let Some(m) = columns.get("metadata").cloned() {
        let stored = current.get("metadata").cloned().unwrap_or(Value::Null);
        let Some(merged) = merged_metadata(&stored, &m) else {
            return Ok(None);
        };
        columns.insert("metadata".into(), merged);
    }
    let changed: Vec<String> = columns
        .iter()
        .filter(|(k, v)| !same(current.get(*k).unwrap_or(&Value::Null), v))
        .map(|(k, _)| k.clone())
        .collect();
    // The unique codes a change sets must be free.
    for code in ["sku", "ean", "upc", "barcode"] {
        if let Some(Value::String(value)) = columns.get(code)
            && changed.iter().any(|c| c == code)
        {
            let taken: bool = sqlx::query_scalar(&format!(
                "select exists(select 1 from product_variant where deleted_at is null \
                 and {code} = $1 and id <> $2)"
            ))
            .bind(value)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if taken {
                return Ok(None);
            }
        }
    }
    let mut after = current.clone();
    for (k, v) in &columns {
        after.insert(k.clone(), v.clone());
    }

    // `manage_inventory`: dismiss the variant's inventory link, or give it a default item.
    let links: Vec<String> = sqlx::query_scalar(
        "select id from product_variant_inventory_item where variant_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    if links.len() > 1 && manage.is_some() {
        return Ok(None);
    }
    let dismiss = manage == Some(false) && !links.is_empty();
    let create_item = manage == Some(true) && links.is_empty();
    if changed.is_empty() && prices.is_none() && !dismiss && !create_item {
        return Ok(None);
    }
    if create_item && !item_possible(&mut tx, &after).await? {
        return Ok(None);
    }

    // Prices: the price set's plain prices replaced.
    let price_plan = match &prices {
        Some(list) => match plan_prices(&mut tx, id, list).await? {
            Some(plan) => Some(plan),
            None => return Ok(None),
        },
        None => None,
    };

    let mut published = Published::new();
    let at = now();
    set_columns(&mut tx, "product_variant", id, &columns, Some(at)).await?;
    published.module(
        "product.product-variant.updated",
        "product",
        "product_variant",
        "updated",
        id,
    );
    if dismiss {
        sqlx::query(
            "update product_variant_inventory_item set deleted_at = $2, updated_at = $2 \
             where id = $1",
        )
        .bind(&links[0])
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module_rows(
            "LinkProductVariantInventoryItem.detached",
            INVENTORY_LINK.1,
            INVENTORY_LINK.2,
            "detached",
            &links,
        );
    }
    if create_item {
        default_item(&mut tx, &mut published, id, &after).await?;
    }
    if let Some(plan) = price_plan {
        write_prices(&mut tx, &mut published, plan).await?;
    }
    tx.commit().await?;
    published.workflow("product-variant.updated", id);
    published.emit(events, "variant updated").await;
    answer(state, product_id, node).await
}

/// The variant update's columns, its `manage_inventory` and its prices; `None` for a key or
/// value left to Medusa.
#[allow(clippy::type_complexity)]
fn variant_change(
    body: &Map<String, Value>,
) -> Option<(Map<String, Value>, Option<bool>, Option<Vec<NewPrice>>)> {
    let mut columns = Map::new();
    let mut manage = None;
    let mut prices = None;
    for (k, v) in body {
        let value = match k.as_str() {
            "sku" => match text_or_null(v)? {
                Value::String(s) if s.is_empty() => return None,
                x => x,
            },
            k if VARIANT_UPDATE_TEXT.contains(&k) => {
                let x = text_or_null(v)?;
                if k == "title" && x.is_null() {
                    return None;
                }
                x
            }
            k if DIMENSIONS.contains(&k) => dimension(v)?,
            "allow_backorder" => Value::Bool(v.as_bool()?),
            "manage_inventory" => {
                manage = Some(v.as_bool()?);
                Value::Bool(v.as_bool()?)
            }
            "metadata" => match v {
                Value::Null => Value::Null,
                Value::Object(m) if !m.is_empty() && storable(v) => v.clone(),
                _ => return None,
            },
            "prices" => {
                prices = Some(
                    v.as_array()?
                        .iter()
                        .map(price_entry)
                        .collect::<Option<Vec<NewPrice>>>()?,
                );
                continue;
            }
            _ => return None,
        };
        columns.insert(k.clone(), value);
    }
    (!body.is_empty()).then_some((columns, manage, prices))
}

/// Whether `createDefaultInventoryItem` of the updated variant can be written as Medusa writes it:
/// its SKU free among live items, its dimensions whole numbers (the item's columns are integers).
async fn item_possible(
    tx: &mut PgConnection,
    variant: &Map<String, Value>,
) -> Result<bool, sqlx::Error> {
    let whole = DIMENSIONS.iter().all(|d| match variant.get(*d) {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n
            .as_f64()
            .is_some_and(|f| f.fract() == 0.0 && f.abs() <= 1e6),
        _ => false,
    });
    if !whole {
        return Ok(false);
    }
    if let Some(Value::String(sku)) = variant.get("sku") {
        let taken: bool = sqlx::query_scalar(
            "select exists(select 1 from inventory_item where deleted_at is null and sku = $1)",
        )
        .bind(sku)
        .fetch_one(&mut *tx)
        .await?;
        return Ok(!taken);
    }
    Ok(true)
}

/// `createProductVariantsDefaultInventoryStep` for one variant: the item (module event only) and
/// its link (`required_quantity` 1).
async fn default_item(
    tx: &mut PgConnection,
    published: &mut Published,
    variant_id: &str,
    variant: &Map<String, Value>,
) -> Result<(), sqlx::Error> {
    let item_id = new_id("iitem");
    let title = variant.get("title").cloned().unwrap_or(Value::Null);
    let mut item = Map::new();
    for key in ITEM_COPIES.iter().chain(&["sku"]) {
        item.insert(
            (*key).to_owned(),
            variant.get(*key).cloned().unwrap_or(Value::Null),
        );
    }
    item.insert("title".into(), title.clone());
    item.insert("description".into(), title);
    sqlx::query(
        "insert into inventory_item (id, requires_shipping, created_at, updated_at) \
         values ($1, true, $2, $2)",
    )
    .bind(&item_id)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    set_columns(tx, "inventory_item", &item_id, &item, None).await?;
    published.module(
        "inventory.inventory-item.created",
        "inventory",
        "inventory_item",
        "created",
        &item_id,
    );
    let link = new_id("pvitem");
    sqlx::query(
        "insert into product_variant_inventory_item \
           (id, variant_id, inventory_item_id, required_quantity) values ($1, $2, $3, 1)",
    )
    .bind(&link)
    .bind(variant_id)
    .bind(&item_id)
    .execute(&mut *tx)
    .await?;
    published.module_rows(
        INVENTORY_LINK.0,
        INVENTORY_LINK.1,
        INVENTORY_LINK.2,
        "attached",
        &[link],
    );
    Ok(())
}

/// What `updatePriceSets` does with the given prices on the variant's price set.
struct PricePlan {
    set_id: String,
    /// `(price id, currency, amount)`.
    update: Vec<(String, String, String)>,
    create: Vec<(String, String)>,
    delete: Vec<String>,
}

/// The plan for the variant's one live price set, whose prices are all plain (no rules, no
/// quantities, no price list); `None` otherwise, when a price named by id does not change, or
/// when more than one price is updated or deleted (the module's event order is not checked).
async fn plan_prices(
    tx: &mut PgConnection,
    variant_id: &str,
    list: &[NewPrice],
) -> Result<Option<PricePlan>, sqlx::Error> {
    let sets: Vec<String> = sqlx::query_scalar(
        "select l.price_set_id from product_variant_price_set l \
         join price_set s on s.id = l.price_set_id and s.deleted_at is null \
         where l.variant_id = $1 and l.deleted_at is null",
    )
    .bind(variant_id)
    .fetch_all(&mut *tx)
    .await?;
    let [set_id] = sets.as_slice() else {
        return Ok(None);
    };
    let stored: Vec<(String, String, String, bool)> = sqlx::query_as(
        "select id, currency_code, amount::text, \
           price_list_id is null and rules_count = 0 and min_quantity is null \
           and max_quantity is null \
         from price where price_set_id = $1 and deleted_at is null order by id",
    )
    .bind(set_id)
    .fetch_all(&mut *tx)
    .await?;
    if stored.iter().any(|s| !s.3) {
        return Ok(None);
    }
    let mut plan = PricePlan {
        set_id: set_id.clone(),
        update: Vec::new(),
        create: Vec::new(),
        delete: Vec::new(),
    };
    let mut currencies = HashSet::new();
    let mut named = HashSet::new();
    for (price_id, currency, amount) in list {
        match price_id {
            Some(pid) => {
                let Some(s) = stored.iter().find(|s| s.0 == *pid) else {
                    return Ok(None);
                };
                if !named.insert(pid.clone()) {
                    return Ok(None);
                }
                let currency = currency.clone().unwrap_or_else(|| s.1.clone());
                let same_amount = s.2.parse::<f64>().ok() == amount.parse::<f64>().ok();
                if (currency == s.1 && same_amount) || !currencies.insert(currency.clone()) {
                    return Ok(None);
                }
                plan.update.push((pid.clone(), currency, amount.clone()));
            }
            None => {
                let Some(currency) = currency else {
                    return Ok(None);
                };
                if !currencies.insert(currency.clone()) {
                    return Ok(None);
                }
                plan.create.push((currency.clone(), amount.clone()));
            }
        }
    }
    plan.delete = stored
        .iter()
        .filter(|s| !named.contains(&s.0))
        .map(|s| s.0.clone())
        .collect();
    if plan.delete.len() > 1 || plan.update.len() > 1 {
        return Ok(None);
    }
    Ok(Some(plan))
}

async fn write_prices(
    tx: &mut PgConnection,
    published: &mut Published,
    plan: PricePlan,
) -> Result<(), sqlx::Error> {
    let at = now();
    for price_id in &plan.delete {
        sqlx::query("delete from price where id = $1")
            .bind(price_id)
            .execute(&mut *tx)
            .await?;
        published.module(
            "pricing.price.deleted",
            "pricing",
            "price",
            "deleted",
            price_id,
        );
    }
    for (currency, amount) in &plan.create {
        let price_id = new_id("price");
        sqlx::query(
            "insert into price (id, price_set_id, currency_code, raw_amount, rules_count, \
               amount, created_at, updated_at) \
             values ($1, $2, $3, $4, 0, $5::numeric, $6, $6)",
        )
        .bind(&price_id)
        .bind(&plan.set_id)
        .bind(currency)
        .bind(json!({ "value": amount, "precision": 20 }))
        .bind(amount)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "pricing.price.created",
            "pricing",
            "price",
            "created",
            &price_id,
        );
    }
    for (price_id, currency, amount) in &plan.update {
        sqlx::query(
            "update price set currency_code = $2, amount = $3::numeric, raw_amount = $4, \
               updated_at = $5 where id = $1",
        )
        .bind(price_id)
        .bind(currency)
        .bind(amount)
        .bind(json!({ "value": amount, "precision": 20 }))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "pricing.price.updated",
            "pricing",
            "price",
            "updated",
            price_id,
        );
    }
    Ok(())
}
