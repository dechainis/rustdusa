//! Admin routes of the dashboard's optional features, as a Medusa 2.23 with its default
//! configuration answers them, and the layout writes. Notes: `rust/research/admin-settings-reads.md`.
//!
//! - `/admin/views/*` (9 routes) and `/admin/property-labels/*` (6): every one starts with
//!   `ensureViewConfigurationsEnabled` (after `authenticate` and, for the labels, an `authorize`
//!   that is a no-op without the RBAC module): with the `view_configurations` feature flag off
//!   (its default) the answer is `404 {"type":"not_found","message":"Route not found"}`, before
//!   any validation. Whether the flag is on is resolved by rustdusa itself from Medusa's
//!   configuration and environment ([`crate::config`]), see [`flag`].
//! - `/admin/index/details` and `POST /admin/index/sync`: `isIndexEnabledMiddleware` answers
//!   `404 Trying to access '/admin/index/*' route but the index module is not configured` when
//!   the index module is not installed (its `index_data` table does not exist) or the
//!   `index_engine` flag is off.
//! - `POST` and `DELETE /admin/layouts/:zone/configuration`: the `setLayoutConfigurationWorkflow`
//!   and `clearLayoutConfigurationWorkflow` on the settings module (see [`set_layout`]).
//! - `GET /admin/translations/entities?type=<type>` for a type with no active translation
//!   settings row: `{"data":[],"count":0,"offset":0,"limit":0}`.
//! - `GET /admin/audit-logs` (+ `/:id`) without the audit module: Express's `Cannot GET` page.
//! - With `view_configurations` on: the reads of property labels and of view configurations
//!   (list, one, active), see [`flag_on_read`]; the writes are [`super::view_writes`].
//! - `GET /admin/translations/entities` of an active type: its rows and their translations.
//!
//! Feature flags, plugins, search indexes and the translation settings and statistics are
//! [`super::configuration`]. Left to Medusa: the views' entities and columns (built at start from
//! every module's joiner config by the settings module's `EntityDiscoveryService`) with the flag
//! on, and view updates.
//!
//! A body Medusa's JSON parser would refuse, a missing credential (Medusa's 401), a session
//! cookie, an API key and the RBAC module go to Medusa, as everywhere in this port.

use super::{admin_user, misc_reads, writes};
use crate::{Shared, auth_routes, store::or_forward, store::plain_query};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

type Answer = Result<Option<Response>, sqlx::Error>;

const LAYOUT_CREATED: &str = "settings.layout-configuration.created";
const LAYOUT_UPDATED: &str = "settings.layout-configuration.updated";
const LAYOUT_DELETED: &str = "settings.layout-configuration.deleted";
const PREFERENCE_CREATED: &str = "settings.user-preference.created";
const PREFERENCE_UPDATED: &str = "settings.user-preference.updated";

