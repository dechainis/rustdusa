//! Admin writes of taxes and price preferences, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/admin/tax-rates`, `tax-regions`, `price-preferences`, the
//! workflows of `@medusajs/core-flows/tax` and `pricing`, the tax and pricing modules). Notes:
//! `rust/research/admin-taxes.md`.
//!
//! - `POST /admin/tax-rates`: `createTaxRatesWorkflow`: the rate (`created_by` the user), then
//!   its `rules` (`created_by` the rate's); `tax.tax-rate.created`, `tax.tax-rate-rule.created`.
//! - `POST /admin/tax-rates/:id`: `404 Tax rate with id "<id>" not found` for a rate that is not
//!   there, else `updateTaxRatesWorkflow` on the columns given. `rules` is left to Medusa.
//! - `DELETE /admin/tax-rates/:id`: the rate soft deleted with every rule of it, deleted ones
//!   included (`cascades`, see [`cascade_rates`]). A missing id answers `deleted: true` all the same.
//! - `POST /admin/tax-rates/:id/rules`, `DELETE .../rules/:rule_id`: one rule created or soft
//!   deleted; the answer is the rate read again (`parent` of the deletion).
//! - `POST /admin/tax-regions`: the region (codes in lower case), then its `default_tax_rate`
//!   (`is_default: true`); `DELETE /admin/tax-regions/:id`: the region soft deleted with its
//!   rates (deleted ones included) and their rules; a region with provinces goes to Medusa.
//! - `POST /admin/price-preferences`, `POST .../:id`, `DELETE .../:id`.
//!
//! Every answer that holds an entity is that entity read again with the request's `fields`
//! (`refetchTaxRate`, `refetchTaxRegion`, `refetchEntity`) by the generic reader. A request's
//! writes are one transaction; its events are published after it commits ([`crate::events`]).
//!
//! The database's own refusals are answered as the module's `dbErrorMapper` writes them, from
//! the same insert tried and rolled back: a second default rate in a region, a rate for a region
//! with no row, a rule repeated on a rate or on a rate with no row, a region whose country (and
//! province) is taken.
//!
//! Left to Medusa: a query other than `fields`, any body key or value these routes do not take
//! as they are (unknown keys, `additional_data`, wrong types, metadata JavaScript would write
//! differently), and the other errors: a province whose parent is missing or of another country, a provider that does not
//! exist, a price preference whose attribute and value are taken, a rate or region that is
//! soft deleted. This assumes the plain workflows (no hook handlers).

use crate::{
    Shared,
    admin::admin_user,
    admin_customers::JOINER_ALIASES,
    auth_routes,
    events::{Event, Events},
    fields::Node,
    graph::Graph,
    medusa_http,
    store::{
        customer_writes::{metadata, now, object_body},
        is_id, js_numbers, new_id, plain_query, reply, take_fields,
    },
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Row, Transaction};

const RATE_CONFIG: &str = "admin/tax-rates#retrieveTransformQueryConfig";
const REGION_CONFIG: &str = "admin/tax-regions#retrieveTransformQueryConfig";
const PREFERENCE_CONFIG: &str = "admin/price-preferences#retrivePricePreferenceQueryConfig";

/// What every write here needs before it reads its body: the admin user, the event bus, a JSON
/// body (or none for a deletion), and a query of `fields` only.
struct Prepared {
    actor: String,
    node: Node,
}

async fn prepare(state: &Shared, parts: &Parts, config: &str) -> Option<Prepared> {
    state.events.as_ref()?;
    let actor = admin_user(state, &parts.headers).await?;
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, config);
    q.is_empty().then_some(Prepared {
        actor: actor.actor_id,
        node,
    })
}

/// The event bus, which [`prepare`] made sure is there.
fn bus(state: &Shared) -> &Events {
    state.events.as_ref().expect("checked by prepare")
}

/// The events of one workflow run: they share its group id.
struct Published {
    group: String,
    events: Vec<Event>,
}

impl Published {
    fn new() -> Published {
        Published {
            group: ulid::Ulid::new().to_string(),
            events: Vec::new(),
        }
    }

