//! The rest of the Admin API's product routes (import and export aside), as Medusa 2.23 answers
//! them: deleting a product, the batch routes, a variant's inventory item links and the variant
//! image pivots (`@medusajs/medusa/dist/api/admin/products/...`, `deleteProductsWorkflow`,
//! `batchProductsWorkflow`, `batchProductVariantsWorkflow`, `updateLinksWorkflow`,
//! `dismissLinksWorkflow`, `batchLinksWorkflow`, `batchImageVariantsWorkflow`,
//! `batchVariantImagesWorkflow`). See `rust/research/admin-product-batches.md`.
//!
//! - `DELETE /admin/products/:id` and the batch's `delete`: a live product with at most one live
//!   variant (a link step publishes one event for all its rows, `{ id: [...] }`, in the physical
//!   order its soft delete returns them), at most one live sales channel and shipping profile
//!   link and no soft deleted one, no tag, category or soft deleted image or pivot. Its links are
//!   dismissed (`Link...detached`), the product soft deleted, the cascade soft deletes its images
//!   (`product.product-image.deleted`) and its live variant as a variant delete does
//!   ([`super::variant_writes::delete_variant_rows`]); its already deleted variants get a new
//!   `updated_at` and `deleted_at` and `product.product-variant.updated`. Each exclusive option
//!   goes with its values and pivots (`deleteProductOptionsWorkflow`: only `product-option.deleted`);
//!   options shared with other products stay. Then `inventory-item.deleted`, `product.deleted`. An
//!   unknown or deleted product (with no live link or variant left) writes nothing and still
//!   publishes `product.deleted`.
//! - `POST /admin/products/batch`: nothing, one creation (the rows and events of `POST
//!   /admin/products`), one update of the columns `POST /admin/products/:id` takes (the row and
//!   only the workflow's `product.updated`: a list update publishes no module event) or one
//!   delete. Answered `{ created, updated, deleted: { ids, object: "product", deleted } }`, the
//!   products read as `GET /admin/products/:id` reads them.
//! - `POST /admin/products/:id/variants/batch`: nothing, one variant added, one variant's `title`
//!   updated, or one variant deleted, each as its own route does it; an id that is no live
//!   variant (unknown, or a deleted variant of this product) only publishes
//!   `product-variant.deleted`. Answered `{ created, updated, deleted: { ids, object: "variant",
//!   deleted } }`, the variants read as `GET /admin/products/:id/variants/:variant_id` reads them.
//! - `POST` and `DELETE /admin/products/:id/variants/:variant_id/inventory-items/:item_id`: the
//!   link's update is the link module's upsert, which writes a **new link id** and the quantity
//!   and keeps both dates (`Link...attached` with the new id); a missing or dismissed link is
//!   `404 Could not find all existing links from data`. The dismiss soft deletes a live link
//!   (`Link...detached`) and answers `{ id: <the workflow's input>, object:
//!   "variant-inventory-item-link", deleted: true, parent }`; `parent` is absent for an unknown
//!   variant. Neither route looks at the product in the path.
//! - `POST /admin/products/:id/variants/inventory-items/batch`: `create` upserts (a new link or a
//!   new id on an existing one, live or dismissed, `deleted_at` cleared, dates kept; Medusa checks
//!   neither the variant nor the item), `update` needs live links (else the 404 above when it is
//!   the only list), `delete` dismisses; one event per list, the rows in input order. Answered
//!   with the three lists as `buildBatchVariantInventoryData` wrote them.
//! - `POST /admin/products/:id/options/batch`: one option to add (a new global one, or a global
//!   option by id) and one global option to remove that no variant of the product uses
//!   ([`batch_options`]); always `product.updated`; answered with the product.
//! - `POST /admin/products/:id/images/:image_id/variants/batch` and
//!   `/:id/variants/:variant_id/images/batch`: pivot rows (`product_variant_product_image`)
//!   inserted for `add`, hard deleted for `remove`, then the workflow's `product-variant.updated`
//!   for each variant named; answered `{ added, removed }` as sent.
//!
//! Left to Medusa: a session cookie or any credential other than an admin bearer token; a query
//! other than `fields` (none at all on the link batch and image routes); every key or value the
//! routes this reuses leave to Medusa; batches with more than one entry (rows of one request in
//! one millisecond and parallel steps), several live links dismissed at once, an update that
//! changes nothing, a variant of another product, a quantity that is not a whole number, image
//! pivots that exist already or are soft deleted, removing an image from a variant that has a
//! thumbnail (the workflow may clear it), empty image batches, and every error but the link 404.

use super::catalog_writes::{Published, now, object_body, prelude, string};
use super::product_writes::{
    answer_node, product_input, product_update, update_product_row, write_product,
};
use super::products::{PRODUCT_VARIANT, parse_one, products, variant_tree, variants};
use super::variant_writes::{delete_variant_rows, prepare_variant};
use crate::store::{is_id, new_id, reply};
use crate::{Shared, auth_routes, fields::Node, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;
use std::collections::HashSet;

/// The variant–inventory item link, as the link module names its events' `source` and `object`.
const ITEM_LINK_SOURCE: &str = "ProductVariantInventoryInventoryItemLink";
const ITEM_LINK_OBJECT: &str = "LinkProductVariantInventoryItem";

fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "code": "unknown_error", "type": "unknown_error",
                 "message": "An unknown error occurred." }),
    )
}