/// The `source` and `object` of a settings module event.
struct Object(&'static str);

impl Object {
    fn with(&self, action: &'static str) -> (&'static str, &'static str, &'static str) {
        ("settings", self.0, action)
    }
}

const LAYOUT: Object = Object("layout_configuration");
const PREFERENCE: Object = Object("user_preference");

/// The value of one of Medusa's feature flags, as `featureFlagRouter.isFeatureEnabled` reads it,
/// from the configuration rustdusa reads itself ([`crate::config`]). `None` when it is not known
/// (no configuration, or a value that is not a plain boolean): then the route forwards.
pub(crate) fn flag(key: &str) -> Option<bool> {
    crate::config::flag(key)
}

/// Whether the request's body is one Medusa's JSON body parser lets through to the route's
/// middlewares unchanged: none for `GET` and `DELETE`, a JSON object for `POST`.
fn body_passes(parts: &Parts, body: &[u8]) -> bool {
    match parts.method {
        Method::GET | Method::DELETE => {
            body.is_empty() && !parts.headers.contains_key(header::CONTENT_TYPE)
        }
        Method::POST => {
            auth_routes::is_json(&parts.headers)
                && matches!(serde_json::from_slice(body), Ok(Value::Object(_)))
        }
        _ => false,
    }
}

/// What every route here needs before its own rule: no cookie, a body the parser passes, and a
/// plain admin bearer token with no RBAC module.
async fn admin_request(state: &Shared, parts: &Parts, body: &[u8]) -> bool {
    !parts.headers.contains_key(header::COOKIE)
        && body_passes(parts, body)
        && admin_user(state, &parts.headers).await.is_some()
}

fn not_found(message: &str) -> Response {
    crate::medusa_http::not_found(message.to_owned())
}

/// The views and property labels routes with an id (`GET`, `POST`, `DELETE`), and the GET-only
/// routes: `404 Route not found` while the `view_configurations` flag is off.
// ported: GET, POST, DELETE
pub async fn view_configurations(State(state): State<Shared>, req: Request<Body>) -> Response {
    flag_off(state, req, true).await
}

/// The list routes (`GET` and `POST`) of views configurations and property labels.
// ported: GET, POST
pub async fn view_configurations_list(State(state): State<Shared>, req: Request<Body>) -> Response {
    flag_off(state, req, false).await
}

async fn flag_off(state: Shared, req: Request<Body>, delete: bool) -> Response {
    let on_get = req.method() == Method::GET;
    if flag("view_configurations") == Some(true) {
        if on_get {
            return flag_on_read(state, req).await;
        }
        return auth_routes::with_body(
            state,
            req,
            "view configuration write",
            |state, parts, body| async move {
                super::view_writes::write(&state, &parts, &body).await
            },
        )
        .await;
    }
    auth_routes::with_body(
        state,
        req,
        "view configurations",
        |state, parts, body| async move {
            if (delete || parts.method != Method::DELETE)
                && admin_request(&state, &parts, &body).await
                && flag("view_configurations") == Some(false)
            {
                return Ok(Some(not_found("Route not found")));
            }
            Ok(None)
        },
    )
    .await
}

/// `GET /admin/property-labels` and `/admin/property-labels/:id`
/// (`api/admin/property-labels/route.js`): `query.graph` on the settings module's labels, the
/// plain list and retrieve of [`super::list`] (`limit` 50 by default: the validator has none and
/// `prepareListQuery` falls back to 50).
pub const PROPERTY_LABELS: super::Resource = super::Resource {
    module: "settings",
    entity: "PropertyLabel",
    list_key: "property_labels",
    one_key: "property_label",
    list_config: "admin/property-labels#listTransformQueryConfig",
    one_config: "admin/property-labels#retrieveTransformQueryConfig",
    default_limit: 50,
    not_found: super::NotFound::Message("Property label with id: ", " not found"),
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};

const VIEW_LIST: &str = "admin/views/[entity]/configurations#retrieveViewConfigurationList";
const VIEW_ONE: &str = "admin/views/[entity]/configurations#retrieveViewConfiguration";

/// The columns of `ViewConfiguration`, in the model's order (what the settings service's
/// `serialize` writes).
const VIEW_FIELDS: [&str; 9] = [
    "id",
    "entity",
    "name",
    "user_id",
    "is_system_default",
    "configuration",
    "created_at",
    "updated_at",
    "deleted_at",
];

/// A path segment of plain characters, so no two decoders have to agree on it.
fn plain_segment(s: &str) -> Option<&str> {
    let plain = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    plain.then_some(s)
}

/// The reads of the views and property labels routes with the `view_configurations` flag on.
/// `GET /admin/views/entities` and `/columns` (built from every module's joiner config when
/// Medusa starts) go to Medusa.
async fn flag_on_read(state: Shared, req: Request<Body>) -> Response {
    let path = req.uri().path().to_owned();
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["admin", "property-labels"] => super::list(state, req, &PROPERTY_LABELS).await,
        ["admin", "property-labels", id] => {
            let id = (*id).to_owned();
            super::retrieve(state, id, req, &PROPERTY_LABELS).await
        }
        ["admin", "views", entity, "configurations", rest @ ..] => {
            let entity = plain_segment(entity).map(str::to_owned);
            let (parts, body) = req.into_parts();
            let answer = match (entity, rest) {
                (Some(entity), []) => view_list(&state, &parts, &entity).await,
                (Some(entity), ["active"]) => view_active(&state, &parts, &entity).await,
                (Some(entity), [id]) => match plain_segment(id) {
                    Some(id) => view_one(&state, &parts, &entity, id).await,
                    None => Ok(None),
                },
                _ => Ok(None),
            };
            let req = Request::from_parts(parts, body);
            or_forward(&state, req, "view configurations", answer).await
        }
        _ => state.upstream.forward(req).await,
    }
}

