//! Admin API reads of the catalog, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/...`): product tags, types, collections, categories,
//! inventory items, price lists, products and their variants; and the simplest writes of tags,
//! types, collections, products and variants ([`catalog_writes`], [`product_writes`]). Every
//! other write on these paths goes to Medusa.
//!
//! Who may ask: every `/admin` route runs `authenticate("user", ["session", "bearer",
//! "api-key"])`. Only a plain, valid bearer token of a `user` actor is recognized here
//! ([`crate::auth::bearer`]); a session cookie, a secret API key (Basic) or anything else is left
//! to Medusa, which owns those paths and their 401s. Medusa does not look the user up on a read,
//! so neither does this module. The `authorize` middleware is a no-op without the RBAC module,
//! which a plain Medusa does not install; with RBAC these routes would have to check roles (not
//! ported: rustdusa cannot see `medusa-config`, as for auth settings).
//!
//! Admin query configs have no `allowed` list: any field goes through `fields`, and a field the
//! entity does not have is dropped (seen on Medusa: `fields=nonexistent` answers only `id`), as
//! the generic reader does. A relation it does not know makes it decline.

pub mod catalog_small;
pub mod catalog_writes;
pub mod categories;
pub mod category_writes;
pub mod inventory;
pub mod price_lists;
pub mod product_batches;
pub mod product_depth;
pub mod product_options;
pub mod product_writes;
pub mod products;
pub mod variant_writes;

use crate::store::{or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, auth, fields::Node, graph::Graph, medusa_http, model, query_filters};
use axum::{body::Body, extract::Request, http::HeaderMap, http::StatusCode, response::Response};
use serde_json::{Map, Value, json};

/// Whether an admin read may be answered here: ported routes on, no header only Medusa handles,
/// and a plain bearer token of a `user`.
pub fn answerable(state: &Shared, headers: &HeaderMap) -> bool {
    state.ported
        && !medusa_http::needs_medusa(headers)
        && auth::bearer(headers, state.jwt_secret.as_deref(), "user").is_some()
        && crate::admin::rbac_absent()
}

/// [`answerable`] for a read whose answer does not depend on who asks: any credential Medusa's
/// `authenticate` lets through ([`crate::auth_answers::verdict`]: a valid bearer token of a `user`
/// whatever its HMAC algorithm or claims, a secret API key), a session cookie still left to
/// Medusa.
pub async fn answerable_read(state: &Shared, headers: &HeaderMap) -> bool {
    use crate::auth_answers::{ADMIN, Verdict, verdict};
    state.ported
        && !medusa_http::needs_medusa(headers)
        && crate::admin::rbac_absent()
        && verdict(state, headers, &ADMIN).await == Verdict::Pass
}

/// An admin route that lists or retrieves one kind of entity of the product module with no
/// relation of its own: not deleted, ordered by `id`, `limit`, `offset` and `fields`. A retrieve
/// by an unknown id answers `200 {}`: the route writes `res.json({ <key>: undefined })`.
pub struct Simple {
    pub entity: &'static str,
    pub list_key: &'static str,
    pub one_key: &'static str,
    pub list_config: &'static str,
    pub one_config: &'static str,
    pub default_limit: i64,
}

/// `GET /admin/product-tags` (`refetchEntities`, `product_tag`): limit 20.
pub const PRODUCT_TAGS: Simple = Simple {
    entity: "ProductTag",
    list_key: "product_tags",
    one_key: "product_tag",
    list_config: "admin/product-tags#listProductTagsTransformQueryConfig",
    one_config: "admin/product-tags#retrieveProductTagTransformQueryConfig",
    default_limit: 20,
};

/// `GET /admin/product-types` (`remoteQuery`, `product_type`): limit 10.
pub const PRODUCT_TYPES: Simple = Simple {
    entity: "ProductType",
    list_key: "product_types",
    one_key: "product_type",
    list_config: "admin/product-types#listProductTypesTransformQueryConfig",
    one_config: "admin/product-types#retrieveProductTypeTransformQueryConfig",
    default_limit: 10,
};

/// `GET /admin/collections` (`remoteQuery`, `product_collection`): limit 10. Unlike the Store
/// API's, the admin validator has no default `order`.
pub const COLLECTIONS: Simple = Simple {
    entity: "ProductCollection",
    list_key: "collections",
    one_key: "collection",
    list_config: "admin/collections#listTransformQueryConfig",
    one_config: "admin/collections#retrieveTransformQueryConfig",
    default_limit: 10,
};

/// True when the tree asks for a relation, as a child or as a plain field naming one: these
/// routes answer only the entity's own columns (`products` under them is left to Medusa).
pub(super) fn asks_for_relations(entity: &str, node: &Node) -> bool {
    let e = model::entity("product", entity);
    !node.children.is_empty()
        || node.fields.iter().any(|f| {
            e.prop(f)
                .is_some_and(|p| !p.is_scalar() && !p.is_foreign_key())
        })
}