/// An answer once the write is done: the request cannot be forwarded any more, so a value the
/// reader declines (it was checked before writing) is a 500.
fn written(value: Option<Value>) -> Option<Response> {
    Some(
        value
            .and_then(|v| reply(StatusCode::OK, v))
            .unwrap_or_else(unknown_error),
    )
}

/// Bodies a `DELETE` may carry: none.
fn empty(body: &[u8]) -> bool {
    body.iter().all(u8::is_ascii_whitespace)
}

/// The variant read as `refetchVariant` reads it: `Ok(None)` when the reader declines,
/// `Some(None)` when there is no live variant with this id.
async fn read_variant(
    state: &Shared,
    id: &str,
    node: &Node,
) -> Result<Option<Option<Value>>, sqlx::Error> {
    Ok(variants(&state.db, &[id.to_owned()], node)
        .await?
        .map(|mut v| v.pop()))
}

/// The product read as `GET /admin/products/:id` reads it, with the same two layers.
async fn read_product(
    state: &Shared,
    id: &str,
    node: &Node,
) -> Result<Option<Option<Value>>, sqlx::Error> {
    Ok(products(&state.db, &[id.to_owned()], node)
        .await?
        .map(|mut p| p.pop()))
}

/// A `required_quantity` as this port writes it: a whole number from 0 (`z.number()` takes
/// fractions and negatives too; those go to Medusa).
fn quantity(v: &Value) -> Option<i32> {
    i32::try_from(v.as_u64()?).ok()
}

// ---------------------------------------------------------------------------------------------
// Deleting a product

/// `DELETE /admin/products/:id`.
pub async fn delete(state: Shared, id: String, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "delete product", |state, parts, body| async move {
        if !is_id(&id) || !empty(&body) || parts.uri.query().is_some() {
            return Ok(None);
        }
        let Some(events) = prelude(&state, &parts).await else {
            return Ok(None);
        };
        if !delete_product(&state, events, &id).await? {
            return Ok(None);
        }
        Ok(reply(
            StatusCode::OK,
            json!({ "id": id, "object": "product", "deleted": true }),
        ))
    })
    .await
}

