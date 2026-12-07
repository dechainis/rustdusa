//! Store API routes that only list or retrieve one kind of entity: not deleted, ordered by id,
//! with `limit`, `offset` and any `fields` the route allows, through the generic reader
//! ([`crate::graph`]). Filters and `q` go to Medusa, as does `products` under these entities
//! (Medusa then applies its published-products rules).

use super::{answerable, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, graph::Graph, medusa_http, model};
use axum::{body::Body, extract::Request, http::StatusCode, response::Response};
use serde_json::{Map, Value, json};

pub struct Simple {
    pub module: &'static str,
    pub entity: &'static str,
    /// The keys of the answer: `product_tags` for the list, `product_tag` for one.
    pub list_key: &'static str,
    pub one_key: &'static str,
    /// As Medusa names it in `<label> with id: <id> was not found`.
    pub label: &'static str,
    pub list_config: &'static str,
    pub one_config: &'static str,
    pub default_limit: i64,
}

pub const PRODUCT_TAGS: Simple = Simple {
    module: "product",
    entity: "ProductTag",
    list_key: "product_tags",
    one_key: "product_tag",
    label: "Product tag",
    list_config: "store/product-tags#listProductTagConfig",
    one_config: "store/product-tags#retrieveProductTagConfig",
    default_limit: 50,
};

pub const PRODUCT_TYPES: Simple = Simple {
    module: "product",
    entity: "ProductType",
    list_key: "product_types",
    one_key: "product_type",
    label: "Product type",
    list_config: "store/product-types#listProductTypeConfig",
    one_config: "store/product-types#retrieveProductTypeConfig",
    default_limit: 50,
};

pub const PRODUCT_OPTIONS: Simple = Simple {
    module: "product",
    entity: "ProductOption",
    list_key: "product_options",
    one_key: "product_option",
    label: "Product option",
    list_config: "store/product-options#listProductOptionConfig",
    one_config: "store/product-options#retrieveProductOptionConfig",
    default_limit: 50,
};

pub async fn list(state: Shared, req: Request<Body>, route: &'static Simple) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, route.default_limit)?;
        let node = take_fields(&mut q, route.list_config);
        (q.is_empty() && !asks_for_products(&node)).then_some((page, node))
    });
    let answer = match parsed {
        Some((page, node)) if answerable(&state, req.headers()).await => {
            let entity = model::entity(route.module, route.entity);
            let live = "where deleted_at is null";
            let ids_sql = format!(
                "select \"{pk}\" from \"{}\" {live} order by \"{pk}\" asc limit {} offset {}",
                entity.table,
                page.limit,
                page.offset,
                pk = entity.pk()
            );
            let count_sql = format!("select count(*) from \"{}\" {live}", entity.table);
            async {
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql).fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(&count_sql).fetch_one(&state.db)
                )?;
                let found = Graph::new(&state.db, route.module)
                    .fetch(route.entity, &ids, &node)
                    .await?;
                Ok(found.and_then(|items| {
                    let mut body = Map::new();
                    body.insert(route.list_key.into(), Value::Array(items));
                    body.insert("count".into(), count.into());
                    body.insert("offset".into(), page.offset.into());
                    body.insert("limit".into(), page.limit.into());
                    reply(StatusCode::OK, Value::Object(body))
                }))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, route.list_key, answer).await
}

pub async fn retrieve(
    state: Shared,
    id: String,
    req: Request<Body>,
    route: &'static Simple,
) -> Response {
    // A missing row is the route's 404 whatever the fields: answered even when they ask for
    // `products` (the row is then read by Medusa).
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, route.one_config);
        q.is_empty().then_some(node)
    });
    let answer = match node {
        Some(node) if answerable(&state, req.headers()).await => {
            let entity = model::entity(route.module, route.entity);
            let sql = format!(
                "select \"{pk}\" from \"{}\" where deleted_at is null and \"{pk}\" = $1",
                entity.table,
                pk = entity.pk()
            );
            async {
                let found: Option<String> = sqlx::query_scalar(&sql)
                    .bind(&id)
                    .fetch_optional(&state.db)
                    .await?;
                let Some(found) = found else {
                    return Ok(Some(medusa_http::not_found(format!(
                        "{} with id: {id} was not found",
                        route.label
                    ))));
                };
                if asks_for_products(&node) {
                    return Ok(None);
                }
                let items = Graph::new(&state.db, route.module)
                    .fetch(route.entity, &[found], &node)
                    .await?;
                Ok(items
                    .and_then(|mut items| items.pop())
                    .and_then(|item| reply(StatusCode::OK, json!({ route.one_key: item }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, route.one_key, answer).await
}

fn asks_for_products(node: &crate::fields::Node) -> bool {
    node.child("products").is_some() || node.fields.iter().any(|f| f == "products")
}
