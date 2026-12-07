//! `GET /store/products`, as Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/store/products`), with any `fields` the route allows.
//!
//! Answered here: `limit`, `offset`, `region_id`, `fields`, one `handle`, one `category_id[0]` and
//! `order` (`-created_at`, `title` or none). Everything else (`q`, `id`, `collection_id`,
//! `country_code`, customer sessions...) goes to Medusa.
//!
//! The products themselves are read by the generic reader ([`crate::graph`]). What is specific
//! to this route, read from Medusa's source and SQL log, and kept on purpose:
//! - published products, of the key's sales channels when the store has more than one sales
//!   channel (with one, Medusa drops that filter), paged by an inner query that groups by product
//!   and orders by the sort key, then the first image rank; the same query is run here, and a
//!   page whose sort keys tie is left to Medusa, whose order would then be arbitrary;
//! - with a `region_id`, `variants.calculated_price` is added to the fields when absent
//!   (`normalizeDataForContext`); it comes from the pricing module: the one price of the region's
//!   currency, tax-inclusive when the currency's price preference says so. A variant priced by a
//!   price list, a price rule or a quantity tier is left to Medusa;
//! - `variants.inventory_quantity` becomes `variants.id` and `variants.manage_inventory` in the
//!   field list (`prepareInventoryQuantityFields`), and the quantity is set, last, on variants
//!   that manage inventory: the stock available at the locations of the key's one sales channel;
//! - `variants.images` is the product's images not assigned to a variant (a page with an
//!   assignment goes to Medusa), and option values are those linked to the product.

use super::{MAX_LIMIT, Page, answerable, digits, is_id, js_number, or_forward, reply};
use crate::{
    Shared,
    fields::{self, Node},
    graph::Graph,
    model,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, postgres::PgRow};
use std::collections::{HashMap, HashSet};

const DEFAULT_LIMIT: i64 = 50;
const PRICE: &str = "variants.calculated_price";
const INVENTORY: &str = "variants.inventory_quantity";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Order {
    Id,
    CreatedDesc,
    Title,
}

impl Order {
    /// The inner query's ORDER BY, as Medusa's ORM writes it for this sort.
    fn sql(self) -> (&'static str, &'static str) {
        match self {
            Order::Id => ("p0.id", "asc"),
            Order::CreatedDesc => ("p0.created_at", "desc"),
            Order::Title => ("p0.title", "asc"),
        }
    }
}

#[derive(Debug)]
struct Query {
    page: Page,
    region: Option<String>,
    handle: Option<String>,
    category: Option<String>,
    order: Order,
    /// The field tree, after the route's own changes to the field list.
    node: Node,
    with_price: bool,
    with_inventory: bool,
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    // A customer session or token can change prices (customer groups): those go to Medusa.
    let anonymous = !req.headers().contains_key(header::AUTHORIZATION)
        && !req.headers().contains_key(header::COOKIE);
    let answer = match parse(req.uri().query()) {
        Some(q) if anonymous && answerable(&state, req.headers()).await => {
            let token = req
                .headers()
                .get("x-publishable-api-key")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            build(&state.db, token, &q).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "products", answer).await
}

fn parse(raw: Option<&str>) -> Option<Query> {
    let mut seen = HashSet::new();
    let mut page = Page {
        limit: DEFAULT_LIMIT,
        offset: 0,
    };
    let (mut region, mut handle, mut category, mut order, mut requested) =
        (None, None, None, Order::Id, None);
    for (k, v) in form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
        if v.contains('\u{FFFD}') || !seen.insert(k.to_string()) {
            return None;
        }
        match k.as_ref() {
            "limit" => page.limit = digits(&v).filter(|n| (1..=MAX_LIMIT).contains(n))?,
            "offset" => page.offset = digits(&v)?,
            "region_id" if is_id(&v) => region = Some(v.into_owned()),
            "fields" => requested = Some(v.into_owned()),
            "handle" if !v.is_empty() => handle = Some(v.into_owned()),
            // `qs` reads `category_id[0]=x` (how the storefront's SDK writes arrays) as `["x"]`.
            "category_id[0]" if is_id(&v) => category = Some(v.into_owned()),
            "order" if v == "-created_at" => order = Order::CreatedDesc,
            "order" if v == "title" => order = Order::Title,
            _ => return None,
        }
    }

