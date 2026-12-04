//! `GET /store/products`, as Medusa 2.23 answers the storefront's catalog requests
//! (`@medusajs/medusa/dist/api/store/products`).
//!
//! Answered here: `limit`, `offset`, `region_id`, one of the storefront's three `fields` strings,
//! one `handle`, one `category_id[0]` and `order` (`-created_at`, `title` or none). Everything
//! else (`q`, `id`, `collection_id`, `country_code`, customer sessions...) goes to Medusa.
//!
//! What Medusa does, read from its source and SQL log, and kept here on purpose:
//! - published products of the key's sales channels, paged by an inner query that groups by
//!   product and orders by the sort key, then the first image rank; the same query is run here,
//!   and a page whose sort keys tie is left to Medusa, whose order would then be arbitrary;
//! - variants, option values, tags and categories are loaded with **no ORDER BY**, so in the
//!   order Postgres returns them: the same statements are run here, with the ids inlined as
//!   Medusa's ORM writes them, so Postgres plans them the same way;
//! - `calculated_price` comes from the pricing module: the one price of the region's currency,
//!   tax-inclusive when the currency's price preference says so. A variant priced by a price
//!   list, a price rule or a quantity tier is left to Medusa;
//! - `variants.images` is the product's images not assigned to a variant (no assignment exists in
//!   the recorded store: a page with one goes to Medusa), and option values are those linked to
//!   the product;
//! - `inventory_quantity` is only added to variants that manage inventory: such a page is left to
//!   Medusa;
//! - a category's `parent_category` is the full parent when the same page loaded that parent as a
//!   product category (the ORM's identity map), and `{ "id": ... }` otherwise.

use super::{
    MAX_LIMIT, Page, answerable, digits, js_number, json_col, num_col, opt_str, opt_ts, or_forward,
    reply, ts,
};
use crate::Shared;
use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row, postgres::PgRow};
use std::collections::{HashMap, HashSet};

const DEFAULT_LIMIT: i64 = 50;

/// The storefront's `fields` strings. Each adds to Medusa's default product fields, and each
/// gives the answer a different key order, recorded in [`Shape::tail`].
const CARD_FIELDS: &str =
    "*variants.calculated_price,+variants.inventory_quantity,+metadata,+tags,*categories";
const LIST_FIELDS: &str = "*variants.calculated_price,+variants.inventory_quantity,\
     *variants.images,*variants.options,+metadata,+tags,";
const PAGE_FIELDS: &str = "*variants.calculated_price,+variants.inventory_quantity,\
     *variants.images,*variants.options,+metadata,*tags,*type,*categories";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Shape {
    Card,
    List,
    Page,
}

impl Shape {
    fn from_fields(fields: &str) -> Option<Shape> {
        match fields {
            CARD_FIELDS => Some(Shape::Card),
            LIST_FIELDS => Some(Shape::List),
            PAGE_FIELDS => Some(Shape::Page),
            _ => None,
        }
    }

    fn variant_images(self) -> bool {
        self != Shape::Card
    }

    fn categories(self) -> bool {
        self != Shape::List
    }

    /// The relations after the product's own columns, in the order Medusa writes them.
    fn tail(self) -> &'static [&'static str] {
        match self {
            Shape::Card => &[
                "tags",
                "variants",
                "type",
                "collection",
                "options",
                "images",
                "categories",
            ],
            Shape::List => &[
                "tags",
                "variants",
                "type",
                "collection",
                "options",
                "images",
            ],
            Shape::Page => &[
                "variants",
                "type",
                "collection",
                "options",
                "tags",
                "images",
                "categories",
            ],
        }
    }
}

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
    region: String,
    shape: Shape,
    handle: Option<String>,
    category: Option<String>,
    order: Order,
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
    let mut q = Query {
        page: Page {
            limit: DEFAULT_LIMIT,
            offset: 0,
        },
        region: String::new(),
        shape: Shape::Card,
        handle: None,
        category: None,
        order: Order::Id,
    };
    let mut fields = None;
    for (k, v) in form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
        if v.contains('\u{FFFD}') || !seen.insert(k.to_string()) {
            return None;
        }
        match k.as_ref() {
            "limit" => q.page.limit = digits(&v).filter(|n| (1..=MAX_LIMIT).contains(n))?,
            "offset" => q.page.offset = digits(&v)?,
            "region_id" if is_id(&v) => q.region = v.into_owned(),
            "fields" => fields = Some(Shape::from_fields(&v)?),
            "handle" if !v.is_empty() => q.handle = Some(v.into_owned()),
            // `qs` reads `category_id[0]=x` (how the storefront's SDK writes arrays) as `["x"]`.
            "category_id[0]" if is_id(&v) => q.category = Some(v.into_owned()),
            "order" if v == "-created_at" => q.order = Order::CreatedDesc,
            "order" if v == "title" => q.order = Order::Title,
            _ => return None,
        }
    }
    // Without a region there is no `calculated_price`; without `fields` the shape differs.
    q.shape = fields?;
    (!q.region.is_empty()).then_some(q)
}