/// `GET /admin/views/:entity/configurations`: the entity's configurations of the user or
/// system defaults, `$or: [{ user_id }, { is_system_default: true }]`, ordered by `id`, `limit`
/// 20 by default. Filters and `order` go to Medusa.
async fn view_list(state: &Shared, req: &Parts, entity: &str) -> Answer {
    let Some(mut q) = plain_query(req.uri.query()) else {
        return Ok(None);
    };
    let Some(page) = crate::store::take_page(&mut q, 20) else {
        return Ok(None);
    };
    let node = crate::store::take_fields(&mut q, VIEW_LIST);
    if !q.is_empty() {
        return Ok(None);
    }
    let Some(user) = admin_user(state, &req.headers).await else {
        return Ok(None);
    };
    const VISIBLE: &str = "where deleted_at is null and entity = $1 \
                           and (user_id = $2 or is_system_default = true)";
    let ids_sql = format!(
        "select id from view_configuration {VISIBLE} order by id asc limit {} offset {}",
        page.limit, page.offset
    );
    let count_sql = format!("select count(*) from view_configuration {VISIBLE}");
    let (ids, count) = tokio::try_join!(
        sqlx::query_scalar::<_, String>(&ids_sql)
            .bind(entity)
            .bind(&user.actor_id)
            .fetch_all(&state.db),
        sqlx::query_scalar::<_, i64>(&count_sql)
            .bind(entity)
            .bind(&user.actor_id)
            .fetch_one(&state.db)
    )?;
    let Some(rows) = crate::graph::Graph::new(&state.db, "settings")
        .fetch("ViewConfiguration", &ids, &node)
        .await?
    else {
        return Ok(None);
    };
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({
            "view_configurations": rows,
            "count": count,
            "offset": page.offset,
            "limit": page.limit,
        }),
    ))
}

/// `GET /admin/views/:entity/configurations/:id`: the configuration of that id and entity, or
/// `404 View configuration with id: <id> not found`. Another user's configuration (which Medusa
/// refuses unless the token's `app_metadata.admin`) goes to Medusa.
async fn view_one(state: &Shared, req: &Parts, entity: &str, id: &str) -> Answer {
    let Some(node) = super::only_fields(req.uri.query(), VIEW_ONE) else {
        return Ok(None);
    };
    let Some(user) = admin_user(state, &req.headers).await else {
        return Ok(None);
    };
    let found: Option<Option<String>> = sqlx::query_scalar(
        "select user_id from view_configuration where deleted_at is null and id = $1 \
         and entity = $2",
    )
    .bind(id)
    .bind(entity)
    .fetch_optional(&state.db)
    .await?;
    let owner = match found {
        None => {
            return Ok(Some(not_found(&format!(
                "View configuration with id: {id} not found"
            ))));
        }
        Some(owner) => owner,
    };
    if owner.is_some_and(|o| o != user.actor_id) {
        return Ok(None);
    }
    let Some(mut rows) = crate::graph::Graph::new(&state.db, "settings")
        .fetch("ViewConfiguration", &[id.to_owned()], &node)
        .await?
    else {
        return Ok(None);
    };
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "view_configuration": row }),
    ))
}

/// `GET /admin/views/:entity/configurations/active`: the settings service's
/// `getActiveViewConfiguration(entity, user)`:
/// 1. the user preference `active_view.<entity>`: when its `value.viewConfigurationId` is set,
///    that configuration if it is still there (any entity);
/// 2. unless the preference holds `viewConfigurationId: null`, the user's first configuration of
///    the entity by `created_at`;
/// 3. the entity's system default (the first of a list with no order: with more than one, Medusa
///    answers).
///
/// The configuration is the service's serialized row (every column); the answer adds
/// `is_default_active` and `default_type` (`"system"`, or `"code"` with no configuration). Taken
/// with no query string (the route's `fields` are never used, but they are validated).
async fn view_active(state: &Shared, req: &Parts, entity: &str) -> Answer {
    if req.uri.query().is_some() {
        return Ok(None);
    }
    let Some(user) = admin_user(state, &req.headers).await else {
        return Ok(None);
    };
    let db = &state.db;
    let preference: Option<Value> = sqlx::query_scalar(
        "select value from user_preference where deleted_at is null and user_id = $1 \
         and key = $2 order by id asc limit 1",
    )
    .bind(&user.actor_id)
    .bind(format!("active_view.{entity}"))
    .fetch_optional(db)
    .await?;
    let wanted = preference.as_ref().map(|v| v.get("viewConfigurationId"));
    let mut found: Option<String> = None;
    if let Some(Some(id)) = wanted {
        match id {
            Value::String(s) if !s.is_empty() => {
                found = sqlx::query_scalar(
                    "select id from view_configuration where deleted_at is null and id = $1",
                )
                .bind(s)
                .fetch_optional(db)
                .await?;
            }
            Value::Null | Value::String(_) | Value::Bool(false) => {}
            // A number, `true`, an object: JavaScript truthiness this port does not follow.
            _ => return Ok(None),
        }
    }
    let cleared = matches!(wanted, Some(Some(Value::Null)));
    if found.is_none() && !cleared {
        let firsts: Vec<(String, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
            "select id, created_at from view_configuration where deleted_at is null \
             and entity = $1 and user_id = $2 order by created_at asc limit 2",
        )
        .bind(entity)
        .bind(&user.actor_id)
        .fetch_all(db)
        .await?;
        if let [a, b] = firsts.as_slice()
            && a.1 == b.1
        {
            // Two personal views made in one millisecond: their order is Postgres's.
            return Ok(None);
        }
        found = firsts.into_iter().next().map(|(id, _)| id);
    }
    if found.is_none() {
        let defaults: Vec<String> = sqlx::query_scalar(
            "select id from view_configuration where deleted_at is null and entity = $1 \
             and is_system_default = true limit 2",
        )
        .bind(entity)
        .fetch_all(db)
        .await?;
        if defaults.len() > 1 {
            return Ok(None);
        }
        found = defaults.into_iter().next();
    }
    let Some(id) = found else {
        return Ok(crate::store::reply(
            StatusCode::OK,
            json!({ "view_configuration": null, "is_default_active": true, "default_type": "code" }),
        ));
    };
    let node = crate::fields::Node {
        fields: VIEW_FIELDS.iter().map(|f| (*f).to_owned()).collect(),
        children: Vec::new(),
    };
    let Some(mut rows) = crate::graph::Graph::new(db, "settings")
        .fetch("ViewConfiguration", &[id], &node)
        .await?
    else {
        return Ok(None);
    };
    let Some(row) = rows.pop() else {
        return Ok(None);
    };
    let system = row.get("is_system_default").and_then(Value::as_bool) == Some(true);
    let mut body = Map::new();
    body.insert("view_configuration".into(), row);
    body.insert("is_default_active".into(), Value::Bool(system));
    if system {
        body.insert("default_type".into(), json!("system"));
    }
    Ok(crate::store::reply(StatusCode::OK, Value::Object(body)))
}

