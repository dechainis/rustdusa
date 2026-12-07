//! `GET /store/product-variants` and `GET /store/product-variants/:id`, as Medusa 2.23 answers
//! them (`@medusajs/medusa/dist/api/store/product-variants`), for fields that leave out `images`.
//!
//! Answered here: `fields` and `region_id`, and on the list `limit` (default 20), `offset`,
//! `order` on one plain column, and the filters of [`crate::query_filters`] (`id`, `sku`,
//! `product_id`...).
//! `q`, `options`, `country_code` (tax lines),
//! `cart_id`, `sales_channel_id` and customer sessions go to Medusa.
//!
//! What the route does, read from its source and middlewares, and kept:
//! - variants not deleted, of a published product linked to one of the key's sales channels
//!   (`applyCrossModuleFilter` on `product.sales_channels.id`, with no count check), ordered by
//!   `id`; an unknown id answers `404 Product variant with id: <id> was not found`;
//! - `calculated_price` is added with a region and priced as on the products routes
//!   ([`super::products`]); `inventory_quantity` becomes `id` and `manage_inventory` in the field
//!   list and is set last on variants that manage inventory.
//!
//! **Left to Medusa:** any field tree with `images` (the defaults have `*images`). The product
//! module then builds each variant's images from the product's (`getVariantImages`), and their
//! shape depends on what the same request loaded of the product (the ORM's identity map): with
//! `*images` alone each image carries the whole product. That was not ported.