/// `deleteProductsWorkflow` for one product: its rows and events, committed and published. False
/// (nothing written) when the product holds a case left to Medusa.
async fn delete_product(
    state: &Shared,
    events: &crate::events::Events,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = state.db.begin().await?;
    let live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from product where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let mut published = Published::new();
    if live != Some(true) {
        // Unknown or already deleted: the steps find nothing, the workflow still publishes.
        let leftovers: bool = sqlx::query_scalar(
            "select exists(select 1 from product_variant where product_id = $1 \
                           and deleted_at is null) \
             or exists(select 1 from product_sales_channel where product_id = $1 \
                       and deleted_at is null) \
             or exists(select 1 from product_shipping_profile where product_id = $1 \
                       and deleted_at is null)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if leftovers {
            return Ok(false);
        }
        published.workflow("product.deleted", id);
        published.emit(events, "product deleted").await;
        return Ok(true);
    }
    let row = sqlx::query(
        "select \
           array(select v.id from product_variant v where v.product_id = $1 \
                 and v.deleted_at is null) as live_variants, \
           array(select v.id from product_variant v where v.product_id = $1 \
                 and v.deleted_at is not null order by v.id) as dead_variants, \
           array(select l.id from product_sales_channel l where l.product_id = $1 \
                 and l.deleted_at is null) as channel_links, \
           array(select l.id from product_shipping_profile l where l.product_id = $1 \
                 and l.deleted_at is null) as profile_links, \
           array(select i.id from image i where i.product_id = $1 \
                 and i.deleted_at is null order by i.id) as images, \
           (select count(*) from product_sales_channel l where l.product_id = $1 \
              and l.deleted_at is not null) \
           + (select count(*) from product_shipping_profile l where l.product_id = $1 \
              and l.deleted_at is not null) \
           + (select count(*) from image i where i.product_id = $1 and i.deleted_at is not null) \
           + (select count(*) from product_tags t where t.product_id = $1) \
           + (select count(*) from product_category_product c where c.product_id = $1) \
           + (select count(*) from product_variant_product_image x \
              join product_variant v on v.id = x.variant_id where v.product_id = $1) \
           + (select count(*) from product_variant_product_image x \
              join image i on i.id = x.image_id where i.product_id = $1) \
           + (select count(*) from product_product_option ppo where ppo.product_id = $1 \
              and (ppo.deleted_at is not null or exists(select 1 \
                from product_product_option_value ppov \
                where ppov.product_product_option_id = ppo.id \
                  and ppov.deleted_at is not null))) as unchecked",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let live_variants: Vec<String> = row.get("live_variants");
    let dead_variants: Vec<String> = row.get("dead_variants");
    let channel_links: Vec<String> = row.get("channel_links");
    let profile_links: Vec<String> = row.get("profile_links");
    let images: Vec<String> = row.get("images");
    let unchecked: i64 = row.get("unchecked");
    if unchecked > 0 || live_variants.len() > 1 || channel_links.len() > 1 || profile_links.len() > 1
    {
        return Ok(false);
    }
    // The exclusive options its live pivots hold, each only this product's, with no soft deleted
    // value or pivot (the option's cascade would rewrite them).
    let options = sqlx::query(
        "select o.id, \
           exists(select 1 from product_product_option x where x.product_option_id = o.id \
                  and x.product_id <> $1) \
           or exists(select 1 from product_option_value v where v.option_id = o.id \
                     and v.deleted_at is not null) as shared \
         from product_product_option ppo \
         join product_option o on o.id = ppo.product_option_id and o.deleted_at is null \
         where ppo.product_id = $1 and ppo.deleted_at is null and o.is_exclusive \
         order by o.id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    if options.iter().any(|r| r.get::<bool, _>("shared")) {
        return Ok(false);
    }
    let options: Vec<String> = options.iter().map(|r| r.get("id")).collect();

    // removeRemoteLinkStep on the product, then its soft delete and the cascade.
    let link_at = now();
    for (table, ids, name, source, object) in [
        (
            "product_sales_channel",
            &channel_links,
            "LinkProductSalesChannel.detached",
            "ProductProductSalesChannelSalesChannelLink",
            "LinkProductSalesChannel",
        ),
        (
            "product_shipping_profile",
            &profile_links,
            "LinkProductShippingProfile.detached",
            "ProductProductFulfillmentShippingProfileLink",
            "LinkProductShippingProfile",
        ),
    ] {
        sqlx::query(&format!(
            "update {table} set updated_at = $2, deleted_at = $2 where id = any($1)"
        ))
        .bind(ids)
        .bind(link_at)
        .execute(&mut *tx)
        .await?;
        published.module_rows(name, source, object, "detached", ids);
    }
    let mut deleted_item = None;
    if let Some(variant) = live_variants.first() {
        let Some(item) = delete_variant_rows(&mut tx, &mut published, id, variant).await? else {
            return Ok(false);
        };
        deleted_item = item;
    }
    let at = now();
    sqlx::query("update product set updated_at = $2, deleted_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    published.module("product.product.deleted", "product", "product", "deleted", id);
    sqlx::query("update image set updated_at = $2, deleted_at = $2 where id = any($1)")
        .bind(&images)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    for image in &images {
        published.module(
            "product.product-image.deleted",
            "product",
            "product_image",
            "deleted",
            image,
        );
    }
    sqlx::query("update product_variant set updated_at = $2, deleted_at = $2 where id = any($1)")
        .bind(&dead_variants)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    for variant in &dead_variants {
        published.module(
            "product.product-variant.updated",
            "product",
            "product_variant",
            "updated",
            variant,
        );
    }
    // deleteProductOptionsWorkflow on the exclusive options: their pivots, the options and every
    // value, with no module event.
    let option_at = now();
    sqlx::query(
        "update product_product_option_value set updated_at = $2, deleted_at = $2 \
         where product_product_option_id in (select id from product_product_option \
                                            where product_option_id = any($1))",
    )
    .bind(&options)
    .bind(option_at)
    .execute(&mut *tx)
    .await?;
    for table in ["product_product_option", "product_option"] {
        let key = if table == "product_option" { "id" } else { "product_option_id" };
        sqlx::query(&format!(
            "update {table} set updated_at = $2, deleted_at = $2 where {key} = any($1)"
        ))
        .bind(&options)
        .bind(option_at)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "update product_option_value set updated_at = $2, deleted_at = $3 where option_id = any($1)",
    )
    .bind(&options)
    .bind(now())
    .bind(option_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if let Some(item) = &deleted_item {
        published.workflow("inventory-item.deleted", item);
    }
    for option in &options {
        published.workflow("product-option.deleted", option);
    }
    published.workflow("product.deleted", id);
    published.emit(events, "product deleted").await;
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Batches of products and variants

/// The three lists of a `createBatchBody` body, each absent or an array; `None` for other keys.
fn batch_lists(body: &Map<String, Value>) -> Option<[&[Value]; 3]> {
    let mut lists: [&[Value]; 3] = [&[], &[], &[]];
    for (k, v) in body {
        let i = ["create", "update", "delete"]
            .iter()
            .position(|x| x == k)?;
        lists[i] = v.as_array()?.as_slice();
    }
    Some(lists)
}

/// `{ created, updated, deleted: { ids, object, deleted: true } }`.
fn batch_answer(created: Vec<Value>, updated: Vec<Value>, deleted: &[&str], object: &str) -> Value {
    json!({
        "created": created,
        "updated": updated,
        "deleted": { "ids": deleted, "object": object, "deleted": true },
    })
}

/// `POST /admin/products/batch`.
pub async fn products_batch(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "batch products", |state, parts, body| async move {
        batch_products(&state, &parts, &body).await
    })
    .await
}

async fn batch_products(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some([create, update, delete]) = batch_lists(&body) else {
        return Ok(None);
    };
    match (create, update, delete) {
        ([], [], []) => Ok(reply(
            StatusCode::OK,
            batch_answer(vec![], vec![], &[], "product"),
        )),
        ([p], [], []) => {
            let Some(p) = p.as_object().and_then(product_input) else {
                return Ok(None);
            };
            let Some(id) = write_product(state, events, &p).await? else {
                return Ok(None);
            };
            let created = read_product(state, &id, &node).await?.flatten();
            Ok(written(created.map(|p| batch_answer(vec![p], vec![], &[], "product"))))
        }
        ([], [u], []) => {
            let Some(u) = u.as_object() else {
                return Ok(None);
            };
            let Some(id) = u.get("id").and_then(string).filter(|id| is_id(id)) else {
                return Ok(None);
            };
            let mut columns = u.clone();
            columns.remove("id");
            let Some(update) = product_update(&columns) else {
                return Ok(None);
            };
            if !matches!(read_product(state, &id, &node).await?, Some(Some(_))) {
                return Ok(None);
            }
            if !update_product_row(state, &id, &update).await? {
                return Ok(None);
            }
            let mut published = Published::new();
            published.workflow("product.updated", &id);
            published.emit(events, "product updated").await;
            let updated = read_product(state, &id, &node).await?.flatten();
            Ok(written(updated.map(|p| batch_answer(vec![], vec![p], &[], "product"))))
        }
        ([], [], [d]) => {
            let Some(id) = string(d).filter(|id| is_id(id)) else {
                return Ok(None);
            };
            if !delete_product(state, events, &id).await? {
                return Ok(None);
            }
            Ok(reply(
                StatusCode::OK,
                batch_answer(vec![], vec![], &[&id], "product"),
            ))
        }
        _ => Ok(None),
    }
}

/// `POST /admin/products/:id/variants/batch`.
pub async fn variants_batch(
    State(state): State<Shared>,
    Path(product): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "batch variants", |state, parts, body| async move {
        batch_variants(&state, &parts, &body, &product).await
    })
    .await
}

async fn batch_variants(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    product: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(product) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = parse_one(parts.uri.query(), PRODUCT_VARIANT, variant_tree) else {
        return Ok(None);
    };
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some([create, update, delete]) = batch_lists(&body) else {
        return Ok(None);
    };
    match (create, update, delete) {
        ([], [], []) => Ok(reply(
            StatusCode::OK,
            batch_answer(vec![], vec![], &[], "variant"),
        )),
        ([v], [], []) => {
            let mut tx = state.db.begin().await?;
            let Some((variant, chosen)) = prepare_variant(&mut tx, product, v).await? else {
                return Ok(None);
            };
            let mut published = Published::new();
            let ids = super::product_writes::write_variants(
                &mut tx,
                &mut published,
                product,
                &[variant],
                &[chosen],
            )
            .await?;
            tx.commit().await?;
            for id in &ids {
                published.workflow("product-variant.created", id);
            }
            published.emit(events, "variant added").await;
            let created = read_variant(state, &ids[0], &node).await?.flatten();
            Ok(written(created.map(|v| batch_answer(vec![v], vec![], &[], "variant"))))
        }
        ([], [u], []) => {
            let Some((id, title)) = u.as_object().and_then(|u| {
                if u.len() != 2 {
                    return None;
                }
                let id = string(u.get("id")?)?;
                is_id(&id).then_some(())?;
                Some((id, string(u.get("title")?)?))
            }) else {
                return Ok(None);
            };
            if !matches!(read_variant(state, &id, &node).await?, Some(Some(_))) {
                return Ok(None);
            }
            let mut tx = state.db.begin().await?;
            let current: Option<String> = sqlx::query_scalar(
                "select v.title from product_variant v join product p on p.id = v.product_id \
                 where v.id = $1 and v.product_id = $2 and v.deleted_at is null \
                   and p.deleted_at is null for update of v",
            )
            .bind(&id)
            .bind(product)
            .fetch_optional(&mut *tx)
            .await?;
            if current.is_none_or(|t| t == title) {
                return Ok(None);
            }
            sqlx::query("update product_variant set title = $2, updated_at = $3 where id = $1")
                .bind(&id)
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
                &id,
            );
            published.workflow("product-variant.updated", &id);
            published.emit(events, "variant updated").await;
            let updated = read_variant(state, &id, &node).await?.flatten();
            Ok(written(updated.map(|v| batch_answer(vec![], vec![v], &[], "variant"))))
        }
        ([], [], [d]) => {
            let Some(id) = string(d).filter(|id| is_id(id)) else {
                return Ok(None);
            };
            let mut tx = state.db.begin().await?;
            let found: Option<(String, bool)> = sqlx::query_as(
                "select product_id, deleted_at is null from product_variant where id = $1 \
                 for update",
            )
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
            let mut published = Published::new();
            match found {
                // Unknown, or already deleted: the steps find nothing to write.
                None => {}
                Some((owner, false)) if owner == product => {}
                Some((owner, true)) if owner == product => {
                    let Some(item) =
                        delete_variant_rows(&mut tx, &mut published, product, &id).await?
                    else {
                        return Ok(None);
                    };
                    if let Some(item) = &item {
                        published.workflow("inventory-item.deleted", item);
                    }
                }
                Some(_) => return Ok(None),
            }
            tx.commit().await?;
            published.workflow("product-variant.deleted", &id);
            published.emit(events, "variant deleted").await;
            Ok(reply(
                StatusCode::OK,
                batch_answer(vec![], vec![], &[&id], "variant"),
            ))
        }
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------------
// A variant's inventory item links

/// `/admin/products/:id/variants/:variant_id/inventory-items/:inventory_item_id`: the update
/// (`POST`) and the dismiss (`DELETE`).
pub async fn inventory_item_link(
    State(state): State<Shared>,
    Path((product, variant, item)): Path<(String, String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::POST {
        return auth_routes::with_body(state, req, "update variant link", |state, parts, body| {
            async move { update_link(&state, &parts, &body, &product, &variant, &item).await }
        })
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(state, req, "dismiss variant link", |state, parts, body| {
            async move { dismiss_link(&state, &parts, &body, &product, &variant, &item).await }
        })
        .await;
    }
    state.upstream.forward(req).await
}

fn link_not_found() -> Response {
    medusa_http::not_found("Could not find all existing links from data".to_owned())
}

/// `updateLinksWorkflow` with one link, then `refetchVariant`.
async fn update_link(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    product: &str,
    variant: &str,
    item: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(product) || !is_id(variant) || !is_id(item) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = parse_one(parts.uri.query(), PRODUCT_VARIANT, variant_tree) else {
        return Ok(None);
    };
    let Some(q) = object_body(parts, body).and_then(|b| match (b.len(), b.get("required_quantity")) {
        (1, Some(q)) => quantity(q),
        _ => None,
    }) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from product_variant_inventory_item where variant_id = $1 \
           and inventory_item_id = $2 and deleted_at is null)",
    )
    .bind(variant)
    .bind(item)
    .fetch_one(&mut *tx)
    .await?;
    if !live {
        return Ok(Some(link_not_found()));
    }
    if !matches!(read_variant(state, variant, &node).await?, Some(Some(_))) {
        return Ok(None);
    }
    let link = new_id("pvitem");
    sqlx::query(
        "update product_variant_inventory_item set id = $3, required_quantity = $4 \
         where variant_id = $1 and inventory_item_id = $2",
    )
    .bind(variant)
    .bind(item)
    .bind(&link)
    .bind(q)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "LinkProductVariantInventoryItem.attached",
        ITEM_LINK_SOURCE,
        ITEM_LINK_OBJECT,
        "attached",
        &link,
    );
    published.emit(events, "variant link updated").await;
    let found = read_variant(state, variant, &node).await?.flatten();
    Ok(written(found.map(|v| json!({ "variant": v }))))
}

/// The link's two keys, as `buildBatchVariantInventoryData` and the dismiss route write them.
fn link_keys(variant: &str, item: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("product".to_owned(), json!({ "variant_id": variant }));
    m.insert("inventory".to_owned(), json!({ "inventory_item_id": item }));
    m
}

/// `dismissLinksWorkflow` with one link, then `refetchVariant` as the answer's `parent`.
async fn dismiss_link(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    product: &str,
    variant: &str,
    item: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(product) || !is_id(variant) || !is_id(item) || !empty(body) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = parse_one(parts.uri.query(), PRODUCT_VARIANT, variant_tree) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let variant_live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from product_variant where id = $1")
            .bind(variant)
            .fetch_optional(&mut *tx)
            .await?;
    // A deleted variant would be no parent either; not checked.
    if variant_live == Some(false) {
        return Ok(None);
    }
    if variant_live == Some(true)
        && !matches!(read_variant(state, variant, &node).await?, Some(Some(_)))
    {
        return Ok(None);
    }
    let link: Option<String> = sqlx::query_scalar(
        "select id from product_variant_inventory_item where variant_id = $1 \
           and inventory_item_id = $2 and deleted_at is null for update",
    )
    .bind(variant)
    .bind(item)
    .fetch_optional(&mut *tx)
    .await?;
    let mut published = Published::new();
    if let Some(link) = &link {
        sqlx::query(
            "update product_variant_inventory_item set updated_at = $2, deleted_at = $2 \
             where id = $1",
        )
        .bind(link)
        .bind(now())
        .execute(&mut *tx)
        .await?;
        published.module(
            "LinkProductVariantInventoryItem.detached",
            ITEM_LINK_SOURCE,
            ITEM_LINK_OBJECT,
            "detached",
            link,
        );
    }
    tx.commit().await?;
    published.emit(events, "variant link dismissed").await;
    let mut answer = Map::new();
    answer.insert("id".to_owned(), Value::Object(link_keys(variant, item)));
    answer.insert("object".to_owned(), json!("variant-inventory-item-link"));
    answer.insert("deleted".to_owned(), json!(true));
    if variant_live == Some(true) {
        let Some(parent) = read_variant(state, variant, &node).await?.flatten() else {
            return Ok(Some(unknown_error()));
        };
        answer.insert("parent".to_owned(), parent);
    }
    Ok(written(Some(Value::Object(answer))))
}

/// One entry of a link batch: the pair and, for creations and updates, the quantity.
struct LinkEntry {
    variant: String,
    item: String,
    quantity: Option<i32>,
}

impl LinkEntry {
    fn parse(v: &Value, with_quantity: bool) -> Option<LinkEntry> {
        let m = v.as_object()?;
        if m.len() != 2 + usize::from(with_quantity) {
            return None;
        }
        let variant = string(m.get("variant_id")?)?;
        let item = string(m.get("inventory_item_id")?)?;
        (is_id(&variant) && is_id(&item)).then_some(())?;
        let quantity = if with_quantity {
            Some(quantity(m.get("required_quantity")?)?)
        } else {
            None
        };
        Some(LinkEntry {
            variant,
            item,
            quantity,
        })
    }

    /// As `buildBatchVariantInventoryData` writes it.
    fn echo(&self) -> Value {
        let mut m = link_keys(&self.variant, &self.item);
        if let Some(q) = self.quantity {
            m.insert("data".to_owned(), json!({ "required_quantity": q }));
        }
        Value::Object(m)
    }
}

/// `POST /admin/products/:id/variants/inventory-items/batch`.
pub async fn inventory_items_batch(
    State(state): State<Shared>,
    Path(product): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "batch variant links", |state, parts, body| async move {
        batch_links(&state, &parts, &body, &product).await
    })
    .await
}

