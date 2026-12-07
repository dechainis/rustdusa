//! The batch writes of the translation module (`api/admin/translations/batch`,
//! `/settings/batch`). Notes: `rust/research/config.md`.
//!
//! `POST /admin/translations/batch` (`batchTranslationsWorkflow`: the create, update and delete
//! workflows in parallel, so the order of their events and of ids made in one millisecond is
//! Medusa's when more than one list has work). Taken here:
//! - every list empty: `{"created": [], "updated": [], "deleted": {"ids": [], ...}}`, nothing
//!   written, no event;
//! - one create: the module's `createTranslations` normalizes `locale_code` (`normalizeLocale`)
//!   and counts the translated fields (`computeTranslatedFieldCount`: the active fields of the
//!   `reference` whose value is not `""` or `"null"`), stores `translations` as given (keys the
//!   settings do not list included), then `translation.translation.created` and
//!   `translation.created`. A live translation of the same `reference_id` and locale is the unique
//!   index's `400 Translation with reference_id: <id>, locale_code: <locale>, already exists.`;
//! - one update of a missing id: `404 Translation with id "<id>" not found`;
//! - deletes of ids that do not exist: `translation.deleted` for each id given, nothing written.
//!
//! The answer's `created` and `updated` are `query.graph` on `translation` with the route's
//! default fields, through the module's `listTranslations`, which keeps in `translations` only the
//! active fields of the row's `reference`, in the settings' order (`filterTranslationFields`).
//! The route takes no query (a `fields` is ignored).
//!
//! `POST /admin/translations/settings/batch` (`batchTranslationSettingsWorkflow`). Taken here:
//! every list empty; deletes of ids that do not exist (no event); creates or updates that
//! `validateSettings` refuses (`400 Invalid translation settings:` and a line per invalid item); a
//! create of an entity type that has its row already (the unique index's 400); and one update of
//! a row whose entity type has no live translation (the module would recount them), which
//! changes it: the row updated, `translation.translation-settings.updated`, the row serialized
//! in `updated`.
//!
//! Left to Medusa: zod's 400s, several items or lists, updates and deletes of existing
//! translations, creates of a settings row, updates that recount translations or change nothing,
//! and deletes of existing settings.

use super::writes::{self, Published};
use crate::{Shared, auth_routes, medusa_http};
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

const CREATED: &str = "translation.created";
const MODULE_CREATED: &str = "translation.translation.created";
const SETTINGS_UPDATED: &str = "translation.translation-settings.updated";

/// The lists of a `createBatchBody` body (strict at the top): `None` for another key or a list
/// that is not an array.
fn lists(body: &Map<String, Value>) -> Option<[&[Value]; 3]> {
    static EMPTY: Vec<Value> = Vec::new();
    if !body
        .keys()
        .all(|k| matches!(k.as_str(), "create" | "update" | "delete"))
    {
        return None;
    }
    let list = |key: &str| -> Option<&[Value]> {
        match body.get(key) {
            None => Some(EMPTY.as_slice()),
            Some(v) => v.as_array().map(Vec::as_slice),
        }
    };
    Some([list("create")?, list("update")?, list("delete")?])
}

/// A string zod's `z.string()` takes and Postgres stores (no NUL).
fn text(v: Option<&Value>) -> Option<String> {
    writes::string(v?)
}

/// `z.record(z.string(), z.string())` as Postgres's `jsonb` keeps it: string values, no NUL, no
/// `__proto__` key (which JavaScript would not keep as a key).
fn record(v: Option<&Value>) -> Option<Map<String, Value>> {
    let m = v?.as_object()?;
    let ok = m.iter().all(|(k, v)| {
        !k.contains('\0') && k != "__proto__" && v.as_str().is_some_and(|s| !s.contains('\0'))
    });
    ok.then(|| m.clone())
}

/// `computeTranslatedFieldCount(translations, fields)`.
fn translated_count(translations: &Map<String, Value>, fields: &[String]) -> i64 {
    fields
        .iter()
        .filter(|f| {
            translations
                .get(f.as_str())
                .is_some_and(|v| !v.is_null() && v != "" && v != "null")
        })
        .count() as i64
}

/// The active fields of `reference` in `getTranslatableFields()` (empty when none).
fn fields_of<'a>(settings: &'a [(String, Vec<String>)], reference: &str) -> &'a [String] {
    settings
        .iter()
        .find(|(k, _)| k == reference)
        .map_or(&[][..], |(_, f)| f.as_slice())
}

