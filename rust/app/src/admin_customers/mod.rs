//! Admin API reads of customers and marketing, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/...`): customers and their addresses, customer groups,
//! promotions, campaigns, return and refund reasons, notifications, fulfillment and payment
//! providers, shipping options. Notes: `rust/research/admin-customers.md`.
//!
//! Every one of these routes is `remoteQuery` (or `query.graph`) on one entity of one module,
//! with the route's query config ([`crate::model::route`]): rows not deleted, ordered by the
//! primary key unless `order` says otherwise (`MedusaInternalService.applyDefaultOrdering`),
//! `limit` and `offset` with the route's own defaults. The answer is written by the generic
//! reader ([`crate::graph`]), relations included; when it meets something it was not checked
//! against, it declines and the request goes to Medusa.
//!
//! Answered here for a plain bearer token of a `user` ([`admin_actor`]), with `fields`, `limit`,
//! `offset` and `order` on one of the entity's own columns. Left to Medusa: filters, `q`,
//! `with_deleted`, an order on a relation or on a column that is not plain, an order whose column
//! has repeated values (their order is Medusa's plan's), a session cookie or a secret API key
//! (Basic auth), and every write. A shipping option's `prices` come from the pricing module
//! ([`reader`]); its `calculated_price` goes to Medusa.
//!
//! RBAC (`authorize`) and the audit middleware only run when their modules are installed, which
//! a plain Medusa does not do (they are Medusa Cloud modules): this port assumes they are not.

mod resources;
pub mod writes;

pub use resources::*;

use crate::store::{Page, is_id, or_forward, plain_query, reply, take_fields, take_page};
use crate::{Shared, auth, fields::Node, graph::Graph, medusa_http, model, query_filters};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

/// One admin resource: an entity of a module, read through the generic reader.
pub struct Resource {
    pub module: &'static str,
    pub entity: &'static str,
    /// The answer's keys: `customers` for the list, `customer` for one.
    pub list_key: &'static str,
    pub one_key: &'static str,
    pub list_config: &'static str,
    pub one_config: &'static str,
    /// The validator's default `limit` (`createFindParams({ limit })`).
    pub default_limit: i64,
    /// The validator's default `order` (`-created_at` for notifications).
    pub default_order: Option<&'static str>,
    /// What `/:id` answers for an id that is not found.
    pub missing: Missing,
}