/// `batchLinksWorkflow`: the create, update and dismiss steps run in parallel on distinct pairs.
async fn batch_links(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    product: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(product) || parts.uri.query().is_some() {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let Some([create, update, delete]) = batch_lists(&body) else {
        return Ok(None);
    };
    let parse = |list: &[Value], q: bool| -> Option<Vec<LinkEntry>> {
        list.iter().map(|v| LinkEntry::parse(v, q)).collect()
    };
    let (Some(create), Some(update), Some(delete)) =
        (parse(create, true), parse(update, true), parse(delete, false))
    else {
        return Ok(None);
    };
    let pairs: HashSet<(&str, &str)> = create
        .iter()
        .chain(&update)
        .chain(&delete)
        .map(|e| (e.variant.as_str(), e.item.as_str()))
        .collect();
    if pairs.len() != create.len() + update.len() + delete.len() {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    // The state of every pair named: no row, a live link or a dismissed one.
    let mut live = Vec::new();
    for e in create.iter().chain(&update).chain(&delete) {
        let row: Option<bool> = sqlx::query_scalar(
            "select deleted_at is null from product_variant_inventory_item \
             where variant_id = $1 and inventory_item_id = $2 for update",
        )
        .bind(&e.variant)
        .bind(&e.item)
        .fetch_optional(&mut *tx)
        .await?;
        live.push(row);
    }
    let (create_state, rest) = live.split_at(create.len());
    let (update_state, delete_state) = rest.split_at(update.len());
    if update_state.iter().any(|s| *s != Some(true)) {
        // The update step throws before writing; alone, nothing else runs.
        return Ok((create.is_empty() && delete.is_empty()).then(link_not_found));
    }
    if delete_state.iter().filter(|s| **s == Some(true)).count() > 1 {
        return Ok(None);
    }
    let mut published = Published::new();
    let mut created = Vec::new();
    for (e, s) in create.iter().zip(create_state) {
        let link = new_id("pvitem");
        if s.is_some() {
            sqlx::query(
                "update product_variant_inventory_item set id = $3, required_quantity = $4, \
                   deleted_at = null where variant_id = $1 and inventory_item_id = $2",
            )
        } else {
            sqlx::query(
                "insert into product_variant_inventory_item (variant_id, inventory_item_id, id, \
                   required_quantity) values ($1, $2, $3, $4)",
            )
        }
        .bind(&e.variant)
        .bind(&e.item)
        .bind(&link)
        .bind(e.quantity)
        .execute(&mut *tx)
        .await?;
        created.push(link);
    }
    let mut updated = Vec::new();
    for e in &update {
        let link = new_id("pvitem");
        sqlx::query(
            "update product_variant_inventory_item set id = $3, required_quantity = $4 \
             where variant_id = $1 and inventory_item_id = $2",
        )
        .bind(&e.variant)
        .bind(&e.item)
        .bind(&link)
        .bind(e.quantity)
        .execute(&mut *tx)
        .await?;
        updated.push(link);
    }
    let mut dismissed = Vec::new();
    for (e, s) in delete.iter().zip(delete_state) {
        if *s != Some(true) {
            continue;
        }
        let link: String = sqlx::query_scalar(
            "update product_variant_inventory_item set updated_at = $3, deleted_at = $3 \
             where variant_id = $1 and inventory_item_id = $2 returning id",
        )
        .bind(&e.variant)
        .bind(&e.item)
        .bind(now())
        .fetch_one(&mut *tx)
        .await?;
        dismissed.push(link);
    }
    tx.commit().await?;
    for (ids, action) in [(&created, "attached"), (&updated, "attached"), (&dismissed, "detached")]
    {
        let name = if action == "attached" {
            "LinkProductVariantInventoryItem.attached"
        } else {
            "LinkProductVariantInventoryItem.detached"
        };
        published.module_rows(name, ITEM_LINK_SOURCE, ITEM_LINK_OBJECT, action, ids);
    }
    published.emit(events, "variant links batch").await;
    let echo = |list: &[LinkEntry]| list.iter().map(LinkEntry::echo).collect::<Vec<_>>();
    Ok(reply(
        StatusCode::OK,
        json!({ "created": echo(&create), "updated": echo(&update), "deleted": echo(&delete) }),
    ))
}

// ---------------------------------------------------------------------------------------------
// A product's options

/// What `add` names: an existing option by id, or a new one (`{ title, values }`).
enum OptionToAdd {
    Existing(String),
    New { title: String, values: Vec<String> },
}

fn option_to_add(v: &Value) -> Option<OptionToAdd> {
    if let Some(id) = string(v) {
        return is_id(&id).then_some(OptionToAdd::Existing(id));
    }
    let m = v.as_object()?;
    if m.len() != 2 {
        return None;
    }
    let title = string(m.get("title")?)?;
    let values: Vec<String> = m
        .get("values")?
        .as_array()?
        .iter()
        .map(string)
        .collect::<Option<_>>()?;
    let distinct: HashSet<&String> = values.iter().collect();
    (!title.is_empty() && !values.is_empty() && distinct.len() == values.len())
        .then_some(OptionToAdd::New { title, values })
}

/// `POST /admin/products/:id/options/batch`.
pub async fn options_batch(
    State(state): State<Shared>,
    Path(product): Path<String>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "batch product options", |state, parts, body| async move {
        batch_options(&state, &parts, &body, &product).await
    })
    .await
}

/// `createAndLinkProductOptionsToProductWorkflow` with at most one option to add and one to
/// remove: a new option is created global (`createProductOptionsStep`: the option and its values,
/// their module events), an option is linked with every live value (`addProductOptionToProduct`:
/// the pivots and their module events), a global option no variant of the product uses is
/// unlinked (`removeProductOptionFromProduct`: the pivots hard deleted, their module events);
/// then `product.updated`, and the product read as `GET /admin/products/:id` reads it.
async fn batch_options(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    product: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(product) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let mut add: &[Value] = &[];
    let mut remove: &[Value] = &[];
    for (k, v) in &body {
        match k.as_str() {
            "add" => add = v.as_array().map(Vec::as_slice).unwrap_or(&[]),
            "remove" => remove = v.as_array().map(Vec::as_slice).unwrap_or(&[]),
            _ => return Ok(None),
        }
        if !v.is_array() {
            return Ok(None);
        }
    }
    if add.len() > 1 || remove.len() > 1 || add.len() + remove.len() == 0 {
        return Ok(None);
    }
    let Some(add) = add.first().map(option_to_add).transpose_none() else {
        return Ok(None);
    };
    let Some(remove) = remove
        .first()
        .map(|v| string(v).filter(|id| is_id(id)))
        .transpose_none()
    else {
        return Ok(None);
    };
    if let (Some(OptionToAdd::Existing(a)), Some(r)) = (&add, &remove)
        && a == r
    {
        return Ok(None);
    }
    if !matches!(read_product(state, product, &node).await?, Some(Some(_))) {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from product where id = $1 and deleted_at is null) \
         and not exists(select 1 from product_product_option ppo where ppo.product_id = $1 \
           and (ppo.deleted_at is not null or exists(select 1 from product_product_option_value v \
             where v.product_product_option_id = ppo.id and v.deleted_at is not null)))",
    )
    .bind(product)
    .fetch_one(&mut *tx)
    .await?;
    if !live {
        return Ok(None);
    }
    let mut published = Published::new();
    let at = now();

    // The option to link and the values it brings.
    let mut link: Option<(String, Vec<String>)> = None;
    match &add {
        None => {}
        Some(OptionToAdd::Existing(option)) => {
            let ok: bool = sqlx::query_scalar(
                "select exists(select 1 from product_option where id = $1 \
                   and deleted_at is null and not is_exclusive) \
                 and not exists(select 1 from product_product_option \
                   where product_option_id = $1 and product_id = $2)",
            )
            .bind(option)
            .bind(product)
            .fetch_one(&mut *tx)
            .await?;
            if !ok {
                return Ok(None);
            }
            let values: Vec<String> = sqlx::query_scalar(
                "select id from product_option_value where option_id = $1 \
                 and deleted_at is null order by id",
            )
            .bind(option)
            .fetch_all(&mut *tx)
            .await?;
            link = Some((option.clone(), values));
        }
        Some(OptionToAdd::New { title, values }) => {
            let taken: bool = sqlx::query_scalar(
                "select exists(select 1 from product_option where title = $1 \
                   and deleted_at is null and not is_exclusive)",
            )
            .bind(title)
            .fetch_one(&mut *tx)
            .await?;
            if taken {
                return Ok(None);
            }
            let option = new_id("opt");
            sqlx::query(
                "insert into product_option (id, title, is_exclusive, created_at, updated_at) \
                 values ($1, $2, false, $3, $3)",
            )
            .bind(&option)
            .bind(title)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            published.module(
                "product.product-option.created",
                "product",
                "product_option",
                "created",
                &option,
            );
            let mut ids = Vec::new();
            for value in values {
                let id = new_id("optval");
                sqlx::query(
                    "insert into product_option_value (id, value, option_id, created_at, \
                       updated_at) values ($1, $2, $3, $4, $4)",
                )
                .bind(&id)
                .bind(value)
                .bind(&option)
                .bind(at)
                .execute(&mut *tx)
                .await?;
                published.module(
                    "product.product-option-value.created",
                    "product",
                    "product_option_value",
                    "created",
                    &id,
                );
                ids.push(id);
            }
            link = Some((option, ids));
        }
    }
    if let Some((option, values)) = &link {
        let pivot = new_id("prodopt");
        sqlx::query(
            "insert into product_product_option (id, product_id, product_option_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $4)",
        )
        .bind(&pivot)
        .bind(product)
        .bind(option)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "product.product-product-option.created",
            "product",
            "product_product_option",
            "created",
            &pivot,
        );
        for value in values {
            let id = new_id("prodoptval");
            sqlx::query(
                "insert into product_product_option_value (id, product_product_option_id, \
                   product_option_value_id, created_at, updated_at) values ($1, $2, $3, $4, $4)",
            )
            .bind(&id)
            .bind(&pivot)
            .bind(value)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            published.module(
                "product.product-product-option-value.created",
                "product",
                "product_product_option_value",
                "created",
                &id,
            );
        }
    }
    if let Some(option) = &remove {
        let pivots: Vec<String> = sqlx::query_scalar(
            "select ppo.id from product_product_option ppo \
             join product_option o on o.id = ppo.product_option_id and not o.is_exclusive \
               and o.deleted_at is null \
             where ppo.product_id = $1 and ppo.product_option_id = $2",
        )
        .bind(product)
        .bind(option)
        .fetch_all(&mut *tx)
        .await?;
        // A variant of the product holding one of the option's values would lose it
        // (`detachOptionFromVariants_`): left to Medusa.
        let used: bool = sqlx::query_scalar(
            "select exists(select 1 from product_variant_option vo \
               join product_variant v on v.id = vo.variant_id and v.product_id = $1 \
               join product_option_value ov on ov.id = vo.option_value_id and ov.option_id = $2)",
        )
        .bind(product)
        .bind(option)
        .fetch_one(&mut *tx)
        .await?;
        let [pivot] = pivots.as_slice() else {
            return Ok(None);
        };
        if used {
            return Ok(None);
        }
        let values: Vec<String> = sqlx::query_scalar(
            "delete from product_product_option_value where product_product_option_id = $1 \
             returning id",
        )
        .bind(pivot)
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("delete from product_product_option where id = $1")
            .bind(pivot)
            .execute(&mut *tx)
            .await?;
        for value in &values {
            published.module(
                "product.product-product-option-value.deleted",
                "product",
                "product_product_option_value",
                "deleted",
                value,
            );
        }
        published.module(
            "product.product-product-option.deleted",
            "product",
            "product_product_option",
            "deleted",
            pivot,
        );
    }
    tx.commit().await?;
    published.workflow("product.updated", product);
    published.emit(events, "product options batch").await;
    super::product_writes::answer(state, product, &node).await
}

