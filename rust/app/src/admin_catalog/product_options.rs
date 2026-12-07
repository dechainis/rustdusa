//! Product options on the Admin API, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/product-options`, `admin/products/[id]/options`,
//! `createProductOptionsWorkflow`, `updateProductOptionsWorkflow`, `deleteProductOptionsWorkflow`,
//! `updateProductOptionValuesWorkflow`, `deleteProductOptionValuesWorkflow` and the product
//! module). See `rust/research/admin-product-options.md`.
//!
//! Reads (`query.graph`, a plain bearer token of a `user`, `fields`, `limit`, `offset`):
//! - `GET /admin/product-options` (limit 20) and `/:id`, whose defaults load the option's
//!   `values` and `products`; an unknown id answers `200 {}` (`{ product_option: undefined }`);
//! - `GET /admin/product-options/:id/values` (limit 20) and `/:id/values/:value_id`, which
//!   answers `404 Product option value with id "<v>" was not found for option with id "<o>"`
//!   when the value is not a live value of that option;
//! - `GET /admin/products/:id/options` (limit 50, defaults `id`, `title`): the options a live
//!   pivot links to the product (none for an unknown product).
//!   Rows are ordered by `id`, as the module lists them.
//!
//! Writes (an admin user, no cookie, a JSON body, `fields` only in the query):
//! - `POST /admin/product-options`: `title`, `values` (strings), `ranks` (whole numbers by
//!   value) and `is_exclusive` (false by default): the option and its values (`rank` from
//!   `ranks`, else null); events `product.product-option.created`,
//!   `product.product-option-value.created` per value and the workflow's
//!   `product-option.created`;
//! - `POST /admin/product-options/:id`: `title` and `is_exclusive` of a live option
//!   (`product.product-option.updated`, `product-option.updated`);
//! - `DELETE /admin/product-options/:id`: an option no product ever had: soft delete of the
//!   option and the ORM's cascade on **every** value it has (already deleted ones too, which get
//!   the option's `deleted_at`); `product.product-option.deleted` and `product-option.deleted`
//!   (no event for the values); `{ id, object: "product_option", deleted: true }`;
//! - `POST /admin/product-options/:id/values/:value_id`: a value's `value`
//!   (`product.product-option-value.updated`, `product-option-value.updated`);
//! - `DELETE /admin/product-options/:id/values/:value_id`: a value no product or variant uses:
//!   soft delete, only the workflow's `product-option-value.deleted` (the module's base soft
//!   delete emits nothing); `{ id, object: "product_option_value", deleted: true }`.
//!
//! Left to Medusa: filters, `q`, `order`, `with_deleted`; `fields` naming a relation other than
//! an option's `values` and `products` or a value's `option`, or anything under them; a session
//! cookie or any other credential; `metadata`, `values` or `ranks` on an option update; a
//! repeated value, a rank that is not a whole number or names no value; a title a live global
//! (non-exclusive) option already has; making a global option exclusive (Medusa's 400); a value
//! another live value of the option has; an update that changes nothing; deleting an option some
//! product has or had, or a value a product or variant uses (Medusa's 400s); every id that is not
//! live (Medusa's 404s). This assumes the plain workflows: no hook handlers.

use super::catalog_writes::{
    Published, already_exists, now, object_body, prelude, string, validated,
};
use super::{answerable, page_reply};
use crate::store::{is_id, new_id, or_forward, plain_query, reply, take_fields, take_page};
use crate::validation::schemas::{
    OPTION_CREATE, OPTION_UPDATE, OPTION_VALUE_UPDATE, Q_OPTION, Q_OPTION_VALUE,
};
use crate::{Shared, auth_routes, fields::Node, graph::Graph, medusa_http, model, query_filters};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

const OPTIONS: &str = "admin/product-options#listProductOptionsTransformQueryConfig";
const OPTION: &str = "admin/product-options#retrieveProductOptionsTransformQueryConfig";
const VALUES: &str = "admin/product-options#listProductOptionValuesTransformQueryConfig";
const VALUE: &str = "admin/product-options#retrieveProductOptionValuesTransformQueryConfig";
const PRODUCT_OPTIONS: &str = "admin/products#listOptionConfig";