    /// A module's own event (`tax.tax-rate.created`): `object` is the model in snake case.
    fn module(&mut self, source: &str, name: &'static str, object: &str, action: &str, id: &str) {
        let metadata = [
            ("source", source),
            ("object", object),
            ("action", action),
            ("eventGroupId", self.group.as_str()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect();
        self.events.push(Event {
            name,
            data: json!({ "id": id }),
            metadata,
            internal: true,
        });
    }

    /// The event of a soft delete on a tax row: `deleted` when it was live, `updated` when it was
    /// deleted already and only got a new `deleted_at`.
    fn change(&mut self, object: &str, prefix: &str, id: &str, was_deleted: bool) {
        let action = if was_deleted { "updated" } else { "deleted" };
        let name = match (prefix, was_deleted) {
            ("tax.tax-region", false) => "tax.tax-region.deleted",
            ("tax.tax-region", true) => "tax.tax-region.updated",
            ("tax.tax-rate", false) => "tax.tax-rate.deleted",
            ("tax.tax-rate", true) => "tax.tax-rate.updated",
            ("tax.tax-rate-rule", false) => "tax.tax-rate-rule.deleted",
            _ => "tax.tax-rate-rule.updated",
        };
        self.module("tax", name, object, action, id);
    }

    async fn emit(self, events: &Events, what: &str) {
        if let Err(err) = events.emit(self.events).await {
            eprintln!("rustdusa: {what}, but its events were not published: {err}");
        }
    }
}

/// One entity of `module` read again with `node`: `Some(None)` when it is not there (or is
/// deleted), `None` when the reader declines.
async fn refetch(
    db: &sqlx::PgPool,
    module: &'static str,
    entity: &'static str,
    id: &str,
    node: &Node,
) -> Result<Option<Option<Value>>, sqlx::Error> {
    let e = crate::model::entity(module, entity);
    let live: Option<String> = sqlx::query_scalar(&format!(
        "select id from \"{}\" where id = $1 and deleted_at is null",
        e.table
    ))
    .bind(id)
    .fetch_optional(db)
    .await?;
    if live.is_none() {
        return Ok(Some(None));
    }
    let Some(mut rows) = Graph::new(db, module)
        .with_joiner_aliases(JOINER_ALIASES)
        .fetch(entity, &[id.to_owned()], node)
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(rows.pop()))
}

/// `{ <key>: <entity> }`, or `{}` when the entity is not there (`res.json({ key: undefined })`).
fn answer(key: &str, entity: Option<Value>) -> Option<Response> {
    let mut body = Map::new();
    if let Some(e) = entity {
        body.insert(key.to_owned(), e);
    }
    reply(StatusCode::OK, Value::Object(body))
}

/// A string value (zod's `z.string()`): no NUL, which Postgres refuses.
fn string(v: Option<&Value>) -> Option<Option<String>> {
    match v {
        None => Some(None),
        Some(Value::String(s)) if !s.contains('\0') => Some(Some(s.clone())),
        _ => None,
    }
}

/// `z.string().nullish()`: absent, `null` or a string.
fn nullish_string(v: Option<&Value>) -> Option<Option<Option<String>>> {
    match v {
        None => Some(None),
        Some(Value::Null) => Some(Some(None)),
        Some(Value::String(s)) if !s.contains('\0') => Some(Some(Some(s.clone()))),
        _ => None,
    }
}

fn boolean(v: Option<&Value>) -> Option<Option<bool>> {
    match v {
        None => Some(None),
        Some(Value::Bool(b)) => Some(Some(*b)),
        _ => None,
    }
}

/// A rate (`z.number()`) as the text JavaScript sends to Postgres (`String(n)`), for plain
/// numbers only.
fn number(v: Option<&Value>) -> Option<Option<String>> {
    match v {
        None => Some(None),
        Some(Value::Number(_)) => {
            let mut n = v?.clone();
            if !js_numbers(&mut n) {
                return None;
            }
            let text = n.to_string();
            let f: f64 = text.parse().ok()?;
            // Within what a `real` column keeps as JavaScript wrote it.
            (f.is_finite() && f.abs() < 1e7 && text.len() <= 9).then_some(Some(text))
        }
        _ => None,
    }
}

/// `z.record(...).nullish()`: absent, `null`, or an object written as JavaScript writes it.
fn nullish_metadata(v: Option<&Value>) -> Option<Option<Option<Value>>> {
    match v {
        None => Some(None),
        Some(Value::Null) => Some(Some(None)),
        Some(v) => Some(Some(Some(Value::Object(metadata(v)?)))),
    }
}

fn only(body: &Map<String, Value>, keys: &[&str]) -> bool {
    body.keys().all(|k| keys.contains(&k.as_str()))
}

/// A rule of a rate (`AdminCreateTaxRateRule`): `reference` and `reference_id`, nothing else.
fn rule(v: &Value) -> Option<(String, String)> {
    let Value::Object(m) = v else { return None };
    if !only(m, &["reference", "reference_id"]) {
        return None;
    }
    Some((
        string(m.get("reference"))??,
        string(m.get("reference_id"))??,
    ))
}

/// The columns of a new rate.
struct NewRate {
    rate: Option<String>,
    code: String,
    name: String,
    is_default: bool,
    is_combinable: bool,
    metadata: Option<Value>,
}

impl NewRate {
    fn parse(m: &Map<String, Value>) -> Option<NewRate> {
        Some(NewRate {
            rate: number(m.get("rate"))?,
            code: string(m.get("code"))??,
            name: string(m.get("name"))??,
            is_default: boolean(m.get("is_default"))?.unwrap_or(false),
            is_combinable: boolean(m.get("is_combinable"))?.unwrap_or(false),
            metadata: nullish_metadata(m.get("metadata"))?.flatten(),
        })
    }
}

async fn live_default(
    tx: &mut Transaction<'_, Postgres>,
    region: &str,
    except: Option<&str>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from tax_rate where tax_region_id = $1 and is_default \
         and deleted_at is null and id is distinct from $2)",
    )
    .bind(region)
    .bind(except)
    .fetch_one(&mut **tx)
    .await
}

