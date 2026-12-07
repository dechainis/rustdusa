//! `GET /admin/products` (+`/:id`), `GET /admin/products/:id/variants` (+`/:variant_id`) and
//! `GET /admin/product-variants`, as Medusa 2.23 answers them, with `fields`, `limit` and
//! `offset`.
//!
//! What the routes do, read from `admin/products/route.js`, `[id]/route.js`, `[id]/variants/...`,
//! `admin/product-variants/route.js` and `admin/products/helpers.js`, and kept:
//! - every product (any status) or variant not deleted, ordered by `id`, `limit` 50;
//! - prices are **the price set's prices**, not calculated: the field list is remapped
//!   (`remapKeysForProduct`, `remapKeysForVariant`) so that the pricing fields go last and read
//!   `price_set.prices`, and each variant's answer gets `prices` rebuilt by
//!   `remapVariantResponse`: `{ id, amount, currency_code, min_quantity, max_quantity,
//!   variant_id, created_at, updated_at, rules }`, keeping only what was loaded (`id` always),
//!   with `variant_id` the variant's and `rules` from the price's rules (`{}` without them).
//!   `price_set` is deleted from the answer. Without pricing fields `prices` is left out;
//! - variants picked field by field under a product still carry `id`, as on the Store API;
//! - `variants.images` are the product's images (no variant has an image of its own here), and a
//!   product's option values are those linked to it, as on the Store API
//!   ([`crate::store::products`]); the product module does both;
//! - `GET /admin/products/<unknown>` answers `404 Product not found`;
//!   `GET /admin/products/:id/variants/<unknown>` answers `200 {}` (`remapVariantResponse` of
//!   `undefined`).
//!
//! The product list also takes `order` on one plain column and the product's own filters
//! ([`crate::query_filters`]: `status`, `id`, `title`, `handle`...).
//!
//! Left to Medusa: the other filters, `q`, `with_deleted`; `inventory_quantity`
//! (`wrapVariantsWithTotalInventoryQuantity`); a variant's `images` on the variant routes (built
//! from the product's, with what the request loaded of it); `price_set`, `calculated_price`,
//! `inventory` and the other links not listed below; a price with rules or of a price list; a
//! variant without exactly one live price set; images of a product with the same rank; variant
//! images assigned to a variant; an option value not linked to its product.

use super::{answerable, page_reply};
use crate::store::{MAX_LIMIT, Page, digits, or_forward, plain_query, reply};
use crate::{
    Shared,
    fields::{self, Node},
    graph::Graph,
    medusa_http, model, query_filters,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};

const DEFAULT_LIMIT: i64 = 50;
const PRODUCTS: &str = "admin/products#listProductQueryConfig";
pub(super) const PRODUCT: &str = "admin/products#retrieveProductQueryConfig";
const PRODUCT_VARIANTS: &str = "admin/products#listVariantConfig";
pub(super) const PRODUCT_VARIANT: &str = "admin/products#retrieveVariantConfig";
const VARIANTS: &str = "admin/product-variants#listProductVariantQueryConfig";

/// The keys of a price as `remapVariantResponse` writes them, in its order, before `rules`.
/// `variant_id` and `rules` are always set; the others only when the price had them (`id`
/// always: the query adds it).
const PRICE_KEYS: [&str; 8] = [
    "id",
    "amount",
    "currency_code",
    "min_quantity",
    "max_quantity",
    "variant_id",
    "created_at",
    "updated_at",
];

