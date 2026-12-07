//! Admin routes answered from Medusa's configuration, which rustdusa reads itself
//! ([`crate::config`], `rust/research/config.md`), and the translation settings reads that need
//! it. Notes: `rust/research/config.md`.
//!
//! - `GET /admin/feature-flags` (`api/admin/feature-flags/route.js`, `AUTHENTICATE = false`):
//!   `{"feature_flags": {<key>: <value>}}`, every flag in registration order.
//! - `GET /admin/plugins`: `{"plugins": [{"name"}]}`, the plugins of medusa-config after
//!   `defineConfig` (which adds `@medusajs/draft-order` and `@medusajs/cloud`).
//! - `GET /admin/search-indexes` and `DELETE /admin/search-indexes/:id` while the search module
//!   defines no index (Medusa's default) or is not installed: the empty list, and the 404s of
//!   `validateSearchIndexesExistStep` (`retrieveIndexDefinition`) or of the route.
//! - `GET /admin/translations/settings` (`translationService.getTranslatableFields`,
//!   `getInactiveTranslatableFields`, `listTranslationSettings`).
//! - `GET /admin/translations/statistics` (`translationService.getStatistics` over each entity
//!   type's `query.graph` count), for any number of locales and entity types.
//! - `POST /admin/search-indexes/:id/reindex` for an index the options do not define: the 404 of
//!   `reindexSearchIndexesWorkflow`'s first step.
//! - `GET /admin/search` for the entities named in `entity` whose `query.graph` is the plain one
//!   ([`SEARCH_ENTITIES`]).
//!
//! Left to Medusa: `GET /admin/modules` (no route here: Medusa lists the module keys in the order
//! they finished loading, which changes between starts, see `rust/research/config.md`), the
//! search of every entity (no `entity`) and of `order`, `product`, `product_variant`,
//! `product_category`, `inventory_item`, `promotion`, `price_list`, search indexes defined in the
//! search module's options, and reindexing a defined index.

use super::admin_user;
use crate::{Shared, medusa_http, store::or_forward, store::plain_query};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

/// No body and no content type, as a GET or DELETE route takes it.
fn bodyless(parts: &Parts) -> bool {
    !parts.headers.contains_key(header::CONTENT_TYPE)
        && !parts.headers.contains_key(header::CONTENT_LENGTH)
        && !parts.headers.contains_key(header::TRANSFER_ENCODING)
}

/// A plain admin bearer token (no session cookie, no RBAC module) on a request with no body.
async fn admin(state: &Shared, parts: &Parts) -> bool {
    !parts.headers.contains_key(header::COOKIE)
        && bodyless(parts)
        && admin_user(state, &parts.headers).await.is_some()
}

/// `GET /admin/feature-flags`: no authentication and no validator, so any credential and any
/// query string get the same answer.
pub async fn feature_flags(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let answer = (state.ported
        && !parts.headers.contains_key(header::COOKIE)
        && !medusa_http::needs_medusa(&parts.headers)
        && bodyless(&parts))
    .then(crate::config::get)
    .flatten()
    .and_then(|c| c.flags_object())
    .and_then(|flags| crate::store::reply(StatusCode::OK, json!({ "feature_flags": flags })));
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "feature flags", Ok(answer)).await
}

/// `GET /admin/plugins`: authenticated, no validator (the query string is not read).
pub async fn plugins(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let answer = match crate::config::get() {
        Some(config) if admin(&state, &parts).await => {
            let plugins: Vec<Value> = config
                .plugins()
                .iter()
                .map(|name| json!({ "name": name }))
                .collect();
            crate::store::reply(StatusCode::OK, json!({ "plugins": plugins }))
        }
        _ => None,
    };
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "plugins", Ok(answer)).await
}

/// `GET /admin/search-indexes`: `{"search_indexes": [], "enabled": false}` without the search
/// module; with it and no index in its options, `listIndexes()` is `[]` (it reads nothing).
pub async fn search_indexes(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    // The route has no query validator and reads no query: any query string gets this answer.
    let answer = match crate::config::get() {
        Some(config) if config.search_indexes().is_empty() && admin(&state, &parts).await => {
            crate::store::reply(
                StatusCode::OK,
                json!({ "search_indexes": [], "enabled": config.search_installed() }),
            )
        }
        _ => None,
    };
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "search indexes", Ok(answer)).await
}