    let (node, with_price, with_inventory, _) = field_tree(
        requested.as_deref(),
        "store/products#listProductQueryConfig",
        region.is_some(),
        false,
    )?;
    Some(Query {
        page,
        region,
        handle,
        category,
        order,
        node,
        with_price,
        with_inventory,
    })
}

/// The field tree of a products route after the route's own changes to the field list, with
/// whether it asks for prices and for inventory quantities, and (on the retrieve) whether the
/// request named categories. `None` when prices are asked for without a region.
fn field_tree(
    requested: Option<&str>,
    config: &str,
    with_region: bool,
    retrieve: bool,
) -> Option<(Node, bool, bool, bool)> {
    let mut list = fields::select(requested, model::route(config));
    // normalizeDataForContext: a bare price field means all of it, and a region means prices.
    for f in list.iter_mut() {
        if f == PRICE {
            *f = format!("{PRICE}.*");
        }
    }
    let mut with_price = list.iter().any(|f| f.starts_with(&format!("{PRICE}.")));
    if !with_price && with_region {
        list.push(format!("{PRICE}.*"));
        with_price = true;
    }
    // Prices without a region use the store's default region: left to Medusa.
    if with_price && !with_region {
        return None;
    }
    // prepareInventoryQuantityFields: the quantity is not a field of the query; the two it
    // needs are, and go last when they were not there.
    let with_inventory = list.iter().any(|f| f == INVENTORY);
    if with_inventory {
        list.retain(|f| f != INVENTORY);
        for needed in ["variants.id", "variants.manage_inventory"] {
            if !list.iter().any(|f| f == needed) {
                list.push(needed.to_owned());
            }
        }
    }
    // The retrieve route asks for `categories.is_internal` whatever the fields say, to drop
    // internal categories afterwards, which it does only when the request named categories.
    let mut with_categories = false;
    if retrieve {
        with_categories = list.iter().any(|f| f.starts_with("categories"));
        if !list.iter().any(|f| f == "categories.is_internal") {
            list.push("categories.is_internal".to_owned());
        }
    }
    let mut node = fields::tree(&list);
    // Variants picked field by field still come with their id, after the fields asked for
    // (seen on Medusa; other relations do not).
    if node.child("variants").is_some_and(|v| !v.star()) {
        let variants = node.child_mut("variants");
        if !variants.fields.iter().any(|f| f == "id") {
            variants.fields.push("id".to_owned());
        }
    }
    Some((node, with_price, with_inventory, with_categories))
}

async fn build(db: &PgPool, token: &str, q: &Query) -> Result<Option<Response>, sqlx::Error> {
    // Independent lookups run together: each is a round trip to Postgres.
    let channels = key_channels(db, token);
    let total_channels =
        sqlx::query_scalar::<_, i64>("select count(*) from sales_channel where deleted_at is null")
            .fetch_one(db);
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
    // Medusa filters by `{ id, is_active: true, is_internal: false }`; for an active, public
    // category that is the plain link filter its SQL shows.
    let category_usable = async {
        match &q.category {
            None => Ok(true),
            Some(cat) => {
                sqlx::query_scalar::<_, bool>(
                    "select exists(select 1 from product_category where id = $1 \
                     and deleted_at is null and is_active = true and is_internal = false)",
                )
                .bind(cat)
                .fetch_one(db)
                .await
            }
        }
    };
    let (channels, total_channels, currency, category_usable) =
        tokio::try_join!(channels, total_channels, currency, category_usable)?;
    if channels.is_empty() || !category_usable {
        return Ok(None);
    }
    let currency = currency.map(|c| c.to_lowercase());
    if q.with_price && currency.is_none() {
        return Ok(None);
    }

    // Filters, as in Medusa's count and page queries. With one sales channel or fewer in the
    // store, Medusa drops the sales channel filter.
    let mut wh = String::from("p0.deleted_at is null and p0.status = 'published'");
    let by_channel = total_channels > 1;
    if by_channel {
        wh.push_str(
            " and exists (select 1 from public.product_sales_channel as cm_link_0 where \
             cm_link_0.product_id = p0.id and cm_link_0.deleted_at is null and \
             cm_link_0.sales_channel_id = any($1))",
        );
    } else {
        // Keeps the bind list the same shape in both cases.
        wh.push_str(" and $1::text[] is not null");
    }
    let mut binds = vec![];
    let mut cat_join = "";
    if let Some(h) = &q.handle {
        binds.push(h.clone());
        wh.push_str(&format!(" and p0.handle = ${}", binds.len() + 1));
    }
    if let Some(c) = &q.category {
        binds.push(c.clone());
        wh.push_str(&format!(
            " and p3.product_category_id = ${}",
            binds.len() + 1
        ));
        cat_join = " left join product_category_product as p3 on p0.id = p3.product_id";
    }

    let count_sql = format!("select count(distinct p0.id) from product as p0{cat_join} where {wh}");
    let mut count_q = sqlx::query_scalar::<_, i64>(&count_sql).bind(&channels);
    // The page of ids, by Medusa's inner query, with one neighbour on each side to see ties.
    let (key, dir) = q.order.sql();
    let from = (q.page.offset - 1).max(0);
    let skip = usize::from(q.page.offset > 0);
    let ids_sql = format!(
        "select p0.id, min({key})::text as k from product as p0{cat_join} \
         left join image as pimg on p0.id = pimg.product_id where {wh} group by p0.id \
         order by min({key}) {dir}, min(pimg.rank) asc limit {} offset {from}",
        q.page.limit + 2
    );
    let mut ids_q = sqlx::query(&ids_sql).bind(&channels);
    for b in &binds {
        count_q = count_q.bind(b);
        ids_q = ids_q.bind(b);
    }
    let (count, window) = tokio::try_join!(count_q.fetch_one(db), ids_q.fetch_all(db))?;
    let keys: Vec<String> = window.iter().map(|r| r.get("k")).collect();
    if keys.windows(2).any(|w| w[0] == w[1]) {
        return Ok(None);
    }
    let ids: Vec<String> = window
        .iter()
        .skip(skip)
        .take(q.page.limit as usize)
        .map(|r| r.get("id"))
        .collect();

    let Some(products) = products(db, &ids, q, currency.as_deref(), &channels).await? else {
        return Ok(None);
    };
    Ok(reply(
        StatusCode::OK,
        json!({
            "products": products,
            "count": count,
            "offset": q.page.offset,
            "limit": q.page.limit,
        }),
    ))
}