/// `/admin/layouts/:zone/configuration`: the read is [`misc_reads`], the writes are here.
// ported: GET, POST, DELETE
pub async fn layout(State(state): State<Shared>, req: Request<Body>) -> Response {
    match *req.method() {
        Method::GET => misc_reads::layout_configuration(State(state), req).await,
        Method::POST | Method::DELETE => layout_write(State(state), req).await,
        _ => state.upstream.forward(req).await,
    }
}

static INDEX: OnceLock<bool> = OnceLock::new();

/// Whether the index module is installed (its `index_data` table exists). Checked once; a failed
/// check counts as installed, so the routes ask the flag.
async fn index_installed(db: &sqlx::PgPool) -> bool {
    if let Some(&installed) = INDEX.get() {
        return installed;
    }
    match sqlx::query_scalar::<_, bool>("select to_regclass('public.index_data') is not null")
        .fetch_one(db)
        .await
    {
        Ok(installed) => *INDEX.get_or_init(|| installed),
        Err(_) => true,
    }
}

/// `GET /admin/index/details` and `POST /admin/index/sync` without the index module or with
/// the `index_engine` flag off.
// ported: GET, POST
pub async fn index(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "index", |state, parts, body| async move {
        let route = matches!(
            (&parts.method, parts.uri.path()),
            (&Method::GET, "/admin/index/details") | (&Method::POST, "/admin/index/sync")
        );
        if route
            && admin_request(&state, &parts, &body).await
            && (!index_installed(&state.db).await || flag("index_engine") == Some(false))
        {
            return Ok(Some(not_found(
                "Trying to access '/admin/index/*' route but the index module is not configured",
            )));
        }
        Ok(None)
    })
    .await
}

static AUDIT: OnceLock<bool> = OnceLock::new();

/// Whether the audit module is installed (its `audit_log` table exists). Checked once; a failed
/// check counts as installed, so the routes forward.
async fn audit_installed(db: &sqlx::PgPool) -> bool {
    if let Some(&installed) = AUDIT.get() {
        return installed;
    }
    match sqlx::query_scalar::<_, bool>("select to_regclass('public.audit_log') is not null")
        .fetch_one(db)
        .await
    {
        Ok(installed) => *AUDIT.get_or_init(|| installed),
        Err(_) => true,
    }
}

/// `GET /admin/audit-logs` and `/admin/audit-logs/:id` without the audit module (a default
/// Medusa: only Cloud adds it). The route files are disabled (`defineFileConfig({ isDisabled })`)
/// but their middlewares stay: `authenticate`, an `authorize` that is a no-op without RBAC, and
/// the query validator, which passes an empty query. Then no route matches and Express's final
/// handler answers its HTML `404 Cannot GET <url>` with only helmet's headers. Answered for no
/// query string and a path of plain characters (the page writes the URL escaped).
pub async fn audit_logs(State(state): State<Shared>, req: Request<Body>) -> Response {
    let path = req.uri().path().to_owned();
    let plain = path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'));
    let answer = if plain
        && req.uri().query().is_none()
        && !req.headers().contains_key(header::COOKIE)
        && admin_user(&state, req.headers()).await.is_some()
        && !audit_installed(&state.db).await
    {
        Some(cannot_get(&path))
    } else {
        None
    };
    or_forward(&state, req, "audit logs", Ok(answer)).await
}