/// `Option<Option<T>>` read as "absent, or present and valid": `Some(None)` when absent,
/// `Some(Some(t))` when valid, `None` when present and invalid.
trait TransposeNone<T> {
    fn transpose_none(self) -> Option<Option<T>>;
}

impl<T> TransposeNone<T> for Option<Option<T>> {
    fn transpose_none(self) -> Option<Option<T>> {
        match self {
            None => Some(None),
            Some(Some(t)) => Some(Some(t)),
            Some(None) => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Variant images

/// An image batch body: `add` and `remove`, each absent or a list of distinct ids, the two
/// disjoint and not both empty.
fn image_lists(parts: &Parts, body: &[u8]) -> Option<(Vec<String>, Vec<String>)> {
    if parts.uri.query().is_some() {
        return None;
    }
    let body = object_body(parts, body)?;
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for (k, v) in &body {
        let list: Vec<String> = v
            .as_array()?
            .iter()
            .map(|x| string(x).filter(|s| is_id(s)))
            .collect::<Option<_>>()?;
        match k.as_str() {
            "add" => add = list,
            "remove" => remove = list,
            _ => return None,
        }
    }
    let all: HashSet<&String> = add.iter().chain(&remove).collect();
    (all.len() == add.len() + remove.len() && !all.is_empty()).then_some((add, remove))
}

/// `POST /admin/products/:id/images/:image_id/variants/batch`.
pub async fn image_variants_batch(
    State(state): State<Shared>,
    Path((product, image)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "batch image variants", |state, parts, body| async move {
        let Some((add, remove)) = image_lists(&parts, &body) else {
            return Ok(None);
        };
        let pairs: Vec<(String, String)> = add
            .iter()
            .chain(&remove)
            .map(|v| (v.clone(), image.clone()))
            .collect();
        Ok(image_pivots(&state, &parts, &product, &pairs, add.len())
            .await?
            .and_then(|_| reply(StatusCode::OK, json!({ "added": add, "removed": remove }))))
    })
    .await
}

/// `POST /admin/products/:id/variants/:variant_id/images/batch`.
pub async fn variant_images_batch(
    State(state): State<Shared>,
    Path((product, variant)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    auth_routes::with_body(state, req, "batch variant images", |state, parts, body| async move {
        let Some((add, remove)) = image_lists(&parts, &body) else {
            return Ok(None);
        };
        let pairs: Vec<(String, String)> = add
            .iter()
            .chain(&remove)
            .map(|i| (variant.clone(), i.clone()))
            .collect();
        Ok(image_pivots(&state, &parts, &product, &pairs, add.len())
            .await?
            .and_then(|_| reply(StatusCode::OK, json!({ "added": add, "removed": remove }))))
    })
    .await
}

/// The image pivots of both batches: `(variant, image)` pairs, the first `added` to insert, the
/// rest to delete; every variant and image live and of `product`, no pivot for an added pair, no
/// soft deleted pivot, no thumbnail on a variant losing an image. Then `product-variant.updated`
/// for each variant named, in order. `None` (nothing written) for anything else.
async fn image_pivots(
    state: &Shared,
    parts: &Parts,
    product: &str,
    pairs: &[(String, String)],
    added: usize,
) -> Result<Option<()>, sqlx::Error> {
    if !is_id(product) || pairs.iter().any(|(v, i)| !is_id(v) || !is_id(i)) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    for (n, (variant, image)) in pairs.iter().enumerate() {
        let ok: bool = sqlx::query_scalar(
            "select exists(select 1 from product p \
                join product_variant v on v.product_id = p.id and v.id = $2 \
                  and v.deleted_at is null and ($4 or v.thumbnail is null) \
                join image i on i.product_id = p.id and i.id = $3 and i.deleted_at is null \
                where p.id = $1 and p.deleted_at is null) \
             and not exists(select 1 from product_variant_product_image x \
                where x.variant_id = $2 and x.image_id = $3 and ($4 or x.deleted_at is not null))",
        )
        .bind(product)
        .bind(variant)
        .bind(image)
        .bind(n < added)
        .fetch_one(&mut *tx)
        .await?;
        if !ok {
            return Ok(None);
        }
    }
    let at = now();
    for (n, (variant, image)) in pairs.iter().enumerate() {
        if n < added {
            sqlx::query(
                "insert into product_variant_product_image (id, variant_id, image_id, \
                   created_at, updated_at) values ($1, $2, $3, $4, $4)",
            )
            .bind(new_id("pvpi"))
            .bind(variant)
            .bind(image)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "delete from product_variant_product_image where variant_id = $1 and image_id = $2",
            )
            .bind(variant)
            .bind(image)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    let mut published = Published::new();
    let mut seen = HashSet::new();
    for (variant, _) in pairs {
        if seen.insert(variant) {
            published.workflow("product-variant.updated", variant);
        }
    }
    published.emit(events, "variant images batch").await;
    Ok(Some(()))
}