/// What a write needs: Medusa's bus, no cookie, an admin bearer token, a JSON object body. The
/// route reads no query.
async fn ready<'a>(
    state: &'a Shared,
    parts: &Parts,
    body: &Bytes,
) -> Option<(&'a crate::events::Events, Map<String, Value>)> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let body = writes::object_body(parts, body)?;
    super::admin_user(state, &parts.headers).await?;
    Some((events, body))
}

/// `{"created", "updated", "deleted": {"ids", "object", "deleted": true}}`.
fn batch_answer(created: Vec<Value>, updated: Vec<Value>, deleted: &[String], object: &str) -> Option<Response> {
    crate::store::reply(
        StatusCode::OK,
        json!({
            "created": created,
            "updated": updated,
            "deleted": { "ids": deleted, "object": object, "deleted": true },
        }),
    )
}

/// Delete ids as `z.array(z.string())` gives them, when none of them is the id of a row of
/// `table` (live or not): deleting them writes nothing.
async fn missing_ids(
    db: &sqlx::PgPool,
    table: &str,
    ids: &[Value],
) -> Result<Option<Vec<String>>, sqlx::Error> {
    let Some(ids) = ids
        .iter()
        .map(writes::string)
        .collect::<Option<Vec<String>>>()
    else {
        return Ok(None);
    };
    let found: bool = sqlx::query_scalar(&format!(
        "select exists (select 1 from {table} where id = any($1))"
    ))
    .bind(&ids)
    .fetch_one(db)
    .await?;
    Ok((!found).then_some(ids))
}

// ---------------------------------------------------------------------------------------------
// Translations

/// `POST /admin/translations/batch`.
pub async fn translations_batch(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "translations batch",
        |state, parts, body| async move { translations_inner(&state, &parts, &body).await },
    )
    .await
}

async fn translations_inner(state: &Shared, parts: &Parts, body: &Bytes) -> Answer {
    if crate::config::get().is_none_or(|c| !c.modules().iter().any(|m| m == "translation")) {
        return Ok(None);
    }
    let Some((events, body)) = ready(state, parts, body).await else {
        return Ok(None);
    };
    let Some([create, update, delete]) = lists(&body) else {
        return Ok(None);
    };
    match (create, update, delete) {
        ([], [], []) => Ok(batch_answer(vec![], vec![], &[], "translation")),
        ([item], [], []) => create_one(state, events, item).await,
        ([], [item], []) => update_missing(state, item).await,
        ([], [], ids) => {
            let Some(ids) = missing_ids(&state.db, "translation", ids).await? else {
                return Ok(None);
            };
            // `deleteTranslationsWorkflow` publishes one event per id given, deleted or not.
            let mut published = Published::new();
            for id in &ids {
                published.workflow("translation.deleted", id);
            }
            published.publish(events, "translations deleted").await;
            Ok(batch_answer(vec![], vec![], &ids, "translation"))
        }
        _ => Ok(None),
    }
}

/// One `AdminCreateTranslation` (unknown keys stripped by zod).
async fn create_one(state: &Shared, events: &crate::events::Events, item: &Value) -> Answer {
    let item = item.as_object();
    let parsed = item.and_then(|i| {
        Some((
            text(i.get("reference_id"))?,
            text(i.get("reference"))?,
            text(i.get("locale_code"))?,
            record(i.get("translations"))?,
        ))
    });
    let Some((reference_id, reference, locale, translations)) = parsed else {
        return Ok(None);
    };
    let Some(locale) = super::configuration::normalize_locale(&locale).filter(|l| !l.is_empty())
    else {
        return Ok(None);
    };
    let db = &state.db;
    let Some(settings) = super::configuration::active_fields(db).await? else {
        return Ok(None);
    };
    let count = translated_count(&translations, fields_of(&settings, &reference));
    let mut tx = db.begin().await?;
    let taken: bool = sqlx::query_scalar(
        "select exists (select 1 from translation where deleted_at is null \
         and reference_id = $1 and locale_code = $2)",
    )
    .bind(&reference_id)
    .bind(&locale)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Ok(Some(writes::error(
            400,
            "invalid_data",
            format!(
                "Translation with reference_id: {reference_id}, locale_code: {locale}, already exists."
            ),
        )));
    }
    let id = crate::store::new_id("trans");
    sqlx::query(
        "insert into translation (id, reference_id, reference, locale_code, translations, \
         translated_field_count, created_at, updated_at) \
         values ($1, $2, $3, $4, $5::jsonb, $6, $7, $7)",
    )
    .bind(&id)
    .bind(&reference_id)
    .bind(&reference)
    .bind(&locale)
    .bind(Value::Object(translations.clone()).to_string())
    .bind(count)
    .bind(writes::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(MODULE_CREATED, ("translation", "translation", "created"), &id);
    published.workflow(CREATED, &id);
    published.publish(events, "translation created").await;
    let mut shown = Map::new();
    for field in fields_of(&settings, &reference) {
        if let Some(v) = translations.get(field) {
            shown.insert(field.clone(), v.clone());
        }
    }
    let row = json!({
        "id": id,
        "reference_id": reference_id,
        "reference": reference,
        "locale_code": locale,
        "translations": shown,
    });
    Ok(batch_answer(vec![row], vec![], &[], "translation"))
}

