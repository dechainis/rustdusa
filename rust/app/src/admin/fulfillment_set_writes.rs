//! The Admin API writes of fulfillment sets and their service zones
//! (`api/admin/fulfillment-sets`), and the options of the manual fulfillment provider
//! (`api/admin/fulfillment-providers/[id]/options`). Notes: `rust/research/stock-fulfillment.md`.
//!
//! - `DELETE /admin/fulfillment-sets/:id` (`deleteFulfillmentSetsWorkflow`): the fulfillment
//!   module's `softDeleteFulfillmentSets`, then `removeRemoteLinkStep` on the set (its links to
//!   stock locations, `LinkLocationFulfillmentSet.detached`). Any id answers `deleted: true`; one
//!   not live writes and publishes nothing.
//! - `POST /admin/fulfillment-sets/:id/service-zones` (`createServiceZonesWorkflow`): the zone
//!   and its geo zones in one flush (`fulfillment.service-zone.created`,
//!   `fulfillment.geo-zone.created`), answered with the set read again (`refetchFulfillmentSet`).
//! - `POST /admin/fulfillment-sets/:id/service-zones/:zone_id`: the route checks the zone is one
//!   of the set's live zones (`404 Service zone with id: <zone> not found on fulfillment set`),
//!   then `updateServiceZonesWorkflow`: a new `name` (a name taken by another live zone breaks
//!   the unique index: `400 Service zone with name: <name>, already exists.`);
//!   `fulfillment.service-zone.updated` only when it changes.
//! - `DELETE /admin/fulfillment-sets/:id/service-zones/:zone_id`: the same check, the zone soft
//!   deleted, answered with the set as the route read it before (`parent`).
//!
//! The soft deletes cascade as the models declare (`fulfillment_set` → `service_zones` →
//! `geo_zones`, `shipping_options` → `rules`) over **every** child row, live or not: each gets
//! the parent's `deleted_at` (a child deleted before is stamped again), a later `updated_at`, and
//! `<module>.<entity>.deleted` when it was live, `.updated` when it was not (checked on a plain
//! Medusa). The price sets of the options are not touched.
//!
//! A zone's creation on a set with no row, or with a name taken, is the insert's foreign key or
//! unique index error, as `dbErrorMapper` writes it (rolled back); a zone's update on a set that
//! is not live is `retrieveFulfillmentSet`'s `404 FulfillmentSet with id: <id> was not found`.
//!
//! Left to Medusa: a set or zone that is not live otherwise, the geo zones of an update (the existing ones
//! not named are hard deleted and the rest reassigned by the ORM), `name: null`, geo zones with
//! keys or values the validators or `validateGeoZones` refuse, an
//! answer whose `fields` go past the set, its zones and their geo zones, and every query on the
//! deletions.

use crate::admin::writes::{Published, delete_prelude, deleted, error, object_body};
use crate::admin_inventory::location_writes::LOCATION_FULFILLMENT_SET;
use crate::store::{is_id, new_id, or_forward, plain_query, reply, take_fields};
use crate::{Shared, auth_routes, events::Events, fields::Node, graph::Graph, medusa_http, model};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

type Answer = Result<Option<Response>, sqlx::Error>;

const CONFIG: &str = "admin/fulfillment-sets#retrieveTransformQueryConfig";
const MODULE: &str = "fulfillment";

// ---------------------------------------------------------------------------------------------
// Cascading soft deletes

/// One level of a cascade: a table, the column naming its parent, and its events.
struct Level {
    table: &'static str,
    parent: &'static str,
    object: &'static str,
    deleted: &'static str,
    updated: &'static str,
}

const ZONES: Level = Level {
    table: "service_zone",
    parent: "fulfillment_set_id",
    object: "service_zone",
    deleted: "fulfillment.service-zone.deleted",
    updated: "fulfillment.service-zone.updated",
};
const GEO_ZONES: Level = Level {
    table: "geo_zone",
    parent: "service_zone_id",
    object: "geo_zone",
    deleted: "fulfillment.geo-zone.deleted",
    updated: "fulfillment.geo-zone.updated",
};
const OPTIONS: Level = Level {
    table: "shipping_option",
    parent: "service_zone_id",
    object: "shipping_option",
    deleted: "fulfillment.shipping-option.deleted",
    updated: "fulfillment.shipping-option.updated",
};
const RULES: Level = Level {
    table: "shipping_option_rule",
    parent: "shipping_option_id",
    object: "shipping_option_rule",
    deleted: "fulfillment.shipping-option-rule.deleted",
    updated: "fulfillment.shipping-option-rule.updated",
};