/// The sales channels of a publishable key.
pub(super) async fn key_channels(db: &PgPool, token: &str) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(
        "select l.sales_channel_id from api_key a \
         join publishable_api_key_sales_channel l \
           on l.publishable_key_id = a.id and l.deleted_at is null \
         where a.token = $1 and a.type = 'publishable' and a.deleted_at is null",
    )
    .bind(token)
    .fetch_all(db)
    .await
}

/// `GET /store/products/:id`. Takes `fields` and `region_id`; anything else (`country_code`,
/// `cart_id`, `sales_channel_id`...) goes to Medusa, as do customer sessions.
///
/// What differs from the list, read from Medusa's route and middlewares:
/// - the product must be published and linked to one of the key's sales channels, whatever the
///   number of sales channels in the store (`applyCrossModuleFilter`, with no count check here);
///   otherwise `404 Product with id: <id> was not found`;
/// - the route pushes `categories.is_internal` to the fields, so every answer has `categories`
///   with at least that key; internal categories are dropped only when the request's fields
///   named categories (`filterOutInternalProductCategories`).
pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let anonymous = !req.headers().contains_key(header::AUTHORIZATION)
        && !req.headers().contains_key(header::COOKIE);
    let parsed = super::plain_query(req.uri().query()).and_then(|mut q| {
        let region = match q.remove("region_id") {
            Some(r) if is_id(&r) => Some(r),
            Some(_) => return None,
            None => None,
        };
        let requested = q.remove("fields");
        // The route validates with the list's `StoreGetProductsParams` but its query config is
        // not a list: `limit` and `offset` are checked as numbers and not used.
        for key in ["limit", "offset"] {
            if let Some(v) = q.remove(key) {
                digits(&v)?;
            }
        }
        if !q.is_empty() {
            return None;
        }
        let (node, with_price, with_inventory, with_categories) = field_tree(
            requested.as_deref(),
            "store/products#retrieveProductQueryConfig",
            region.is_some(),
            true,
        )?;
        Some((
            Query {
                page: Page {
                    limit: 1,
                    offset: 0,
                },
                region,
                handle: None,
                category: None,
                order: Order::Id,
                node,
                with_price,
                with_inventory,
            },
            with_categories,
        ))
    });
    let answer = match parsed {
        Some((q, with_categories))
            if (anonymous
                || (!q.with_price && super::cart_actor::anonymous_or_customer(req.headers())))
                && answerable(&state, req.headers()).await =>
        {
            let token = req
                .headers()
                .get("x-publishable-api-key")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            one(&state.db, token, &id, &q, with_categories).await
        }
        _ => Ok(None),
    };
    let route = super::store_depth::Read::Product(&id);
    super::store_depth::or_refuse(&state, route, req, "product", answer).await
}