async fn insert_rate(
    tx: &mut Transaction<'_, Postgres>,
    region: &str,
    rate: &NewRate,
    created_by: &str,
) -> Result<String, sqlx::Error> {
    let id = new_id("txr");
    let at = now();
    sqlx::query(
        "insert into tax_rate (id, rate, code, name, is_default, is_combinable, tax_region_id, \
           metadata, created_by, created_at, updated_at) \
         values ($1, $2::text::real, $3, $4, $5, $6, $7, $8, $9, $10, $10)",
    )
    .bind(&id)
    .bind(&rate.rate)
    .bind(&rate.code)
    .bind(&rate.name)
    .bind(rate.is_default)
    .bind(rate.is_combinable)
    .bind(region)
    .bind(&rate.metadata)
    .bind(created_by)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

async fn insert_rule(
    tx: &mut Transaction<'_, Postgres>,
    rate: &str,
    (reference, reference_id): &(String, String),
    created_by: Option<&str>,
) -> Result<String, sqlx::Error> {
    let id = new_id("txrule");
    sqlx::query(
        "insert into tax_rate_rule (id, tax_rate_id, reference_id, reference, created_by, \
           created_at, updated_at) values ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(&id)
    .bind(rate)
    .bind(reference_id)
    .bind(reference)
    .bind(created_by)
    .bind(now())
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// Whether a live rule of `rate` already references `reference_id` (the unique index
/// `IDX_tax_rate_rule_unique_rate_reference`).
async fn rule_taken(
    tx: &mut Transaction<'_, Postgres>,
    rate: &str,
    reference_id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from tax_rate_rule where tax_rate_id = $1 and reference_id = $2 \
         and deleted_at is null)",
    )
    .bind(rate)
    .bind(reference_id)
    .fetch_one(&mut **tx)
    .await
}

/// Whether `table` has a row with this id, deleted or not (a foreign key accepts a deleted one).
async fn row_exists(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    id: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "select exists(select 1 from \"{table}\" where id = $1)"
    ))
    .bind(id)
    .fetch_one(&mut **tx)
    .await
}

/// Locks a live row of `table` for this request's transaction: whether it is there.
async fn lock_live(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    id: &str,
) -> Result<bool, sqlx::Error> {
    let found: Option<String> = sqlx::query_scalar(&format!(
        "select id from \"{table}\" where id = $1 and deleted_at is null for update"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(found.is_some())
}

// ---------------------------------------------------------------------------------------------
// Tax rates

/// `POST /admin/tax-rates`.
pub async fn create_rate(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create tax rate",
        |state, parts, body| async move {
            let Some(r) = prepare(&state, &parts, RATE_CONFIG).await else {
                return Ok(None);
            };
            let Some(m) = object_body(&parts.headers, &body) else {
                return Ok(None);
            };
            let keys = [
                "rate",
                "code",
                "rules",
                "name",
                "is_default",
                "is_combinable",
                "tax_region_id",
                "metadata",
            ];
            if !only(&m, &keys) {
                return Ok(None);
            }
            let (Some(rate), Some(Some(region))) =
                (NewRate::parse(&m), string(m.get("tax_region_id")))
            else {
                return Ok(None);
            };
            let rules: Vec<(String, String)> = match m.get("rules") {
                None => vec![],
                Some(Value::Array(list)) => match list.iter().map(rule).collect::<Option<Vec<_>>>()
                {
                    Some(rules) => rules,
                    None => return Ok(None),
                },
                Some(_) => return Ok(None),
            };
            // Two rules on one reference break the unique index.
            let mut seen: Vec<&str> = rules.iter().map(|(_, id)| id.as_str()).collect();
            seen.sort_unstable();
            seen.dedup();
            if seen.len() != rules.len() {
                return Ok(None);
            }
            let mut tx = state.db.begin().await?;
            let live = lock_live(&mut tx, "tax_region", &region).await?;
            let refused = if live {
                rate.is_default && live_default(&mut tx, &region, None).await?
            } else {
                !row_exists(&mut tx, "tax_region", &region).await?
            };
            if refused {
                // The partial unique index of default rates, or the foreign key: rolled back.
                let attempt = insert_rate(&mut tx, &region, &rate, &r.actor).await;
                return Ok(attempt
                    .err()
                    .and_then(|err| crate::inventory_depth::db_error(&err)));
            }
            if !live {
                return Ok(None);
            }
            let mut published = Published::new();
            let id = insert_rate(&mut tx, &region, &rate, &r.actor).await?;
            published.module("tax", "tax.tax-rate.created", "tax_rate", "created", &id);
            for rl in &rules {
                let rule_id = insert_rule(&mut tx, &id, rl, Some(&r.actor)).await?;
                published.module(
                    "tax",
                    "tax.tax-rate-rule.created",
                    "tax_rate_rule",
                    "created",
                    &rule_id,
                );
            }
            tx.commit().await?;
            published.emit(bus(&state), "create tax rate").await;
            written(&state, &parts, "tax_rate", "TaxRate", &id, &r.node).await
        },
    )
    .await
}

/// The answer of a write: the entity read again, or Medusa's own answer when the reader
/// declines (the write is done: the request cannot be forwarded any more, so it is read through
/// Medusa with a GET of the same entity).
async fn written(
    state: &Shared,
    parts: &Parts,
    key: &str,
    entity: &'static str,
    id: &str,
    node: &Node,
) -> Result<Option<Response>, sqlx::Error> {
    let (module, path) = match entity {
        "PricePreference" => ("pricing", "price-preferences"),
        "TaxRegion" => ("tax", "tax-regions"),
        _ => ("tax", "tax-rates"),
    };
    if let Some(found) = refetch(&state.db, module, entity, id, node).await?
        && let Some(res) = answer(key, found)
    {
        return Ok(Some(res));
    }
    Ok(Some(
        read_through(state, parts, &format!("/admin/{path}/{id}")).await,
    ))
}

/// Medusa's `GET` of `path` with this request's query and credentials: the same read the route
/// runs after its write (`refetch*` with `req.queryConfig.fields`), for an answer the reader
/// declines once the write is done and the request can no longer be forwarded.
async fn read_through(state: &Shared, parts: &Parts, path: &str) -> Response {
    let uri = match parts.uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_owned(),
    };
    let mut req = Request::get(uri).body(Body::empty()).expect("request");
    if let Some(auth) = parts.headers.get(axum::http::header::AUTHORIZATION) {
        req.headers_mut()
            .insert(axum::http::header::AUTHORIZATION, auth.clone());
    }
    state.upstream.forward(req).await
}