/// Every row of `level` under `parents`, stamped with `at` as deleted (a later `updated_at`),
/// with its event; returns their ids.
async fn cascade(
    tx: &mut Transaction<'_, Postgres>,
    level: &Level,
    parents: &[String],
    at: chrono::DateTime<chrono::Utc>,
    published: &mut Published,
) -> Result<Vec<String>, sqlx::Error> {
    if parents.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, bool)> = sqlx::query_as(&format!(
        "select id, deleted_at is null from \"{}\" where \"{}\" = any($1) for update",
        level.table, level.parent
    ))
    .bind(parents)
    .fetch_all(&mut **tx)
    .await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
    sqlx::query(&format!(
        "update \"{}\" set deleted_at = $2, updated_at = $3 where id = any($1)",
        level.table
    ))
    .bind(&ids)
    .bind(at)
    .bind(crate::admin::writes::now())
    .execute(&mut **tx)
    .await?;
    for (id, live) in &rows {
        let (name, action) = if *live {
            (level.deleted, "deleted")
        } else {
            (level.updated, "updated")
        };
        published.module(name, (MODULE, level.object, action), id);
    }
    Ok(ids)
}

/// The zones' cascade: their geo zones, their shipping options and the options' rules.
async fn cascade_zones(
    tx: &mut Transaction<'_, Postgres>,
    zones: &[String],
    at: chrono::DateTime<chrono::Utc>,
    published: &mut Published,
) -> Result<(), sqlx::Error> {
    cascade(tx, &GEO_ZONES, zones, at, published).await?;
    let options = cascade(tx, &OPTIONS, zones, at, published).await?;
    cascade(tx, &RULES, &options, at, published).await?;
    Ok(())
}

/// A shipping option's cascade (its rules), for [`super::shipping_option_writes`].
pub(crate) async fn cascade_option_rules(
    tx: &mut Transaction<'_, Postgres>,
    option: &str,
    at: chrono::DateTime<chrono::Utc>,
    published: &mut Published,
) -> Result<(), sqlx::Error> {
    cascade(tx, &RULES, &[option.to_owned()], at, published).await?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The set read again

/// The set's own fields, its zones and their geo zones, nothing deeper.
fn checked(node: &Node) -> bool {
    let plain = |entity: &str, n: &Node| {
        let e = model::entity(MODULE, entity);
        n.fields.iter().all(|f| {
            f == "*"
                || e.prop(f)
                    .is_some_and(|p| p.is_scalar() || p.is_foreign_key())
        })
    };
    plain("FulfillmentSet", node)
        && node.children.iter().all(|(name, zones)| {
            name == "service_zones"
                && plain("ServiceZone", zones)
                && zones.children.iter().all(|(name, geo)| {
                    name == "geo_zones" && geo.children.is_empty() && plain("GeoZone", geo)
                })
        })
}

async fn read_set(state: &Shared, id: &str, node: &Node) -> Result<Option<Value>, sqlx::Error> {
    let rows = Graph::new(&state.db, MODULE)
        .with_joiner_aliases(crate::admin_customers::JOINER_ALIASES)
        .fetch("FulfillmentSet", &[id.to_owned()], node)
        .await?;
    Ok(rows.and_then(|mut rows| rows.pop()))
}

/// `{ fulfillment_set }` read after a write. Medusa has no route that reads a set alone to fall
/// back on: the write first checks the reader answers the set as it is ([`read_set`]).
async fn answer_set(state: &Shared, id: &str, node: &Node) -> Response {
    match read_set(state, id, node).await {
        Ok(Some(set)) => reply(StatusCode::OK, json!({ "fulfillment_set": set }))
            .unwrap_or_else(unknown_error),
        other => {
            if let Err(e) = other {
                eprintln!("rustdusa: read of fulfillment set {id} after a write: {e}");
            }
            unknown_error()
        }
    }
}

fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({ "code": "unknown_error", "type": "unknown_error",
                 "message": "An unknown error occurred." }),
    )
}