/// Express's `finalhandler` page for a GET no route matched.
fn cannot_get(path: &str) -> Response {
    let body = format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>Error</title>\n\
         </head>\n<body>\n<pre>Cannot GET {path}</pre>\n</body>\n</html>\n"
    );
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = StatusCode::NOT_FOUND;
    let h = res.headers_mut();
    h.insert(
        "content-security-policy",
        header::HeaderValue::from_static("default-src 'none'"),
    );
    h.insert(
        "x-content-type-options",
        header::HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        "x-frame-options",
        header::HeaderValue::from_static("SAMEORIGIN"),
    );
    if crate::medusa_http::mark_served() {
        h.insert("x-rustdusa-served", header::HeaderValue::from_static("1"));
    }
    res
}

/// `GET /admin/translations/entities` (`api/admin/translations/entities/route.js`).
///
/// For a type with no live, active `translation_settings` row the route answers
/// `{"data":[],"count":0,"offset":0,"limit":0}` before reading anything else. For an active type
/// that names exactly one model (see [`super::configuration::graph_entity`]), `query.graph` lists
/// its rows (`id` and the setting's fields, ordered by `id`, `limit` 20 by default) and each gets
/// `translations`: its live translations of every locale with all their columns, in `id` order.
/// Taken: `type` and the validator's `limit` and `offset`; an `id` filter goes to Medusa. The
/// route's `query.graph` asks for its cache, which acts only with the `caching` flag on: then
/// Medusa answers.
pub async fn translation_entities(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (req, body) = req.into_parts();
    let answer = async {
        let Some(mut q) = crate::query_filters::parse(req.uri.query()) else {
            return Ok(None);
        };
        let kind = match crate::query_filters::take_text(&mut q, "type") {
            Ok(kind) => kind,
            Err(()) => return Ok(None),
        };
        // `id`: a string or a list of strings (`filters.id`).
        let ids = match q.iter().position(|(k, _)| k == "id") {
            None => None,
            Some(i) => match q.remove(i).1 {
                Value::String(s) => Some(vec![s]),
                Value::Array(items) => {
                    let Some(list) = items
                        .into_iter()
                        .map(|v| v.as_str().map(str::to_owned))
                        .collect::<Option<Vec<String>>>()
                    else {
                        return Ok(None);
                    };
                    Some(list)
                }
                _ => return Ok(None),
            },
        };
        let Some(page) =
            crate::query_filters::take_page(&mut q, 20).filter(|p| p.limit >= 1)
        else {
            return Ok(None);
        };
        if !q.is_empty()
            || req.headers.contains_key(header::COOKIE)
            || admin_user(&state, &req.headers).await.is_none()
        {
            return Ok(None);
        }
        let Some(kind) = kind else {
            // The validator's only issue for a query of plain `limit`/`offset` and no `type`.
            if ids.is_some() {
                return Ok(None);
            }
            return Ok(Some(crate::validation::invalid(
                "Invalid request: Field 'type' is required",
            )));
        };
        if kind.contains('\0')
            || ids
                .as_ref()
                .is_some_and(|ids| ids.is_empty() || ids.iter().any(|i| i.contains('\0')))
            || flag("caching") != Some(false)
        {
            return Ok(None);
        }
        let active: Option<Value> = sqlx::query_scalar(
            "select fields from translation_settings where deleted_at is null \
             and entity_type = $1 and is_active = true order by id asc limit 1",
        )
        .bind(&kind)
        .fetch_optional(&state.db)
        .await?;
        let Some(fields) = active else {
            return Ok(crate::store::reply(
                StatusCode::OK,
                json!({ "data": [], "count": 0, "offset": 0, "limit": 0 }),
            ));
        };
        translated_entities(&state, &kind, &fields, &page, ids.as_deref()).await
    }
    .await;
    let req = Request::from_parts(req, body);
    or_forward(&state, req, "translation entities", answer).await
}