/// What a route answers for an id it does not find.
pub enum Missing {
    /// `404 {"type":"not_found","message":...}`; `{id}` in the message is the id asked for.
    NotFound(&'static str),
    /// `200 {}`: the route writes `res.json({ <key>: undefined })`.
    Empty,
}

/// A filter of the route's own, added to `deleted_at is null`: SQL on the entity's table
/// (`$1`, `$2`... for the values), and its values.
struct Scope {
    sql: &'static str,
    values: Vec<String>,
}

/// The admin user of the request, when it is one this port recognizes: a plain bearer JWT of a
/// `user` (Medusa's `authenticate("user", ["session", "bearer", "api-key"])`, which does not look
/// the user up). Ported routes on, and no header only Medusa handles (`Origin`...).
pub fn admin_actor(state: &Shared, headers: &HeaderMap) -> Option<auth::AuthContext> {
    if !state.ported || medusa_http::needs_medusa(headers) {
        return None;
    }
    auth::bearer(headers, state.jwt_secret.as_deref(), "user")
        .filter(|_| crate::admin::rbac_absent())
}

/// [`admin_actor`] for a read, also taking a request whose session cookie is not signed with
/// Medusa's secret ([`crate::auth_session::unsigned_session_cookie`]): Medusa answers it by the
/// bearer token and stores nothing. Writes keep refusing every cookie.
pub fn admin_reader(state: &Shared, headers: &HeaderMap) -> Option<auth::AuthContext> {
    if headers.contains_key(axum::http::header::COOKIE)
        && crate::auth_session::unsigned_session_cookie(headers)
    {
        let mut plain = headers.clone();
        plain.remove(axum::http::header::COOKIE);
        return admin_actor(state, &plain);
    }
    admin_actor(state, headers)
}

/// `order` as the route would apply it: a plain column of the entity (`created_at`), ascending
/// or descending with a leading `-`. `None` for anything else (a relation, a computed field, a
/// `json` column), which goes to Medusa.
fn order_by(entity: &model::Entity, order: &str) -> Option<String> {
    let (name, dir) = match order.strip_prefix('-') {
        Some(rest) => (rest, "desc"),
        None => (order, "asc"),
    };
    let prop = entity.prop(name)?;
    let plain = prop.is_scalar()
        && prop.persist
        && !prop.hidden
        && !prop.getter
        && prop.columns.len() == 1
        && prop.columns[0] == name
        && prop.column_types.len() == 1
        && ORDERABLE.contains(&prop.column_types[0].as_str());
    plain.then(|| format!("\"{name}\" {dir}"))
}

/// Column types an `order` is taken on: ordered the same way by Postgres whoever sends the
/// statement (`real`: a tax rate's `rate`). `jsonb`, arrays and big numbers are left to Medusa.
const ORDERABLE: [&str; 7] = [
    "text",
    "timestamptz",
    "integer",
    "boolean",
    "character varying",
    "varchar",
    "real",
];

/// The query of a list: page, order and fields, or `None` when it holds anything else.
#[cfg(test)]
fn list_query(raw: Option<&str>, res: &Resource) -> Option<(Page, String, Node)> {
    list_query_from(raw, res, 1).map(|(p, o, n, _)| (p, o, n))
}

/// [`list_query`] with the route's filters when [`crate::query_filters`] has them (their
/// placeholders from `$<first>`), and nothing else otherwise.
fn list_query_from(
    raw: Option<&str>,
    res: &Resource,
    first: usize,
) -> Option<(Page, String, Node, query_filters::Where)> {
    if let Some(spec) = query_filters::spec(res.list_config) {
        let mut q = query_filters::parse(raw)?;
        let page = query_filters::take_page(&mut q, res.default_limit)?;
        let entity = model::entity(res.module, res.entity);
        let order = match query_filters::take_text(&mut q, "order")
            .ok()?
            .or(res.default_order.map(str::to_owned))
        {
            Some(o) => order_by(entity, &o)?,
            None => format!("\"{}\" asc", entity.pk()),
        };
        let node = query_filters::take_fields(&mut q, res.list_config)?;
        let filters = query_filters::filters(&mut q, spec, res.module, res.entity, None, first)?;
        return q.is_empty().then_some((page, order, node, filters));
    }
    let mut q = plain_query(raw)?;
    let page = take_page(&mut q, res.default_limit)?;
    let entity = model::entity(res.module, res.entity);
    let order = match q.remove("order").or(res.default_order.map(str::to_owned)) {
        Some(o) => order_by(entity, &o)?,
        None => format!("\"{}\" asc", entity.pk()),
    };
    let mut node = take_fields(&mut q, res.list_config);
    query_filters::drop_bare_star(&mut node);
    q.is_empty()
        .then_some((page, order, node, query_filters::Where::default()))
}

/// The fields of a retrieve, or `None` when the query holds anything else.
fn one_query(raw: Option<&str>, res: &Resource) -> Option<Node> {
    let mut q = plain_query(raw)?;
    let mut node = take_fields(&mut q, res.one_config);
    query_filters::drop_bare_star(&mut node);
    q.is_empty().then_some(node)
}

fn live(entity: &model::Entity) -> &'static str {
    if entity.soft_delete {
        "deleted_at is null"
    } else {
        "true"
    }
}

/// The pricing module's joiner aliases (`joiner-config.js`: price sets, price lists, prices,
/// price preferences).
pub(crate) const PRICING_ALIASES: &[(&str, &str)] = &[
    ("pricing", "price_set"),
    ("pricing", "price_sets"),
    ("pricing", "price_list"),
    ("pricing", "price_lists"),
    ("pricing", "price"),
    ("pricing", "prices"),
    ("pricing", "price_preference"),
    ("pricing", "price_preferences"),
];