/// An id as Medusa generates them (`prod_01...`): safe to inline in SQL, as the ORM does.
fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// `'a', 'b'` for `in (...)`, the way Medusa's ORM inlines ids. `None` when an id is not plain.
fn inline(ids: &[String]) -> Option<String> {
    ids.iter().all(|id| is_id(id)).then(|| {
        ids.iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

async fn build(db: &PgPool, token: &str, q: &Query) -> Result<Option<Response>, sqlx::Error> {
    // Independent lookups run together: each is a round trip to Postgres.
    let channels = sqlx::query_scalar::<_, String>(
        "select l.sales_channel_id from api_key a \
         join publishable_api_key_sales_channel l \
           on l.publishable_key_id = a.id and l.deleted_at is null \
         where a.token = $1 and a.type = 'publishable' and a.deleted_at is null",
    )
    .bind(token)
    .fetch_all(db);
    let total_channels =
        sqlx::query_scalar::<_, i64>("select count(*) from sales_channel where deleted_at is null")
            .fetch_one(db);
    let currency = sqlx::query_scalar::<_, String>(
        "select currency_code from region where id = $1 and deleted_at is null",
    )
    .bind(&q.region)
    .fetch_optional(db);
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
    // With one sales channel or fewer, Medusa drops the sales channel filter.
    if channels.is_empty() || total_channels <= 1 || !category_usable {
        return Ok(None);
    }
    let Some(currency) = currency.map(|c| c.to_lowercase()) else {
        return Ok(None);
    };

    // Filters, as in Medusa's count and page queries.
    let mut wh = String::from(
        "p0.deleted_at is null and p0.status = 'published' and exists (select 1 from \
         public.product_sales_channel as cm_link_0 where cm_link_0.product_id = p0.id and \
         cm_link_0.deleted_at is null and cm_link_0.sales_channel_id = any($1))",
    );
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

    let products = if ids.is_empty() {
        vec![]
    } else {
        match products(db, &ids, &currency, q.shape).await? {
            Some(p) => p,
            None => return Ok(None),
        }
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

/// The products with these ids, in this order, or `None` when one holds a case left to Medusa.
async fn products(
    db: &PgPool,
    ids: &[String],
    currency: &str,
    shape: Shape,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let Some(in_products) = inline(ids) else {
        return Ok(None);
    };

    // Everything keyed by product id, at once.
    let rows = sqlx::query(
        "select p0.id, p0.title, p0.subtitle, p0.description, p0.handle, p0.is_giftcard, \
         p0.discountable, p0.thumbnail, p0.collection_id, p0.type_id, p0.weight::text as weight, \
         p0.length::text as length, p0.height::text as height, p0.width::text as width, \
         p0.hs_code, p0.origin_country, p0.mid_code, p0.material, p0.created_at, p0.updated_at, \
         p0.metadata, t1.id as t1_id, t1.value as t1_value, t1.external_id as t1_external_id, \
         t1.metadata as t1_metadata, t1.created_at as t1_created_at, \
         t1.updated_at as t1_updated_at, t1.deleted_at as t1_deleted_at \
         from product as p0 \
         left join product_type as t1 on p0.type_id = t1.id and t1.deleted_at is null \
         where p0.id = any($1)",
    )
    .bind(ids)
    .fetch_all(db);
    let variants_sql = format!(
        "select p0.id, p0.title, p0.sku, p0.barcode, p0.ean, p0.upc, p0.allow_backorder, \
         p0.manage_inventory, p0.hs_code, p0.origin_country, p0.mid_code, p0.material, \
         p0.weight::text as weight, p0.length::text as length, p0.height::text as height, \
         p0.width::text as width, p0.metadata, p0.variant_rank, p0.thumbnail, p0.product_id, \
         p0.created_at, p0.updated_at, p0.deleted_at \
         from product_variant as p0 where p0.deleted_at is null and p0.product_id in ({in_products})"
    );
    let options_sql = format!(
        "select p0.product_id, p1.id, p1.title, p1.is_exclusive, p1.metadata, p1.created_at, \
         p1.updated_at, p1.deleted_at from product_product_option as p0 \
         inner join product_option as p1 on p0.product_option_id = p1.id \
         inner join product as p2 on p0.product_id = p2.id \
         left join product_type as p3 on p2.type_id = p3.id and p3.deleted_at is null \
         left join product_collection as p4 on p2.collection_id = p4.id and p4.deleted_at is null \
         where p0.product_id in ({in_products}) and p1.deleted_at is null order by p0.id asc"
    );
    let allowed_sql = format!(
        "select ppo.product_id, ppov.product_option_value_id from product_product_option_value \
         as ppov inner join product_product_option as ppo on ppo.id = \
         ppov.product_product_option_id and ppo.deleted_at is null \
         where ppo.product_id in ({in_products}) and ppov.deleted_at is null"
    );
    let tags_sql = format!(
        "select p0.product_id, p1.id, p1.value, p1.external_id, p1.metadata, p1.created_at, \
         p1.updated_at, p1.deleted_at from product_tags as p0 \
         inner join product_tag as p1 on p0.product_tag_id = p1.id \
         inner join product as p2 on p0.product_id = p2.id \
         left join product_type as p3 on p2.type_id = p3.id and p3.deleted_at is null \
         left join product_collection as p4 on p2.collection_id = p4.id and p4.deleted_at is null \
         where p0.product_id in ({in_products}) and p1.deleted_at is null"
    );
    let images_sql = format!(
        "select {IMAGE_COLUMNS_P0} from image as p0 \
         where p0.deleted_at is null and p0.product_id in ({in_products}) order by p0.rank asc"
    );
    let categories = async {
        if shape.categories() {
            categories(db, &in_products).await
        } else {
            Ok(Some(vec![]))
        }
    };
    let (rows, variants, options, allowed, tags, images, categories) = tokio::try_join!(
        rows,
        sqlx::query(&variants_sql).fetch_all(db),
        sqlx::query(&options_sql).fetch_all(db),
        sqlx::query_as::<_, (String, String)>(&allowed_sql).fetch_all(db),
        sqlx::query(&tags_sql).fetch_all(db),
        sqlx::query(&images_sql).fetch_all(db),
        categories,
    )?;
    let Some(categories) = categories else {
        return Ok(None);
    };
    let mut by_id: HashMap<String, &PgRow> = rows.iter().map(|r| (r.get("id"), r)).collect();

    if variants
        .iter()
        .any(|v| v.get::<bool, _>("manage_inventory"))
    {
        return Ok(None);
    }
    let variant_ids: Vec<String> = variants.iter().map(|v| v.get("id")).collect();
    let option_ids: Vec<String> = options.iter().map(|o| o.get("id")).collect();
    let (Some(in_variants), Some(in_options)) = (inline(&variant_ids), inline(&option_ids)) else {
        return Ok(None);
    };

    // Then what is keyed by variant or option id, at once.
    let links = async {
        if variant_ids.is_empty() {
            return Ok((0, 0));
        }
        // `variants.images` is the product's images not assigned to a variant, plus the
        // variant's own (`assignImagesToVariants`). Only the first part was checked: a page
        // with assignments goes to Medusa. Variant option links likewise.
        sqlx::query_as::<_, (i64, i64)>(&format!(
            "select (select count(*) from product_variant_option as p0 \
               inner join product_option_value as p1 on p0.option_value_id = p1.id \
               where p0.variant_id in ({in_variants}) and p1.deleted_at is null), \
             (select count(*) from product_variant_product_image as p0 \
               where p0.deleted_at is null and p0.variant_id in ({in_variants}))"
        ))
        .fetch_one(db)
        .await
    };
    let values = async {
        if option_ids.is_empty() {
            return Ok(vec![]);
        }
        sqlx::query(&format!(
            "select p0.id, p0.value, p0.rank, p0.metadata, p0.option_id, p0.created_at, \
             p0.updated_at, p0.deleted_at from product_option_value as p0 \
             where p0.deleted_at is null and p0.option_id in ({in_options})"
        ))
        .fetch_all(db)
        .await
    };
    let ((option_links, image_links), prices, values) =
        tokio::try_join!(links, prices(db, &variant_ids, currency), values)?;
    if option_links > 0 || (shape.variant_images() && image_links > 0) {
        return Ok(None);
    }
    let Some(prices) = prices else {
        return Ok(None);
    };

    // Medusa keeps only the values linked to the product (`filterOptionValues`). Checked only
    // when every value is linked: a page where one would be dropped goes to Medusa.
    let allowed: HashSet<(String, String)> = allowed.into_iter().collect();
    for o in &options {
        let (pid, oid): (String, String) = (o.get("product_id"), o.get("id"));
        for v in values
            .iter()
            .filter(|v| v.get::<String, _>("option_id") == oid)
        {
            if !allowed.contains(&(pid.clone(), v.get("id"))) {
                return Ok(None);
            }
        }
    }

    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(r) = by_id.remove(id) else {
            return Ok(None);
        };
        if r.get::<Option<String>, _>("collection_id").is_some() {
            return Ok(None);
        }
        let type_id: Option<String> = r.get("type_id");
        let product_type = match (&type_id, r.get::<Option<String>, _>("t1_id")) {
            (None, _) => Value::Null,
            (Some(_), None) => return Ok(None),
            (Some(_), Some(_)) => named(r, "t1_"),
        };

        let mut p = Map::new();
        p.insert("id".into(), id.clone().into());
        for col in ["title", "subtitle", "description", "handle"] {
            p.insert(col.into(), opt_str(r, col));
        }
        p.insert("is_giftcard".into(), r.get::<bool, _>("is_giftcard").into());
        p.insert(
            "discountable".into(),
            r.get::<bool, _>("discountable").into(),
        );
        p.insert("thumbnail".into(), opt_str(r, "thumbnail"));
        p.insert("collection_id".into(), Value::Null);
        p.insert("type_id".into(), type_id.into());
        for col in ["weight", "length", "height", "width"] {
            let Some(n) = num_col(r, col) else {
                return Ok(None);
            };
            p.insert(col.into(), n);
        }
        for col in ["hs_code", "origin_country", "mid_code", "material"] {
            p.insert(col.into(), opt_str(r, col));
        }
        p.insert("created_at".into(), ts(r, "created_at"));
        p.insert("updated_at".into(), ts(r, "updated_at"));
        p.insert("metadata".into(), json_col(r, "metadata"));

        let mut product_images = vec![];
        let mut ranks = HashSet::new();
        for img in images
            .iter()
            .filter(|i| i.get::<String, _>("product_id") == *id)
        {
            // Two images with the same rank come back in an arbitrary order.
            if !ranks.insert(img.get::<i32, _>("rank")) {
                return Ok(None);
            }
            product_images.push(image(img, ""));
        }

        let mut product_variants = vec![];
        for v in variants
            .iter()
            .filter(|v| v.get::<String, _>("product_id") == *id)
        {
            let vid: String = v.get("id");
            let Some(mut m) = variant(v) else {
                return Ok(None);
            };
            if shape.variant_images() {
                m.insert("images".into(), Value::Array(product_images.clone()));
            }
            m.insert("options".into(), Value::Array(vec![]));
            let Some(price) = prices.get(&vid) else {
                return Ok(None);
            };
            m.insert("calculated_price".into(), price.clone());
            product_variants.push(Value::Object(m));
        }

        let product_options: Vec<Value> = options
            .iter()
            .filter(|o| o.get::<String, _>("product_id") == *id)
            .map(|o| {
                let oid: String = o.get("id");
                let mut m = Map::new();
                m.insert("id".into(), oid.clone().into());
                m.insert("title".into(), o.get::<String, _>("title").into());
                m.insert(
                    "is_exclusive".into(),
                    o.get::<bool, _>("is_exclusive").into(),
                );
                m.insert("metadata".into(), json_col(o, "metadata"));
                m.insert("created_at".into(), ts(o, "created_at"));
                m.insert("updated_at".into(), ts(o, "updated_at"));
                m.insert("deleted_at".into(), opt_ts(o, "deleted_at"));
                let vals: Vec<Value> = values
                    .iter()
                    .filter(|v| v.get::<String, _>("option_id") == oid)
                    .map(|v| {
                        let mut m = Map::new();
                        m.insert("id".into(), v.get::<String, _>("id").into());
                        m.insert("value".into(), v.get::<String, _>("value").into());
                        m.insert("rank".into(), v.get::<Option<i32>, _>("rank").into());
                        m.insert("metadata".into(), json_col(v, "metadata"));
                        m.insert("option_id".into(), oid.clone().into());
                        m.insert("created_at".into(), ts(v, "created_at"));
                        m.insert("updated_at".into(), ts(v, "updated_at"));
                        m.insert("deleted_at".into(), opt_ts(v, "deleted_at"));
                        Value::Object(m)
                    })
                    .collect();
                m.insert("values".into(), Value::Array(vals));
                Value::Object(m)
            })
            .collect();

        let product_tags: Vec<Value> = tags
            .iter()
            .filter(|t| t.get::<String, _>("product_id") == *id)
            .map(|t| named(t, ""))
            .collect();

        let product_categories: Vec<Value> = categories
            .iter()
            .filter(|(pid, _)| pid == id)
            .map(|(_, c)| c.clone())
            .collect();

        for key in shape.tail() {
            let v = match *key {
                "tags" => Value::Array(product_tags.clone()),
                "variants" => Value::Array(product_variants.clone()),
                "type" => product_type.clone(),
                "collection" => Value::Null,
                "options" => Value::Array(product_options.clone()),
                "images" => Value::Array(product_images.clone()),
                "categories" => Value::Array(product_categories.clone()),
                _ => unreachable!(),
            };
            p.insert((*key).into(), v);
        }
        out.push(Value::Object(p));
    }
    Ok(Some(out))
}

const IMAGE_COLUMNS_P0: &str = "p0.id, p0.url, p0.metadata, p0.rank, p0.product_id, \
     p0.created_at, p0.updated_at, p0.deleted_at";
fn image(r: &PgRow, p: &str) -> Value {
    let c = |n: &str| format!("{p}{n}");
    let mut m = Map::new();
    m.insert("id".into(), r.get::<String, _>(c("id").as_str()).into());
    m.insert("url".into(), r.get::<String, _>(c("url").as_str()).into());
    m.insert("metadata".into(), json_col(r, &c("metadata")));
    m.insert("rank".into(), r.get::<i32, _>(c("rank").as_str()).into());
    m.insert("product_id".into(), opt_str(r, &c("product_id")));
    m.insert("created_at".into(), ts(r, &c("created_at")));
    m.insert("updated_at".into(), ts(r, &c("updated_at")));
    m.insert("deleted_at".into(), opt_ts(r, &c("deleted_at")));
    Value::Object(m)
}

/// A product type or tag: `id, value, external_id, metadata` and the dates.
fn named(r: &PgRow, p: &str) -> Value {
    let c = |n: &str| format!("{p}{n}");
    let mut m = Map::new();
    m.insert("id".into(), r.get::<String, _>(c("id").as_str()).into());
    m.insert(
        "value".into(),
        r.get::<String, _>(c("value").as_str()).into(),
    );
    m.insert("external_id".into(), opt_str(r, &c("external_id")));
    m.insert("metadata".into(), json_col(r, &c("metadata")));
    m.insert("created_at".into(), ts(r, &c("created_at")));
    m.insert("updated_at".into(), ts(r, &c("updated_at")));
    m.insert("deleted_at".into(), opt_ts(r, &c("deleted_at")));
    Value::Object(m)
}

/// A variant's own columns, in the order Medusa writes them; `None` for a dimension JavaScript
/// would print differently.
fn variant(v: &PgRow) -> Option<Map<String, Value>> {
    let mut m = Map::new();
    for col in ["id", "title"] {
        m.insert(col.into(), v.get::<String, _>(col).into());
    }
    for col in ["sku", "barcode", "ean", "upc"] {
        m.insert(col.into(), opt_str(v, col));
    }
    m.insert(
        "allow_backorder".into(),
        v.get::<bool, _>("allow_backorder").into(),
    );
    m.insert(
        "manage_inventory".into(),
        v.get::<bool, _>("manage_inventory").into(),
    );
    for col in ["hs_code", "origin_country", "mid_code", "material"] {
        m.insert(col.into(), opt_str(v, col));
    }
    for col in ["weight", "length", "height", "width"] {
        m.insert(col.into(), num_col(v, col)?);
    }
    m.insert("metadata".into(), json_col(v, "metadata"));
    m.insert(
        "variant_rank".into(),
        v.get::<Option<i32>, _>("variant_rank").into(),
    );
    m.insert("thumbnail".into(), opt_str(v, "thumbnail"));
    m.insert("product_id".into(), opt_str(v, "product_id"));
    m.insert("created_at".into(), ts(v, "created_at"));
    m.insert("updated_at".into(), ts(v, "updated_at"));
    m.insert("deleted_at".into(), opt_ts(v, "deleted_at"));
    Some(m)
}

/// `calculated_price` per variant id, or `None` when a variant is priced in a way left to Medusa
/// (no price, several candidates, a price list, a price rule or a quantity tier).
async fn prices(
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

const CATEGORY_COLUMNS: [&str; 10] = [
    "id",
    "name",
    "description",
    "handle",
    "mpath",
    "is_active",
    "is_internal",
    "rank",
    "external_id",
    "metadata",
];

/// `(product id, category)` pairs, in the order Medusa's query returns them, with
/// `parent_category` resolved as its identity map would; `None` for a case left to Medusa.
async fn categories(
    db: &PgPool,
    in_products: &str,
) -> Result<Option<Vec<(String, Value)>>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "select p0.product_id, p1.id, p1.name, p1.description, p1.handle, p1.mpath, \
         p1.is_active, p1.is_internal, p1.rank, p1.external_id, p1.metadata, \
         p1.parent_category_id, p1.created_at, p1.updated_at, p1.deleted_at \
         from product_category_product as p0 \
         inner join product_category as p1 on p0.product_category_id = p1.id \
         inner join product as p2 on p0.product_id = p2.id \
         left join product_type as p3 on p2.type_id = p3.id and p3.deleted_at is null \
         left join product_collection as p4 on p2.collection_id = p4.id and p4.deleted_at is null \
         where p0.product_id in ({in_products}) and p1.deleted_at is null"
    ))
    .fetch_all(db)
    .await?;
    let loaded: HashMap<String, &PgRow> = rows.iter().map(|r| (r.get("id"), r)).collect();

    // Parents not loaded on this page are written `{ "id": ... }`; that was checked against a
    // live parent only, so a missing or deleted one goes to Medusa.
    let mut unloaded: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get::<Option<String>, _>("parent_category_id"))
        .filter(|p| !loaded.contains_key(p))
        .collect();
    unloaded.sort();
    unloaded.dedup();
    if !unloaded.is_empty() {
        let live: i64 = sqlx::query_scalar(
            "select count(*) from product_category where id = any($1) and deleted_at is null",
        )
        .bind(&unloaded)
        .fetch_one(db)
        .await?;
        if live != unloaded.len() as i64 {
            return Ok(None);
        }
    }

    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let parent_id: Option<String> = r.get("parent_category_id");
        let parent = match &parent_id {
            None => Value::Null,
            Some(pid) => match loaded.get(pid) {
                // A loaded parent is written without its own `parent_category`; checked only
                // for parents at the root.
                Some(pr) if pr.get::<Option<String>, _>("parent_category_id").is_none() => {
                    let mut m = category_columns(pr);
                    m.insert("parent_category_id".into(), Value::Null);
                    dates(&mut m, pr);
                    Value::Object(m)
                }
                Some(_) => return Ok(None),
                None => json!({ "id": pid }),
            },
        };
        let mut m = category_columns(r);
        m.insert("parent_category_id".into(), parent_id.clone().into());
        m.insert("parent_category".into(), parent);
        dates(&mut m, r);
        out.push((r.get("product_id"), Value::Object(m)));
    }
    Ok(Some(out))
}