/// The rows of an active translatable type with their translations (see
/// [`translation_entities`]).
async fn translated_entities(
    state: &Shared,
    kind: &str,
    fields: &Value,
    page: &crate::store::Page,
    only: Option<&[String]>,
) -> Answer {
    let (Some((module, class)), Some(list)) =
        (super::configuration::graph_entity(kind), fields.as_array())
    else {
        return Ok(None);
    };
    let entity = crate::model::entity(module, class);
    let mut wanted = vec!["id".to_owned()];
    for f in list {
        let Some(name) = f.as_str() else {
            return Ok(None);
        };
        let scalar = entity
            .prop(name)
            .is_some_and(|p| p.is_scalar() && p.persist && !p.hidden);
        if !scalar || wanted.iter().any(|w| w == name) {
            return Ok(None);
        }
        wanted.push(name.to_owned());
    }
    let mut wheres = Vec::new();
    if entity.soft_delete {
        wheres.push("deleted_at is null");
    }
    // The route's `filters.id`: one id or a list, `in (...)`.
    if only.is_some() {
        wheres.push("id = any($1)");
    }
    let live = if wheres.is_empty() {
        String::new()
    } else {
        format!(" where {}", wheres.join(" and "))
    };
    let db = &state.db;
    let ids_sql = format!(
        "select id from \"{}\"{live} order by id asc limit {} offset {}",
        entity.table, page.limit, page.offset
    );
    let count_sql = format!("select count(*) from \"{}\"{live}", entity.table);
    let mut ids_query = sqlx::query_scalar::<_, String>(&ids_sql);
    let mut count_query = sqlx::query_scalar::<_, i64>(&count_sql);
    if let Some(only) = only {
        ids_query = ids_query.bind(only);
        count_query = count_query.bind(only);
    }
    let (ids, count) = tokio::try_join!(ids_query.fetch_all(db), count_query.fetch_one(db))?;
    let node = crate::fields::Node {
        fields: wanted,
        children: Vec::new(),
    };
    let Some(mut rows) = crate::graph::Graph::new(db, module)
        .fetch(class, &ids, &node)
        .await?
    else {
        return Ok(None);
    };
    if !rows.is_empty() {
        let translation_ids: Vec<String> = sqlx::query_scalar(
            "select id from translation where deleted_at is null and reference_id = any($1) \
             order by id asc",
        )
        .bind(&ids)
        .fetch_all(db)
        .await?;
        let star = crate::fields::Node {
            fields: vec!["*".to_owned()],
            children: Vec::new(),
        };
        let Some(mut translations) = crate::graph::Graph::new(db, "translation")
            .fetch("Translation", &translation_ids, &star)
            .await?
        else {
            return Ok(None);
        };
        // The module's `listTranslations` keeps only the fields its settings make translatable
        // (`filterTranslationFields`): those of an active setting of the translation's
        // `reference`, in the setting's order; none otherwise.
        let settings: Vec<(String, Value, bool)> = sqlx::query_as(
            "select entity_type, fields, is_active from translation_settings \
             where deleted_at is null order by id asc",
        )
        .fetch_all(db)
        .await?;
        for t in &mut translations {
            let reference = t
                .get("reference")
                .and_then(Value::as_str)
                .map(str::to_owned);
            // The last row of a type wins in Medusa's reduce; the unique index keeps one.
            let allowed: Vec<String> = settings
                .iter()
                .rev()
                .find(|(kind, _, _)| Some(kind) == reference.as_ref())
                .filter(|(_, _, active)| *active)
                .and_then(|(_, f, _)| f.as_array())
                .map(|f| {
                    f.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let Some(obj) = t.as_object_mut() else {
                return Ok(None);
            };
            let Some(Value::Object(stored)) = obj.get("translations") else {
                return Ok(None);
            };
            let mut kept = Map::new();
            for field in &allowed {
                if let Some(v) = stored.get(field) {
                    kept.insert(field.clone(), v.clone());
                }
            }
            obj.insert("translations".into(), Value::Object(kept));
        }
        for row in &mut rows {
            let id = row.get("id").cloned();
            let mine: Vec<Value> = translations
                .iter()
                .filter(|t| t.get("reference_id") == id.as_ref())
                .cloned()
                .collect();
            let Some(obj) = row.as_object_mut() else {
                return Ok(None);
            };
            obj.insert("translations".into(), Value::Array(mine));
        }
    }
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "data": rows, "count": count, "offset": page.offset, "limit": page.limit }),
    ))
}

/// A JSON value this port stores in `jsonb` exactly as Medusa's `JSON.stringify` would: no NUL,
/// no `__proto__` key, and numbers Rust prints as JavaScript does (integers within 2^53, plain
/// fractions like `1.5`; not `2.0`, `-0.0` or exponents).
fn js_storable(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(_) => true,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return i.unsigned_abs() <= 1 << 53;
            }
            let s = n.to_string();
            n.as_f64().is_some_and(f64::is_finite)
                && s.contains('.')
                && !s.contains(['e', 'E'])
                && !s.ends_with(".0")
        }
        Value::String(s) => !s.contains('\0'),
        Value::Array(a) => a.iter().all(js_storable),
        Value::Object(m) => m
            .iter()
            .all(|(k, v)| !k.contains('\0') && k != "__proto__" && js_storable(v)),
    }
}