/// The generic reader for these rows of `res`, with what the route needs from other modules:
/// a shipping option's `prices` (the field alias `price_set_link.price_set.prices` of the
/// `shipping_option_price_set` link), read from the pricing module as it writes them under their
/// price set. `None` (forward) for an option without exactly one live price set, two options
/// sharing one, or `calculated_price` (it needs a pricing context).
async fn reader<'a>(
    db: &'a sqlx::PgPool,
    res: &Resource,
    ids: &[String],
    node: &Node,
) -> Result<Option<Graph<'a>>, sqlx::Error> {
    let graph = Graph::new(db, res.module).with_joiner_aliases(JOINER_ALIASES);
    if res.entity != "ShippingOption" {
        return Ok(Some(graph));
    }
    let named = |n: &str| node.fields.iter().any(|f| f == n) || node.child(n).is_some();
    if node.fields.iter().any(|f| f == "prices") || named("calculated_price") {
        return Ok(None);
    }
    let Some(prices) = node.child("prices") else {
        return Ok(Some(graph));
    };
    let links = sqlx::query_as::<_, (String, String, bool)>(
        "select l.shipping_option_id, l.price_set_id, s.id is not null and s.deleted_at is null \
         from shipping_option_price_set l left join price_set s on s.id = l.price_set_id \
         where l.deleted_at is null and l.shipping_option_id = any($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    let mut set_of: HashMap<String, String> = HashMap::new();
    for (option, set, live) in links {
        if !live || set_of.insert(option, set).is_some() {
            return Ok(None);
        }
    }
    let sets: Vec<String> = ids.iter().filter_map(|o| set_of.get(o).cloned()).collect();
    if sets.len() != ids.len() || sets.iter().collect::<HashSet<_>>().len() != sets.len() {
        return Ok(None);
    }
    let mut set_node = Node::default();
    set_node
        .children
        .push(("prices".to_owned(), prices.clone()));
    let Some(read) = Graph::new(db, "pricing")
        .with_joiner_aliases(PRICING_ALIASES)
        .fetch("PriceSet", &sets, &set_node)
        .await?
    else {
        return Ok(None);
    };
    if read.len() != sets.len() {
        return Ok(None);
    }
    let mut values = HashMap::new();
    for (option, set) in ids.iter().zip(read) {
        let Some(list) = set.get("prices") else {
            return Ok(None);
        };
        values.insert(option.clone(), list.clone());
    }
    Ok(Some(graph.with_computed(
        "ShippingOption",
        "prices",
        values,
    )))
}

async fn page(
    db: &sqlx::PgPool,
    res: &Resource,
    page: Page,
    order: &str,
    scope: Option<Scope>,
    filters: query_filters::Where,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let entity = model::entity(res.module, res.entity);
    let (mut scope_sql, mut values) = match scope {
        Some(s) => (format!(" and ({})", s.sql), s.values),
        None => (String::new(), vec![]),
    };
    if let Some(sql) = filters.joined() {
        scope_sql.push_str(&format!(" and {sql}"));
        values.extend(filters.values);
    }
    let filter = format!(
        "from \"{}\" where {}{scope_sql}",
        entity.table,
        live(entity)
    );
    let ids_sql = format!(
        "select \"{}\"::text {filter} order by {order} limit {} offset {}",
        entity.pk(),
        page.limit,
        page.offset
    );
    let count_sql = format!("select count(*) {filter}");
    let mut ids = sqlx::query_scalar::<_, String>(&ids_sql);
    let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
    for v in &values {
        ids = ids.bind(v);
        count = count.bind(v);
    }
    let (ids, count) = tokio::try_join!(ids.fetch_all(db), count.fetch_one(db))?;
    // A promotion with a target or buy rule of several values: their order is that of Medusa's
    // joined statement (see `admin_pricing::promotions::multi_valued_rules`), left to Medusa.
    let reads_rules = node.children.iter().any(|(name, method)| {
        name == "application_method"
            && method
                .children
                .iter()
                .any(|(rule, _)| rule == "target_rules" || rule == "buy_rules")
    });
    if res.entity == "Promotion" && reads_rules {
        for id in &ids {
            if crate::admin_pricing::promotions::multi_valued_rules(db, id).await? {
                return Ok(None);
            }
        }
    }
    // Medusa orders by that column alone: rows with the same value come in the order of its
    // own statement's plan, which this one may not share. Left to Medusa when any value repeats
    // (NULLs included).
    let column = order.split('"').nth(1).unwrap_or_default();
    if column != entity.pk() {
        let ties_sql =
            format!("select exists (select 1 {filter} group by \"{column}\" having count(*) > 1)");
        let mut ties = sqlx::query_scalar::<_, bool>(&ties_sql);
        for v in &values {
            ties = ties.bind(v);
        }
        if ties.fetch_one(db).await? {
            return Ok(None);
        }
    }
    let Some(graph) = reader(db, res, &ids, node).await? else {
        return Ok(None);
    };
    let Some(items) = graph.fetch(res.entity, &ids, node).await? else {
        return Ok(None);
    };
    let mut body = Map::new();
    body.insert(res.list_key.into(), Value::Array(items));
    body.insert("count".into(), count.into());
    body.insert("offset".into(), page.offset.into());
    body.insert("limit".into(), page.limit.into());
    Ok(reply(StatusCode::OK, Value::Object(body)))
}