/// `DELETE /admin/search-indexes/:id` for an index the search module does not define:
/// `404 The Search Module is not enabled` without the module, else the
/// `deleteSearchIndexWorkflow`'s first step throws `No search index registered for "<id>".
/// Registered indexes: <names, or (none)>` before anything is written.
pub async fn search_index_delete(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let id = parts
        .uri
        .path()
        .strip_prefix("/admin/search-indexes/")
        .filter(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        })
        .map(str::to_owned);
    // No query validator: the query string is not read.
    let answer = match (crate::config::get(), id) {
        (Some(config), Some(id))
            if !config.search_indexes().contains(&id) && admin(&state, &parts).await =>
        {
            Some(medusa_http::not_found(index_missing(config, &id)))
        }
        _ => None,
    };
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "search index delete", Ok(answer)).await
}

/// The 404 message for an index the search module does not define: the route's own without the
/// module, else `validateSearchIndexesExistStep`'s (`retrieveIndexDefinition`).
fn index_missing(config: &crate::config::Config, id: &str) -> String {
    if !config.search_installed() {
        return "The Search Module is not enabled".to_owned();
    }
    let names = config.search_indexes().join(", ");
    let names = if names.is_empty() {
        "(none)".to_owned()
    } else {
        names
    };
    format!("No search index registered for \"{id}\". Registered indexes: {names}")
}

/// `z.iso.datetime({ offset: true })` for the plain UTC form `YYYY-MM-DDTHH:MM:SS(.mmm)Z` with a
/// day this port is sure of (1 to 28); anything else is left to Medusa.
fn plain_datetime(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = s.get(r)?;
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let tail = match b.len() {
        20 => true,
        24 => b[19] == b'.' && digits(20..23).is_some(),
        _ => false,
    };
    tail && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[b.len() - 1] == b'Z'
        && digits(0..4).is_some()
        && digits(5..7).is_some_and(|m| (1..=12).contains(&m))
        && digits(8..10).is_some_and(|d| (1..=28).contains(&d))
        && digits(11..13).is_some_and(|h| h < 24)
        && digits(14..16).is_some_and(|m| m < 60)
        && digits(17..19).is_some_and(|s| s < 60)
}

/// `AdminReindexSearchIndex` (strict): `since`, `filters` (`z.record(z.string(), z.unknown())`)
/// and `strategy` (`swap` or `in_place`), each optional. `false` for anything else (Medusa's
/// 400s, left to it).
fn reindex_body(body: &Map<String, Value>) -> bool {
    body.iter().all(|(k, v)| match k.as_str() {
        "since" => v.as_str().is_some_and(plain_datetime),
        "filters" => v.is_object(),
        "strategy" => matches!(v.as_str(), Some("swap" | "in_place")),
        _ => false,
    })
}

/// `POST /admin/search-indexes/:id/reindex` for an index the search module does not define:
/// after the body validator, `404 The Search Module is not enabled` without the module, else
/// `reindexSearchIndexesWorkflow`'s first step, `validateSearchIndexesExistStep`, throws the 404
/// of [`index_missing`] before its async step runs (nothing is written).
pub async fn search_index_reindex(State(state): State<Shared>, req: Request<Body>) -> Response {
    crate::auth_routes::with_body(
        state,
        req,
        "search index reindex",
        |state, parts, body| async move {
            let Some(config) = crate::config::get() else {
                return Ok(None);
            };
            let id = parts
                .uri
                .path()
                .strip_prefix("/admin/search-indexes/")
                .and_then(|rest| rest.strip_suffix("/reindex"))
                .filter(|id| {
                    !id.is_empty()
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                })
                .map(str::to_owned);
            let Some(id) = id.filter(|id| !config.search_indexes().contains(id)) else {
                return Ok(None);
            };
            let ok = !parts.headers.contains_key(header::COOKIE)
                && super::writes::object_body(&parts, &body).is_some_and(|b| reindex_body(&b))
                && admin_user(&state, &parts.headers).await.is_some();
            Ok(ok.then(|| medusa_http::not_found(index_missing(config, &id))))
        },
    )
    .await
}

