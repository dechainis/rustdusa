//! Ported Admin API routes: the first reads (`@medusajs/medusa/dist/api/admin`).
//!
//! Medusa authenticates every `/admin` route with `authenticate("user", ["bearer", "session",
//! "api-key"])` (`framework/dist/http/router.js`): a session cookie, a bearer JWT of a `user`
//! actor, or a secret API key sent as HTTP Basic. Here only the plain bearer JWT is recognized
//! ([`crate::auth::bearer`]: no cookie, HS256 with `JWT_SECRET`, an actor id, no MFA); anything
//! else, a missing credential included, goes to Medusa, which owns its 401s and the API key path
//! (its actor is the key, which `/admin/users/me` and the routes that record who acted read).
//!
//! The routes here are Medusa's plain list and retrieve routes on one entity: `remoteQuery` on
//! the entity, not deleted, ordered by its key (or by `order`), with `limit`, `offset` and any
//! `fields` (the admin query configs have no allowlist), through the generic reader
//! ([`crate::graph`]). Filters, `q` and `with_deleted` go to Medusa.
//!
//! The routes carry `authorize(...)` RBAC policies, which are a no-op when the RBAC module is
//! not installed (`MedusaModule.isInstalled(Modules.RBAC)`): a plain Medusa. With it installed
//! (its `rbac_role` table exists), every admin route here is forwarded.

pub mod api_key_writes;
pub mod api_keys;
pub mod campaign_promotions;
pub mod change_lists;
pub mod configuration;
pub mod claims;
pub mod currencies;
pub mod draft_order_writes;
pub mod draft_orders;
pub mod drafts;
pub mod exchanges;
pub mod exports;
pub mod files_exports;
pub mod fulfillment_set_writes;
pub mod fulfillments;
pub mod layouts;
pub mod locales;
pub mod misc_reads;
pub mod order_edits;
pub mod order_lifecycle;
pub mod order_money;
pub mod order_refusals;
pub mod order_rest;
pub mod orders;
pub mod payment_writes;
pub mod payments;
pub mod reason_writes;
pub mod region_writes;
pub mod regions;
pub mod return_receive;
pub mod return_writes;
pub mod returns;
pub mod sales_channels;
pub mod settings_reads;
pub mod settings_writes;
pub mod shipping_option_writes;
pub mod shipping_profiles;
pub mod stock_locations;
pub mod stores;
pub mod tax_regions;
pub mod tax_writes;
pub mod taxes;
pub mod translation_writes;
pub mod translations;
pub mod user_writes;
pub mod users;
pub mod users_writes;
pub mod view_writes;
pub mod workflow_execution_writes;
pub mod workflow_executions;
pub mod writes;

