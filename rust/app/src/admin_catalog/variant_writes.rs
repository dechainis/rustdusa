//! Adding and deleting a product's variants on the Admin API, as Medusa 2.23 answers them
//! (`admin/products/[id]/variants/route.js`, `[variant_id]/route.js`,
//! `createProductVariantsWorkflow`, `deleteProductVariantsWorkflow`, `deleteInventoryItemWorkflow`,
//! and the product, pricing, inventory and link modules). See
//! `rust/research/admin-product-options.md`.
//!
//! - `POST /admin/products/:id/variants`: one variant of a live product whose options all come
//!   through live pivots, naming one value of each of the product's options (a value the product's
//!   pivot allows), with prices as on a product creation
//!   ([`super::product_writes::write_variants`]): the variant, its option values, a default
//!   inventory item when it manages inventory, its price set; the module and link events, then
//!   `product-variant.created` and `inventory-item.created`. Answered with the product.
//! - `DELETE /admin/products/:id/variants/:variant_id`: a live variant of that product, with one
//!   live price set (prices without rules or price list) and, when it manages inventory, at most
//!   one inventory item that only it uses, with no location level or reservation. The links are
//!   dismissed (`Link...detached`), the price set and its prices soft deleted by the link's cascade
//!   (`pricing.price-set.deleted`, `pricing.price.deleted`), the inventory item soft deleted
//!   (`inventory.inventory-item.deleted`, `inventory-item.deleted`), then the variant
//!   (`product.product-variant.deleted`, `product-variant.deleted`); its option rows stay. A
//!   variant that does not manage inventory keeps its item (at most one); only the link goes.
//!   Answered `{ id, object: "variant", deleted: true, parent: <the product> }`.
//! - `POST /admin/products/:id/variants/:variant_id/inventory-items`: links an inventory item to
//!   a variant ([`link_item`]).
//!
//! Left to Medusa: everything [`super::product_writes`] leaves to it on a variant (other keys,
//! `inventory_items`, rules); a product with soft deleted option pivots, two options with one
//! title, or no option; a value the product does not allow, a missing option, a combination a
//! live variant already has, a SKU taken (Medusa's 400s); a variant of another product, unknown
//! or deleted; a variant with images, several or no price sets, prices with rules, an inventory
//! item shared, stocked or reserved, several items, or any soft deleted link row; a query other
//! than `fields`. The batch routes reuse [`prepare_variant`] and [`delete_variant_rows`]
//! ([`super::product_batches`]).

use super::catalog_writes::{Published, now, object_body, prelude};
use super::product_writes::{
    NewOption, NewVariant, answer, answer_node, variant_input, write_variants,
};
use super::products::products;
use crate::store::{is_id, reply};
use crate::{Shared, auth_routes, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Value, json};
use sqlx::Row;
use std::collections::HashSet;