fn category_columns(r: &PgRow) -> Map<String, Value> {
    let mut m = Map::new();
    for col in CATEGORY_COLUMNS {
        let v = match col {
            "is_active" | "is_internal" => r.get::<bool, _>(col).into(),
            "rank" => r.get::<i32, _>(col).into(),
            "external_id" => opt_str(r, col),
            "metadata" => json_col(r, col),
            _ => r.get::<String, _>(col).into(),
        };
        m.insert(col.into(), v);
    }
    m
}

fn dates(m: &mut Map<String, Value>, r: &PgRow) {
    m.insert("created_at".into(), ts(r, "created_at"));
    m.insert("updated_at".into(), ts(r, "updated_at"));
    m.insert("deleted_at".into(), opt_ts(r, "deleted_at"));
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGION: &str = "region_id=reg_01ABC";

    #[test]
    fn storefront_queries_are_answered_here() {
        let card = format!(
            "limit=16&offset=0&{REGION}&fields=%2Avariants.calculated_price%2C%2Bvariants.inventory_quantity%2C%2Bmetadata%2C%2Btags%2C%2Acategories&category_id%5B0%5D=pcat_01X&order=-created_at"
        );
        let q = parse(Some(&card)).unwrap();
        assert_eq!(q.shape, Shape::Card);
        assert_eq!(q.order, Order::CreatedDesc);
        assert_eq!(q.category.as_deref(), Some("pcat_01X"));

        let page = format!(
            "limit=12&offset=0&{REGION}&fields=%2Avariants.calculated_price%2C%2Bvariants.inventory_quantity%2C%2Avariants.images%2C%2Avariants.options%2C%2Bmetadata%2C%2Atags%2C%2Atype%2C%2Acategories&handle=a-b"
        );
        let q = parse(Some(&page)).unwrap();
        assert_eq!(q.shape, Shape::Page);
        assert_eq!(q.handle.as_deref(), Some("a-b"));
    }

    #[test]
    fn anything_else_goes_to_medusa() {
        let fields = "fields=%2Avariants.calculated_price%2C%2Bvariants.inventory_quantity%2C%2Bmetadata%2C%2Btags%2C%2Acategories";
        assert!(parse(Some(&format!("{REGION}&{fields}"))).is_some());
        for extra in [
            "q=casco",
            "id=prod_1",
            "order=created_at",
            "category_id%5B1%5D=pcat_2",
            "category_id=pcat_1",
            "country_code=pe",
            "limit=0",
            "handle=a&handle=b",
        ] {
            assert!(
                parse(Some(&format!("{REGION}&{fields}&{extra}"))).is_none(),
                "{extra}"
            );
        }
        assert!(parse(Some(fields)).is_none(), "no region");
        assert!(parse(Some(REGION)).is_none(), "no fields");
        assert!(parse(Some(&format!("region_id=x';--&{fields}"))).is_none());
    }

    #[test]
    fn ids_are_inlined_only_when_plain() {
        assert_eq!(
            inline(&["prod_1".into(), "prod_2".into()]).as_deref(),
            Some("'prod_1', 'prod_2'")
        );
        assert!(inline(&["a'b".into()]).is_none());
    }
}