/// One `AdminUpdateTranslation` of an id with no row: the module's update throws its 404 before
/// anything is written (the step's `listTranslations` of the previous data reads nothing).
async fn update_missing(state: &Shared, item: &Value) -> Answer {
    let Some(item) = item.as_object() else {
        return Ok(None);
    };
    let Some(id) = text(item.get("id")) else {
        return Ok(None);
    };
    for key in ["reference_id", "reference", "locale_code"] {
        if item.get(key).is_some_and(|v| writes::string(v).is_none()) {
            return Ok(None);
        }
    }
    if item.get("translations").is_some() && record(item.get("translations")).is_none() {
        return Ok(None);
    }
    let found: bool = sqlx::query_scalar("select exists (select 1 from translation where id = $1)")
        .bind(&id)
        .fetch_one(&state.db)
        .await?;
    if found {
        return Ok(None);
    }
    Ok(Some(medusa_http::not_found(format!(
        "Translation with id \"{id}\" not found"
    ))))
}

// ---------------------------------------------------------------------------------------------
// Translation settings

/// `POST /admin/translations/settings/batch`.
pub async fn settings_batch(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "translation settings batch",
        |state, parts, body| async move { settings_inner(&state, &parts, &body).await },
    )
    .await
}

/// `z.array(z.string())`.
fn strings(v: &Value) -> Option<Vec<String>> {
    v.as_array()?.iter().map(writes::string).collect()
}

/// `validateSettings`' line for one item, `None` when it is valid.
fn invalid_line(config: &crate::config::Config, entity_type: &str, fields: &[String]) -> Option<String> {
    let Some(model) = config.translatable_fields(entity_type) else {
        return Some(format!("- {entity_type} is not a translatable entity"));
    };
    let bad: Vec<&str> = fields
        .iter()
        .filter(|f| !model.contains(f))
        .map(String::as_str)
        .collect();
    (!bad.is_empty()).then(|| {
        format!(
            "- {entity_type} doesn't have the following fields set as translatable: {}",
            bad.join(", ")
        )
    })
}

fn invalid_settings(lines: &[String]) -> Response {
    writes::error(
        400,
        "invalid_data",
        format!("Invalid translation settings:\n{}", lines.join("\n")),
    )
}

async fn settings_inner(state: &Shared, parts: &Parts, body: &Bytes) -> Answer {
    let Some(config) =
        crate::config::get().filter(|c| c.modules().iter().any(|m| m == "translation"))
    else {
        return Ok(None);
    };
    let Some((events, body)) = ready(state, parts, body).await else {
        return Ok(None);
    };
    let Some([create, update, delete]) = lists(&body) else {
        return Ok(None);
    };
    match (create, update, delete) {
        ([], [], []) => Ok(batch_answer(vec![], vec![], &[], "translation_settings")),
        ([], [], ids) => match missing_ids(&state.db, "translation_settings", ids).await? {
            Some(ids) => Ok(batch_answer(vec![], vec![], &ids, "translation_settings")),
            None => Ok(None),
        },
        (items, [], []) => settings_create(state, config, items).await,
        ([], [item], []) => settings_update(state, events, config, item).await,
        _ => Ok(None),
    }
}