// ---------------------------------------------------------------------------------------------
// Routes

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    // Page, `order` and the product's own filters ([`query_filters`]).
    let parsed = query_filters::parse(req.uri().query()).and_then(|mut q| {
        let spec = query_filters::spec(PRODUCTS)?;
        let page = query_filters::take_page(&mut q, DEFAULT_LIMIT)?;
        let entity = model::entity("product", "Product");
        let order = match query_filters::take_text(&mut q, "order").ok()? {
            Some(o) => Some(query_filters::order_by(entity, &o, Some("t"))?),
            None => None,
        };
        let requested = query_filters::take_text(&mut q, "fields").ok()?;
        let filters = query_filters::filters(&mut q, spec, "product", "Product", Some("t"), 1)?;
        let node = product_tree(requested.as_deref(), PRODUCTS)?;
        q.is_empty().then_some((page, order, filters, node))
    });
    let answer = match parsed {
        Some((page, order, filters, node)) if answerable(&state, req.headers()) => {
            async {
                let Some((ids, count)) = query_filters::page_ids(
                    &state.db,
                    "product",
                    "t.deleted_at is null",
                    &[],
                    &filters,
                    order.as_ref(),
                    &page,
                )
                .await?
                else {
                    return Ok(None);
                };
                Ok(products(&state.db, &ids, &node).await?.and_then(|items| {
                    page_reply("products", items, count, page.offset, page.limit)
                }))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin products", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let parsed = parse_one(req.uri().query(), PRODUCT, product_tree);
    let answer = match parsed {
        Some(node) if answerable(&state, req.headers()) => {
            async {
                let found: Option<String> = sqlx::query_scalar(
                    "select id from product where deleted_at is null and id = $1",
                )
                .bind(&id)
                .fetch_optional(&state.db)
                .await?;
                let Some(found) = found else {
                    return Ok(Some(medusa_http::not_found("Product not found".into())));
                };
                Ok(products(&state.db, &[found], &node)
                    .await?
                    .and_then(|mut p| p.pop())
                    .and_then(|p| reply(StatusCode::OK, json!({ "product": p }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product", answer).await
}

/// `GET /admin/products/:id/variants`: the product's variants (none for an unknown product).
pub async fn product_variants(
    State(state): State<Shared>,
    Path(product): Path<String>,
    req: Request<Body>,
) -> Response {
    let parsed = parse_page(req.uri().query(), PRODUCT_VARIANTS, variant_tree);
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()) => {
            variant_page(&state.db, Some(&product), &page, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product variants", answer).await
}

pub async fn product_variant(
    State(state): State<Shared>,
    Path((product, id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let parsed = parse_one(req.uri().query(), PRODUCT_VARIANT, variant_tree);
    let answer = match parsed {
        Some(node) if answerable(&state, req.headers()) => {
            async {
                let found: Option<String> = sqlx::query_scalar(
                    "select id from product_variant where deleted_at is null \
                     and id = $1 and product_id = $2",
                )
                .bind(&id)
                .bind(&product)
                .fetch_optional(&state.db)
                .await?;
                let Some(found) = found else {
                    return Ok(reply(StatusCode::OK, json!({})));
                };
                Ok(variants(&state.db, &[found], &node)
                    .await?
                    .and_then(|mut v| v.pop())
                    .and_then(|v| reply(StatusCode::OK, json!({ "variant": v }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product variant", answer).await
}

/// `GET /admin/product-variants`: every variant.
pub async fn all_variants(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = parse_page(req.uri().query(), VARIANTS, variant_tree);
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()) => {
            variant_page(&state.db, None, &page, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin variants", answer).await
}

async fn variant_page(
    db: &PgPool,
    product: Option<&str>,
    page: &Page,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let wh = if product.is_some() {
        "deleted_at is null and product_id = $1"
    } else {
        "deleted_at is null and $1::text is null"
    };
    let ids_sql = format!(
        "select id from product_variant where {wh} order by id asc limit {} offset {}",
        page.limit, page.offset
    );
    let count_sql = format!("select count(*) from product_variant where {wh}");
    let (ids, count) = tokio::try_join!(
        sqlx::query_scalar::<_, String>(&ids_sql)
            .bind(product)
            .fetch_all(db),
        sqlx::query_scalar::<_, i64>(&count_sql)
            .bind(product)
            .fetch_one(db)
    )?;
    Ok(variants(db, &ids, node)
        .await?
        .and_then(|items| page_reply("variants", items, count, page.offset, page.limit)))
}

// ---------------------------------------------------------------------------------------------
// The query

fn parse_page(
    raw: Option<&str>,
    config: &str,
    tree: fn(Option<&str>, &str) -> Option<Node>,
) -> Option<(Page, Node)> {
    let mut q = plain_query(raw)?;
    let limit = match q.remove("limit") {
        Some(v) => digits(&v).filter(|n| (1..=MAX_LIMIT).contains(n))?,
        None => DEFAULT_LIMIT,
    };
    let offset = match q.remove("offset") {
        Some(v) => digits(&v)?,
        None => 0,
    };
    let requested = q.remove("fields");
    if !q.is_empty() {
        return None;
    }
    Some((Page { limit, offset }, tree(requested.as_deref(), config)?))
}

pub(super) fn parse_one(
    raw: Option<&str>,
    config: &str,
    tree: fn(Option<&str>, &str) -> Option<Node>,
) -> Option<Node> {
    let mut q = plain_query(raw)?;
    let requested = q.remove("fields");
    if !q.is_empty() {
        return None;
    }
    tree(requested.as_deref(), config)
}

/// `isPricing` of `admin/products/helpers.js`.
fn is_pricing(f: &str) -> bool {
    f.starts_with("variants.prices")
        || f.starts_with("*variants.prices")
        || f.starts_with("prices")
        || f.starts_with("*prices")
}

/// The field list with its pricing fields last, as `remapKeysForProduct` and
/// `remapKeysForVariant` leave it (the renaming to `price_set.prices` is undone here: the tree
/// keeps `prices`, which this module builds itself).
fn remapped(list: Vec<String>) -> Vec<String> {
    let (pricing, rest): (Vec<String>, Vec<String>) = list.into_iter().partition(|f| is_pricing(f));
    rest.into_iter().chain(pricing).collect()
}

/// The product tree, or `None` when it asks for something left to Medusa.
pub(super) fn product_tree(requested: Option<&str>, config: &str) -> Option<Node> {
    product_tree_of(fields::select(requested, model::route(config)))
}

/// [`product_tree`] of a final field list (the product export's).
pub(crate) fn product_tree_of(list: Vec<String>) -> Option<Node> {
    // A product has no prices of its own: Medusa would ask the product module for them.
    if list.iter().any(|f| f.starts_with("prices")) {
        return None;
    }
    let mut node = fields::tree(&remapped(list));
    let own_leaf = [
        "type",
        "collection",
        "tags",
        "images",
        "sales_channels",
        "categories",
    ];
    for (name, child) in &node.children {
        let ok = match name.as_str() {
            n if own_leaf.contains(&n) => child.children.is_empty(),
            "options" => child
                .children
                .iter()
                .all(|(n, c)| n == "values" && c.children.is_empty()),
            "variants" => variant_children_ok(child, true),
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    // Variants picked field by field still come with their id, after the fields asked for.
    if node.child("variants").is_some_and(|v| !v.star()) {
        let variants = node.child_mut("variants");
        if !variants.fields.iter().any(|f| f == "id") {
            variants.fields.push("id".to_owned());
        }
    }
    Some(node)
}

/// The variant tree of the variant routes, or `None` when it asks for something left to Medusa.
pub(super) fn variant_tree(requested: Option<&str>, config: &str) -> Option<Node> {
    let list = fields::select(requested, model::route(config));
    // prepareInventoryQuantityFields, then wrapVariantsWithTotalInventoryQuantity: not ported.
    if list.iter().any(|f| f == "inventory_quantity") {
        return None;
    }
    let mut node = fields::tree(&remapped(list));
    // With the variant's fields picked one by one, asking for `product` adds `product_id` after
    // them, and the product's `id` after its own fields (the ORM selects the foreign key and the
    // key to join the product), as on the Store API.
    if node.child("product").is_some() && !node.star() {
        if !node.fields.iter().any(|f| f == "product_id") {
            node.fields.push("product_id".to_owned());
        }
        let product = node.child_mut("product");
        if !product.star() && !product.fields.iter().any(|f| f == "id") {
            product.fields.push("id".to_owned());
        }
    }
    variant_children_ok(&node, false).then_some(node)
}

/// The relations of a variant answered here: its option values (with their option), its prices
/// (with their rules), its product's own columns on the variant routes, and its images under a
/// product.
fn variant_children_ok(node: &Node, under_product: bool) -> bool {
    let relation_as_field = node.fields.iter().any(|f| {
        model::entity("product", "ProductVariant")
            .prop(f)
            .is_some_and(|p| !p.is_scalar() && !p.is_foreign_key())
            || f == "prices"
    });
    !relation_as_field
        && node
            .children
            .iter()
            .all(|(name, child)| match name.as_str() {
                "options" => child
                    .children
                    .iter()
                    .all(|(n, c)| n == "option" && c.children.is_empty()),
                "prices" => child
                    .children
                    .iter()
                    .all(|(n, c)| n == "price_rules" && c.children.is_empty()),
                "images" => under_product && child.children.is_empty(),
                "product" => !under_product && child.children.is_empty(),
                _ => false,
            })
}

// ---------------------------------------------------------------------------------------------
// Reading

/// The products with these ids, in this order, or `None` when one holds a case left to Medusa.
pub(crate) async fn products(
    db: &PgPool,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let variants_node = node.child("variants");
    let variant_ids: Vec<String> = if variants_node.is_some() && !ids.is_empty() {
        sqlx::query_scalar(
            "select id from product_variant where deleted_at is null and product_id = any($1)",
        )
        .bind(ids)
        .fetch_all(db)
        .await?
    } else {
        vec![]
    };

    // The pivot queries of the root join the product and the to-one relations it loaded.
    let mut joins = String::from("inner join \"product\" as p2 on p0.\"product_id\" = p2.\"id\"");
    for (relation, table, alias) in [
        ("type", "product_type", "p3"),
        ("collection", "product_collection", "p4"),
    ] {
        if node.child(relation).is_some() {
            joins.push_str(&format!(
                " left join \"{table}\" as {alias} on p2.\"{relation}_id\" = {alias}.\"id\" \
                 and {alias}.\"deleted_at\" is null"
            ));
        }
    }
    let mut graph = Graph::new(db, "product").with_root_pivot_joins(&joins);

    let variant_images = variants_node.is_some_and(|v| v.child("images").is_some());
    let option_values = node
        .child("options")
        .is_some_and(|o| o.child("values").is_some());
    let any_images = node.child("images").is_some() || variant_images;
    let prices_node = variants_node.and_then(|v| v.child("prices"));

    let prices = async {
        match prices_node {
            Some(p) => prices(db, &variant_ids, p).await,
            None => Ok(Some(HashMap::new())),
        }
    };
    let assigned = exists_if(
        db,
        variant_images,
        "select exists(select 1 from product_variant_product_image \
         where deleted_at is null and variant_id = any($1))",
        &variant_ids,
    );
    let dropped = exists_if(
        db,
        option_values,
        "select exists(select 1 from product_product_option ppo \
         join product_option_value v on v.option_id = ppo.product_option_id \
           and v.deleted_at is null \
         where ppo.product_id = any($1) and not exists (\
           select 1 from product_product_option_value x \
           where x.product_product_option_id = ppo.id \
             and x.product_option_value_id = v.id and x.deleted_at is null))",
        ids,
    );
    let tie = exists_if(
        db,
        any_images,
        "select exists(select 1 from image where deleted_at is null and product_id = any($1) \
         group by product_id, rank having count(*) > 1)",
        ids,
    );
    let (prices, assigned, dropped, tie) = tokio::try_join!(prices, assigned, dropped, tie)?;
    let (Some(prices), false, false, false) = (prices, assigned, dropped, tie) else {
        return Ok(None);
    };
    if prices_node.is_some() {
        graph = graph.with_rebuilt("ProductVariant", "prices", prices);
    }
    if variant_images {
        graph = graph.with_relation_sql(
            "ProductVariant",
            "images",
            "select v.\"id\" as owner_key, {select} from \"product_variant\" as v \
             inner join \"image\" as x on x.\"product_id\" = v.\"product_id\" \
             where v.\"id\" in ({list}) and x.deleted_at is null order by x.\"rank\" asc",
            "Product",
        );
    }
    graph.fetch("Product", ids, node).await
}

/// The variants with these ids, in this order, or `None` when one holds a case left to Medusa.
pub(super) async fn variants(
    db: &PgPool,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    // When the request loads the product, the pivot queries of the root (`options`) join the
    // variant and the product, as on the Store API ([`crate::store::variants`]).
    let mut graph = Graph::new(db, "product");
    if node.child("product").is_some() {
        graph = graph.with_root_pivot_joins(
            "inner join \"product_variant\" as p2 on p0.\"variant_id\" = p2.\"id\" \
             left join \"product\" as p3 on p2.\"product_id\" = p3.\"id\" and p3.\"deleted_at\" is null",
        );
    }
    if let Some(p) = node.child("prices") {
        let Some(prices) = prices(db, ids, p).await? else {
            return Ok(None);
        };
        graph = graph.with_rebuilt("ProductVariant", "prices", prices);
    }
    graph.fetch("ProductVariant", ids, node).await
}

/// Whether `sql` (one `exists`, bound to `ids`) holds; false without asking when not `wanted`.
async fn exists_if(
    db: &PgPool,
    wanted: bool,
    sql: &str,
    ids: &[String],
) -> Result<bool, sqlx::Error> {
    if !wanted || ids.is_empty() {
        return Ok(false);
    }
    sqlx::query_scalar(sql).bind(ids).fetch_one(db).await
}

/// Each variant's `prices` as `remapVariantResponse` writes them, or `None` when a variant has
/// not exactly one live price set, or a price has rules or belongs to a price list.
async fn prices(
    db: &PgPool,
    variant_ids: &[String],
    price_node: &Node,
) -> Result<Option<HashMap<String, Value>>, sqlx::Error> {
    if variant_ids.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let links = sqlx::query(
        "select l.variant_id, l.price_set_id, \
           exists(select 1 from price_set s where s.id = l.price_set_id and s.deleted_at is null) as live \
         from product_variant_price_set l where l.deleted_at is null and l.variant_id = any($1)",
    )
    .bind(variant_ids)
    .fetch_all(db)
    .await?;
    let mut set_of: HashMap<String, String> = HashMap::new();
    for r in &links {
        let live: bool = r.get("live");
        if !live
            || set_of
                .insert(r.get("variant_id"), r.get("price_set_id"))
                .is_some()
        {
            return Ok(None);
        }
    }
    if set_of.len() != variant_ids.len() {
        return Ok(None);
    }
    let mut set_ids: Vec<String> = Vec::new();
    for v in variant_ids {
        let s = &set_of[v];
        if !set_ids.contains(s) {
            set_ids.push(s.clone());
        }
    }
    let special: bool = sqlx::query_scalar(
        "select exists(select 1 from price p where p.deleted_at is null \
           and p.price_set_id = any($1) and (p.price_list_id is not null \
             or exists(select 1 from price_rule r where r.price_id = p.id and r.deleted_at is null)))",
    )
    .bind(&set_ids)
    .fetch_one(db)
    .await?;
    if special {
        return Ok(None);
    }

    // The price set's prices, as the pricing module reads them.
    let mut set_node = Node::default();
    set_node
        .children
        .push(("prices".to_owned(), fields::tree(&["*".to_owned()])));
    let Some(sets) = Graph::new(db, "pricing")
        .fetch("PriceSet", &set_ids, &set_node)
        .await?
    else {
        return Ok(None);
    };
    if sets.len() != set_ids.len() {
        return Ok(None);
    }
    let star = price_node.star();
    let asked: HashSet<&str> = price_node.fields.iter().map(String::as_str).collect();
    let mut of_set: HashMap<&str, &Vec<Value>> = HashMap::new();
    for (id, set) in set_ids.iter().zip(&sets) {
        let Some(Value::Array(list)) = set.get("prices") else {
            return Ok(None);
        };
        of_set.insert(id.as_str(), list);
    }
    let mut out = HashMap::new();
    for v in variant_ids {
        let mut list = Vec::new();
        for price in of_set[set_of[v].as_str()] {
            let mut p = Map::new();
            for key in PRICE_KEYS {
                if key == "variant_id" {
                    p.insert(key.to_owned(), json!(v));
                } else if key == "id" || star || asked.contains(key) {
                    let Some(value) = price.get(key) else {
                        return Ok(None);
                    };
                    p.insert(key.to_owned(), value.clone());
                }
            }
            p.insert("rules".to_owned(), json!({}));
            list.push(Value::Object(p));
        }
        out.insert(v.clone(), Value::Array(list));
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_fields_go_last() {
        let node = product_tree(Some("id,*variants.prices,*images"), PRODUCTS).unwrap();
        let names: Vec<&str> = node.children.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["images", "variants"]);
        let v = node.child("variants").unwrap();
        assert_eq!(v.fields, ["id"], "variants carry their id");
        assert!(v.child("prices").unwrap().star());
    }

    #[test]
    fn what_is_left_to_medusa() {
        assert!(product_tree(None, PRODUCTS).is_some(), "the defaults");
        assert!(product_tree(Some("id,*variants.calculated_price"), PRODUCTS).is_none());
        assert!(product_tree(Some("id,variants.price_set.id"), PRODUCTS).is_none());
        assert!(product_tree(Some("id,*variants.product"), PRODUCTS).is_none());
        assert!(product_tree(Some("id,prices.amount"), PRODUCTS).is_none());
        assert!(product_tree(Some("id,variants.prices"), PRODUCTS).is_none());
        assert!(variant_tree(None, VARIANTS).is_some(), "the defaults");
        assert!(variant_tree(Some("id,inventory_quantity"), VARIANTS).is_none());
        assert!(variant_tree(Some("id,*images"), VARIANTS).is_none());
        assert!(variant_tree(Some("id,*product.variants"), VARIANTS).is_none());
        assert!(variant_tree(Some("id,*inventory_items"), VARIANTS).is_none());
    }
}