/// Whether the translation module is installed (a default module of Medusa 2.23).
fn translation_installed(config: &crate::config::Config) -> bool {
    config.modules().iter().any(|m| m == "translation")
}

/// `GET /admin/translations/settings` (`AdminTranslationSettingsParams`: `entity_type`, and
/// `is_active` as `"true"` or `"false"`). Every live settings row of the entity type (all with
/// none), ordered by `id` (the module service's default order), keeps its entry when it also
/// passes the `is_active` filter: `{id, fields, inactive_fields, is_active}`, where `fields` are
/// the row's fields when it is active (else `[]`) and `inactive_fields` the model's translatable
/// fields not among them (left out for an entity type no model declares).
pub async fn translation_settings(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let answer = translation_settings_inner(&state, &parts).await;
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "translation settings", answer).await
}

async fn translation_settings_inner(state: &Shared, parts: &Parts) -> Answer {
    let Some(config) = crate::config::get().filter(|c| translation_installed(c)) else {
        return Ok(None);
    };
    let Some(mut q) = plain_query(parts.uri.query()) else {
        return Ok(None);
    };
    let entity_type = q.remove("entity_type");
    let is_active = match q.remove("is_active").map(|v| v.to_lowercase()) {
        None => Some(None),
        Some(v) if v == "true" => Some(Some(true)),
        Some(v) if v == "false" => Some(Some(false)),
        // `booleanString()`'s refinement: zod's default message.
        Some(_) => None,
    };
    if entity_type.as_ref().is_some_and(|t| t.contains('\0')) || !admin(state, parts).await {
        return Ok(None);
    }
    // One issue at a time, as zod reports it: the refinement, or (with every value valid) the
    // strict schema's unknown keys. Both together, or keys `qs` would parse otherwise, go to
    // Medusa.
    let unknown: Vec<&String> = q.keys().collect();
    let Some(is_active) = is_active else {
        if unknown.is_empty() {
            return Ok(Some(crate::validation::invalid(
                "Invalid request: Invalid input",
            )));
        }
        return Ok(None);
    };
    if !unknown.is_empty() {
        // The keys in the order the query gives them.
        let raw = parts.uri.query().unwrap_or("");
        let ordered: Vec<String> = form_urlencoded::parse(raw.as_bytes())
            .map(|(k, _)| k.into_owned())
            .filter(|k| k != "entity_type" && k != "is_active")
            .collect();
        // Integer-like keys come first in a JavaScript object: not followed here.
        if ordered.iter().any(|k| {
            !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || k.bytes().all(|b| b.is_ascii_digit())
        }) {
            return Ok(None);
        }
        return Ok(Some(crate::validation::invalid(&format!(
            "Invalid request: Unrecognized fields: '{}'",
            ordered.join(", ")
        ))));
    }
    let rows: Vec<(String, String, Value, bool)> = sqlx::query_as(
        "select id, entity_type, fields, is_active from translation_settings \
         where deleted_at is null and ($1::text is null or entity_type = $1) order by id asc",
    )
    .bind(&entity_type)
    .fetch_all(&state.db)
    .await?;
    let mut out = Map::new();
    for (id, kind, fields, active) in rows {
        if is_active.is_some_and(|want| want != active) {
            continue;
        }
        let Some(stored) = fields.as_array() else {
            return Ok(None);
        };
        let mut stored_names = Vec::new();
        for f in stored {
            stored_names.push(f.as_str().map(str::to_owned).ok_or(()).ok());
        }
        let Some(stored_names) = stored_names.into_iter().collect::<Option<Vec<String>>>() else {
            return Ok(None);
        };
        // An integer-like key would come first in JavaScript; a repeated one is the unique
        // index's to refuse.
        if kind.parse::<u32>().is_ok() || out.contains_key(&kind) {
            return Ok(None);
        }
        let shown: Vec<String> = if active { stored_names } else { Vec::new() };
        let mut entry = Map::new();
        entry.insert("id".into(), json!(id));
        entry.insert("fields".into(), json!(shown));
        if let Some(model) = config.translatable_fields(&kind) {
            let inactive: Vec<&String> = model.iter().filter(|f| !shown.contains(f)).collect();
            entry.insert("inactive_fields".into(), json!(inactive));
        }
        entry.insert("is_active".into(), json!(active));
        out.insert(kind, Value::Object(entry));
    }
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "translation_settings": out }),
    ))
}