/// What a write on a set needs first: Medusa's bus, no cookie, an admin, a query with `fields`
/// only, a tree this port answers and a set the reader answers as it is now.
async fn prelude<'a>(state: &'a Shared, parts: &Parts, set: &str) -> Option<(&'a Events, Node)> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, CONFIG);
    if !q.is_empty() || !checked(&node) {
        return None;
    }
    crate::admin::admin_user(state, &parts.headers).await?;
    read_set(state, set, &node).await.ok()??;
    Some((events, node))
}

/// The checks of [`prelude`] but the set's read, for the answers of a set that is not there: the
/// state (`None`), or whether the set has a live row and whether it has a row at all.
async fn missing_set(state: &Shared, parts: &Parts, set: &str) -> Option<(bool, bool)> {
    state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, CONFIG);
    if !q.is_empty() || !checked(&node) {
        return None;
    }
    crate::admin::admin_user(state, &parts.headers).await?;
    sqlx::query_as::<_, (bool, bool)>(
        "select coalesce(bool_or(deleted_at is null), false), count(*) > 0 \
         from fulfillment_set where id = $1",
    )
    .bind(set)
    .fetch_one(&state.db)
    .await
    .ok()
}

// ---------------------------------------------------------------------------------------------
// Routes

pub async fn delete_set(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() != Method::DELETE || !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "delete fulfillment set", |s, p, b| async move {
        remove_set(&s, &p, &b, &id).await
    })
    .await
}