/// One row found by `lookup` (SQL on the table, `$1`...), or the route's answer for a missing
/// one. More than one row (a promotion whose code is another's id) is left to Medusa.
async fn one(
    db: &sqlx::PgPool,
    res: &Resource,
    id: &str,
    lookup: Scope,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let entity = model::entity(res.module, res.entity);
    let sql = format!(
        "select \"{}\"::text from \"{}\" where {} and ({}) limit 2",
        entity.pk(),
        entity.table,
        live(entity),
        lookup.sql
    );
    let mut query = sqlx::query_scalar::<_, String>(&sql);
    for v in &lookup.values {
        query = query.bind(v);
    }
    let found = query.fetch_all(db).await?;
    let found = match found.as_slice() {
        [] => {
            return Ok(Some(match res.missing {
                Missing::NotFound(message) => medusa_http::not_found(message.replace("{id}", id)),
                Missing::Empty => match reply(StatusCode::OK, json!({})) {
                    Some(r) => r,
                    None => return Ok(None),
                },
            }));
        }
        [one] => one.clone(),
        _ => return Ok(None),
    };
    let ids = [found];
    let Some(graph) = reader(db, res, &ids, node).await? else {
        return Ok(None);
    };
    let Some(mut items) = graph.fetch(res.entity, &ids, node).await? else {
        return Ok(None);
    };
    Ok(items
        .pop()
        .and_then(|item| reply(StatusCode::OK, json!({ res.one_key: item }))))
}

async fn list_route(
    state: Shared,
    req: Request<Body>,
    res: &'static Resource,
    scope: impl FnOnce(&auth::AuthContext) -> Option<Scope>,
) -> Response {
    let actor = admin_reader(&state, req.headers());
    let answer = match actor {
        Some(actor) => {
            let scope = scope(&actor);
            let first = scope.as_ref().map_or(0, |s| s.values.len()) + 1;
            match list_query_from(req.uri().query(), res, first) {
                Some((p, order, node, filters)) => {
                    page(&state.db, res, p, &order, scope, filters, &node).await
                }
                None => Ok(crate::inventory_depth::invalid_list_query(
                    req.uri().query(),
                    res.list_config,
                    |rest| list_query_from(rest, res, first).is_some(),
                )),
            }
        }
        None => Ok(None),
    };
    or_forward(&state, req, res.list_key, answer).await
}

async fn one_route(
    state: Shared,
    req: Request<Body>,
    res: &'static Resource,
    id: &str,
    lookup: impl FnOnce(&auth::AuthContext) -> Scope,
) -> Response {
    let actor = admin_actor(&state, req.headers()).filter(|_| is_id(id));
    let node = one_query(req.uri().query(), res);
    let answer = match (actor, node) {
        (Some(actor), Some(node)) => one(&state.db, res, id, lookup(&actor), &node).await,
        _ => Ok(None),
    };
    or_forward(&state, req, res.one_key, answer).await
}

/// The fields of a retrieve on `res` (for the writes that answer with the row read again, as
/// the routes' `refetch*` helpers do), or `None` when the query holds anything else.
pub(crate) fn retrieve_node(raw: Option<&str>, res: &Resource) -> Option<Node> {
    one_query(raw, res)
}

/// The answer of a retrieve of `id` on `res` (`{ <one_key>: ... }`), `None` when the reader
/// declines it.
pub(crate) async fn retrieve_by_id(
    db: &sqlx::PgPool,
    res: &Resource,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    one(db, res, id, by_id(id), node).await
}

fn by_id(id: &str) -> Scope {
    Scope {
        sql: "id = $1",
        values: vec![id.to_owned()],
    }
}

/// A list route with no filter of its own (`GET /admin/customers`...).
pub fn list(
    res: &'static Resource,
) -> impl Fn(State<Shared>, Request<Body>) -> Boxed + Clone + Send + Sync + 'static {
    move |State(state), req| Box::pin(list_route(state, req, res, |_| None))
}

/// A retrieve by id (`GET /admin/customers/:id`...).
pub fn retrieve(
    res: &'static Resource,
) -> impl Fn(State<Shared>, Path<String>, Request<Body>) -> Boxed + Clone + Send + Sync + 'static {
    move |State(state), Path(id), req| {
        Box::pin(async move { one_route(state, req, res, &id, |_| by_id(&id)).await })
    }
}

type Boxed = std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>>;

/// `GET /admin/customers/:id/addresses`: the customer's addresses, whether the customer exists
/// or not (an unknown customer has an empty page).
pub async fn customer_addresses(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    list_route(state, req, &CUSTOMER_ADDRESSES, |_| {
        Some(Scope {
            sql: "customer_id = $1",
            values: vec![id],
        })
    })
    .await
}