/// The query of a [`Simple`] list: page and fields, and where [`query_filters`] has the route's
/// filters, those, `q` and `order` on one plain column (as the ORDER BY and its column).
type SimpleQuery = (
    crate::store::Page,
    Node,
    query_filters::Where,
    Option<(String, String)>,
);

fn simple_query(raw: Option<&str>, route: &Simple) -> Option<SimpleQuery> {
    let Some(spec) = query_filters::spec(route.list_config) else {
        let mut q = plain_query(raw)?;
        let page = take_page(&mut q, route.default_limit)?;
        let node = take_fields(&mut q, route.list_config);
        return (q.is_empty() && !asks_for_relations(route.entity, &node)).then_some((
            page,
            node,
            query_filters::Where::default(),
            None,
        ));
    };
    let mut q = query_filters::parse(raw)?;
    let page = query_filters::take_page(&mut q, route.default_limit)?;
    let entity = model::entity("product", route.entity);
    let order = match query_filters::take_text(&mut q, "order").ok()? {
        Some(o) => Some(query_filters::order_by(entity, &o, None)?),
        None => None,
    };
    let node = query_filters::take_fields(&mut q, route.list_config)?;
    let filters = query_filters::filters(&mut q, spec, "product", route.entity, None, 1)?;
    (q.is_empty() && !asks_for_relations(route.entity, &node))
        .then_some((page, node, filters, order))
}

pub async fn simple_list(state: Shared, req: Request<Body>, route: &'static Simple) -> Response {
    let parsed = simple_query(req.uri().query(), route);
    let allowed = parsed.is_some() && answerable_read(&state, req.headers()).await;
    let answer = match parsed {
        Some((page, node, filters, order)) if allowed => {
            let entity = model::entity("product", route.entity);
            let from = match filters.joined() {
                Some(sql) => format!(
                    "from \"{}\" where deleted_at is null and {sql}",
                    entity.table
                ),
                None => format!("from \"{}\" where deleted_at is null", entity.table),
            };
            let order_sql = order
                .as_ref()
                .map_or("id asc", |(sql, _)| sql.as_str())
                .to_owned();
            let ids_sql = format!(
                "select id {from} order by {order_sql} limit {} offset {}",
                page.limit, page.offset
            );
            let count_sql = format!("select count(*) {from}");
            async {
                if let Some((_, column)) = &order
                    && query_filters::has_ties(&state.db, &from, column, &filters.values).await?
                {
                    return Ok(None);
                }
                let mut ids = sqlx::query_scalar::<_, String>(&ids_sql);
                let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
                for v in &filters.values {
                    ids = ids.bind(v);
                    count = count.bind(v);
                }
                let (ids, count) =
                    tokio::try_join!(ids.fetch_all(&state.db), count.fetch_one(&state.db))?;
                let found = Graph::new(&state.db, "product")
                    .fetch(route.entity, &ids, &node)
                    .await?;
                Ok(found.and_then(|items| {
                    page_reply(route.list_key, items, count, page.offset, page.limit)
                }))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, route.list_key, answer).await
}

pub async fn simple_one(
    state: Shared,
    id: String,
    req: Request<Body>,
    route: &'static Simple,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let node = take_fields(&mut q, route.one_config);
        (q.is_empty() && !asks_for_relations(route.entity, &node)).then_some(node)
    });
    let allowed = node.is_some() && answerable_read(&state, req.headers()).await;
    let answer = match node {
        Some(node) if allowed => {
            let entity = model::entity("product", route.entity);
            let sql = format!(
                "select id from \"{}\" where deleted_at is null and id = $1",
                entity.table
            );
            async {
                let found: Option<String> = sqlx::query_scalar(&sql)
                    .bind(&id)
                    .fetch_optional(&state.db)
                    .await?;
                let Some(found) = found else {
                    return Ok(reply(StatusCode::OK, json!({})));
                };
                let items = Graph::new(&state.db, "product")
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

/// `{ <key>: [...], count, offset, limit }`, the page every admin list answers.
pub fn page_reply(
    key: &str,
    items: Vec<Value>,
    count: i64,
    offset: i64,
    limit: i64,
) -> Option<Response> {
    let mut body = Map::new();
    body.insert(key.into(), Value::Array(items));
    body.insert("count".into(), count.into());
    body.insert("offset".into(), offset.into());
    body.insert("limit".into(), limit.into());
    reply(StatusCode::OK, Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;

    fn tree(f: &str, config: &str) -> Node {
        fields::tree(&fields::select(Some(f), model::route(config)))
    }

    #[test]
    fn relations_go_to_medusa() {
        let c = PRODUCT_TAGS.list_config;
        assert!(asks_for_relations("ProductTag", &tree("*products", c)));
        assert!(asks_for_relations("ProductTag", &tree("id,products", c)));
        assert!(asks_for_relations("ProductTag", &tree("products.id", c)));
        assert!(!asks_for_relations(
            "ProductTag",
            &tree("id,value,nonexistent", c)
        ));
        assert!(!asks_for_relations("ProductTag", &tree("+metadata", c)));
    }
}