use crate::{
    Shared, auth,
    fields::Node,
    graph::Graph,
    medusa_http, model, query_filters,
    store::{or_forward, plain_query, reply, take_fields, take_page},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::OnceLock;

/// The user a request is authenticated as, when a ported admin route may answer it: ported routes
/// on, no header only Medusa handles, a plain valid bearer token of a `user` actor, and no RBAC
/// module.
pub async fn admin_user(state: &Shared, headers: &HeaderMap) -> Option<auth::AuthContext> {
    if !state.ported || medusa_http::needs_medusa(headers) {
        return None;
    }
    let user = auth::bearer(headers, state.jwt_secret.as_deref(), "user")?;
    (!rbac_installed(&state.db).await).then_some(user)
}

static RBAC: OnceLock<bool> = OnceLock::new();

/// Whether the RBAC module is installed (its table exists). Checked once; a failed check counts
/// as installed, so the routes forward.
async fn rbac_installed(db: &sqlx::PgPool) -> bool {
    if let Some(&installed) = RBAC.get() {
        return installed;
    }
    match sqlx::query_scalar::<_, bool>("select to_regclass('public.rbac_role') is not null")
        .fetch_one(db)
        .await
    {
        Ok(installed) => *RBAC.get_or_init(|| installed),
        Err(_) => true,
    }
}

/// [`rbac_installed`] for the routes that check synchronously (`admin_catalog`, `admin_customers`):
/// true only once the check ran and found no RBAC module. [`warm`] runs it at startup; until it
/// has, those routes forward.
pub fn rbac_absent() -> bool {
    RBAC.get() == Some(&false)
}

/// Runs the RBAC check once, at startup.
pub async fn warm(db: sqlx::PgPool) {
    rbac_installed(&db).await;
}

/// What Medusa answers for a retrieve of a key that is not there.
pub enum NotFound {
    /// `404 {"type":"not_found","message": "<prefix><key><suffix>"}`.
    Message(&'static str, &'static str),
    /// `200 {}`: the route writes `res.json({ <one_key>: undefined })`.
    Empty,
}

/// One admin resource read through Medusa's plain list and retrieve routes.
pub struct Resource {
    pub module: &'static str,
    pub entity: &'static str,
    /// The keys of the answer: `users` for the list, `user` for one.
    pub list_key: &'static str,
    pub one_key: &'static str,
    pub list_config: &'static str,
    pub one_config: &'static str,
    /// The `limit` default of the route's validator (`createFindParams`).
    pub default_limit: i64,
    pub not_found: NotFound,
    /// The retrieve matches the key in lower case (the currency module stores codes so).
    pub lower_case_key: bool,
    /// Whether `order` is taken as it is: where Medusa's root query reads one table, so Postgres
    /// orders ties the same way for the statement run here. Elsewhere (the root query joins) an
    /// `order` is taken only when its column has no repeated value among the rows filtered.
    pub orderable: bool,
    /// What the entity's module does to each root row after reading it (`omitToken` of the API
    /// key module).
    pub finish: Option<fn(&mut Map<String, Value>)>,
    /// A query that, when it returns true, sends the route to Medusa: data this port does not
    /// write the same way yet.
    pub declines_when: Option<&'static str>,
}

/// The query of a list on `resource`: page, `order`, fields, and the filters of
/// [`crate::query_filters`] when the route's are ported (none otherwise).
fn list_query(
    raw: Option<&str>,
    resource: &Resource,
) -> Option<(crate::store::Page, Option<String>, Node, query_filters::Where)> {
    let Some(spec) = query_filters::spec(resource.list_config) else {
        let mut q = plain_query(raw)?;
        let page = take_page(&mut q, resource.default_limit)?;
        let order = match q.remove("order") {
            Some(order) => Some(order_by(resource, &order)?),
            None => None,
        };
        let mut node = take_fields(&mut q, resource.list_config);
        query_filters::drop_bare_star(&mut node);
        return q
            .is_empty()
            .then_some((page, order, node, query_filters::Where::default()));
    };
    let mut q = query_filters::parse(raw)?;
    let page = query_filters::take_page(&mut q, resource.default_limit)?;
    let order = match query_filters::take_text(&mut q, "order").ok()? {
        Some(order) => Some(order_by(resource, &order)?),
        None => None,
    };
    let node = query_filters::take_fields(&mut q, resource.list_config)?;
    let filters = query_filters::filters(&mut q, spec, resource.module, resource.entity, None, 1)?;
    q.is_empty().then_some((page, order, node, filters))
}

/// A list route on `resource`: `GET /admin/<resource>`.
pub async fn list(state: Shared, req: Request<Body>, resource: &'static Resource) -> Response {
    let parsed = list_query(req.uri().query(), resource);
    let answer = match parsed {
        Some((page, order, node, filters)) if admin_user(&state, req.headers()).await.is_some() => {
            let entity = model::entity(resource.module, resource.entity);
            let pk = entity.pk();
            let tie_check = order.is_some() && !resource.orderable;
            let order = order.unwrap_or_else(|| format!("\"{pk}\" asc"));
            let live = match filters.joined() {
                Some(sql) => format!("where deleted_at is null and {sql}"),
                None => "where deleted_at is null".to_owned(),
            };
            let ids_sql = format!(
                "select \"{pk}\" from \"{}\" {live} order by {order} limit {} offset {}",
                entity.table, page.limit, page.offset
            );
            let count_sql = format!("select count(*) from \"{}\" {live}", entity.table);
            async {
                if tie_check {
                    let column = order.rsplit_once(' ').map_or("", |(c, _)| c);
                    let from = format!("from \"{}\" {live}", entity.table);
                    if query_filters::has_ties(&state.db, &from, column, &filters.values).await? {
                        return Ok(None);
                    }
                }
                let mut ids = sqlx::query_scalar::<_, String>(&ids_sql);
                let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
                for v in &filters.values {
                    ids = ids.bind(v);
                    count = count.bind(v);
                }
                let (ids, count) =
                    tokio::try_join!(ids.fetch_all(&state.db), count.fetch_one(&state.db))?;
                let Some(rows) = read_rows(&state.db, resource, &ids, &node).await? else {
                    return Ok(None);
                };
                let mut body = Map::new();
                body.insert(resource.list_key.into(), Value::Array(rows));
                body.insert("count".into(), count.into());
                body.insert("offset".into(), page.offset.into());
                body.insert("limit".into(), page.limit.into());
                Ok(reply(StatusCode::OK, Value::Object(body)))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, resource.list_key, answer).await
}

/// A retrieve route on `resource`: `GET /admin/<resource>/:id`.
pub async fn retrieve(
    state: Shared,
    key: String,
    req: Request<Body>,
    resource: &'static Resource,
) -> Response {
    let node = plain_query(req.uri().query()).and_then(|mut q| {
        let mut node = take_fields(&mut q, resource.one_config);
        query_filters::drop_bare_star(&mut node);
        q.is_empty().then_some(node)
    });
    // A non-ASCII key goes to Medusa rather than trust Rust and JavaScript to lower-case it the
    // same way.
    let answer = match node {
        Some(node)
            if (key.is_ascii() || !resource.lower_case_key)
                && admin_user(&state, req.headers()).await.is_some() =>
        {
            one(&state.db, resource, key, &node).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, resource.one_key, answer).await
}

/// The answer of a retrieve of `key` on `resource`, shaped by `node`.
pub async fn one(
    db: &sqlx::PgPool,
    resource: &Resource,
    key: String,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let entity = model::entity(resource.module, resource.entity);
    let sql = format!(
        "select \"{pk}\" from \"{}\" where deleted_at is null and \"{pk}\" = $1",
        entity.table,
        pk = entity.pk()
    );
    let wanted = if resource.lower_case_key {
        key.to_ascii_lowercase()
    } else {
        key.clone()
    };
    let found: Option<String> = sqlx::query_scalar(&sql)
        .bind(&wanted)
        .fetch_optional(db)
        .await?;
    let Some(found) = found else {
        return Ok(match resource.not_found {
            NotFound::Message(prefix, suffix) => Some(medusa_http::json(
                StatusCode::NOT_FOUND,
                &serde_json::json!({ "type": "not_found", "message": format!("{prefix}{key}{suffix}") }),
            )),
            NotFound::Empty => reply(StatusCode::OK, Value::Object(Map::new())),
        });
    };
    let Some(mut rows) = read_rows(db, resource, &[found], node).await? else {
        return Ok(None);
    };
    let mut body = Map::new();
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    body.insert(resource.one_key.into(), row);
    Ok(reply(StatusCode::OK, Value::Object(body)))
}

async fn read_rows(
    db: &sqlx::PgPool,
    resource: &Resource,
    ids: &[String],
    node: &Node,
) -> Result<Option<Vec<Value>>, sqlx::Error> {
    if let Some(sql) = resource.declines_when
        && sqlx::query_scalar::<_, bool>(sql).fetch_one(db).await?
    {
        return Ok(None);
    }
    let Some(mut rows) = Graph::new(db, resource.module)
        .fetch(resource.entity, ids, node)
        .await?
    else {
        return Ok(None);
    };
    if let Some(finish) = resource.finish {
        for row in &mut rows {
            if let Value::Object(row) = row {
                finish(row);
            }
        }
    }
    Ok(Some(rows))
}

/// The ORDER BY of `order` (`name`, `-created_at`), as `prepareListQuery` builds it: one column
/// of the root entity, ascending or (with `-`) descending, and nothing else, so ties come in the
/// order Postgres returns them (on a resource whose root query joins, [`list`] also requires the
/// column to have no repeated value). `None` for what is left to Medusa: a relation or a field
/// the entity does not store, a column type not checked.
fn order_by(resource: &Resource, order: &str) -> Option<String> {
    let (field, direction) = match order.strip_prefix('-') {
        Some(field) => (field, "desc"),
        None => (order, "asc"),
    };
    let entity = model::entity(resource.module, resource.entity);
    let prop = entity.prop(field)?;
    let column = prop.columns.first()?;
    let orderable_type = matches!(
        prop.column_types.first().map(String::as_str),
        Some("text" | "integer" | "numeric" | "boolean" | "timestamptz")
    );
    (prop.is_scalar() && prop.persist && column == field && orderable_type)
        .then(|| format!("\"{column}\" {direction}"))
}

/// Axum handler adapters for a [`Resource`].
type Boxed = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;

pub fn list_route(
    resource: &'static Resource,
) -> impl Fn(State<Shared>, Request<Body>) -> Boxed + Clone + Send + Sync + 'static {
    move |State(state), req| Box::pin(list(state, req, resource))
}

pub fn retrieve_route(
    resource: &'static Resource,
) -> impl Fn(State<Shared>, Path<String>, Request<Body>) -> Boxed + Clone + Send + Sync + 'static {
    move |State(state), Path(key), req| Box::pin(retrieve(state, key, req, resource))
}

/// The query of a route that takes only `fields`, or `None` with anything else.
pub fn only_fields(raw: Option<&str>, config: &str) -> Option<Node> {
    let mut q: HashMap<String, String> = plain_query(raw)?;
    let node = take_fields(&mut q, config);
    q.is_empty().then_some(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_takes_one_stored_column() {
        let currencies = &currencies::CURRENCIES;
        assert_eq!(
            order_by(currencies, "-decimal_digits").as_deref(),
            Some("\"decimal_digits\" desc")
        );
        assert_eq!(
            order_by(currencies, "code").as_deref(),
            Some("\"code\" asc")
        );
        assert!(order_by(currencies, "raw_rounding").is_none(), "jsonb");
        assert!(order_by(currencies, "nope").is_none());
        assert!(order_by(currencies, "").is_none());
        assert!(order_by(currencies, "--code").is_none());
        assert_eq!(
            order_by(&stock_locations::STOCK_LOCATIONS, "name").as_deref(),
            Some("\"name\" asc"),
            "taken when the names do not repeat"
        );
        assert!(order_by(&regions::REGIONS, "countries").is_none());
    }
}