async fn remove_set(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(events) = delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: Option<bool> = sqlx::query_scalar(
        "select deleted_at is null from fulfillment_set where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let link = &LOCATION_FULFILLMENT_SET;
    if live != Some(true) {
        let links: i64 = sqlx::query_scalar(
            "select count(*) from location_fulfillment_set \
             where fulfillment_set_id = $1 and deleted_at is null",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if links > 0 {
            return Ok(None);
        }
        return Ok(Some(deleted(id, "fulfillment_set")));
    }
    let at = crate::admin::writes::now();
    let mut published = Published::new();
    sqlx::query("update fulfillment_set set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    published.module(
        "fulfillment.fulfillment-set.deleted",
        (MODULE, "fulfillment_set", "deleted"),
        id,
    );
    let zones = cascade(&mut tx, &ZONES, &[id.to_owned()], at, &mut published).await?;
    cascade_zones(&mut tx, &zones, at, &mut published).await?;
    let ids = crate::admin::writes::soft_delete_links(
        &mut tx,
        link,
        "fulfillment_set_id",
        id,
        None,
        crate::admin::writes::now(),
    )
    .await?;
    published.link(link, "detached", link.detached, &ids);
    tx.commit().await?;
    published
        .publish(events, &format!("fulfillment set {id} deleted"))
        .await;
    Ok(Some(deleted(id, "fulfillment_set")))
}

pub async fn create_zone(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "create service zone", |s, p, b| async move {
        new_zone(&s, &p, &b, &id).await
    })
    .await
}

/// A geo zone of `AdminCreateFulfillmentSetServiceZonesSchema`: `type`, `country_code`, the
/// columns its type requires, `metadata`; the values `validateGeoZones` accepts (non-empty).
#[derive(Debug, PartialEq)]
struct GeoZone {
    kind: String,
    country_code: String,
    province_code: Option<String>,
    city: Option<String>,
    postal_expression: Option<Value>,
    metadata: Option<Map<String, Value>>,
}

fn geo_zone(v: &Value) -> Option<GeoZone> {
    let m = v.as_object()?;
    let kind = m.get("type")?.as_str()?;
    let needs: &[&str] = match kind {
        "country" => &[],
        "province" => &["province_code"],
        "city" => &["province_code", "city"],
        "zip" => &["province_code", "city", "postal_expression"],
        _ => return None,
    };
    let mut allowed = vec!["type", "country_code", "metadata"];
    allowed.extend_from_slice(needs);
    if !m.keys().all(|k| allowed.contains(&k.as_str())) {
        return None;
    }
    let text = |k: &str| -> Option<Option<String>> {
        if !needs.contains(&k) {
            return Some(None);
        }
        let s = m.get(k)?.as_str()?;
        (!s.is_empty() && !s.contains('\0')).then(|| Some(s.to_owned()))
    };
    let country_code = m.get("country_code")?.as_str()?;
    if country_code.is_empty() || country_code.contains('\0') {
        return None;
    }
    let postal_expression = if needs.contains(&"postal_expression") {
        let e = m.get("postal_expression")?;
        Some(Value::Object(crate::store::customer_writes::metadata(e)?))
    } else {
        None
    };
    let metadata = match m.get("metadata") {
        None => None,
        Some(v) => crate::admin::writes::nullable_metadata(v)?,
    };
    Some(GeoZone {
        kind: kind.to_owned(),
        country_code: country_code.to_owned(),
        province_code: text("province_code")?,
        city: text("city")?,
        postal_expression,
        metadata,
    })
}

fn zone_body(body: &Map<String, Value>) -> Option<(String, Vec<GeoZone>)> {
    if !body.keys().all(|k| k == "name" || k == "geo_zones") {
        return None;
    }
    let name = crate::admin::writes::string(body.get("name")?)?;
    let geo = match body.get("geo_zones") {
        None => Vec::new(),
        Some(v) => v
            .as_array()?
            .iter()
            .map(geo_zone)
            .collect::<Option<Vec<_>>>()?,
    };
    Some((name, geo))
}

async fn new_zone(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some((name, geo)) = object_body(parts, body).and_then(|b| zone_body(&b)) else {
        return Ok(None);
    };
    let Some((events, node)) = prelude(state, parts, id).await else {
        // A set with no row: the zone's insert breaks the foreign key (rolled back).
        if missing_set(state, parts, id).await == Some((false, false)) {
            let mut tx = state.db.begin().await?;
            let attempt = sqlx::query(
                "insert into service_zone (id, name, fulfillment_set_id, created_at, updated_at) \
                 values ($1, $2, $3, $4, $4)",
            )
            .bind(new_id("serzo"))
            .bind(&name)
            .bind(id)
            .bind(crate::admin::writes::now())
            .execute(&mut *tx)
            .await;
            return Ok(attempt
                .err()
                .and_then(|err| crate::inventory_depth::db_error(&err)));
        }
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: Option<bool> = sqlx::query_scalar(
        "select deleted_at is null from fulfillment_set where id = $1 for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let refused = match live {
        None => true,
        Some(true) => name_taken(&mut tx, &name, None).await?,
        Some(false) => return Ok(None),
    };
    let zone = new_id("serzo");
    let at = crate::admin::writes::now();
    let inserted = sqlx::query(
        "insert into service_zone (id, name, fulfillment_set_id, created_at, updated_at) \
         values ($1, $2, $3, $4, $4)",
    )
    .bind(&zone)
    .bind(&name)
    .bind(id)
    .bind(at)
    .execute(&mut *tx)
    .await;
    // A set with no row (the foreign key) or a taken name (the unique index): rolled back.
    if let Err(err) = &inserted
        && let Some(answer) = crate::inventory_depth::db_error(err)
    {
        return Ok(Some(answer));
    }
    inserted?;
    if refused {
        return Ok(None);
    }
    let mut published = Published::new();
    published.module(
        "fulfillment.service-zone.created",
        (MODULE, "service_zone", "created"),
        &zone,
    );
    for g in &geo {
        let geo_id = new_id("fgz");
        sqlx::query(
            "insert into geo_zone (id, type, country_code, province_code, city, \
               postal_expression, service_zone_id, metadata, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)",
        )
        .bind(&geo_id)
        .bind(&g.kind)
        .bind(&g.country_code)
        .bind(&g.province_code)
        .bind(&g.city)
        .bind(&g.postal_expression)
        .bind(&zone)
        .bind(g.metadata.clone().map(Value::Object))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "fulfillment.geo-zone.created",
            (MODULE, "geo_zone", "created"),
            &geo_id,
        );
    }
    tx.commit().await?;
    published
        .publish(events, &format!("service zone {zone} created"))
        .await;
    Ok(Some(answer_set(state, id, &node).await))
}

/// Whether another live zone has this name (the unique index on live names).
async fn name_taken(
    tx: &mut Transaction<'_, Postgres>,
    name: &str,
    except: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "select count(*) from service_zone where name = $1 and deleted_at is null \
         and id is distinct from $2",
    )
    .bind(name)
    .bind(except)
    .fetch_one(&mut **tx)
    .await?;
    Ok(n > 0)
}

/// `/admin/fulfillment-sets/:id/service-zones/:zone_id`: the read as before, the update and
/// the deletion here.
// ported: GET, POST, DELETE
pub async fn zone(
    State(state): State<Shared>,
    Path((set, zone)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_inventory::service_zones::retrieve(
            State(state),
            Path((set, zone)),
            req,
        )
        .await;
    }
    if !is_id(&set) || !is_id(&zone) || (method != Method::POST && method != Method::DELETE) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "service zone", |s, p, b| async move {
        if method == Method::POST {
            update_zone(&s, &p, &b, &set, &zone).await
        } else {
            delete_zone(&s, &p, &b, &set, &zone).await
        }
    })
    .await
}