/// `/admin/tax-rates/:id`: the read in [`crate::admin_customers::retrieve`], the update and the
/// deletion here, every other method forwarded.
pub async fn rate(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_customers::retrieve(&super::taxes::TAX_RATES)(
            State(state),
            Path(id),
            req,
        )
        .await;
    }
    if method == Method::POST && is_id(&id) {
        return auth_routes::with_body(state, req, "update tax rate", |state, parts, body| {
            update_rate(state, parts, body, id)
        })
        .await;
    }
    if method == Method::DELETE && is_id(&id) {
        return auth_routes::with_body(state, req, "delete tax rate", |state, parts, body| {
            delete_rate(state, parts, body, id)
        })
        .await;
    }
    state.upstream.forward(req).await
}

/// A rate as an update reads it: rate (as text), code, name, flags, metadata, region.
type RateRow = (
    Option<String>,
    String,
    String,
    bool,
    bool,
    Option<Value>,
    String,
);

async fn update_rate(
    state: Shared,
    parts: Parts,
    body: axum::body::Bytes,
    id: String,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(r) = prepare(&state, &parts, RATE_CONFIG).await else {
        return Ok(None);
    };
    let Some(m) = object_body(&parts.headers, &body) else {
        return Ok(None);
    };
    let keys = [
        "rate",
        "code",
        "name",
        "is_default",
        "is_combinable",
        "metadata",
    ];
    if !only(&m, &keys) {
        return Ok(None);
    }
    let (Some(rate), Some(code), Some(name), Some(is_default), Some(is_combinable), Some(meta)) = (
        number(m.get("rate")),
        string(m.get("code")),
        string(m.get("name")),
        boolean(m.get("is_default")),
        boolean(m.get("is_combinable")),
        nullish_metadata(m.get("metadata")),
    ) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<RateRow> = sqlx::query_as(
        "select rate::text, code, name, is_default, is_combinable, metadata, tax_region_id \
             from tax_rate where id = $1 and deleted_at is null for update",
    )
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((old_rate, old_code, old_name, old_default, old_combinable, old_meta, region)) = row
    else {
        return Ok(Some(medusa_http::not_found(format!(
            "Tax rate with id \"{id}\" not found"
        ))));
    };
    if is_default == Some(true) && live_default(&mut tx, &region, Some(&id)).await? {
        return Ok(None);
    }
    // A `real` read back as text: only compared when both sides are plain.
    let rate_changed = match (&rate, &old_rate) {
        (None, _) => false,
        (Some(new), Some(old)) => {
            let (Ok(a), Ok(b)) = (new.parse::<f32>(), old.parse::<f32>()) else {
                return Ok(None);
            };
            a != b
        }
        (Some(_), None) => true,
    };
    let changed = rate_changed
        || code.as_ref().is_some_and(|c| *c != old_code)
        || name.as_ref().is_some_and(|n| *n != old_name)
        || is_default.is_some_and(|b| b != old_default)
        || is_combinable.is_some_and(|b| b != old_combinable)
        || meta.as_ref().is_some_and(|v| *v != old_meta);
    let mut published = Published::new();
    if changed {
        sqlx::query(
            "update tax_rate set rate = coalesce($2::text::real, rate), code = coalesce($3, code), \
               name = coalesce($4, name), is_default = coalesce($5, is_default), \
               is_combinable = coalesce($6, is_combinable), \
               metadata = case when $7 then $8 else metadata end, updated_at = $9 \
             where id = $1",
        )
        .bind(&id)
        .bind(&rate)
        .bind(&code)
        .bind(&name)
        .bind(is_default)
        .bind(is_combinable)
        .bind(meta.is_some())
        .bind(meta.clone().flatten())
        .bind(now())
        .execute(&mut *tx)
        .await?;
        published.module("tax", "tax.tax-rate.updated", "tax_rate", "updated", &id);
    }
    tx.commit().await?;
    published.emit(bus(&state), "update tax rate").await;
    written(&state, &parts, "tax_rate", "TaxRate", &id, &r.node).await
}

async fn delete_rate(
    state: Shared,
    parts: Parts,
    body: axum::body::Bytes,
    id: String,
) -> Result<Option<Response>, sqlx::Error> {
    if prepare(&state, &parts, RATE_CONFIG).await.is_none()
        || !body.is_empty()
        || parts.uri.query().is_some()
    {
        return Ok(None);
    }
    let events = bus(&state);
    let mut tx = state.db.begin().await?;
    let mut published = Published::new();
    if lock_live(&mut tx, "tax_rate", &id).await? {
        let at = now();
        if !cascade_rates(&mut tx, &mut published, &[(id.clone(), false)], at).await? {
            return Ok(None);
        }
    }
    tx.commit().await?;
    published.emit(events, "delete tax rate").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "tax_rate", "deleted": true }),
    ))
}