/// Medusa's `toSnakeCase` for a model class name of plain words (`ProductVariant`); `None` for
/// one with consecutive capitals or other characters.
fn snake(class: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_upper = true;
    for c in class.chars() {
        if !c.is_ascii_alphanumeric() {
            return None;
        }
        if c.is_ascii_uppercase() {
            if prev_upper && !out.is_empty() {
                return None;
            }
            if !out.is_empty() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_upper = true;
        } else {
            out.push(c);
            prev_upper = false;
        }
    }
    Some(out)
}

/// The module entity `query.graph({ entity })` resolves a snake-case name to, when exactly one
/// model class has that name: `(module, class)`.
pub(crate) fn graph_entity(name: &str) -> Option<(&'static str, &'static str)> {
    let mut found = None;
    for (module, m) in &crate::model::model().modules {
        for class in m.entities.keys() {
            if snake(class).as_deref() == Some(name) {
                if found.is_some() {
                    return None;
                }
                found = Some((module.as_str(), class.as_str()));
            }
        }
    }
    found
}

/// The rows `query.graph({ entity: <name> })` counts: the live rows of the entity's table.
async fn graph_count(db: &sqlx::PgPool, module: &str, class: &str) -> Result<i64, sqlx::Error> {
    let entity = crate::model::entity(module, class);
    let live = if entity.soft_delete {
        " where deleted_at is null"
    } else {
        ""
    };
    sqlx::query_scalar(&format!("select count(*) from \"{}\"{live}", entity.table))
        .fetch_one(db)
        .await
}

/// Medusa's `normalizeLocale` for ASCII letters, digits and dashes; `None` otherwise.
pub(crate) fn normalize_locale(locale: &str) -> Option<String> {
    if !locale
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let upper_first = |s: &str| {
        let lower = s.to_ascii_lowercase();
        let mut c = lower.chars();
        c.next()
            .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
            .unwrap_or_default()
    };
    let parts: Vec<&str> = locale.split('-').collect();
    Some(match parts.as_slice() {
        [one] => one.to_ascii_lowercase(),
        [lang, second] => {
            let script = second.len() == 4 && second.bytes().all(|b| b.is_ascii_alphabetic());
            let second = if script {
                upper_first(second)
            } else {
                second.to_ascii_uppercase()
            };
            format!("{}-{second}", lang.to_ascii_lowercase())
        }
        [lang, script, region] => format!(
            "{}-{}-{}",
            lang.to_ascii_lowercase(),
            upper_first(script),
            region.to_ascii_uppercase()
        ),
        _ => locale.to_owned(),
    })
}

/// `GET /admin/translations/statistics?locales=<locale>&entity_types=<type>`: for each entity
/// type, `query.graph`'s count of its rows, then `getStatistics`: an entity type without active
/// translatable fields is all zeros; the others expect `count × fields` per locale and add the
/// `translated_field_count` of their live translations. Entity types without fields come first in
/// the answer, then the others, each in the order asked. Taken for one locale and one entity type
/// given as plain values (a list goes to Medusa), an entity type that names exactly one model, and
/// the `caching` flag off (the counts ask for Medusa's cache).
pub async fn translation_statistics(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let answer = translation_statistics_inner(&state, &parts).await;
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "translation statistics", answer).await
}