async fn one(
    db: &PgPool,
    token: &str,
    id: &str,
    q: &Query,
    with_categories: bool,
) -> Result<Option<Response>, sqlx::Error> {
    let channels = key_channels(db, token);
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
    let (channels, currency) = tokio::try_join!(channels, currency)?;
    if channels.is_empty() {
        return Ok(None);
    }
    let currency = currency.map(|c| c.to_lowercase());
    if q.with_price && currency.is_none() {
        return Ok(None);
    }
    let found: Option<String> = sqlx::query_scalar(
        "select p.id from product p where p.id = $1 and p.deleted_at is null \
         and p.status = 'published' and exists (select 1 from product_sales_channel l \
           where l.product_id = p.id and l.deleted_at is null and l.sales_channel_id = any($2))",
    )
    .bind(id)
    .bind(&channels)
    .fetch_optional(db)
    .await?;
    let Some(found) = found else {
        return Ok(Some(crate::medusa_http::not_found(format!(
            "Product with id: {id} was not found"
        ))));
    };
    let Some(mut found) = products(db, &[found], q, currency.as_deref(), &channels).await? else {
        return Ok(None);
    };
    let Some(mut product) = found.pop() else {
        return Ok(None);
    };
    if with_categories && let Some(Value::Array(categories)) = product.get_mut("categories") {
        categories.retain(|c| c.get("is_internal") != Some(&Value::Bool(true)));
    }
    Ok(reply(StatusCode::OK, json!({ "product": product })))
}