/// The route's check: the set live (else left to Medusa) and the zone one of its live zones.
async fn zone_of_set(
    tx: &mut Transaction<'_, Postgres>,
    set: &str,
    zone: &str,
) -> Result<Option<bool>, sqlx::Error> {
    let live: Option<bool> = sqlx::query_scalar(
        "select deleted_at is null from fulfillment_set where id = $1 for update",
    )
    .bind(set)
    .fetch_optional(&mut **tx)
    .await?;
    if live != Some(true) {
        return Ok(None);
    }
    let n: i64 = sqlx::query_scalar(
        "select count(*) from service_zone where id = $1 and fulfillment_set_id = $2 \
         and deleted_at is null",
    )
    .bind(zone)
    .bind(set)
    .fetch_one(&mut **tx)
    .await?;
    Ok(Some(n > 0))
}

fn not_on_set(zone: &str) -> Response {
    medusa_http::not_found(format!(
        "Service zone with id: {zone} not found on fulfillment set"
    ))
}

async fn update_zone(state: &Shared, parts: &Parts, body: &[u8], set: &str, zone: &str) -> Answer {
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    if body.len() != 1 {
        return Ok(None);
    }
    let Some(name) = body.get("name").and_then(crate::admin::writes::string) else {
        return Ok(None);
    };
    let Some((events, node)) = prelude(state, parts, set).await else {
        // `retrieveFulfillmentSet` finds no live set.
        if matches!(missing_set(state, parts, set).await, Some((false, _))) {
            return Ok(Some(medusa_http::not_found(format!(
                "FulfillmentSet with id: {set} was not found"
            ))));
        }
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    match zone_of_set(&mut tx, set, zone).await? {
        None => {
            return Ok(Some(medusa_http::not_found(format!(
                "FulfillmentSet with id: {set} was not found"
            ))));
        }
        Some(false) => return Ok(Some(not_on_set(zone))),
        Some(true) => {}
    }
    let stored: String =
        sqlx::query_scalar("select name from service_zone where id = $1 for update")
            .bind(zone)
            .fetch_one(&mut *tx)
            .await?;
    let mut published = Published::new();
    if stored != name {
        if name_taken(&mut tx, &name, Some(zone)).await? {
            return Ok(Some(error(
                400,
                "invalid_data",
                format!("Service zone with name: {name}, already exists."),
            )));
        }
        sqlx::query("update service_zone set name = $2, updated_at = $3 where id = $1")
            .bind(zone)
            .bind(&name)
            .bind(crate::admin::writes::now())
            .execute(&mut *tx)
            .await?;
        published.module(
            "fulfillment.service-zone.updated",
            (MODULE, "service_zone", "updated"),
            zone,
        );
    }
    tx.commit().await?;
    published
        .publish(events, &format!("service zone {zone} updated"))
        .await;
    Ok(Some(answer_set(state, set, &node).await))
}

/// The set as `retrieveFulfillmentSet(id, { relations: ["service_zones"] })` serializes it: its
/// columns in model order, then its live zones' columns.
async fn parent(
    tx: &mut Transaction<'_, Postgres>,
    set: &str,
) -> Result<Option<Value>, sqlx::Error> {
    let r = sqlx::query(
        "select id, name, type, metadata, created_at, updated_at, deleted_at \
         from fulfillment_set where id = $1",
    )
    .bind(set)
    .fetch_one(&mut **tx)
    .await?;
    let date = |v: Option<chrono::DateTime<chrono::Utc>>| {
        v.map_or(Value::Null, |d| json!(medusa_http::iso(d)))
    };
    let mut out = Map::new();
    out.insert("id".into(), json!(r.get::<String, _>("id")));
    out.insert("name".into(), json!(r.get::<String, _>("name")));
    out.insert("type".into(), json!(r.get::<String, _>("type")));
    out.insert(
        "metadata".into(),
        r.get::<Option<Value>, _>("metadata").unwrap_or(Value::Null),
    );
    for c in ["created_at", "updated_at", "deleted_at"] {
        out.insert(c.into(), date(r.get(c)));
    }
    let zones = sqlx::query(
        "select id, name, fulfillment_set_id, metadata, created_at, updated_at, deleted_at \
         from service_zone where fulfillment_set_id = $1 and deleted_at is null",
    )
    .bind(set)
    .fetch_all(&mut **tx)
    .await?;
    let mut list = Vec::new();
    for z in zones {
        let mut m = Map::new();
        for c in ["id", "name", "fulfillment_set_id"] {
            m.insert(c.into(), json!(z.get::<String, _>(c)));
        }
        m.insert(
            "metadata".into(),
            z.get::<Option<Value>, _>("metadata").unwrap_or(Value::Null),
        );
        for c in ["created_at", "updated_at", "deleted_at"] {
            m.insert(c.into(), date(z.get(c)));
        }
        list.push(Value::Object(m));
    }
    out.insert("service_zones".into(), Value::Array(list));
    let mut v = Value::Object(out);
    Ok(crate::store::js_numbers(&mut v).then_some(v))
}

async fn delete_zone(state: &Shared, parts: &Parts, body: &[u8], set: &str, zone: &str) -> Answer {
    let Some(events) = delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    match zone_of_set(&mut tx, set, zone).await? {
        None => return Ok(None),
        Some(false) => return Ok(Some(not_on_set(zone))),
        Some(true) => {}
    }
    let Some(parent) = parent(&mut tx, set).await? else {
        return Ok(None);
    };
    let at = crate::admin::writes::now();
    let mut published = Published::new();
    sqlx::query("update service_zone set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(zone)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    published.module(ZONES.deleted, (MODULE, "service_zone", "deleted"), zone);
    cascade_zones(&mut tx, &[zone.to_owned()], at, &mut published).await?;
    tx.commit().await?;
    published
        .publish(events, &format!("service zone {zone} deleted"))
        .await;
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "id": zone, "object": "service_zone", "deleted": true, "parent": parent }),
    )))
}