/// A query value zod's `z.union([z.string(), z.array(z.string())])` takes, as a list.
fn string_list(v: Value) -> Option<Vec<String>> {
    match v {
        Value::String(s) => Some(vec![s]),
        Value::Array(items) => items
            .into_iter()
            .map(|i| match i {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// The active translatable fields of every settings row, by entity type, as
/// `getTranslatableFields()` builds them (`id` order, the last row of a type wins; there is one by
/// the unique index). `None` for a row whose fields are not a list of strings.
pub(crate) async fn active_fields(
    db: &sqlx::PgPool,
) -> Result<Option<Vec<(String, Vec<String>)>>, sqlx::Error> {
    let rows: Vec<(String, Value, bool)> = sqlx::query_as(
        "select entity_type, fields, is_active from translation_settings \
         where deleted_at is null order by id asc",
    )
    .fetch_all(db)
    .await?;
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    for (kind, fields, active) in rows {
        let Some(list) = fields.as_array() else {
            return Ok(None);
        };
        let Some(names) = list
            .iter()
            .map(|f| f.as_str().map(str::to_owned))
            .collect::<Option<Vec<String>>>()
        else {
            return Ok(None);
        };
        let names = if active { names } else { Vec::new() };
        match out.iter_mut().find(|(k, _)| *k == kind) {
            Some(entry) => entry.1 = names,
            None => out.push((kind, names)),
        }
    }
    Ok(Some(out))
}

/// Whether an entity type with no active fields is one this port can let `query.graph` count
/// (whatever it counts, the statistics are zeros): a model's name, or a name no module, link or
/// alias could answer to, whose `query.graph` throws `Service with alias ... was not found`,
/// which the route turns into 0.
fn countless_type(kind: &str) -> bool {
    !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        && (graph_entity(kind).is_some() || !crate::model::model().modules.iter().any(|(_, m)| {
            m.entities.keys().any(|class| {
                snake(class).is_some_and(|s| {
                    // Plural aliases (`products`) and link aliases share a model's stem.
                    kind.starts_with(&s) || s.starts_with(kind)
                })
            })
        }))
}

async fn translation_statistics_inner(state: &Shared, parts: &Parts) -> Answer {
    if crate::config::get().is_none_or(|c| !translation_installed(c))
        || crate::config::flag("caching") != Some(false)
    {
        return Ok(None);
    }
    let Some(mut q) = crate::query_filters::parse(parts.uri.query()) else {
        return Ok(None);
    };
    let mut take = |key: &str| {
        let i = q.iter().position(|(k, _)| k == key)?;
        string_list(q.remove(i).1)
    };
    let (Some(locales), Some(kinds)) = (take("locales"), take("entity_types")) else {
        return Ok(None);
    };
    if !q.is_empty() || locales.is_empty() || kinds.is_empty() {
        return Ok(None);
    }
    let Some(locales) = locales
        .iter()
        .map(|l| normalize_locale(l).filter(|l| !l.is_empty()))
        .collect::<Option<Vec<String>>>()
    else {
        return Ok(None);
    };
    // `entities[type] = { count }`: a repeated type keeps its first position.
    let mut types: Vec<String> = Vec::new();
    for k in kinds {
        if k.parse::<u32>().is_ok() {
            return Ok(None);
        }
        if !types.contains(&k) {
            types.push(k);
        }
    }
    if !admin(state, parts).await {
        return Ok(None);
    }
    let db = &state.db;
    let Some(settings) = active_fields(db).await? else {
        return Ok(None);
    };
    let fields_of = |kind: &str| {
        settings
            .iter()
            .find(|(k, _)| k == kind)
            .map_or(0, |(_, f)| f.len() as i64)
    };
    // `Object.fromEntries` keeps a repeated locale once, at its first position; the expected
    // totals still multiply by every locale given.
    let mut distinct: Vec<&String> = Vec::new();
    for l in &locales {
        if !distinct.contains(&l) {
            distinct.push(l);
        }
    }
    let zero_locales = || {
        let mut m = Map::new();
        for l in &distinct {
            m.insert(
                (*l).clone(),
                json!({ "expected": 0, "translated": 0, "missing": 0 }),
            );
        }
        Value::Object(m)
    };
    let mut zeros = Map::new();
    let mut counted: Vec<(String, i64, i64)> = Vec::new();
    for kind in &types {
        let fields = fields_of(kind);
        if fields == 0 {
            if !countless_type(kind) {
                return Ok(None);
            }
            zeros.insert(
                kind.clone(),
                json!({ "expected": 0, "translated": 0, "missing": 0, "by_locale": zero_locales() }),
            );
        } else {
            let Some((module, class)) = graph_entity(kind) else {
                return Ok(None);
            };
            counted.push((kind.clone(), graph_count(db, module, class).await?, fields));
        }
    }
    let mut out = zeros;
    if !counted.is_empty() {
        let refs: Vec<&String> = counted.iter().map(|(k, _, _)| k).collect();
        let rows: Vec<(String, String, i32)> = sqlx::query_as(
            "select reference, locale_code, coalesce(sum(translated_field_count), 0)::int \
             from translation where reference = any($1) and locale_code = any($2) \
             and deleted_at is null group by reference, locale_code",
        )
        .bind(&refs)
        .bind(&locales)
        .fetch_all(db)
        .await?;
        for (kind, count, fields) in counted {
            let per_locale = count * fields;
            let expected = per_locale * locales.len() as i64;
            let mut by_locale = Map::new();
            let mut translated = 0i64;
            for l in &distinct {
                let done = rows
                    .iter()
                    .find(|(r, lc, _)| *r == kind && lc == *l)
                    .map_or(0, |(_, _, n)| i64::from(*n));
                translated += done;
                by_locale.insert(
                    (*l).clone(),
                    json!({ "expected": per_locale, "translated": done, "missing": per_locale - done }),
                );
            }
            out.insert(
                kind,
                json!({
                    "expected": expected,
                    "translated": translated,
                    "missing": expected - translated,
                    "by_locale": by_locale,
                }),
            );
        }
    }
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "statistics": out }),
    ))
}