// ---------------------------------------------------------------------------------------------
// The query

/// The relations answered here, each with no relation under it.
fn tree_ok(entity: &str, node: &Node) -> bool {
    let allowed: &[&str] = if entity == "ProductOption" {
        &["values", "products"]
    } else {
        &["option"]
    };
    let e = model::entity("product", entity);
    let relation_as_field = node.fields.iter().any(|f| {
        e.prop(f)
            .is_some_and(|p| !p.is_scalar() && !p.is_foreign_key())
    });
    !relation_as_field
        && node
            .children
            .iter()
            .all(|(name, child)| allowed.contains(&name.as_str()) && child.children.is_empty())
}

/// `fields` (and on a list `limit` and `offset`) and nothing else.
fn parse(
    raw: Option<&str>,
    config: &str,
    entity: &str,
    list: Option<i64>,
) -> Option<(i64, i64, Node)> {
    let mut q = plain_query(raw)?;
    let (limit, offset) = match list {
        Some(default) => {
            let page = take_page(&mut q, default)?;
            (page.limit, page.offset)
        }
        None => (0, 0),
    };
    let node = with_product_ids(take_fields(&mut q, config));
    (q.is_empty() && tree_ok(entity, &node)).then_some((limit, offset, node))
}

/// Products picked field by field under an option still carry their id, after the fields
/// asked for (a many-to-many relation: the ORM joins its rows by their key).
fn with_product_ids(mut node: Node) -> Node {
    if node.child("products").is_some_and(|p| !p.star()) {
        let products = node.child_mut("products");
        if !products.fields.iter().any(|f| f == "id") {
            products.fields.push("id".to_owned());
        }
    }
    node
}

/// The query of `GET /admin/product-options`: page, fields, the validator's filters and `q`
/// ([`crate::query_filters`]), and `order` on one plain column (its ORDER BY and column).
type OptionsQuery = (
    crate::store::Page,
    Node,
    query_filters::Where,
    Option<(String, String)>,
);

fn options_query(raw: Option<&str>) -> Option<OptionsQuery> {
    let spec = query_filters::spec(OPTIONS)?;
    let mut q = query_filters::parse(raw)?;
    let page = query_filters::take_page(&mut q, 20)?;
    let entity = model::entity("product", "ProductOption");
    let order = match query_filters::take_text(&mut q, "order").ok()? {
        Some(o) => Some(query_filters::order_by(entity, &o, Some("o"))?),
        None => None,
    };
    let node = with_product_ids(query_filters::take_fields(&mut q, OPTIONS)?);
    let filters = query_filters::filters(&mut q, spec, "product", "ProductOption", Some("o"), 1)?;
    (q.is_empty() && tree_ok("ProductOption", &node)).then_some((page, node, filters, order))
}

/// A page of product options for [`options_query`].
async fn options_page(
    state: &Shared,
    (page, node, filters, order): OptionsQuery,
) -> Result<Option<Response>, sqlx::Error> {
    let from = match filters.joined() {
        Some(sql) => format!("from product_option o where o.deleted_at is null and {sql}"),
        None => "from product_option o where o.deleted_at is null".to_owned(),
    };
    if let Some((_, column)) = &order
        && query_filters::has_ties(&state.db, &from, column, &filters.values).await?
    {
        return Ok(None);
    }
    let order_sql = order.as_ref().map_or("o.id asc", |(sql, _)| sql.as_str());
    let ids_sql = format!(
        "select o.id {from} order by {order_sql} limit {} offset {}",
        page.limit, page.offset
    );
    let count_sql = format!("select count(*) {from}");
    let mut ids = sqlx::query_scalar::<_, String>(&ids_sql);
    let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
    for v in &filters.values {
        ids = ids.bind(v);
        count = count.bind(v);
    }
    let (ids, count) = tokio::try_join!(ids.fetch_all(&state.db), count.fetch_one(&state.db))?;
    Ok(fetch(state, "ProductOption", &ids, &node)
        .await?
        .and_then(|items| page_reply("product_options", items, count, page.offset, page.limit)))
}