// ---------------------------------------------------------------------------------------------
// Provider options

/// `GET /admin/fulfillment-providers/:id/options`: the provider's `getFulfillmentOptions()`.
/// Answered for the manual provider only (`manual_manual`, registered when its row is enabled),
/// whose options are fixed; any other provider is Medusa's.
pub async fn provider_options(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let has_query = req.uri().query().is_some();
    let headers = req.headers().clone();
    let answer = async {
        if id != "manual_manual"
            || has_query
            || crate::admin::admin_user(&state, &headers).await.is_none()
        {
            return Ok(None);
        }
        let enabled: Option<bool> = sqlx::query_scalar(
            "select is_enabled from fulfillment_provider where id = $1 and deleted_at is null",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await?;
        if enabled != Some(true) {
            return Ok(None);
        }
        Ok(Some(medusa_http::json(
            StatusCode::OK,
            &json!({
                "fulfillment_options": [
                    { "id": "manual-fulfillment" },
                    { "id": "manual-fulfillment-return", "is_return": true }
                ],
                "count": 2,
                "limit": 2,
                "offset": 0
            }),
        )))
    }
    .await;
    or_forward(&state, req, "provider options", answer).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;

    fn tree(f: Option<&str>) -> Node {
        fields::tree(&fields::select(f, model::route(CONFIG)))
    }

    #[test]
    fn trees() {
        assert!(checked(&tree(None)));
        assert!(checked(&tree(Some("id,service_zones.name"))));
        assert!(!checked(&tree(Some("id,service_zones.shipping_options.id"))));
        assert!(!checked(&tree(Some("id,location.id"))));
        assert!(!checked(&tree(Some("id,service_zones"))));
    }

    #[test]
    fn geo_zones() {
        let g = geo_zone(&json!({"type": "zip", "country_code": "pe", "province_code": "x",
                                 "city": "Lima", "postal_expression": {"a": 1}}))
        .unwrap();
        assert_eq!(g.city.as_deref(), Some("Lima"));
        assert!(geo_zone(&json!({"type": "country", "country_code": "pe"})).is_some());
        assert!(geo_zone(&json!({"type": "country", "country_code": ""})).is_none());
        assert!(geo_zone(&json!({"type": "country", "country_code": "pe", "city": "x"})).is_none());
        assert!(geo_zone(&json!({"type": "city", "country_code": "pe", "province_code": "x"})).is_none());
        assert!(geo_zone(&json!({"type": "moon", "country_code": "pe"})).is_none());
    }
}