/// One entity of `ADMIN_SEARCH_ENTITIES` (`api/admin/search/search-entities.js`) this port
/// searches: its name in `entity`, the fields of its group, the filter its config adds, and the
/// columns its model marks `.searchable()`. Every one has no searchable relation and is read by
/// its module's plain internal service (no `list` of its own), so `query.graph` runs
/// `applyDefaultOrdering` (`id` ascending) and the free text filter on those columns only.
struct SearchEntity {
    name: &'static str,
    graph: &'static str,
    fields: &'static [&'static str],
    api_key_type: Option<&'static str>,
    searchable: &'static [&'static str],
}

const fn se(
    name: &'static str,
    fields: &'static [&'static str],
    searchable: &'static [&'static str],
) -> SearchEntity {
    SearchEntity {
        name,
        graph: name,
        fields,
        api_key_type: None,
        searchable,
    }
}

/// The search entities this port answers. Left to Medusa (their `query.graph` is not the plain
/// one, or their `q` joins searchable relations): `order`, `product`, `product_variant`,
/// `product_category`, `inventory_item`, `promotion`, `price_list`.
const SEARCH_ENTITIES: &[SearchEntity] = &[
    // customer/dist/models/customer.js
    se(
        "customer",
        &["id", "email", "first_name", "last_name"],
        &["company_name", "first_name", "last_name", "email", "phone"],
    ),
    // product/dist/models/product-collection.js, product-type.js, product-tag.js
    se("product_collection", &["id", "title"], &["title"]),
    se("product_type", &["id", "value"], &["value"]),
    se("product_tag", &["id", "value"], &["value"]),
    // customer/dist/models/customer-group.js
    se("customer_group", &["id", "name"], &["name"]),
    // promotion/dist/models/campaign.js
    se("campaign", &["id", "name"], &["name", "description"]),
    // user/dist/models/user.js
    se(
        "user",
        &["id", "email", "first_name", "last_name"],
        &["first_name", "last_name", "email"],
    ),
    // region/dist/models/region.js
    se("region", &["id", "name"], &["name", "currency_code"]),
    // tax/dist/models/tax-region.js
    se(
        "tax_region",
        &["id", "country_code", "province_code"],
        &["country_code", "province_code"],
    ),
    // order/dist/models/return-reason.js
    se(
        "return_reason",
        &["id", "label", "value"],
        &["value", "label"],
    ),
    // sales-channel/dist/models/sales-channel.js
    se("sales_channel", &["id", "name"], &["name", "description"]),
    // stock-location/dist/models/stock-location.js
    se("stock_location", &["id", "name"], &["name"]),
    // fulfillment/dist/models/shipping-profile.js: nothing searchable, `q` filters nothing.
    se("shipping_profile", &["id", "name"], &[]),
    // api-key/dist/models/api-key.js
    SearchEntity {
        name: "publishable_api_key",
        graph: "api_key",
        fields: &["id", "title", "redacted"],
        api_key_type: Some("publishable"),
        searchable: &["redacted", "title"],
    },
    SearchEntity {
        name: "secret_api_key",
        graph: "api_key",
        fields: &["id", "title", "redacted"],
        api_key_type: Some("secret"),
        searchable: &["redacted", "title"],
    },
];