/// One widget's preferences when `LayoutWidgetPreference` passes them (`hidden` a boolean,
/// `section` a string, `order` a number; other keys stripped by zod only in the validated body).
/// The route stores the raw body's widgets, so the widget is kept as given; `None` for one this
/// port would not store the same way ([`js_storable`]). Values zod refuses are its 400s, answered
/// by [`crate::validation`] before the route.
fn widget(v: &Value) -> Option<Value> {
    let m = v.as_object()?;
    let ok = m.get("hidden").is_none_or(Value::is_boolean)
        && m.get("section").is_none_or(Value::is_string)
        && m.get("order").is_none_or(Value::is_number)
        && js_storable(v);
    ok.then(|| v.clone())
}

/// The body of `POST /admin/layouts/:zone/configuration`: the route passes the raw body's
/// `is_default` and `configuration` to the workflow (not the validated ones), and the module
/// stores `{ widgets: configuration.widgets }` (`upsertLayoutConfiguration_` keeps nothing else).
fn layout_body(body: &Map<String, Value>) -> Option<(bool, Value)> {
    // The validator refuses unknown keys at the top (`Unrecognized fields`, a 400 of
    // `crate::validation`).
    if !body
        .keys()
        .all(|k| matches!(k.as_str(), "is_default" | "configuration"))
    {
        return None;
    }
    let configuration = body.get("configuration")?.as_object()?;
    let is_default = match body.get("is_default") {
        None => false,
        Some(v) => v.as_bool()?,
    };
    let widgets = configuration.get("widgets")?.as_object()?;
    let mut out = Map::new();
    for (key, value) in widgets {
        if key.contains('\0') || key == "__proto__" {
            return None;
        }
        out.insert(key.clone(), widget(value)?);
    }
    Some((is_default, json!({ "widgets": out })))
}

/// `POST` and `DELETE /admin/layouts/:zone/configuration`
/// (`api/admin/layouts/[zone]/configuration/route.js`).
///
/// `POST`, `setLayoutConfigurationWorkflow`: the configuration row of the zone and the user
/// (or, with `is_default`, of the zone with no user, the system default) gets the new
/// configuration, or is created (`lyconf_` id, `upsertWithReplace`); then the user preference
/// `active_layout.<zone>` is set to `{"scope": "personal"}` or `{"scope": "default"}` (updated, or
/// created with a `usrpref_` id). The answer is the route's `GET` ([`misc_reads`]).
///
/// `DELETE`, `clearLayoutConfigurationWorkflow`: the user's configuration rows of the zone are
/// deleted (a hard delete) and the preference set to `{"scope": null}`, created if there was
/// none. The answer is `{"success": true}`.
///
/// Events, the settings module's own: `settings.layout-configuration.<created|updated|deleted>`
/// for the configuration row (an update is published even when the configuration is the same:
/// `upsertWithReplace` always writes), then `settings.user-preference.<created|updated>` when
/// the preference is created or its value changes (the same value writes and publishes
/// nothing). Answered for a plain admin bearer token (with any query string: neither route reads
/// one) and a zone of plain characters; the validation errors (400) are [`crate::validation`]'s.
// ported: POST, DELETE
pub async fn layout_write(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "layout write",
        |state, parts, body| async move { layout_write_inner(&state, &parts, &body).await },
    )
    .await
}