async fn fetch(
    state: &Shared,
    entity: &'static str,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    Graph::new(&state.db, "product")
        .fetch(entity, ids, node)
        .await
}

/// A page of `entity` rows matching `wh` (bound to `arg`), ordered by `id`.
#[allow(clippy::too_many_arguments)]
async fn page(
    state: &Shared,
    entity: &'static str,
    key: &str,
    wh: &str,
    arg: &str,
    limit: i64,
    offset: i64,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let table = model::entity("product", entity).table.as_str();
    let ids_sql = format!(
        "select id from \"{table}\" o where o.deleted_at is null and {wh} \
         order by id asc limit {limit} offset {offset}"
    );
    let count_sql =
        format!("select count(*) from \"{table}\" o where o.deleted_at is null and {wh}");
    let (ids, count) = tokio::try_join!(
        sqlx::query_scalar::<_, String>(&ids_sql)
            .bind(arg)
            .fetch_all(&state.db),
        sqlx::query_scalar::<_, i64>(&count_sql)
            .bind(arg)
            .fetch_one(&state.db)
    )?;
    Ok(fetch(state, entity, &ids, node)
        .await?
        .and_then(|items| page_reply(key, items, count, offset, limit)))
}

/// No pivot to a product or option value is soft deleted among these options: the reader's
/// pivot queries were not checked against them.
async fn plain_pivots(state: &Shared) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select not exists(select 1 from product_product_option where deleted_at is not null)",
    )
    .fetch_one(&state.db)
    .await
}

// ---------------------------------------------------------------------------------------------
// Reads