/// `DEFAULT_ADMIN_SEARCH_ENTITY_NAMES`, for the 404 of a name that is not one of them.
const SEARCH_ENTITY_NAMES: &str = "order, product, product_variant, product_category, \
    product_collection, customer, customer_group, inventory_item, promotion, campaign, \
    price_list, user, region, tax_region, return_reason, sales_channel, product_type, \
    product_tag, stock_location, shipping_profile, publishable_api_key, secret_api_key";

/// `z.coerce.number().int()` on a query value of plain digits (`Number("05")` is 5); `None` for
/// anything else, which this port leaves to Medusa.
fn coerced(v: &str) -> Option<i64> {
    (!v.is_empty() && v.len() <= 15 && v.bytes().all(|b| b.is_ascii_digit()))
        .then(|| v.parse().ok())
        .flatten()
}

/// `GET /admin/search` (`api/admin/search/route.js`) with the search module installed and no
/// index in its options (Medusa's default), for an `entity` list naming only
/// [`SEARCH_ENTITIES`]: each entity's group is `searchWithGraphFallback`'s `query.graph` of its
/// fields, `filters.q` when `q` is not empty (every white-space token must match one of the
/// searchable columns, `ilike '%token%'`), `id` order, `take` 20 by default:
/// `{entity, data, count, offset, limit}`. The groups follow the names asked (a name asked twice
/// shows its group twice). A name that is not a search entity is the fallback's `404 No search
/// entity registered for "<name>"` (when every name before it is one this port searches).
///
/// Left to Medusa: no `entity` (all 22, some of which are not ported), an index in the options,
/// `limit`/`offset` that are not plain digits in range (their 400s), other keys (the strict
/// schema's 400), and lists given as `entity[]`.
pub async fn search(State(state): State<Shared>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let answer = search_inner(&state, &parts).await;
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "search", answer).await
}

async fn search_inner(state: &Shared, parts: &Parts) -> Answer {
    let Some(config) = crate::config::get() else {
        return Ok(None);
    };
    if !config.search_installed() || !config.search_indexes().is_empty() {
        return Ok(None);
    }
    let Some(mut q) = plain_query(parts.uri.query()) else {
        return Ok(None);
    };
    let text = q.remove("q").unwrap_or_default();
    let Some(entity) = q.remove("entity") else {
        return Ok(None);
    };
    let take = match q.remove("limit") {
        None => 20,
        Some(v) => match coerced(&v) {
            Some(n) if (1..=100).contains(&n) => n,
            _ => return Ok(None),
        },
    };
    let skip = match q.remove("offset") {
        None => 0,
        Some(v) => match coerced(&v) {
            Some(n) => n,
            None => return Ok(None),
        },
    };
    // JavaScript's `trim` and `split(/\s+/)` agree with Rust's on ASCII, but for the vertical
    // tab (white space to `\s`, not to `split_ascii_whitespace`).
    if !q.is_empty() || !entity.is_ascii() || !text.is_ascii() || text.contains('\x0B') {
        return Ok(None);
    }
    let names: Vec<&str> = entity
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() || !admin(state, parts).await {
        return Ok(None);
    }
    // The fallback maps every name to its config before it queries anything: the first unknown
    // name throws.
    if let Some(name) = names.iter().find(|n| !search_name(n)) {
        return Ok(Some(medusa_http::not_found(format!(
            "No search entity registered for \"{name}\". Registered entities: \
             {SEARCH_ENTITY_NAMES}"
        ))));
    }
    let mut known = Vec::new();
    for name in &names {
        match SEARCH_ENTITIES.iter().find(|e| e.name == *name) {
            Some(e) => known.push(e),
            None => return Ok(None),
        }
    }
    let tokens: Vec<&str> = text.split_ascii_whitespace().collect();
    let mut groups = Vec::new();
    for e in known {
        let Some(group) = search_group(state, e, &tokens, take, skip).await? else {
            return Ok(None);
        };
        groups.push(group);
    }
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "results": groups }),
    ))
}

