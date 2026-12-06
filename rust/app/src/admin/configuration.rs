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
//!   type's `query.graph` count).
//!
//! Left to Medusa: `GET /admin/modules` (Medusa lists the module keys in the order they finished
//! loading, which changes between starts), `GET /admin/search` (the `q` search of every entity),
//! search indexes defined in the search module's options, and reindexing.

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
    let answer = match crate::config::get() {
        Some(config)
            if config.search_indexes().is_empty()
                && parts.uri.query().is_none()
                && admin(&state, &parts).await =>
        {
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
    let answer = match (crate::config::get(), id) {
        (Some(config), Some(id))
            if !config.search_indexes().contains(&id)
                && parts.uri.query().is_none()
                && admin(&state, &parts).await =>
        {
            let message = if !config.search_installed() {
                "The Search Module is not enabled".to_owned()
            } else {
                let names = config.search_indexes().join(", ");
                let names = if names.is_empty() {
                    "(none)".to_owned()
                } else {
                    names
                };
                format!("No search index registered for \"{id}\". Registered indexes: {names}")
            };
            Some(medusa_http::not_found(message))
        }
        _ => None,
    };
    let req = Request::from_parts(parts, body);
    or_forward(&state, req, "search index delete", Ok(answer)).await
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
        None => None,
        Some(v) if v == "true" => Some(true),
        Some(v) if v == "false" => Some(false),
        Some(_) => return Ok(None),
    };
    if !q.is_empty()
        || entity_type.as_ref().is_some_and(|t| t.contains('\0'))
        || !admin(state, parts).await
    {
        return Ok(None);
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
fn normalize_locale(locale: &str) -> Option<String> {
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

async fn translation_statistics_inner(state: &Shared, parts: &Parts) -> Answer {
    if crate::config::get().is_none_or(|c| !translation_installed(c))
        || crate::config::flag("caching") != Some(false)
    {
        return Ok(None);
    }
    let Some(mut q) = plain_query(parts.uri.query()) else {
        return Ok(None);
    };
    let (Some(locale), Some(kind)) = (q.remove("locales"), q.remove("entity_types")) else {
        return Ok(None);
    };
    let Some(locale) = normalize_locale(&locale).filter(|l| !l.is_empty()) else {
        return Ok(None);
    };
    let Some((module, class)) = graph_entity(&kind) else {
        return Ok(None);
    };
    if !q.is_empty() || kind.parse::<u32>().is_ok() || !admin(state, parts).await {
        return Ok(None);
    }
    let db = &state.db;
    let count = graph_count(db, module, class).await?;
    let fields: Option<(Value, bool)> = sqlx::query_as(
        "select fields, is_active from translation_settings where deleted_at is null \
         and entity_type = $1 order by id asc limit 1",
    )
    .bind(&kind)
    .fetch_optional(db)
    .await?;
    let field_count = match fields {
        Some((fields, true)) => match fields.as_array() {
            Some(list) => list.len() as i64,
            None => return Ok(None),
        },
        _ => 0,
    };
    let zero = json!({ "expected": 0, "translated": 0, "missing": 0 });
    let stats = if field_count == 0 {
        json!({ "expected": 0, "translated": 0, "missing": 0, "by_locale": { locale: zero } })
    } else {
        let translated: Option<i32> = sqlx::query_scalar(
            "select coalesce(sum(translated_field_count), 0)::int from translation \
             where reference = $1 and locale_code = $2 and deleted_at is null \
             group by reference, locale_code",
        )
        .bind(&kind)
        .bind(&locale)
        .fetch_optional(db)
        .await?;
        let translated = i64::from(translated.unwrap_or(0));
        let expected = count * field_count;
        json!({
            "expected": expected,
            "translated": translated,
            "missing": expected - translated,
            "by_locale": { locale: {
                "expected": expected,
                "translated": translated,
                "missing": expected - translated,
            } },
        })
    };
    Ok(crate::store::reply(
        StatusCode::OK,
        json!({ "statistics": { kind: stats } }),
    ))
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