use super::products::{inventory, key_channels, prices};
use super::{Page, answerable, is_id, plain_query, reply};
use crate::{
    Shared,
    fields::{self, Node},
    graph::Graph,
    medusa_http, model, query_filters,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::collections::HashMap;

const DEFAULT_LIMIT: i64 = 20;
const PRICE: &str = "calculated_price";
const INVENTORY: &str = "inventory_quantity";

struct Query {
    region: Option<String>,
    node: Node,
    with_price: bool,
    with_inventory: bool,
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    // Page (a `0` limit included), `order` and the filters of `crate::query_filters`, after `$1`
    // (the key's sales channels); the rest is this route's own.
    const CONFIG: &str = "store/product-variants#listProductVariantConfig";
    let parsed = query_filters::parse(req.uri().query()).and_then(|mut q| {
        let spec = query_filters::spec(CONFIG)?;
        let page = query_filters::take_page(&mut q, DEFAULT_LIMIT)?;
        let entity = model::entity("product", "ProductVariant");
        let order = match query_filters::take_text(&mut q, "order").ok()? {
            Some(o) => Some(query_filters::order_by(entity, &o, Some("v"))?),
            None => None,
        };
        let filters =
            query_filters::filters(&mut q, spec, "product", "ProductVariant", Some("v"), 2)?;
        let query = parse(query_filters::into_plain(q)?, CONFIG)?;
        Some((page, order, filters, query))
    });
    let answer = match parsed {
        Some((page, order, filters, q))
            if signed_in_ok(&req, &q) && answerable(&state, req.headers()).await =>
        {
            let token = key(&req);
            page_of(&state.db, &token, &page, (order, filters), &q).await
        }
        _ => Ok(None),
    };
    super::store_depth::or_refuse(
        &state,
        super::store_depth::Read::Variants,
        req,
        "product variants",
        answer,
    )
    .await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let parsed = plain_query(req.uri().query())
        .and_then(|q| parse(q, "store/product-variants#retrieveProductVariantConfig"));
    let answer = match parsed {
        Some(q) if signed_in_ok(&req, &q) && answerable(&state, req.headers()).await => {
            let token = key(&req);
            one(&state.db, &token, &id, &q).await
        }
        _ => Ok(None),
    };
    let route = super::store_depth::Read::Variant(&id);
    super::store_depth::or_refuse(&state, route, req, "product variant", answer).await
}

/// A customer session or token can change prices (customer groups): those go to Medusa.
fn anonymous(req: &Request<Body>) -> bool {
    !req.headers().contains_key(header::AUTHORIZATION)
        && !req.headers().contains_key(header::COOKIE)
}

/// Who may be answered: anyone [`anonymous`], and a customer's plain token when no price is asked
/// for (the customer's groups only change the pricing context, `setPricingContext`).
fn signed_in_ok(req: &Request<Body>, q: &Query) -> bool {
    anonymous(req) || (!q.with_price && super::cart_actor::anonymous_or_customer(req.headers()))
}

fn key(req: &Request<Body>) -> String {
    req.headers()
        .get("x-publishable-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// `fields` and `region_id` after the route's middlewares, or `None` for anything else.
fn parse(mut q: HashMap<String, String>, config: &str) -> Option<Query> {
    let region = match q.remove("region_id") {
        Some(r) if is_id(&r) => Some(r),
        Some(_) => return None,
        None => None,
    };
    let requested = q.remove("fields");
    if !q.is_empty() {
        return None;
    }
    let mut list = fields::select(requested.as_deref(), model::route(config));
    // normalizeDataForContext({ priceFieldPaths: ["calculated_price"] }).
    for f in list.iter_mut() {
        if f == PRICE {
            *f = format!("{PRICE}.*");
        }
    }
    let mut with_price = list.iter().any(|f| f.starts_with(&format!("{PRICE}.")));
    if !with_price && region.is_some() {
        list.push(format!("{PRICE}.*"));
        with_price = true;
    }
    // Prices without a region use the store's default region: left to Medusa.
    if with_price && region.is_none() {
        return None;
    }
    // prepareInventoryQuantityFields, with no relation prefix.
    let with_inventory = list.iter().any(|f| f == INVENTORY);
    if with_inventory {
        list.retain(|f| f != INVENTORY);
        for needed in ["id", "manage_inventory"] {
            if !list.iter().any(|f| f == needed) {
                list.push(needed.to_owned());
            }
        }
    }
    let mut node = fields::tree(&list);
    // With the variant's fields picked one by one, asking for `product` adds `product_id` after
    // them, and the product's `id` after its own fields, as Medusa answers (the ORM selects the
    // foreign key and the key to join the product). A `*` level was not compared.
    if node.child("product").is_some() {
        if node.star() || node.child("product").is_some_and(|p| p.star()) {
            return None;
        }
        if !node.fields.iter().any(|f| f == "product_id") {
            node.fields.push("product_id".to_owned());
        }
        let product = node.child_mut("product");
        if !product.fields.iter().any(|f| f == "id") {
            product.fields.push("id".to_owned());
        }
    }
    if node.child("images").is_some() || node.fields.iter().any(|f| f == "images") {
        return None;
    }
    // Only the whole price object was checked.
    if node
        .child(PRICE)
        .is_some_and(|p| !(p.star() && p.children.is_empty()))
    {
        return None;
    }
    Some(Query {
        region,
        node,
        with_price,
        with_inventory,
    })
}

/// The filters every variant read applies: not deleted, of a published product (not deleted)
/// linked to one of the sales channels in `$1`.
pub(crate) const VISIBLE: &str = "v.deleted_at is null and exists (select 1 from product p \
     where p.id = v.product_id and p.deleted_at is null and p.status = 'published' \
       and exists (select 1 from product_sales_channel l where l.product_id = p.id \
         and l.deleted_at is null and l.sales_channel_id = any($1)))";

async fn page_of(
    db: &PgPool,
    token: &str,
    page: &Page,
    (order, filters): (Option<(String, String)>, query_filters::Where),
    q: &Query,
) -> Result<Option<Response>, sqlx::Error> {
    let (channels, currency) = context(db, token, q).await?;
    if channels.is_empty() || (q.with_price && currency.is_none()) {
        return Ok(None);
    }
    let from = match filters.joined() {
        Some(sql) => format!("from product_variant v where {VISIBLE} and {sql}"),
        None => format!("from product_variant v where {VISIBLE}"),
    };
    if let Some((_, column)) = &order {
        let sql = format!("select exists (select 1 {from} group by {column} having count(*) > 1)");
        let mut ties = sqlx::query_scalar::<_, bool>(&sql).bind(&channels);
        for v in &filters.values {
            ties = ties.bind(v);
        }
        if ties.fetch_one(db).await? {
            return Ok(None);
        }
    }
    let order_sql = order.as_ref().map_or("v.id asc", |(sql, _)| sql.as_str());
    let ids_sql = format!(
        "select v.id {from} order by {order_sql} limit {} offset {}",
        page.limit, page.offset
    );
    let count_sql = format!("select count(*) {from}");
    let mut ids = sqlx::query_scalar::<_, String>(&ids_sql).bind(&channels);
    let mut count = sqlx::query_scalar::<_, i64>(&count_sql).bind(&channels);
    for v in &filters.values {
        ids = ids.bind(v);
        count = count.bind(v);
    }
    let (ids, count) = tokio::try_join!(ids.fetch_all(db), count.fetch_one(db))?;
    let Some(variants) = variants(db, &ids, q, currency.as_deref(), &channels).await? else {
        return Ok(None);
    };
    Ok(reply(
        StatusCode::OK,
        json!({ "variants": variants, "count": count, "offset": page.offset, "limit": page.limit }),
    ))
}

async fn one(
    db: &PgPool,
    token: &str,
    id: &str,
    q: &Query,
) -> Result<Option<Response>, sqlx::Error> {
    let (channels, currency) = context(db, token, q).await?;
    if channels.is_empty() || (q.with_price && currency.is_none()) {
        return Ok(None);
    }
    let found: Option<String> = sqlx::query_scalar(&format!(
        "select v.id from product_variant v where {VISIBLE} and v.id = $2"
    ))
    .bind(&channels)
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some(found) = found else {
        return Ok(Some(medusa_http::not_found(format!(
            "Product variant with id: {id} was not found"
        ))));
    };
    let Some(mut found) = variants(db, &[found], q, currency.as_deref(), &channels).await? else {
        return Ok(None);
    };
    Ok(found
        .pop()
        .and_then(|variant| reply(StatusCode::OK, json!({ "variant": variant }))))
}

/// The key's sales channels and the region's currency (lower case), together.
async fn context(
    db: &PgPool,
    token: &str,
    q: &Query,
) -> Result<(Vec<String>, Option<String>), sqlx::Error> {
    let currency = async {
        match &q.region {
            None => Ok(None),
            Some(region) => {
                sqlx::query_scalar::<_, String>(
                    "select currency_code from region where id = $1 and deleted_at is null",
                )
                .bind(region)
                .fetch_optional(db)
                .await
            }
        }
    };
    let (channels, currency) = tokio::try_join!(key_channels(db, token), currency)?;
    Ok((channels, currency.map(|c| c.to_lowercase())))
}

/// The variants with these ids, in this order, or `None` when one holds a case left to Medusa.
async fn variants(
    db: &PgPool,
    ids: &[String],
    q: &Query,
    currency: Option<&str>,
    channels: &[String],
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    // When the request loads the product, the pivot queries of the root (`options`) join the
    // variant and the product, as Medusa's ORM writes them (seen in Postgres's statement log);
    // without it, no join. Postgres returns the option values in the order of that plan.
    let mut graph = Graph::new(db, "product");
    if q.node.child("product").is_some() {
        graph = graph.with_root_pivot_joins(
            "inner join \"product_variant\" as p2 on p0.\"variant_id\" = p2.\"id\" \
             left join \"product\" as p3 on p2.\"product_id\" = p3.\"id\" and p3.\"deleted_at\" is null",
        );
    }
    if q.node.child(PRICE).is_some() {
        let Some(currency) = currency else {
            return Ok(None);
        };
        let Some(prices) = prices(db, ids, currency).await? else {
            return Ok(None);
        };
        graph = graph.with_computed("ProductVariant", PRICE, prices);
    }
    if q.with_inventory {
        let managed: Vec<String> = if ids.is_empty() {
            vec![]
        } else {
            sqlx::query_scalar(
                "select id from product_variant where manage_inventory and id = any($1)",
            )
            .bind(ids)
            .fetch_all(db)
            .await?
        };
        let Some(stock) = inventory(db, &managed, channels).await? else {
            return Ok(None);
        };
        graph = graph.with_appended("ProductVariant", INVENTORY, stock);
    }
    graph.fetch("ProductVariant", ids, &q.node).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "store/product-variants#retrieveProductVariantConfig";

    fn parsed(raw: &str) -> Option<Query> {
        parse(plain_query(Some(raw))?, ONE)
    }

    #[test]
    fn images_go_to_medusa() {
        assert!(parsed("").is_none(), "the defaults have *images");
        assert!(parsed("fields=id,images.url").is_none());
        assert!(parsed("fields=-images").is_some());
    }

    #[test]
    fn the_product_brings_its_keys() {
        let q = parsed("fields=title,product.type_id").unwrap();
        assert_eq!(q.node.fields, ["title", "id", "product_id"]);
        assert_eq!(q.node.child("product").unwrap().fields, ["type_id", "id"]);
    }

    #[test]
    fn prices_need_a_region_and_the_quantity_needs_its_fields() {
        assert!(parsed("fields=id,calculated_price").is_none());
        let q = parsed("fields=id,inventory_quantity&region_id=reg_1").unwrap();
        assert!(q.with_price && q.with_inventory);
        assert_eq!(q.node.fields, ["id", "manage_inventory"]);
        assert!(parsed("fields=id&sku=X").is_none());
    }
}