/// The products with these ids, in this order, or `None` when one holds a case left to Medusa.
async fn products(
    db: &PgPool,
    ids: &[String],
    q: &Query,
    currency: Option<&str>,
    channels: &[String],
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let variants_node = q.node.child("variants");
    let variants: Vec<(String, bool)> = if variants_node.is_some() && !ids.is_empty() {
        sqlx::query_as(
            "select id, manage_inventory from product_variant \
             where deleted_at is null and product_id = any($1)",
        )
        .bind(ids)
        .fetch_all(db)
        .await?
    } else {
        vec![]
    };
    let variant_ids: Vec<String> = variants.iter().map(|(id, _)| id.clone()).collect();

    // The pivot queries of the root join the product and the to-one relations it loaded.
    let mut joins = String::from("inner join \"product\" as p2 on p0.\"product_id\" = p2.\"id\"");
    for (relation, table, alias) in [
        ("type", "product_type", "p3"),
        ("collection", "product_collection", "p4"),
    ] {
        if q.node.child(relation).is_some() {
            joins.push_str(&format!(
                " left join \"{table}\" as {alias} on p2.\"{relation}_id\" = {alias}.\"id\" \
                 and {alias}.\"deleted_at\" is null"
            ));
        }
    }
    let mut graph = Graph::new(db, "product").with_root_pivot_joins(&joins);

    let price_node = variants_node.and_then(|v| v.child("calculated_price"));
    // Only the whole price object was checked.
    if price_node.is_some_and(|p| !(p.star() && p.children.is_empty())) {
        return Ok(None);
    }
    let variant_images = variants_node.is_some_and(|v| v.child("images").is_some());
    let option_values = q
        .node
        .child("options")
        .is_some_and(|o| o.child("values").is_some());
    let any_images = q.node.child("images").is_some() || variant_images;
    let managed: Vec<String> = variants
        .iter()
        .filter(|(_, managed)| *managed)
        .map(|(id, _)| id.clone())
        .collect();

    // The route's own lookups, together.
    let prices = async {
        match (price_node, currency) {
            (Some(_), Some(currency)) if q.with_price => prices(db, &variant_ids, currency).await,
            (Some(_), _) => Ok(None),
            (None, _) => Ok(Some(HashMap::new())),
        }
    };
    let stock = async {
        if q.with_inventory && variants_node.is_some() {
            inventory(db, &managed, channels).await
        } else {
            Ok(Some(HashMap::new()))
        }
    };
    // `variants.images` is the product's images not assigned to a variant, plus the variant's
    // own (`assignImagesToVariants`). Only the first part was checked: a page with assignments
    // goes to Medusa.
    let assigned = exists_if(
        db,
        variant_images,
        "select exists(select 1 from product_variant_product_image \
         where deleted_at is null and variant_id = any($1))",
        &variant_ids,
    );
    // Medusa keeps only the option values linked to the product (`filterOptionValues`). Checked
    // only when every value is linked: a page where one would be dropped goes to Medusa.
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
    // Two images of a product with the same rank come back in an arbitrary order.
    let tie = exists_if(
        db,
        any_images,
        "select exists(select 1 from image where deleted_at is null and product_id = any($1) \
         group by product_id, rank having count(*) > 1)",
        ids,
    );
    let (prices, stock, assigned, dropped, tie) =
        tokio::try_join!(prices, stock, assigned, dropped, tie)?;
    let (Some(prices), Some(stock), false, false, false) = (prices, stock, assigned, dropped, tie)
    else {
        return Ok(None);
    };

    if price_node.is_some() {
        graph = graph.with_computed("ProductVariant", "calculated_price", prices);
    }
    if q.with_inventory {
        graph = graph.with_appended("ProductVariant", "inventory_quantity", stock);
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

    graph.fetch("Product", ids, &q.node).await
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

/// `inventory_quantity` per variant that manages inventory (`getVariantAvailability`): for each
/// inventory item the variant needs, the stock available at the sales channel's locations
/// divided by the quantity needed, rounded down; the smallest of them, or `null` with no item.
/// `None` when the key has more than one sales channel (Medusa then refuses) or a number is
/// not plain.
pub(super) async fn inventory(
    db: &PgPool,
    variant_ids: &[String],
    channels: &[String],
) -> Result<Option<HashMap<String, Value>>, sqlx::Error> {
    let [channel] = channels else {
        return Ok(None);
    };
    if variant_ids.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let rows = sqlx::query(
        "select l.variant_id, l.required_quantity::float8 as required, \
           coalesce((select sum(lv.stocked_quantity - lv.reserved_quantity) \
             from inventory_item i join inventory_level lv \
               on lv.inventory_item_id = i.id and lv.deleted_at is null \
             where i.id = l.inventory_item_id and i.deleted_at is null \
               and lv.location_id in (select stock_location_id from sales_channel_stock_location \
                 where sales_channel_id = $2 and deleted_at is null)), 0)::float8 as available \
         from product_variant_inventory_item l \
         where l.deleted_at is null and l.variant_id = any($1)",
    )
    .bind(variant_ids)
    .bind(channel)
    .fetch_all(db)
    .await?;
    let mut out: HashMap<String, Value> = variant_ids
        .iter()
        .map(|id| (id.clone(), Value::Null))
        .collect();
    let mut lowest: HashMap<String, f64> = HashMap::new();
    for r in &rows {
        let (required, available): (f64, f64) = (r.get("required"), r.get("available"));
        let possible = (available / required).floor();
        if !possible.is_finite() || possible.abs() > 9e15 {
            return Ok(None);
        }
        let entry = lowest.entry(r.get("variant_id")).or_insert(possible);
        *entry = entry.min(possible);
    }
    for (variant, quantity) in lowest {
        out.insert(variant, Value::from(quantity as i64));
    }
    Ok(Some(out))
}

/// `calculated_price` per variant id, or `None` when a variant is priced in a way left to Medusa
/// (no price, several candidates, a price list, a price rule or a quantity tier).
pub(super) async fn prices(
    db: &PgPool,
    variant_ids: &[String],
    currency: &str,
) -> Result<Option<HashMap<String, Value>>, sqlx::Error> {
    if variant_ids.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    // The variants' price sets with their candidates from Medusa's pricing query (the currency's
    // prices for quantity 1), and the currency's price preference, together.
    let rows = sqlx::query(
        "select l.variant_id, l.price_set_id, p.id, p.amount::text as amount, p.raw_amount, \
         p.min_quantity::text as min_quantity, p.max_quantity::text as max_quantity, \
         p.price_list_id, p.rules_count \
         from product_variant_price_set l \
         join price_set s on s.id = l.price_set_id and s.deleted_at is null \
         left join price p on p.price_set_id = l.price_set_id and p.currency_code = $2 \
           and p.deleted_at is null and (p.min_quantity <= 1 or p.min_quantity is null) \
         where l.deleted_at is null and l.variant_id = any($1)",
    )
    .bind(variant_ids)
    .bind(currency)
    .fetch_all(db);
    let tax_inclusive = sqlx::query_scalar::<_, bool>(
        "select is_tax_inclusive from price_preference where deleted_at is null \
         and attribute = 'currency_code' and value = $1 order by id asc limit 1",
    )
    .bind(currency)
    .fetch_optional(db);
    let (rows, tax_inclusive) = tokio::try_join!(rows, tax_inclusive)?;
    let tax_inclusive = tax_inclusive.unwrap_or(false);

    let mut set_of: HashMap<String, String> = HashMap::new();
    let mut by_set: HashMap<String, &PgRow> = HashMap::new();
    let mut seen_prices = HashSet::new();
    for r in &rows {
        let (variant, set): (String, String) = (r.get("variant_id"), r.get("price_set_id"));
        if set_of
            .insert(variant, set.clone())
            .is_some_and(|old| old != set)
        {
            return Ok(None);
        }
        let Some(price_id) = r.get::<Option<String>, _>("id") else {
            continue;
        };
        if !seen_prices.insert(price_id) {
            continue;
        }
        let plain = r.get::<Option<String>, _>("price_list_id").is_none()
            && r.get::<i32, _>("rules_count") == 0
            && r.get::<Option<String>, _>("min_quantity").is_none()
            && r.get::<Option<String>, _>("max_quantity").is_none();
        if !plain || by_set.insert(set, r).is_some() {
            return Ok(None);
        }
    }
    if set_of.len() != variant_ids.len() {
        return Ok(None);
    }

    let mut out = HashMap::new();
    for (variant, set) in &set_of {
        let Some(r) = by_set.get(set) else {
            return Ok(None);
        };
        let Some(amount) = js_number(&r.get::<String, _>("amount")) else {
            return Ok(None);
        };
        let raw: Value = r.get::<Option<Value>, _>("raw_amount").into();
        let price_ref = json!({
            "id": r.get::<String, _>("id"),
            "price_list_id": null,
            "price_list_type": null,
            "min_quantity": null,
            "max_quantity": null,
        });
        out.insert(
            variant.clone(),
            json!({
                "id": set,
                "is_calculated_price_price_list": false,
                "is_calculated_price_tax_inclusive": tax_inclusive,
                "calculated_amount": amount,
                "raw_calculated_amount": raw,
                "is_original_price_price_list": false,
                "is_original_price_tax_inclusive": tax_inclusive,
                "original_amount": amount,
                "raw_original_amount": raw,
                "currency_code": currency,
                "calculated_price": price_ref,
                "original_price": price_ref,
            }),
        );
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGION: &str = "region_id=reg_01ABC";
    const CARD: &str = "fields=%2Avariants.calculated_price%2C%2Bvariants.inventory_quantity%2C%2Bmetadata%2C%2Btags%2C%2Acategories";

    #[test]
    fn storefront_queries_are_answered_here() {
        let card = format!(
            "limit=16&offset=0&{REGION}&{CARD}&category_id%5B0%5D=pcat_01X&order=-created_at"
        );
        let q = parse(Some(&card)).unwrap();
        assert_eq!(q.order, Order::CreatedDesc);
        assert_eq!(q.category.as_deref(), Some("pcat_01X"));
        assert!(q.with_price && q.with_inventory);
        let variants = q.node.child("variants").unwrap();
        assert!(variants.child("calculated_price").unwrap().star());
        // The quantity itself is not a field of the query; the two it needs are.
        assert_eq!(variants.fields, ["*", "id", "manage_inventory"]);
    }

    #[test]
    fn a_region_adds_prices_and_prices_need_a_region() {
        let q = parse(Some(REGION)).unwrap();
        assert!(q.with_price);
        assert!(
            q.node
                .child("variants")
                .unwrap()
                .child("calculated_price")
                .is_some()
        );
        let q = parse(None).unwrap();
        assert!(!q.with_price);
        assert!(parse(Some("fields=%2Avariants.calculated_price")).is_none());
    }

    #[test]
    fn anything_else_goes_to_medusa() {
        for extra in [
            "q=casco",
            "id=prod_1",
            "order=created_at",
            "category_id%5B1%5D=pcat_2",
            "category_id=pcat_1",
            "country_code=pe",
            "limit=0",
            "handle=a&handle=b",
            "region_id=x%27%3B--",
        ] {
            assert!(parse(Some(&format!("{CARD}&{extra}"))).is_none(), "{extra}");
        }
    }
}