/// `/admin/products/:id/variants`: the list in [`super::products::product_variants`], the
/// creation here.
pub async fn variants(
    State(state): State<Shared>,
    Path(product): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::products::product_variants(State(state), Path(product), req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "add variant",
            |state, parts, body| async move { add_variant(&state, &parts, &body, &product).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// `POST /admin/products/:id/variants/:variant_id/inventory-items`.
pub async fn link_inventory_item(
    State(state): State<Shared>,
    Path((product, id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    if req.method() != Method::POST {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(
        state,
        req,
        "link inventory item",
        |state, parts, body| async move { link_item(&state, &parts, &body, &product, &id).await },
    )
    .await
}

/// `createLinksWorkflow` with one variant–inventory item link: the link row (the table's
/// default dates) and `LinkProductVariantInventoryItem.attached`; answered with the variant
/// (`refetchVariant`, as `GET /admin/products/:id/variants/:variant_id` writes it). Only for a
/// live variant of that product and a live item that have never been linked, and a whole
/// `required_quantity` of at least 1.
async fn link_item(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    product: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(product) || !is_id(id) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = super::products::parse_one(
        parts.uri.query(),
        super::products::PRODUCT_VARIANT,
        super::products::variant_tree,
    ) else {
        return Ok(None);
    };
    let Some((item, quantity)) = object_body(parts, body).and_then(|b| {
        if b.len() != 2 {
            return None;
        }
        let item = super::catalog_writes::string(b.get("inventory_item_id")?)?;
        let quantity = i32::try_from(b.get("required_quantity")?.as_i64()?).ok()?;
        (is_id(&item) && quantity >= 1).then_some((item, quantity))
    }) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let ok: bool = sqlx::query_scalar(
        "select exists(select 1 from product_variant v join product p on p.id = v.product_id \
           and p.deleted_at is null where v.id = $1 and v.product_id = $2 and v.deleted_at is null) \
         and exists(select 1 from inventory_item where id = $3 and deleted_at is null) \
         and not exists(select 1 from product_variant_inventory_item \
                        where variant_id = $1 and inventory_item_id = $3)",
    )
    .bind(id)
    .bind(product)
    .bind(&item)
    .fetch_one(&mut *tx)
    .await?;
    if !ok {
        return Ok(None);
    }
    let link = crate::store::new_id("pvitem");
    sqlx::query(
        "insert into product_variant_inventory_item (id, variant_id, inventory_item_id, \
           required_quantity) values ($1, $2, $3, $4)",
    )
    .bind(&link)
    .bind(id)
    .bind(&item)
    .bind(quantity)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "LinkProductVariantInventoryItem.attached",
        "ProductVariantInventoryInventoryItemLink",
        "LinkProductVariantInventoryItem",
        "attached",
        &link,
    );
    published.emit(events, "inventory item linked").await;
    let variant = super::products::variants(&state.db, &[id.to_owned()], &node)
        .await?
        .and_then(|mut v| v.pop());
    Ok(Some(
        variant
            .and_then(|v| reply(StatusCode::OK, json!({ "variant": v })))
            .unwrap_or_else(|| {
                medusa_http::json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "code": "unknown_error", "type": "unknown_error",
                             "message": "An unknown error occurred." }),
                )
            }),
    ))
}

/// `DELETE /admin/products/:id/variants/:variant_id`.
pub async fn delete(state: Shared, product: String, id: String, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "delete variant", |state, parts, _| async move {
        delete_variant(&state, &parts, &product, &id).await
    })
    .await
}

async fn add_variant(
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
    let valid = super::catalog_writes::validated(
        parts,
        &body,
        &crate::validation::schemas::VARIANT_CREATE,
        &crate::validation::schemas::Q_PRODUCT,
    );
    let mut tx = state.db.begin().await?;
    if valid {
        // No such product: it has no options, so `assignOptionsToVariants` refuses a variant that
        // names any (`Product has 0 option values but there were N ...`).
        let row: bool = sqlx::query_scalar("select exists(select 1 from product where id = $1)")
            .bind(product)
            .fetch_one(&mut *tx)
            .await?;
        let named = match body.get("options") {
            Some(Value::Object(o)) => o.len(),
            _ => 0,
        };
        if !row && named > 0 {
            let Some(title) = body.get("title").and_then(Value::as_str) else {
                return Ok(None);
            };
            return Ok(Some(crate::validation::invalid(&format!(
                "Product has 0 option values but there were {named} provided option values for \
                 the variant: {title}."
            ))));
        }
    }
    let Some((variant, chosen, exists, taken)) =
        examine_variant(&mut tx, product, &Value::Object(body)).await?
    else {
        return Ok(None);
    };
    if exists {
        // `checkIfVariantWithOptionsAlreadyExists` names the first live variant with every value
        // chosen: answered when exactly one has them (the module's order is not read here).
        let titles: Vec<String> = sqlx::query_scalar(
            "select pv.title from product_variant pv where pv.product_id = $1 \
               and pv.deleted_at is null and (select count(distinct vo.option_value_id) \
                 from product_variant_option vo where vo.variant_id = pv.id \
                   and vo.option_value_id = any($2)) = cardinality($2)",
        )
        .bind(product)
        .bind(&chosen)
        .fetch_all(&mut *tx)
        .await?;
        return Ok(match titles.as_slice() {
            [title] if valid => Some(crate::validation::invalid(&format!(
                "Variant ({title}) with provided options already exists."
            ))),
            _ => None,
        });
    }
    if taken {
        return Ok(None);
    }
    let mut published = Published::new();
    let ids = write_variants(&mut tx, &mut published, product, &[variant], &[chosen]).await?;
    tx.commit().await?;
    for id in &ids {
        published.workflow("product-variant.created", id);
    }
    published.emit(events, "variant added").await;
    answer(state, product, &node).await
}

/// The checks of `createProductVariantsWorkflow` for one new variant of a live product, inside
/// the caller's transaction: the variant read from `body` and the ids of the values it names, or
/// `None` when the product, the body or the data hold a case left to Medusa (its errors
/// included).
pub(super) async fn prepare_variant(
    tx: &mut sqlx::PgConnection,
    product: &str,
    body: &Value,
) -> Result<Option<(NewVariant, Vec<String>)>, sqlx::Error> {
    Ok(examine_variant(tx, product, body)
        .await?
        .and_then(|(v, chosen, exists, taken)| (!exists && !taken).then_some((v, chosen))))
}

/// [`prepare_variant`]'s reading, with what refuses the variant: whether a live variant of the
/// product has every value chosen, and whether its SKU is taken.
async fn examine_variant(
    tx: &mut sqlx::PgConnection,
    product: &str,
    body: &Value,
) -> Result<Option<(NewVariant, Vec<String>, bool, bool)>, sqlx::Error> {
    let live: bool = sqlx::query_scalar(
        "select exists(select 1 from product where id = $1 and deleted_at is null) \
         and not exists(select 1 from product_product_option where product_id = $1 \
                        and deleted_at is not null)",
    )
    .bind(product)
    .fetch_one(&mut *tx)
    .await?;
    if !live {
        return Ok(None);
    }
    // The product's options and the values its pivots allow, as `loadOptionsAndValuesByProductId_`
    // reads them.
    let rows = sqlx::query(
        "select o.id as option_id, o.title, v.id as value_id, v.value \
         from product_product_option ppo \
         join product_option o on o.id = ppo.product_option_id and o.deleted_at is null \
         left join product_product_option_value ppov on ppov.product_product_option_id = ppo.id \
           and ppov.deleted_at is null \
         left join product_option_value v on v.id = ppov.product_option_value_id \
           and v.deleted_at is null \
         where ppo.product_id = $1 order by o.id, v.id",
    )
    .bind(product)
    .fetch_all(&mut *tx)
    .await?;
    let mut options: Vec<NewOption> = Vec::new();
    let mut option_ids: Vec<String> = Vec::new();
    let mut value_ids: Vec<Vec<String>> = Vec::new();
    for r in &rows {
        let option_id: String = r.get("option_id");
        if option_ids.last() != Some(&option_id) {
            option_ids.push(option_id);
            options.push(NewOption {
                title: r.get("title"),
                values: Vec::new(),
            });
            value_ids.push(Vec::new());
        }
        let value_id: Option<String> = r.get("value_id");
        let value: Option<String> = r.get("value");
        if let (Some(id), Some(value)) = (value_id, value) {
            options.last_mut().expect("option").values.push(value);
            value_ids.last_mut().expect("option").push(id);
        }
    }
    let titles: HashSet<&String> = options.iter().map(|o| &o.title).collect();
    if options.is_empty() || titles.len() != options.len() {
        return Ok(None);
    }
    for o in &options {
        let distinct: HashSet<&String> = o.values.iter().collect();
        if distinct.len() != o.values.len() {
            return Ok(None);
        }
    }
    let Some(variant) = variant_input(body, &options) else {
        return Ok(None);
    };
    let chosen: Vec<String> = variant
        .values
        .iter()
        .enumerate()
        .map(|(o, &i)| value_ids[o][i].clone())
        .collect();
    // `checkIfVariantWithOptionsAlreadyExists`: a live variant that has every chosen value.
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from product_variant pv where pv.product_id = $1 \
           and pv.deleted_at is null and (select count(distinct vo.option_value_id) \
             from product_variant_option vo where vo.variant_id = pv.id \
               and vo.option_value_id = any($2)) = cardinality($2))",
    )
    .bind(product)
    .bind(&chosen)
    .fetch_one(&mut *tx)
    .await?;
    let managed_sku: Vec<String> = variant
        .sku
        .iter()
        .filter(|_| variant.manage_inventory)
        .cloned()
        .collect();
    let sku: Vec<String> = variant.sku.iter().cloned().collect();
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from product_variant where deleted_at is null and sku = any($1)) \
         or exists(select 1 from inventory_item where deleted_at is null and sku = any($2))",
    )
    .bind(&sku)
    .bind(&managed_sku)
    .fetch_one(&mut *tx)
    .await?;
    Ok(Some((variant, chosen, exists, taken)))
}