/// `GET /admin/product-options`, and the creation.
pub async fn options(State(state): State<Shared>, req: Request<Body>) -> Response {
    if req.method() == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "create product option",
            |state, parts, body| async move { create_option(&state, &parts, &body).await },
        )
        .await;
    }
    if req.method() != Method::GET {
        return state.upstream.forward(req).await;
    }
    let parsed = options_query(req.uri().query());
    let answer = match parsed {
        Some(query) if answerable(&state, req.headers()) => {
            async {
                if !plain_pivots(&state).await? {
                    return Ok(None);
                }
                options_page(&state, query).await
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product options", answer).await
}

/// `/admin/product-options/:id`: read, update, delete.
pub async fn option(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update product option",
            |state, parts, body| async move { update_option(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete product option",
            |state, parts, _| async move { delete_option(&state, &parts, &id).await },
        )
        .await;
    }
    if method != Method::GET {
        return state.upstream.forward(req).await;
    }
    let parsed = parse(req.uri().query(), OPTION, "ProductOption", None);
    let answer = match parsed {
        Some((_, _, node)) if answerable(&state, req.headers()) => {
            async {
                if !plain_pivots(&state).await? {
                    return Ok(None);
                }
                let found: Option<String> = sqlx::query_scalar(
                    "select id from product_option where deleted_at is null and id = $1",
                )
                .bind(&id)
                .fetch_optional(&state.db)
                .await?;
                let Some(found) = found else {
                    return Ok(reply(StatusCode::OK, json!({})));
                };
                Ok(fetch(&state, "ProductOption", &[found], &node)
                    .await?
                    .and_then(|mut l| l.pop())
                    .and_then(|o| reply(StatusCode::OK, json!({ "product_option": o }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product option", answer).await
}

/// `GET /admin/product-options/:id/values`: the option's live values (none for an unknown
/// option).
pub async fn values(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() != Method::GET {
        return state.upstream.forward(req).await;
    }
    let parsed = parse(req.uri().query(), VALUES, "ProductOptionValue", Some(20));
    let answer = match parsed {
        Some((limit, offset, node)) if answerable(&state, req.headers()) => {
            page(
                &state,
                "ProductOptionValue",
                "product_option_values",
                "o.option_id = $1",
                &id,
                limit,
                offset,
                &node,
            )
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product option values", answer).await
}

/// `/admin/product-options/:id/values/:value_id`: read, update, delete.
pub async fn value(
    State(state): State<Shared>,
    Path((option, id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::POST {
        return auth_routes::with_body(state, req, "update option value", |state, parts, body| async move {
            update_value(&state, &parts, &body, &option, &id).await
        })
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete option value",
            |state, parts, _| async move { delete_value(&state, &parts, &option, &id).await },
        )
        .await;
    }
    if method != Method::GET {
        return state.upstream.forward(req).await;
    }
    let parsed = parse(req.uri().query(), VALUE, "ProductOptionValue", None);
    let answer = match parsed {
        Some((_, _, node)) if answerable(&state, req.headers()) => {
            async {
                if !live_value(&state, &option, &id).await? {
                    return Ok(Some(value_not_found(&option, &id)));
                }
                Ok(fetch(
                    &state,
                    "ProductOptionValue",
                    std::slice::from_ref(&id),
                    &node,
                )
                .await?
                .and_then(|mut l| l.pop())
                .and_then(|v| reply(StatusCode::OK, json!({ "product_option_value": v }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product option value", answer).await
}

fn value_not_found(option: &str, id: &str) -> Response {
    medusa_http::not_found(format!(
        "Product option value with id \"{id}\" was not found for option with id \"{option}\""
    ))
}

async fn live_value(state: &Shared, option: &str, id: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from product_option_value v \
         where v.id = $1 and v.option_id = $2 and v.deleted_at is null)",
    )
    .bind(id)
    .bind(option)
    .fetch_one(&state.db)
    .await
}

/// `GET /admin/products/:id/options`: the options a live pivot links to the product.
pub async fn product_options(
    State(state): State<Shared>,
    Path(product): Path<String>,
    req: Request<Body>,
) -> Response {
    let parsed = parse(
        req.uri().query(),
        PRODUCT_OPTIONS,
        "ProductOption",
        Some(50),
    );
    let answer = match parsed {
        Some((limit, offset, node)) if answerable(&state, req.headers()) => {
            async {
                if !plain_pivots(&state).await? {
                    return Ok(None);
                }
                let wh = "exists(select 1 from product_product_option ppo \
                          join product p on p.id = ppo.product_id and p.deleted_at is null \
                          where ppo.product_option_id = o.id and ppo.product_id = $1)";
                page(
                    &state,
                    "ProductOption",
                    "product_options",
                    wh,
                    &product,
                    limit,
                    offset,
                    &node,
                )
                .await
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin product options of a product", answer).await
}

// ---------------------------------------------------------------------------------------------
// Writes

/// The answer's tree for a write: `fields` only, with the relations the reads answer.
fn write_node(parts: &Parts, config: &str, entity: &str) -> Option<Node> {
    parse(parts.uri.query(), config, entity, None).map(|(_, _, n)| n)
}

/// The row once written: the request cannot be forwarded any more, so a read the reader
/// declines is a 500.
async fn written(
    state: &Shared,
    entity: &'static str,
    key: &str,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let found = fetch(state, entity, &[id.to_owned()], node).await?;
    Ok(Some(
        found
            .and_then(|mut l| l.pop())
            .and_then(|row| reply(StatusCode::OK, json!({ key: row })))
            .unwrap_or_else(|| {
                medusa_http::json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "code": "unknown_error", "type": "unknown_error",
                             "message": "An unknown error occurred." }),
                )
            }),
    ))
}

struct NewOption {
    title: String,
    values: Vec<(String, Option<i32>)>,
    is_exclusive: bool,
    metadata: Option<Map<String, Value>>,
    /// The first key of `ranks` that names no value: `createOptions_`'s 400.
    unranked: Option<String>,
}

/// `AdminCreateProductOption` (strict).
fn new_option(body: &Map<String, Value>) -> Option<NewOption> {
    let mut title = None;
    let mut values: Option<Vec<String>> = None;
    let mut ranks: Option<&Map<String, Value>> = None;
    let mut is_exclusive = false;
    let mut metadata = None;
    for (k, v) in body {
        match k.as_str() {
            "title" => title = Some(string(v)?),
            "values" => values = Some(v.as_array()?.iter().map(string).collect::<Option<_>>()?),
            "ranks" => ranks = Some(v.as_object()?),
            "is_exclusive" => is_exclusive = v.as_bool()?,
            "metadata" => {
                metadata = match v {
                    Value::Null => None,
                    v => Some(crate::store::customer_writes::metadata(v)?),
                }
            }
            _ => return None,
        }
    }
    let values = values?;
    // `Object.keys(ranks)`: keys that look like array indexes come first in JavaScript.
    if ranks.is_some_and(|r| {
        r.keys()
            .any(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_digit()))
    }) {
        return None;
    }
    let unranked = ranks.and_then(|r| r.keys().find(|k| !values.contains(k)).cloned());
    if unranked.is_some() {
        return Some(NewOption {
            title: title?,
            values: Vec::new(),
            is_exclusive,
            metadata,
            unranked,
        });
    }
    let distinct: HashSet<&String> = values.iter().collect();
    if distinct.len() != values.len() {
        return None;
    }
    let mut out = Vec::new();
    for v in &values {
        let rank = match ranks.and_then(|r| r.get(v)) {
            Some(n) => Some(i32::try_from(n.as_i64()?).ok()?),
            None => None,
        };
        out.push((v.clone(), rank));
    }
    if ranks.is_some_and(|r| r.keys().any(|k| !distinct.contains(k))) {
        return None;
    }
    Some(NewOption {
        title: title?,
        values: out,
        is_exclusive,
        metadata,
        unranked: None,
    })
}

/// Whether a live global option other than `except` has this title (the unique index).
async fn global_title_taken(
    tx: &mut sqlx::PgConnection,
    title: &str,
    except: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from product_option where deleted_at is null \
         and not is_exclusive and title = $1 and id <> $2)",
    )
    .bind(title)
    .bind(except)
    .fetch_one(&mut *tx)
    .await
}

async fn create_option(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = write_node(parts, OPTION, "ProductOption") else {
        return Ok(None);
    };
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    let valid = validated(parts, &object, &OPTION_CREATE, &Q_OPTION);
    let Some(o) = new_option(&object) else {
        return Ok(None);
    };
    if let Some(value) = &o.unranked {
        return Ok(valid.then(|| {
            crate::validation::invalid(&format!(
                "Value \"{value}\" is assigned a rank but is not defined in the list of values."
            ))
        }));
    }
    let mut tx = state.db.begin().await?;
    if !o.is_exclusive && global_title_taken(&mut tx, &o.title, "").await? {
        return Ok(if valid {
            already_exists("product_option", "title", &o.title)
        } else {
            None
        });
    }
    let id = new_id("opt");
    let at = now();
    sqlx::query(
        "insert into product_option (id, title, is_exclusive, metadata, created_at, updated_at) \
         values ($1, $2, $3, $5, $4, $4)",
    )
    .bind(&id)
    .bind(&o.title)
    .bind(o.is_exclusive)
    .bind(at)
    .bind(o.metadata.clone().map(Value::Object))
    .execute(&mut *tx)
    .await?;
    let mut published = Published::new();
    published.workflow("product-option.created", &id);
    published.module(
        "product.product-option.created",
        "product",
        "product_option",
        "created",
        &id,
    );
    for (value, rank) in &o.values {
        let value_id = new_id("optval");
        sqlx::query(
            "insert into product_option_value (id, value, rank, option_id, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $5)",
        )
        .bind(&value_id)
        .bind(value)
        .bind(rank)
        .bind(&id)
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
    }
    tx.commit().await?;
    published.emit(events, "product option created").await;
    written(state, "ProductOption", "product_option", &id, &node).await
}

/// `AdminUpdateProductOption`, only `title` and `is_exclusive`.
fn option_update(body: &Map<String, Value>) -> Option<(Option<String>, Option<bool>)> {
    let mut title = None;
    let mut exclusive = None;
    for (k, v) in body {
        match k.as_str() {
            "title" => title = Some(string(v)?),
            "is_exclusive" => exclusive = Some(v.as_bool()?),
            _ => return None,
        }
    }
    Some((title, exclusive))
}

async fn update_option(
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
    let Some(node) = write_node(parts, OPTION, "ProductOption") else {
        return Ok(None);
    };
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    let valid = validated(parts, &object, &OPTION_UPDATE, &Q_OPTION);
    if valid {
        // `updateProductOptionsStep` lists the options of its selector first.
        let live: bool = sqlx::query_scalar(
            "select exists(select 1 from product_option where id = $1 and deleted_at is null)",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await?;
        if !live {
            return Ok(Some(crate::medusa_http::not_found(format!(
                "Product option with id \"{id}\" not found"
            ))));
        }
    }
    let Some((title, exclusive)) = option_update(&object) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<(String, bool)> = sqlx::query_as(
        "select title, is_exclusive from product_option where id = $1 and deleted_at is null \
         for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((current_title, current_exclusive)) = row else {
        return Ok(None);
    };
    // "Cannot change product option ... from global to exclusive."
    if exclusive == Some(true) && !current_exclusive {
        return Ok(None);
    }
    let new_title = title.clone().unwrap_or_else(|| current_title.clone());
    let new_exclusive = exclusive.unwrap_or(current_exclusive);
    if new_title == current_title && new_exclusive == current_exclusive {
        return Ok(None);
    }
    if !new_exclusive && global_title_taken(&mut tx, &new_title, id).await? {
        return Ok(if valid {
            already_exists("product_option", "title", &new_title)
        } else {
            None
        });
    }
    sqlx::query(
        "update product_option set title = $2, is_exclusive = $3, updated_at = $4 where id = $1",
    )
    .bind(id)
    .bind(&new_title)
    .bind(new_exclusive)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.workflow("product-option.updated", id);
    published.module(
        "product.product-option.updated",
        "product",
        "product_option",
        "updated",
        id,
    );
    published.emit(events, "product option updated").await;
    written(state, "ProductOption", "product_option", id, &node).await
}

async fn delete_option(
    state: &Shared,
    parts: &Parts,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) || parts.uri.query().is_some() {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    // `canDeleteProductOption`: a live pivot of a live product to the live option refuses it.
    let blocked: bool = sqlx::query_scalar(
        "select exists(select 1 from product_product_option ppo \
           join product p on p.id = ppo.product_id \
           join product_option po on po.id = ppo.product_option_id \
           where ppo.product_option_id = $1 and ppo.deleted_at is null \
           and p.deleted_at is null and po.deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if blocked {
        return Ok(Some(crate::validation::invalid(
            "Cannot delete product options that are associated with products.",
        )));
    }
    let row: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from product_option where id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if row.is_none() {
        // No such option: nothing is deleted, the module emits nothing, the workflow its event.
        tx.commit().await?;
        let mut published = Published::new();
        published.workflow("product-option.deleted", id);
        published.emit(events, "product option deleted").await;
        return Ok(reply(
            StatusCode::OK,
            json!({ "id": id, "object": "product_option", "deleted": true }),
        ));
    }
    let ok: bool = sqlx::query_scalar(
        "select exists(select 1 from product_option where id = $1 and deleted_at is null) \
         and not exists(select 1 from product_product_option where product_option_id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !ok {
        return Ok(None);
    }
    let at = now();
    sqlx::query("update product_option set updated_at = $2, deleted_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    // The ORM's cascade: every value, deleted or not, takes the option's `deleted_at`.
    sqlx::query(
        "update product_option_value set updated_at = $2, deleted_at = $3 where option_id = $1",
    )
    .bind(id)
    .bind(now())
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.workflow("product-option.deleted", id);
    published.module(
        "product.product-option.deleted",
        "product",
        "product_option",
        "deleted",
        id,
    );
    published.emit(events, "product option deleted").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "product_option", "deleted": true }),
    ))
}

async fn update_value(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    option: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) || !is_id(option) {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    let Some(node) = write_node(parts, VALUE, "ProductOptionValue") else {
        return Ok(None);
    };
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    // The route's `retrieveProductOptionValue` before the workflow.
    if validated(parts, &object, &OPTION_VALUE_UPDATE, &Q_OPTION_VALUE)
        && !live_value(state, option, id).await?
    {
        return Ok(Some(value_not_found(option, id)));
    }
    let Some(new_value) = (match (object.len(), object.get("value")) {
        (1, Some(v)) => string(v),
        _ => None,
    }) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let current: Option<String> = sqlx::query_scalar(
        "select value from product_option_value where id = $1 and option_id = $2 \
         and deleted_at is null for update",
    )
    .bind(id)
    .bind(option)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none_or(|v| v == new_value) {
        return Ok(None);
    }
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from product_option_value where option_id = $1 and value = $2 \
         and deleted_at is null)",
    )
    .bind(option)
    .bind(&new_value)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Ok(None);
    }
    sqlx::query("update product_option_value set value = $2, updated_at = $3 where id = $1")
        .bind(id)
        .bind(&new_value)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.workflow("product-option-value.updated", id);
    published.module(
        "product.product-option-value.updated",
        "product",
        "product_option_value",
        "updated",
        id,
    );
    published.emit(events, "option value updated").await;
    written(
        state,
        "ProductOptionValue",
        "product_option_value",
        id,
        &node,
    )
    .await
}

async fn delete_value(
    state: &Shared,
    parts: &Parts,
    option: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if !is_id(id) || !is_id(option) || parts.uri.query().is_some() {
        return Ok(None);
    }
    let Some(events) = prelude(state, parts).await else {
        return Ok(None);
    };
    if !live_value(state, option, id).await? {
        return Ok(Some(value_not_found(option, id)));
    }
    // `validateOptionValuesNotAssociatedWithProducts_`: a live pivot row holding the value.
    let held: bool = sqlx::query_scalar(
        "select exists(select 1 from product_product_option_value \
         where product_option_value_id = $1 and deleted_at is null)",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    if held {
        return Ok(Some(crate::validation::invalid(
            "Cannot delete product option values that are associated with products.",
        )));
    }
    let mut tx = state.db.begin().await?;
    let ok: bool = sqlx::query_scalar(
        "select exists(select 1 from product_option_value v where v.id = $1 \
           and v.option_id = $2 and v.deleted_at is null) \
         and not exists(select 1 from product_product_option_value where product_option_value_id = $1) \
         and not exists(select 1 from product_variant_option where option_value_id = $1)",
    )
    .bind(id)
    .bind(option)
    .fetch_one(&mut *tx)
    .await?;
    if !ok {
        return Ok(None);
    }
    sqlx::query("update product_option_value set updated_at = $2, deleted_at = $2 where id = $1")
        .bind(id)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.workflow("product-option-value.deleted", id);
    published.emit(events, "option value deleted").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "product_option_value", "deleted": true }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn option_bodies() {
        let b = |v: Value| new_option(v.as_object().unwrap());
        let o = b(json!({"title": "M", "values": ["a", "b"], "ranks": {"b": 2}})).unwrap();
        assert_eq!(
            o.values,
            vec![("a".to_owned(), None), ("b".to_owned(), Some(2))]
        );
        assert!(!o.is_exclusive);
        assert!(b(json!({"title": "M", "values": ["a", "a"]})).is_none());
        let unranked = b(json!({"title": "M", "values": ["a"], "ranks": {"a": 1, "x": 1}}));
        assert_eq!(unranked.unwrap().unranked.as_deref(), Some("x"));
        assert!(b(json!({"title": "M", "values": ["a"], "ranks": {"1": 1}})).is_none());
        assert!(b(json!({"title": "M", "values": ["a"], "ranks": {"a": 1.5}})).is_none());
        let meta = b(json!({"title": "M", "values": ["a"], "metadata": {"k": 1}})).unwrap();
        assert_eq!(meta.metadata.unwrap()["k"], 1);
        assert!(b(json!({"values": ["a"]})).is_none());
    }

    #[test]
    fn relations_left_to_medusa() {
        let t = |f: &str, c: &str, e: &str| parse(Some(&format!("fields={f}")), c, e, None);
        assert!(
            parse(None, OPTION, "ProductOption", None).is_some(),
            "the defaults"
        );
        assert!(t("*products.variants", OPTION, "ProductOption").is_none());
        assert!(t("id,values", OPTION, "ProductOption").is_none());
        assert!(t("id,*option", VALUE, "ProductOptionValue").is_some());
        assert!(t("id,*variants", VALUE, "ProductOptionValue").is_none());
        assert!(parse(Some("title=x"), OPTIONS, "ProductOption", Some(20)).is_none());
    }
}