/// Whether `name` is one of Medusa's search entities (ported here or not).
fn search_name(name: &str) -> bool {
    SEARCH_ENTITY_NAMES.split(", ").any(|n| n == name)
}

/// One entity's group of `GET /admin/search`.
async fn search_group(
    state: &Shared,
    e: &SearchEntity,
    tokens: &[&str],
    take: i64,
    skip: i64,
) -> Result<Option<Value>, sqlx::Error> {
    let Some((module, class)) = graph_entity(e.graph) else {
        return Ok(None);
    };
    let entity = crate::model::entity(module, class);
    let mut wheres: Vec<String> = Vec::new();
    let mut values: Vec<String> = Vec::new();
    if entity.soft_delete {
        wheres.push("deleted_at is null".into());
    }
    if let Some(kind) = e.api_key_type {
        values.push(kind.to_owned());
        wheres.push(format!("type = ${}", values.len()));
    }
    if !e.searchable.is_empty() {
        for token in tokens {
            let mut ors = Vec::new();
            for column in e.searchable {
                let Some(prop) = entity.prop(column) else {
                    return Ok(None);
                };
                values.push(format!("%{token}%"));
                let p = format!("${}", values.len());
                if prop.column_types.iter().any(|t| t == "text") {
                    ors.push(format!("\"{column}\" ilike {p}"));
                } else {
                    ors.push(format!("cast(\"{column}\" as text) ilike {p}"));
                }
            }
            wheres.push(format!("({})", ors.join(" or ")));
        }
    }
    let filter = if wheres.is_empty() {
        String::new()
    } else {
        format!(" where {}", wheres.join(" and "))
    };
    let ids_sql = format!(
        "select id from \"{}\"{filter} order by id asc limit {take} offset {skip}",
        entity.table
    );
    let count_sql = format!("select count(*) from \"{}\"{filter}", entity.table);
    let mut ids = sqlx::query_scalar::<_, String>(&ids_sql);
    let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
    for v in &values {
        ids = ids.bind(v);
        count = count.bind(v);
    }
    let (ids, count) = tokio::try_join!(ids.fetch_all(&state.db), count.fetch_one(&state.db))?;
    let node = crate::fields::Node {
        fields: e.fields.iter().map(|f| (*f).to_owned()).collect(),
        children: Vec::new(),
    };
    let Some(rows) = crate::graph::Graph::new(&state.db, module)
        .fetch(class, &ids, &node)
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(json!({
        "entity": e.name,
        "data": rows,
        "count": count,
        "offset": skip,
        "limit": take,
    })))
}

#[cfg(test)]
mod tests {
    use super::{graph_entity, normalize_locale, snake};

    #[test]
    fn names() {
        assert_eq!(snake("ProductVariant").as_deref(), Some("product_variant"));
        assert_eq!(snake("APIKey"), None);
        assert_eq!(graph_entity("product_tag"), Some(("product", "ProductTag")));
        assert_eq!(normalize_locale("fr-fr").as_deref(), Some("fr-FR"));
        assert_eq!(normalize_locale("zh-hans").as_deref(), Some("zh-Hans"));
        assert_eq!(
            normalize_locale("RU-cYrl-By").as_deref(),
            Some("ru-Cyrl-BY")
        );
        assert_eq!(normalize_locale("eN").as_deref(), Some("en"));
    }
}