/// `GET /admin/customers/:id/addresses/:address_id`: `200 {}` when the address is not the
/// customer's or does not exist.
pub async fn customer_address(
    State(state): State<Shared>,
    Path((id, address_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    if !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    one_route(state, req, &CUSTOMER_ADDRESS, &address_id.clone(), |_| {
        Scope {
            sql: "id = $1 and customer_id = $2",
            values: vec![address_id, id],
        }
    })
    .await
}

/// `GET /admin/promotions/:id`: by id or by code (`$or: [{ id }, { code }]`).
pub async fn promotion(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    one_route(state, req, &PROMOTIONS, &id.clone(), |_| Scope {
        sql: "id = $1 or code = $1",
        values: vec![id],
    })
    .await
}

/// The notifications an admin sees (`scopeFeedToActor`): every channel but `feed`, and the feed
/// notifications sent to this user or to everyone (`to` empty).
const FEED_SCOPE: &str = "channel <> 'feed' or \"to\" in ($1, '')";

/// `GET /admin/notifications`, newest first by default.
pub async fn notifications(State(state): State<Shared>, req: Request<Body>) -> Response {
    list_route(state, req, &NOTIFICATIONS, |actor| {
        Some(Scope {
            sql: FEED_SCOPE,
            values: vec![actor.actor_id.clone()],
        })
    })
    .await
}

/// `GET /admin/notifications/:id`, within the same scope as the list.
pub async fn notification(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    one_route(state, req, &NOTIFICATIONS, &id.clone(), |actor| Scope {
        sql: "id = $2 and (channel <> 'feed' or \"to\" in ($1, ''))",
        values: vec![actor.actor_id.clone(), id],
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_on_plain_columns_only() {
        let customer = model::entity("customer", "Customer");
        assert_eq!(
            order_by(customer, "-created_at").as_deref(),
            Some("\"created_at\" desc")
        );
        assert_eq!(
            order_by(customer, "email").as_deref(),
            Some("\"email\" asc")
        );
        assert!(order_by(customer, "metadata").is_none(), "jsonb");
        assert!(order_by(customer, "addresses").is_none(), "relation");
        assert!(order_by(customer, "groups.name").is_none());
        assert!(order_by(customer, "nope").is_none());
    }

    #[test]
    fn list_query_takes_page_order_fields() {
        let (p, order, node) =
            list_query(Some("limit=5&offset=2&order=-email&fields=id"), &CUSTOMERS).unwrap();
        assert_eq!((p.limit, p.offset), (5, 2));
        assert_eq!(order, "\"email\" desc");
        assert_eq!(node.fields, ["id"]);
        let (p, order, _) = list_query(None, &NOTIFICATIONS).unwrap();
        assert_eq!(p.limit, 50);
        assert_eq!(order, "\"created_at\" desc");
        let (p, order, _) = list_query(None, &REFUND_REASONS).unwrap();
        assert_eq!(p.limit, 15);
        assert_eq!(order, "\"id\" asc");
        // Filters and `q` are taken where `query_filters` has the route's (customers).
        assert!(list_query(Some("q=ana"), &CUSTOMERS).is_some());
        assert!(list_query(Some("email=a@b.c"), &CUSTOMERS).is_some());
        assert!(list_query(Some("with_deleted=true"), &CUSTOMERS).is_some());
        assert!(list_query(Some("with_deleted=yes"), &CUSTOMERS).is_none());
        assert!(list_query(Some("groups=g1"), &CUSTOMERS).is_none());
        assert!(list_query(Some("email=a@b.c"), &NOTIFICATIONS).is_none());
    }

    /// What Medusa's own `prepareListQuery` answers on this unit's admin query configs (no
    /// restricted fields on `/admin`), dumped like `fields-golden.json`.
    #[test]
    fn selects_what_medusa_selects_on_admin_configs() {
        let cases: Vec<Value> =
            serde_json::from_str(include_str!("../../fields-golden-admin-customers.json")).unwrap();
        assert_eq!(cases.len(), 320);
        for case in cases {
            let key = case["route"].as_str().unwrap();
            let fields = case["fields"].as_str();
            let expect: Vec<String> = serde_json::from_value(case["expect"].clone()).unwrap();
            assert_eq!(
                crate::fields::select(fields, model::route(key)),
                expect,
                "{key} fields={fields:?}"
            );
        }
    }

    #[test]
    fn every_config_exists() {
        for res in ALL {
            model::route(res.list_config);
            model::route(res.one_config);
            model::entity(res.module, res.entity);
        }
    }
}