/// `AdminCreateTranslationSettings` items (`entity_type`, `fields`, `is_active` optional).
async fn settings_create(
    state: &Shared,
    config: &crate::config::Config,
    items: &[Value],
) -> Answer {
    let mut parsed = Vec::new();
    for item in items {
        let Some(i) = item.as_object() else {
            return Ok(None);
        };
        let (Some(kind), Some(fields)) = (text(i.get("entity_type")), i.get("fields").and_then(strings))
        else {
            return Ok(None);
        };
        if i.get("is_active").is_some_and(|v| !v.is_boolean()) {
            return Ok(None);
        }
        parsed.push((kind, fields));
    }
    let lines: Vec<String> = parsed
        .iter()
        .filter_map(|(kind, fields)| invalid_line(config, kind, fields))
        .collect();
    if !lines.is_empty() {
        return Ok(Some(invalid_settings(&lines)));
    }
    // A valid create of a type whose row lives already: the unique index's error (one item).
    let [(kind, _)] = parsed.as_slice() else {
        return Ok(None);
    };
    let taken: bool = sqlx::query_scalar(
        "select exists (select 1 from translation_settings where deleted_at is null \
         and entity_type = $1)",
    )
    .bind(kind)
    .fetch_one(&state.db)
    .await?;
    Ok(taken.then(|| {
        writes::error(
            400,
            "invalid_data",
            format!("Translation settings with entity_type: {kind}, already exists."),
        )
    }))
}

/// One `AdminUpdateTranslationSettings` item (`id`, `fields`, `is_active`; an `entity_type` is
/// left to Medusa).
async fn settings_update(
    state: &Shared,
    events: &crate::events::Events,
    config: &crate::config::Config,
    item: &Value,
) -> Answer {
    let Some(i) = item.as_object() else {
        return Ok(None);
    };
    if !i
        .keys()
        .all(|k| matches!(k.as_str(), "id" | "fields" | "is_active"))
    {
        return Ok(None);
    }
    let Some(id) = text(i.get("id")) else {
        return Ok(None);
    };
    let fields = match i.get("fields") {
        None => None,
        Some(v) => match strings(v) {
            Some(f) => Some(f),
            None => return Ok(None),
        },
    };
    let is_active = match i.get("is_active") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Ok(None),
    };
    let db = &state.db;
    let mut tx = db.begin().await?;
    let row: Option<(String, Value, bool)> = sqlx::query_as(
        "select entity_type, fields, is_active from translation_settings \
         where deleted_at is null and id = $1 for update",
    )
    .bind(&id)
    .fetch_optional(&mut *tx)
    .await?;
    // A missing id resolves no entity type: Medusa's message names `undefined`, not followed.
    let Some((kind, stored, active)) = row else {
        return Ok(None);
    };
    // `validateSettings` checks the item's `fields ?? []`.
    if let Some(line) = invalid_line(config, &kind, fields.as_deref().unwrap_or(&[])) {
        return Ok(Some(invalid_settings(&[line])));
    }
    let new_fields = match &fields {
        Some(f) => json!(f),
        None => stored.clone(),
    };
    let new_active = is_active.unwrap_or(active);
    if new_fields == stored && new_active == active {
        return Ok(None);
    }
    let translated: bool = sqlx::query_scalar(
        "select exists (select 1 from translation where deleted_at is null and reference = $1)",
    )
    .bind(&kind)
    .fetch_one(&mut *tx)
    .await?;
    if translated {
        return Ok(None);
    }
    // The answer is read after the commit: check now that the reader takes this row.
    let star = crate::fields::Node {
        fields: vec!["*".to_owned()],
        children: Vec::new(),
    };
    if crate::graph::Graph::new(db, "translation")
        .fetch("TranslationSettings", std::slice::from_ref(&id), &star)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    sqlx::query(
        "update translation_settings set fields = $2::jsonb, is_active = $3, updated_at = $4 \
         where id = $1",
    )
    .bind(&id)
    .bind(new_fields.to_string())
    .bind(new_active)
    .bind(writes::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        SETTINGS_UPDATED,
        ("translation", "translation_settings", "updated"),
        &id,
    );
    published.publish(events, "translation settings updated").await;
    let rows = crate::graph::Graph::new(db, "translation")
        .fetch("TranslationSettings", std::slice::from_ref(&id), &star)
        .await;
    match rows {
        Ok(Some(updated)) if updated.len() == 1 => {
            Ok(batch_answer(vec![], updated, &[], "translation_settings"))
        }
        // Written already and read a moment ago: a database error now is Medusa's 500 too.
        _ => Ok(Some(writes::error(
            500,
            "unknown_error",
            "An unknown error occurred.".into(),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::translated_count;
    use serde_json::json;

    #[test]
    fn counts() {
        let t = json!({"value": "x", "title": "", "name": "null", "other": "y"});
        let fields = ["value", "title", "name", "missing"].map(String::from);
        assert_eq!(translated_count(t.as_object().unwrap(), &fields), 1);
    }
}