async fn layout_write_inner(state: &Shared, parts: &Parts, body: &Bytes) -> Answer {
    let Some(zone) = misc_reads::zone_of(parts.uri.path()) else {
        return Ok(None);
    };
    if parts.headers.contains_key(header::COOKIE) || !body_passes(parts, body) {
        return Ok(None);
    }
    let set = match parts.method {
        Method::POST => match writes::object_body(parts, body)
            .as_ref()
            .and_then(layout_body)
        {
            Some(set) => Some(set),
            None => return Ok(None),
        },
        Method::DELETE => None,
        _ => return Ok(None),
    };
    let Some(bus) = state.events.as_ref() else {
        return Ok(None);
    };
    let Some(user) = admin_user(state, &parts.headers).await else {
        return Ok(None);
    };
    let user_id = user.actor_id;
    let mut published = writes::Published::new();
    let now = writes::now();
    let mut tx = state.db.begin().await?;
    let scope = match &set {
        Some((is_default, configuration)) => {
            let owner = (!is_default).then_some(user_id.as_str());
            let existing: Option<(String, bool)> = sqlx::query_as(
                "select id, is_system_default from layout_configuration where deleted_at is null \
                 and zone = $1 and user_id is not distinct from $2 order by id asc limit 1",
            )
            .bind(zone)
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await?;
            match existing {
                Some((_, system)) if system != *is_default => return Ok(None),
                Some((id, _)) => {
                    sqlx::query(
                        "update layout_configuration set configuration = $2::jsonb, \
                         updated_at = $3 where id = $1",
                    )
                    .bind(&id)
                    .bind(configuration.to_string())
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    published.module(LAYOUT_UPDATED, LAYOUT.with("updated"), &id);
                }
                None => {
                    let id = crate::store::new_id("lyconf");
                    sqlx::query(
                        "insert into layout_configuration (id, zone, user_id, is_system_default, \
                         configuration, created_at, updated_at) \
                         values ($1, $2, $3, $4, $5::jsonb, $6, $6)",
                    )
                    .bind(&id)
                    .bind(zone)
                    .bind(owner)
                    .bind(is_default)
                    .bind(configuration.to_string())
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    published.module(LAYOUT_CREATED, LAYOUT.with("created"), &id);
                }
            }
            json!({ "scope": if *is_default { "default" } else { "personal" } })
        }
        None => {
            let deleted: Vec<String> = sqlx::query_scalar(
                "delete from layout_configuration where deleted_at is null and zone = $1 \
                 and user_id = $2 returning id",
            )
            .bind(zone)
            .bind(&user_id)
            .fetch_all(&mut *tx)
            .await?;
            if deleted.len() > 1 {
                // Not possible under the unique index; the events' order would be Medusa's.
                return Ok(None);
            }
            for id in &deleted {
                published.module(LAYOUT_DELETED, LAYOUT.with("deleted"), id);
            }
            json!({ "scope": null })
        }
    };
    let key = format!("active_layout.{zone}");
    let preference: Option<(String, bool)> = sqlx::query_as(
        "select id, value = $3::jsonb from user_preference where deleted_at is null \
         and user_id = $1 and key = $2 order by id asc limit 1",
    )
    .bind(&user_id)
    .bind(&key)
    .bind(scope.to_string())
    .fetch_optional(&mut *tx)
    .await?;
    match preference {
        // The same value: MikroORM finds no change, so nothing is written or published.
        Some((_, true)) => {}
        Some((id, false)) => {
            sqlx::query(
                "update user_preference set value = $2::jsonb, updated_at = $3 where id = $1",
            )
            .bind(&id)
            .bind(scope.to_string())
            .bind(now)
            .execute(&mut *tx)
            .await?;
            published.module(PREFERENCE_UPDATED, PREFERENCE.with("updated"), &id);
        }
        None => {
            let id = crate::store::new_id("usrpref");
            sqlx::query(
                "insert into user_preference (id, user_id, key, value, created_at, updated_at) \
                 values ($1, $2, $3, $4::jsonb, $5, $5)",
            )
            .bind(&id)
            .bind(&user_id)
            .bind(&key)
            .bind(scope.to_string())
            .bind(now)
            .execute(&mut *tx)
            .await?;
            published.module(PREFERENCE_CREATED, PREFERENCE.with("created"), &id);
        }
    }
    tx.commit().await?;
    published
        .publish(bus, &format!("layout of {zone} written"))
        .await;
    if set.is_none() {
        return Ok(crate::store::reply(
            StatusCode::OK,
            json!({ "success": true }),
        ));
    }
    match misc_reads::configurations(state, zone, &user_id).await {
        Ok(Some(res)) => Ok(Some(res)),
        // Written already: Medusa's own GET of the zone reads the same rows and writes nothing.
        _ => {
            let mut get = Request::new(Body::empty());
            *get.uri_mut() = parts.uri.clone();
            *get.headers_mut() = parts.headers.clone();
            get.headers_mut().remove(header::CONTENT_TYPE);
            get.headers_mut().remove(header::CONTENT_LENGTH);
            Ok(Some(state.upstream.forward(get).await))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{layout_body, widget};
    use serde_json::json;

    #[test]
    fn widgets() {
        assert_eq!(
            widget(&json!({"hidden": true, "order": 3})),
            Some(json!({"hidden": true, "order": 3}))
        );
        // The raw widget is stored: a key zod strips stays.
        assert_eq!(
            widget(&json!({"hidden": true, "x": 1})),
            Some(json!({"hidden": true, "x": 1}))
        );
        assert_eq!(widget(&json!({"order": 1.5})), Some(json!({"order": 1.5})));
        assert_eq!(widget(&json!({"order": 2.0})), None);
        assert_eq!(widget(&json!({"order": 1e300})), None);
        assert_eq!(widget(&json!({"hidden": null})), None);
        assert_eq!(
            layout_body(
                json!({"configuration": {"widgets": {}}})
                    .as_object()
                    .unwrap()
            ),
            Some((false, json!({"widgets": {}})))
        );
        assert_eq!(
            layout_body(
                json!({"configuration": {"widgets": {}}, "x": 1})
                    .as_object()
                    .unwrap()
            ),
            None
        );
        assert_eq!(
            layout_body(json!({"is_default": true}).as_object().unwrap()),
            None
        );
    }
}