/// The ORM's soft delete of these rates (`mikroOrmUpdateDeletedAtRecursively`): each gets
/// `deleted_at` (a rate already deleted gets the new date too), then every rule of theirs,
/// deleted or not, read with `withDeleted` and no ORDER BY. A row whose `deleted_at` was null
/// publishes `deleted`, one already deleted `updated` (`interceptEntityMutationEvents`); the
/// rates' events come before the rules'. The rules of several rates are read by concurrent
/// queries, so their order is not fixed: `false` (decline) when more than one rate has rules.
async fn cascade_rates(
    tx: &mut Transaction<'_, Postgres>,
    published: &mut Published,
    rates: &[(String, bool)],
    at: chrono::DateTime<chrono::Utc>,
) -> Result<bool, sqlx::Error> {
    let mut rules: Vec<(String, bool)> = Vec::new();
    let mut with_rules = 0;
    for (rate, _) in rates {
        let found: Vec<(String, bool)> = sqlx::query_as(
            "select id, deleted_at is not null from tax_rate_rule where tax_rate_id = $1",
        )
        .bind(rate)
        .fetch_all(&mut **tx)
        .await?;
        if !found.is_empty() {
            with_rules += 1;
        }
        rules.extend(found);
    }
    if with_rules > 1 {
        return Ok(false);
    }
    for (id, was_deleted) in rates {
        sqlx::query("update tax_rate set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(id)
            .bind(at)
            .execute(&mut **tx)
            .await?;
        published.change("tax_rate", "tax.tax-rate", id, *was_deleted);
    }
    for (id, was_deleted) in &rules {
        sqlx::query("update tax_rate_rule set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(id)
            .bind(at)
            .execute(&mut **tx)
            .await?;
        published.change("tax_rate_rule", "tax.tax-rate-rule", id, *was_deleted);
    }
    Ok(true)
}

/// `POST /admin/tax-rates/:id/rules`.
pub async fn add_rule(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(
        state,
        req,
        "add tax rate rule",
        |state, parts, body| async move {
            let Some(r) = prepare(&state, &parts, RATE_CONFIG).await else {
                return Ok(None);
            };
            let Some(rl) = object_body(&parts.headers, &body).and_then(|m| rule(&Value::Object(m)))
            else {
                return Ok(None);
            };
            let mut tx = state.db.begin().await?;
            let live = lock_live(&mut tx, "tax_rate", &id).await?;
            let refused = if live {
                rule_taken(&mut tx, &id, &rl.1).await?
            } else {
                !row_exists(&mut tx, "tax_rate", &id).await?
            };
            if refused {
                // The unique index of a rate's references, or the foreign key: rolled back.
                let attempt = insert_rule(&mut tx, &id, &rl, Some(&r.actor)).await;
                return Ok(attempt
                    .err()
                    .and_then(|err| crate::inventory_depth::db_error(&err)));
            }
            if !live {
                return Ok(None);
            }
            let mut published = Published::new();
            let rule_id = insert_rule(&mut tx, &id, &rl, Some(&r.actor)).await?;
            published.module(
                "tax",
                "tax.tax-rate-rule.created",
                "tax_rate_rule",
                "created",
                &rule_id,
            );
            tx.commit().await?;
            published.emit(bus(&state), "add tax rate rule").await;
            written(&state, &parts, "tax_rate", "TaxRate", &id, &r.node).await
        },
    )
    .await
}

/// `DELETE /admin/tax-rates/:id/rules/:rule_id`: the rule soft deleted whichever rate it is on
/// (`deleteTaxRateRulesWorkflow` takes only its id), then `{ id, object, deleted, parent }` with
/// the rate of the path read again (`parent` left out when there is none).
pub async fn delete_rule(
    State(state): State<Shared>,
    Path((id, rule_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    if !is_id(&id) || !is_id(&rule_id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(
        state,
        req,
        "delete tax rate rule",
        |state, parts, body| async move {
            let Some(r) = prepare(&state, &parts, RATE_CONFIG).await else {
                return Ok(None);
            };
            // The answer holds the rate read again: a tree the reader declines goes to Medusa before
            // anything is written.
            if !body.is_empty()
                || refetch(&state.db, "tax", "TaxRate", &id, &r.node)
                    .await?
                    .is_none()
            {
                return Ok(None);
            }
            let mut tx = state.db.begin().await?;
            let mut published = Published::new();
            let deleted: Option<String> = sqlx::query_scalar(
                "update tax_rate_rule set deleted_at = $2, updated_at = $2 where id = $1 \
             and deleted_at is null returning id",
            )
            .bind(&rule_id)
            .bind(now())
            .fetch_optional(&mut *tx)
            .await?;
            if deleted.is_some() {
                published.module(
                    "tax",
                    "tax.tax-rate-rule.deleted",
                    "tax_rate_rule",
                    "deleted",
                    &rule_id,
                );
            }
            tx.commit().await?;
            published.emit(bus(&state), "delete tax rate rule").await;
            let parent = match refetch(&state.db, "tax", "TaxRate", &id, &r.node).await? {
                Some(p) => p,
                None => {
                    let res = read_through(&state, &parts, &format!("/admin/tax-rates/{id}")).await;
                    let bytes = axum::body::to_bytes(res.into_body(), 16 << 20)
                        .await
                        .unwrap_or_default();
                    serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|v| v.get("tax_rate").cloned())
                }
            };
            let mut body = Map::new();
            body.insert("id".into(), rule_id.into());
            body.insert("object".into(), "tax_rate_rule".into());
            body.insert("deleted".into(), true.into());
            if let Some(p) = parent {
                body.insert("parent".into(), p);
            }
            let mut body = Value::Object(body);
            js_numbers(&mut body);
            Ok(Some(medusa_http::json(StatusCode::OK, &body)))
        },
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// Tax regions

/// `normalizeRegionCodes`: lower case. Only ASCII is taken (JavaScript and Rust agree there).
fn region_code(s: &str) -> Option<String> {
    s.is_ascii().then(|| s.to_ascii_lowercase())
}

/// `POST /admin/tax-regions`.
pub async fn create_region(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "create tax region", |state, parts, body| async move {
        let Some(r) = prepare(&state, &parts, REGION_CONFIG).await else {
            return Ok(None);
        };
        let Some(m) = object_body(&parts.headers, &body) else {
            return Ok(None);
        };
        let keys = [
            "country_code",
            "provider_id",
            "province_code",
            "parent_id",
            "default_tax_rate",
            "metadata",
        ];
        if !only(&m, &keys) {
            return Ok(None);
        }
        let (Some(Some(country)), Some(provider), Some(province), Some(parent), Some(meta)) = (
            string(m.get("country_code")),
            nullish_string(m.get("provider_id")),
            nullish_string(m.get("province_code")),
            nullish_string(m.get("parent_id")),
            nullish_metadata(m.get("metadata")),
        ) else {
            return Ok(None);
        };
        let (provider, province, parent) = (provider.flatten(), province.flatten(), parent.flatten());
        let default_rate = match m.get("default_tax_rate") {
            None => None,
            Some(Value::Object(d)) => {
                if !only(d, &["rate", "code", "name", "is_combinable", "metadata"]) {
                    return Ok(None);
                }
                match NewRate::parse(d) {
                    Some(mut rate) => {
                        rate.is_default = true;
                        Some(rate)
                    }
                    None => return Ok(None),
                }
            }
            Some(_) => return Ok(None),
        };
        // The validator's refine (`parent_id || provider_id`), JavaScript truthiness.
        let truthy = |v: &Option<String>| v.as_ref().is_some_and(|s| !s.is_empty());
        if !truthy(&parent) && !truthy(&provider) {
            return Ok(None);
        }
        let (Some(country), province) = (
            region_code(&country),
            match province.as_deref().filter(|p| !p.is_empty()) {
                Some(p) => match region_code(p) {
                    Some(p) => Some(p),
                    None => return Ok(None),
                },
                None => None,
            },
        ) else {
            return Ok(None);
        };
        // The table's checks: a province has no provider and has a province code.
        if parent.is_some() && (provider.is_some() || province.is_none()) {
            return Ok(None);
        }
        let mut tx = state.db.begin().await?;
        if let Some(p) = &parent {
            // `verifyProvinceToCountryMatch`: the parent must be there, of the same country.
            let parent_country: Option<String> = sqlx::query_scalar(
                "select country_code from tax_region where id = $1 and deleted_at is null for update",
            )
            .bind(p)
            .fetch_optional(&mut *tx)
            .await?;
            if parent_country.as_deref() != Some(country.as_str()) {
                return Ok(None);
            }
        }
        if let Some(p) = &provider {
            let found: bool = sqlx::query_scalar(
                "select exists(select 1 from tax_provider where id = $1 and deleted_at is null)",
            )
            .bind(p)
            .fetch_one(&mut *tx)
            .await?;
            if !found {
                return Ok(None);
            }
        }
        let taken: bool = sqlx::query_scalar(
            "select exists(select 1 from tax_region where country_code = $1 \
             and province_code is not distinct from $2 and deleted_at is null)",
        )
        .bind(&country)
        .bind(&province)
        .fetch_one(&mut *tx)
        .await?;
        let id = new_id("txreg");
        let inserted = sqlx::query(
            "insert into tax_region (id, provider_id, country_code, province_code, parent_id, \
               metadata, created_by, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
        )
        .bind(&id)
        .bind(&provider)
        .bind(&country)
        .bind(&province)
        .bind(&parent)
        .bind(meta.flatten())
        .bind(&r.actor)
        .bind(now())
        .execute(&mut *tx)
        .await;
        // A taken country (and province) is the unique index's violation, rolled back.
        if let Err(err) = &inserted
            && let Some(answer) = crate::inventory_depth::db_error(err)
        {
            return Ok(Some(answer));
        }
        inserted?;
        if taken {
            return Ok(None);
        }
        let mut published = Published::new();
        published.module("tax", "tax.tax-region.created", "tax_region", "created", &id);
        if let Some(rate) = &default_rate {
            let rate_id = insert_rate(&mut tx, &id, rate, &r.actor).await?;
            published.module("tax", "tax.tax-rate.created", "tax_rate", "created", &rate_id);
        }
        tx.commit().await?;
        published.emit(bus(&state), "create tax region").await;
        written(&state, &parts, "tax_region", "TaxRegion", &id, &r.node).await
    })
    .await
}

/// `POST /admin/tax-regions/:id` (`updateTaxRegionsWorkflow`): the tax module's internal
/// `update` of `province_code` and `metadata` (merged); `tax.tax-region.updated` only when a
/// column changes, no workflow event; answered with `query.graph` as the region's create is.
/// Left to Medusa: `provider_id` (on a province it is a 500 on a plain Medusa), `metadata: {}`,
/// a `province_code` added to a country region, taken from a province, or already used in the
/// country, a region that is not live (Medusa's 404), and any other key.
async fn update_region(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(r) = prepare(state, parts, REGION_CONFIG).await else {
        return Ok(None);
    };
    let Some(m) = object_body(&parts.headers, body) else {
        return Ok(None);
    };
    if m.is_empty() || !only(&m, &["province_code", "metadata"]) {
        return Ok(None);
    }
    let Some(province) = nullish_string(m.get("province_code")) else {
        return Ok(None);
    };
    let Some(meta) = nullish_metadata(m.get("metadata")) else {
        return Ok(None);
    };
    if matches!(&meta, Some(Some(Value::Object(o))) if o.is_empty()) {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let row = sqlx::query(
        "select country_code, province_code, parent_id, metadata from tax_region \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else { return Ok(None) };
    let country: String = row.get("country_code");
    let stored_province: Option<String> = row.get("province_code");
    let parent: Option<String> = row.get("parent_id");
    let stored_meta: Option<Value> = row.get("metadata");
    let new_province = province.clone().unwrap_or(stored_province.clone());
    if new_province != stored_province {
        let Some(code) = &new_province else {
            return Ok(None);
        };
        let taken: i64 = sqlx::query_scalar(
            "select count(*) from tax_region where country_code = $1 and province_code = $2 \
             and deleted_at is null",
        )
        .bind(&country)
        .bind(code)
        .fetch_one(&mut *tx)
        .await?;
        if parent.is_none() || taken > 0 {
            return Ok(None);
        }
    }
    let new_meta = match meta {
        None => stored_meta.clone(),
        Some(None) => None,
        Some(Some(Value::Object(o))) => {
            match super::writes::updated_metadata(stored_meta.clone(), &Some(o)) {
                Some(Some(v)) => Some(v),
                _ => return Ok(None),
            }
        }
        Some(Some(_)) => return Ok(None),
    };
    let mut published = Published::new();
    if new_province != stored_province
        || new_meta.clone().filter(|v| !v.is_null()) != stored_meta.clone().filter(|v| !v.is_null())
    {
        sqlx::query(
            "update tax_region set province_code = $2, metadata = $3, updated_at = $4 \
             where id = $1",
        )
        .bind(id)
        .bind(&new_province)
        .bind(&new_meta)
        .bind(now())
        .execute(&mut *tx)
        .await?;
        published.module("tax", "tax.tax-region.updated", "tax_region", "updated", id);
    }
    tx.commit().await?;
    published.emit(bus(state), "update tax region").await;
    written(state, parts, "tax_region", "TaxRegion", id, &r.node).await
}

/// `/admin/tax-regions/:id`: the read in [`crate::admin::retrieve`], the update and the deletion
/// here, every other method forwarded.
pub async fn region(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if req.method() == Method::GET {
        return super::retrieve(state, id, req, &super::tax_regions::TAX_REGIONS).await;
    }
    if req.method() == Method::POST && is_id(&id) {
        return auth_routes::with_body(state, req, "update tax region", |s, p, b| async move {
            update_region(&s, &p, &b, &id).await
        })
        .await;
    }
    if req.method() != Method::DELETE || !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(
        state,
        req,
        "delete tax region",
        |state, parts, body| async move {
            if prepare(&state, &parts, REGION_CONFIG).await.is_none()
                || !body.is_empty()
                || parts.uri.query().is_some()
            {
                return Ok(None);
            }
            let events = bus(&state);
            let mut tx = state.db.begin().await?;
            let mut published = Published::new();
            if lock_live(&mut tx, "tax_region", &id).await? {
                let at = now();
                // `cascades: children, tax_rates`, deleted rows included. Each province is
                // cascaded by a query of its own, run concurrently with the others: the order of
                // their rows' events is not fixed, so a region with provinces (even deleted ones)
                // goes to Medusa.
                let children: bool = sqlx::query_scalar(
                    "select exists(select 1 from tax_region where parent_id = $1)",
                )
                .bind(&id)
                .fetch_one(&mut *tx)
                .await?;
                if children {
                    return Ok(None);
                }
                let rates: Vec<(String, bool)> = sqlx::query_as(
                    "select id, deleted_at is not null from tax_rate where tax_region_id = $1",
                )
                .bind(&id)
                .fetch_all(&mut *tx)
                .await?;
                sqlx::query("update tax_region set deleted_at = $2, updated_at = $2 where id = $1")
                    .bind(&id)
                    .bind(at)
                    .execute(&mut *tx)
                    .await?;
                published.change("tax_region", "tax.tax-region", &id, false);
                if !cascade_rates(&mut tx, &mut published, &rates, at).await? {
                    return Ok(None);
                }
            }
            tx.commit().await?;
            published.emit(events, "delete tax region").await;
            Ok(reply(
                StatusCode::OK,
                json!({ "id": id, "object": "tax_region", "deleted": true }),
            ))
        },
    )
    .await
}

// ---------------------------------------------------------------------------------------------
// Price preferences

/// `POST /admin/price-preferences`.
pub async fn create_preference(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create price preference",
        |state, parts, body| async move {
            let Some(r) = prepare(&state, &parts, PREFERENCE_CONFIG).await else {
                return Ok(None);
            };
            let Some(m) = object_body(&parts.headers, &body) else {
                return Ok(None);
            };
            if !only(&m, &["attribute", "value", "is_tax_inclusive"]) {
                return Ok(None);
            }
            let (Some(Some(attribute)), Some(Some(value)), Some(inclusive)) = (
                string(m.get("attribute")),
                string(m.get("value")),
                boolean(m.get("is_tax_inclusive")),
            ) else {
                return Ok(None);
            };
            let mut tx = state.db.begin().await?;
            if preference_taken(&mut tx, &attribute, &value, None).await? {
                return Ok(None);
            }
            let id = new_id("prpref");
            sqlx::query(
                "insert into price_preference (id, attribute, value, is_tax_inclusive, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $5)",
            )
            .bind(&id)
            .bind(&attribute)
            .bind(&value)
            .bind(inclusive.unwrap_or(false))
            .bind(now())
            .execute(&mut *tx)
            .await?;
            let mut published = Published::new();
            published.module(
                "pricing",
                "pricing.price-preference.created",
                "price_preference",
                "created",
                &id,
            );
            tx.commit().await?;
            published.emit(bus(&state), "create price preference").await;
            written(
                &state,
                &parts,
                "price_preference",
                "PricePreference",
                &id,
                &r.node,
            )
            .await
        },
    )
    .await
}

/// The unique index on a preference's attribute and value, among live rows.
async fn preference_taken(
    tx: &mut Transaction<'_, Postgres>,
    attribute: &str,
    value: &str,
    except: Option<&str>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from price_preference where attribute = $1 and value = $2 \
         and deleted_at is null and id is distinct from $3)",
    )
    .bind(attribute)
    .bind(value)
    .bind(except)
    .fetch_one(&mut **tx)
    .await
}

/// `/admin/price-preferences/:id`: the read in [`crate::admin_customers::retrieve`], the update
/// and the deletion here.
pub async fn preference(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_customers::retrieve(&super::taxes::PRICE_PREFERENCES)(
            State(state),
            Path(id),
            req,
        )
        .await;
    }
    if method == Method::POST && is_id(&id) {
        return auth_routes::with_body(
            state,
            req,
            "update price preference",
            |state, parts, body| update_preference(state, parts, body, id),
        )
        .await;
    }
    if method == Method::DELETE && is_id(&id) {
        return auth_routes::with_body(
            state,
            req,
            "delete price preference",
            |state, parts, body| delete_preference(state, parts, body, id),
        )
        .await;
    }
    state.upstream.forward(req).await
}

async fn update_preference(
    state: Shared,
    parts: Parts,
    body: axum::body::Bytes,
    id: String,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(r) = prepare(&state, &parts, PREFERENCE_CONFIG).await else {
        return Ok(None);
    };
    let Some(m) = object_body(&parts.headers, &body) else {
        return Ok(None);
    };
    if !only(&m, &["attribute", "value", "is_tax_inclusive"]) {
        return Ok(None);
    }
    let (Some(attribute), Some(value), Some(inclusive)) = (
        string(m.get("attribute")),
        string(m.get("value")),
        boolean(m.get("is_tax_inclusive")),
    ) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row: Option<(String, Option<String>, bool)> = sqlx::query_as(
        "select attribute, value, is_tax_inclusive from price_preference \
         where id = $1 and deleted_at is null for update",
    )
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut published = Published::new();
    if let Some((old_attribute, old_value, old_inclusive)) = row {
        let new_attribute = attribute.clone().unwrap_or(old_attribute.clone());
        let Some(new_value) = value.clone().or(old_value.clone()) else {
            return Ok(None);
        };
        let changed = new_attribute != old_attribute
            || Some(&new_value) != old_value.as_ref()
            || inclusive.is_some_and(|b| b != old_inclusive);
        if (attribute.is_some() || value.is_some())
            && preference_taken(&mut tx, &new_attribute, &new_value, Some(&id)).await?
        {
            return Ok(None);
        }
        if changed {
            sqlx::query(
                "update price_preference set attribute = $2, value = $3, \
                   is_tax_inclusive = coalesce($4, is_tax_inclusive), updated_at = $5 where id = $1",
            )
            .bind(&id)
            .bind(&new_attribute)
            .bind(&new_value)
            .bind(inclusive)
            .bind(now())
            .execute(&mut *tx)
            .await?;
            published.module(
                "pricing",
                "pricing.price-preference.updated",
                "price_preference",
                "updated",
                &id,
            );
        }
    }
    tx.commit().await?;
    published.emit(bus(&state), "update price preference").await;
    written(
        &state,
        &parts,
        "price_preference",
        "PricePreference",
        &id,
        &r.node,
    )
    .await
}

async fn delete_preference(
    state: Shared,
    parts: Parts,
    body: axum::body::Bytes,
    id: String,
) -> Result<Option<Response>, sqlx::Error> {
    if prepare(&state, &parts, PREFERENCE_CONFIG).await.is_none()
        || !body.is_empty()
        || parts.uri.query().is_some()
    {
        return Ok(None);
    }
    let events = bus(&state);
    let mut tx = state.db.begin().await?;
    let mut published = Published::new();
    let deleted: Option<String> = sqlx::query_scalar(
        "update price_preference set deleted_at = $2, updated_at = $2 where id = $1 \
         and deleted_at is null returning id",
    )
    .bind(&id)
    .bind(now())
    .fetch_optional(&mut *tx)
    .await?;
    if deleted.is_some() {
        published.module(
            "pricing",
            "pricing.price-preference.deleted",
            "price_preference",
            "deleted",
            &id,
        );
    }
    tx.commit().await?;
    published.emit(events, "delete price preference").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "price_preference", "deleted": true }),
    ))
}