async fn delete_variant(
    state: &Shared,
    parts: &Parts,
    product: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(product) || !is_id(id) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = answer_node(parts) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let mut published = Published::new();
    let Some(item) = delete_variant_rows(&mut tx, &mut published, product, id).await? else {
        return Ok(None);
    };
    tx.commit().await?;
    if let Some(item) = &item {
        published.workflow("inventory-item.deleted", item);
    }
    published.workflow("product-variant.deleted", id);
    published.emit(events, "variant deleted").await;

    let parent = products(&state.db, &[product.to_owned()], &node)
        .await?
        .and_then(|mut p| p.pop());
    Ok(Some(
        parent
            .and_then(|p| {
                reply(
                    StatusCode::OK,
                    json!({ "id": id, "object": "variant", "deleted": true, "parent": p }),
                )
            })
            .unwrap_or_else(|| {
                medusa_http::json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "code": "unknown_error", "type": "unknown_error",
                             "message": "An unknown error occurred." }),
                )
            }),
    ))
}

/// What `deleteProductVariantsWorkflow` writes for one live variant of a live product, inside the
/// caller's transaction, with its module events: the variant's links dismissed, its price set and
/// prices soft deleted by the link's cascade, its inventory item soft deleted when the variant
/// manages inventory and is the item's only variant, then the variant soft deleted (a product's
/// delete cascades to its variants with the same rows and events). A variant that does not
/// manage inventory keeps its item; only the link goes. Returns the deleted inventory item, if
/// any (its workflow event is the caller's), or `None` when the variant holds a case left to
/// Medusa.
pub(super) async fn delete_variant_rows(
    tx: &mut sqlx::PgConnection,
    published: &mut Published,
    product: &str,
    id: &str,
) -> Result<Option<Option<String>>, sqlx::Error> {
    let row = sqlx::query(
        "select v.manage_inventory, \
           (select count(*) from product_variant_product_image i where i.variant_id = v.id) as images, \
           (select count(*) from product_variant_price_set l where l.variant_id = v.id \
              and l.deleted_at is not null) \
           + (select count(*) from product_variant_inventory_item l where l.variant_id = v.id \
              and l.deleted_at is not null) as dead_links, \
           array(select l.id from product_variant_price_set l where l.variant_id = v.id \
                 and l.deleted_at is null) as set_links, \
           array(select l.price_set_id from product_variant_price_set l where l.variant_id = v.id \
                 and l.deleted_at is null) as sets, \
           array(select l.id from product_variant_inventory_item l where l.variant_id = v.id \
                 and l.deleted_at is null) as item_links, \
           array(select l.inventory_item_id from product_variant_inventory_item l \
                 where l.variant_id = v.id and l.deleted_at is null) as items \
         from product_variant v join product p on p.id = v.product_id and p.deleted_at is null \
         where v.id = $1 and v.product_id = $2 and v.deleted_at is null for update of v",
    )
    .bind(id)
    .bind(product)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let manage: bool = row.get("manage_inventory");
    let images: i64 = row.get("images");
    let dead: i64 = row.get("dead_links");
    let set_links: Vec<String> = row.get("set_links");
    let sets: Vec<String> = row.get("sets");
    let item_links: Vec<String> = row.get("item_links");
    let items: Vec<String> = row.get("items");
    if images > 0 || dead > 0 || sets.len() != 1 || items.len() > 1 {
        return Ok(None);
    }
    // `deleteInventoryItemWorkflow` runs on the items of a variant that manages inventory.
    let deleted_item = items.first().filter(|_| manage).cloned();
    let set = &sets[0];
    let set_ok: bool = sqlx::query_scalar(
        "select exists(select 1 from price_set where id = $1 and deleted_at is null) \
         and not exists(select 1 from price p where p.price_set_id = $1 and (p.deleted_at is not null \
             or p.price_list_id is not null \
             or exists(select 1 from price_rule r where r.price_id = p.id))) \
         and not exists(select 1 from shipping_option_price_set s where s.price_set_id = $1)",
    )
    .bind(set)
    .fetch_one(&mut *tx)
    .await?;
    if !set_ok {
        return Ok(None);
    }
    if let Some(item) = &deleted_item {
        let item_ok: bool = sqlx::query_scalar(
            "select exists(select 1 from inventory_item where id = $1 and deleted_at is null) \
             and not exists(select 1 from product_variant_inventory_item l \
                            where l.inventory_item_id = $1 and l.variant_id <> $2) \
             and not exists(select 1 from inventory_level where inventory_item_id = $1) \
             and not exists(select 1 from reservation_item where inventory_item_id = $1)",
        )
        .bind(item)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if !item_ok {
            return Ok(None);
        }
    }
    let prices: Vec<String> =
        sqlx::query_scalar("select id from price where price_set_id = $1 order by id")
            .bind(set)
            .fetch_all(&mut *tx)
            .await?;

    // removeRemoteLinkStep: the variant's links, and what their cascade deletes.
    let link_at = now();
    sqlx::query(
        "update product_variant_inventory_item set updated_at = $2, deleted_at = $2 \
         where id = any($1)",
    )
    .bind(&item_links)
    .bind(link_at)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update product_variant_price_set set updated_at = $2, deleted_at = $2 where id = any($1)",
    )
    .bind(&set_links)
    .bind(link_at)
    .execute(&mut *tx)
    .await?;
    published.module_rows(
        "LinkProductVariantInventoryItem.detached",
        "ProductVariantInventoryInventoryItemLink",
        "LinkProductVariantInventoryItem",
        "detached",
        &item_links,
    );
    published.module_rows(
        "LinkProductVariantPriceSet.detached",
        "ProductVariantPricingPriceSetLink",
        "LinkProductVariantPriceSet",
        "detached",
        &set_links,
    );
    let set_at = now();
    sqlx::query("update price_set set updated_at = $2, deleted_at = $2 where id = $1")
        .bind(set)
        .bind(set_at)
        .execute(&mut *tx)
        .await?;
    sqlx::query("update price set updated_at = $2, deleted_at = $3 where price_set_id = $1")
        .bind(set)
        .bind(now())
        .bind(set_at)
        .execute(&mut *tx)
        .await?;
    published.module(
        "pricing.price-set.deleted",
        "pricing",
        "price_set",
        "deleted",
        set,
    );
    for price in &prices {
        published.module(
            "pricing.price.deleted",
            "pricing",
            "price",
            "deleted",
            price,
        );
    }
    // deleteInventoryItemWorkflow.
    if let Some(item) = &deleted_item {
        sqlx::query("update inventory_item set updated_at = $2, deleted_at = $2 where id = $1")
            .bind(item)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        published.module(
            "inventory.inventory-item.deleted",
            "inventory",
            "inventory_item",
            "deleted",
            item,
        );
    }
    sqlx::query("update product_variant set updated_at = $2, deleted_at = $2 where id = $1")
        .bind(id)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    published.module(
        "product.product-variant.deleted",
        "product",
        "product_variant",
        "deleted",
        id,
    );
    Ok(Some(deleted_item))
}
