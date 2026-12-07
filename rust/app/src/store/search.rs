//! `POST /store/search`, as a plain Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/store/search`).
//!
//! The route searches only the indexes a store opts in with the `configureStoreSearch`
//! middleware (`req.storeSearchConfig.allowed_indexes`). A plain Medusa opts in none, so once the
//! body passes `StoreSearch` (one query, or `{ queries: [...] }` with 1 to 20), the first query's
//! index is refused as if it did not exist: `404 {"type":"not_found","message":"No search index
//! named \"<entity>\""}`. Nothing is read or written. (Without the Search Module the answer would
//! be a 400 `not_allowed`; Medusa 2.23 installs it by default.)
//!
//! Answered here for a body this port can tell `StoreSearch` accepts (the validator below follows
//! the zod schema; anything it is not sure of goes to Medusa, which owns the 400s), a JSON
//! content type and no query string. The customer `authenticate` of the route allows anonymous
//! requests and never refuses one, so `Authorization` does not matter; a session cookie goes to
//! Medusa as on every ported route. A store that opts indexes in (its own middleware, which
//! rustdusa cannot see) must set `RUSTDUSA_STORE_SEARCH=off`: then every request goes to Medusa.

use super::answerable;
use crate::{
    Shared, auth_routes, medusa_http,
    validation::{self, Kind, Outcome, schemas},
};
use axum::{
    body::Body,
    extract::{Request, State},
    response::Response,
};
use serde_json::{Map, Value};

/// `MAX_SEARCH_QUERIES` and `MAX_SEARCH_TAKE` of the validator.
const MAX_QUERIES: usize = 20;
const MAX_TAKE: f64 = 100.0;

pub async fn search(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(state, req, "search", |state, parts, body| async move {
        if !search_on()
            || parts.uri.query().is_some()
            || !auth_routes::is_json(&parts.headers)
            || !answerable(&state, &parts.headers).await
        {
            return Ok(None);
        }
        let Ok(value) = serde_json::from_slice::<Value>(&body) else {
            return Ok(None);
        };
        let Some(entity) = first_entity(&value) else {
            return Ok(refusal(&value));
        };
        Ok(Some(medusa_http::not_found(format!(
            "No search index named \"{entity}\""
        ))))
    })
    .await
}

/// `StoreSearch`: `z.union([z.object({ queries }).strict(), StoreSearchQuery])`, the two options
/// generated from Medusa's validator (`tools/zod_schemas.js`).
static STORE_SEARCH: Kind = Kind::Union(&[
    Kind::Object(&schemas::STORE_SEARCH_BATCH),
    Kind::Object(&schemas::STORE_SEARCH_QUERY),
]);

/// `validateAndTransformBody(StoreSearch)`'s `400` for a JSON object body the schema refuses
/// (an unknown key, a missing `entity` or `queries`, a page over 100). `None` when it passes
/// here but [`first_entity`] did not take it, or when the validator cannot judge it (a `filters`
/// tree is `z.lazy`, an `order` is preprocessed): Medusa answers.
fn refusal(body: &Value) -> Option<Response> {
    if !body.is_object() || !auth_routes::js_key_order(body) {
        return None;
    }
    match validation::check_kind(body, &STORE_SEARCH) {
        Outcome::Invalid(answer) => Some(answer),
        Outcome::Valid | Outcome::Unknown => None,
    }
}

/// `RUSTDUSA_STORE_SEARCH=off`: the store exposes search indexes, so Medusa answers.
fn search_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RUSTDUSA_STORE_SEARCH").as_deref() != Ok("off"))
}

/// The entity of the first query of a body `StoreSearch` accepts, or `None`.
fn first_entity(body: &Value) -> Option<String> {
    let obj = body.as_object()?;
    if obj.len() == 1 && obj.contains_key("queries") {
        let queries = obj["queries"].as_array()?;
        if queries.is_empty() || queries.len() > MAX_QUERIES || !queries.iter().all(query) {
            return None;
        }
        return Some(queries[0]["entity"].as_str()?.to_owned());
    }
    query(body).then(|| obj["entity"].as_str().map(str::to_owned))?
}

fn keys_within(m: &Map<String, Value>, allowed: &[&str]) -> bool {
    m.keys().all(|k| allowed.contains(&k.as_str()))
}

fn optional(m: &Map<String, Value>, key: &str, check: impl Fn(&Value) -> bool) -> bool {
    m.get(key).is_none_or(check)
}

fn is_string(v: &Value) -> bool {
    v.is_string()
}

fn strings(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(is_string))
}

/// `z.number().int()`, with `.positive()` or `.nonnegative()` and a maximum.
fn int_in(v: &Value, min: f64, max: f64) -> bool {
    v.as_f64()
        .is_some_and(|n| n.fract() == 0.0 && n >= min && n <= max)
}

/// `StoreSearchQuery` (strict).
fn query(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    keys_within(
        m,
        &[
            "entity",
            "fields",
            "filters",
            "pagination",
            "search_options",
        ],
    ) && m
        .get("entity")
        .and_then(Value::as_str)
        .is_some_and(|e| !e.is_empty())
        && optional(m, "fields", strings)
        && optional(m, "filters", filters)
        && optional(m, "pagination", pagination)
        && optional(m, "search_options", search_options)
}

/// `StoreSearchFilterValue`: a string, number, boolean or null.
fn scalar(v: &Value) -> bool {
    !v.is_array() && !v.is_object()
}

fn scalars(v: &Value) -> bool {
    v.as_array().is_some_and(|a| a.iter().all(scalar))
}

/// `StoreSearchFilters`: a record whose values are a scalar, a list of scalars, an operator map,
/// nested filters, or a list of nested filters.
fn filters(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    m.iter().all(|(k, v)| {
        k != "__proto__"
            && (scalar(v)
                || scalars(v)
                || operators(v)
                || filters(v)
                || v.as_array().is_some_and(|a| a.iter().all(filters)))
    })
}

/// `StoreSearchOperatorMap` (strict).
fn operators(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    m.iter().all(|(k, v)| match k.as_str() {
        "$eq" | "$ne" | "$lt" | "$lte" | "$gt" | "$gte" => scalar(v),
        "$in" | "$nin" | "$overlaps" => scalars(v),
        "$exists" => v.is_boolean(),
        "$contains" => scalar(v) || scalars(v),
        "$prefix" | "$like" => v.is_string(),
        _ => false,
    })
}

/// `StoreSearchPagination` (strict).
fn pagination(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    keys_within(m, &["skip", "take", "order", "cursor"])
        && optional(m, "skip", |v| int_in(v, 0.0, f64::MAX))
        && optional(m, "take", |v| int_in(v, 0.0, MAX_TAKE))
        && optional(m, "cursor", is_string)
        && optional(m, "order", |v| {
            v.as_object().is_some_and(|o| {
                o.iter().all(|(k, d)| {
                    k != "__proto__"
                        && d.as_str()
                            .is_some_and(|d| matches!(d.to_uppercase().as_str(), "ASC" | "DESC"))
                })
            })
        })
}

/// `StoreSearchOptions` (strict).
fn search_options(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    let one_of = |allowed: &'static [&'static str]| {
        move |v: &Value| v.as_str().is_some_and(|s| allowed.contains(&s))
    };
    keys_within(
        m,
        &[
            "attributes_to_search_on",
            "match_strategy",
            "typo_tolerance",
            "facets",
            "disjunctive_facets",
            "highlight",
            "distinct",
            "min_score",
            "include_score",
            "locales",
            "vector",
            "count",
        ],
    ) && optional(m, "attributes_to_search_on", strings)
        && optional(m, "match_strategy", one_of(&["all", "any", "last"]))
        && optional(m, "typo_tolerance", Value::is_boolean)
        && optional(m, "facets", |v| {
            v.as_array().is_some_and(|a| a.iter().all(facet))
        })
        && optional(m, "disjunctive_facets", Value::is_boolean)
        && optional(m, "highlight", highlight)
        && optional(m, "distinct", is_string)
        && optional(m, "min_score", Value::is_number)
        && optional(m, "include_score", Value::is_boolean)
        && optional(m, "locales", strings)
        && optional(m, "vector", vector)
        && optional(m, "count", one_of(&["estimated", "exact", "none"]))
}

/// `StoreSearchFacet`: a field name, or a value, range or stats facet (each strict).
fn facet(v: &Value) -> bool {
    if v.is_string() {
        return true;
    }
    let Some(m) = v.as_object() else { return false };
    if !m.get("field").is_some_and(Value::is_string) {
        return false;
    }
    let value = keys_within(m, &["field", "type", "limit", "sort", "query"])
        && optional(m, "type", |t| t == "value")
        && optional(m, "limit", |v| int_in(v, 1.0, f64::MAX))
        && optional(m, "sort", |s| s == "count" || s == "alpha")
        && optional(m, "query", is_string);
    let range = keys_within(m, &["field", "type", "ranges"])
        && m.get("type").is_some_and(|t| t == "range")
        && m.get("ranges").and_then(Value::as_array).is_some_and(|a| {
            a.iter().all(|r| {
                r.as_object().is_some_and(|r| {
                    let bound = |v: &Value| v.is_number() || v.is_string();
                    keys_within(r, &["key", "from", "to"])
                        && optional(r, "key", is_string)
                        && optional(r, "from", bound)
                        && optional(r, "to", bound)
                })
            })
        });
    let stats = m.len() == 2 && m.get("type").is_some_and(|t| t == "stats");
    value || range || stats
}

/// `StoreSearchHighlight`: a boolean or the strict object.
fn highlight(v: &Value) -> bool {
    if v.is_boolean() {
        return true;
    }
    let Some(m) = v.as_object() else { return false };
    keys_within(m, &["fields", "pre_tag", "post_tag", "snippet"])
        && m.get("fields").is_some_and(strings)
        && optional(m, "pre_tag", is_string)
        && optional(m, "post_tag", is_string)
        && optional(m, "snippet", |s| {
            s.is_boolean()
                || s.as_object().is_some_and(|o| {
                    o.len() == 1 && o.get("length").is_some_and(|l| int_in(l, 1.0, f64::MAX))
                })
        })
}

/// The strict `vector` object of the options.
fn vector(v: &Value) -> bool {
    let Some(m) = v.as_object() else { return false };
    keys_within(m, &["field", "value", "query", "semantic_ratio"])
        && optional(m, "field", is_string)
        && optional(m, "value", |v| {
            v.as_array().is_some_and(|a| a.iter().all(Value::is_number))
        })
        && optional(m, "query", is_string)
        && optional(m, "semantic_ratio", |r| {
            r.as_f64().is_some_and(|r| (0.0..=1.0).contains(&r))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepted_bodies() {
        assert_eq!(
            first_entity(&json!({ "entity": "product" })).unwrap(),
            "product"
        );
        assert_eq!(
            first_entity(&json!({ "queries": [{ "entity": "a" }, { "entity": "b" }] })).unwrap(),
            "a"
        );
        let full = json!({
            "entity": "product",
            "fields": ["id", "title"],
            "filters": { "q": "shirt", "status": { "$in": ["published"] },
                         "$or": [{ "a": 1 }, { "b": null }], "tags": ["x", 2] },
            "pagination": { "skip": 0, "take": 20, "order": { "title": "asc" } },
            "search_options": { "facets": ["type", { "field": "price", "type": "range",
                                 "ranges": [{ "from": 0, "to": "10" }] },
                                 { "field": "n", "type": "stats" }],
                                "highlight": { "fields": ["title"], "snippet": { "length": 3 } },
                                "vector": { "semantic_ratio": 0.5 }, "count": "exact" }
        });
        assert_eq!(first_entity(&full).unwrap(), "product");
    }

    /// The message of [`refusal`]'s 400, or `None` when it does not answer.
    fn refusal_message(body: Value) -> Option<String> {
        let answer = refusal(&body)?;
        assert_eq!(answer.status(), 400);
        let bytes = futures_util::FutureExt::now_or_never(axum::body::to_bytes(
            answer.into_body(),
            usize::MAX,
        ))
        .unwrap()
        .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "invalid_data");
        Some(v["message"].as_str().unwrap().to_owned())
    }

    /// What Medusa answered for these bodies (`account-store-rest` cases).
    #[test]
    fn refusals_as_recorded() {
        let m = |body| refusal_message(body).unwrap();
        assert_eq!(
            m(json!({ "entity": "product", "q": "shirt" })),
            "Invalid request: Unrecognized fields: 'q'"
        );
        assert_eq!(m(json!({})), "Invalid request: Field 'queries' is required");
        assert_eq!(
            m(json!({ "entity": "product", "pagination": { "take": 101 } })),
            "Invalid request: Value for field 'pagination, take' too big, expected at most: '100'"
        );
        // A filter tree is `z.lazy` and an order is preprocessed: not judged here.
        assert!(refusal_message(json!({ "entity": "p", "q": 1, "filters": {} })).is_none());
        assert!(refusal_message(json!({ "entity": "p", "pagination": { "order": {} } })).is_none());
        assert!(refusal_message(json!([1])).is_none());
    }

    #[test]
    fn refused_bodies() {
        for body in [
            json!({}),
            json!({ "entity": "" }),
            json!({ "entity": "p", "q": "x" }),
            json!({ "queries": [] }),
            json!({ "queries": [{ "entity": "p" }], "entity": "p" }),
            json!({ "entity": "p", "pagination": { "take": 101 } }),
            json!({ "entity": "p", "pagination": { "take": 1.5 } }),
            json!({ "entity": "p", "pagination": { "order": { "a": "up" } } }),
            json!({ "entity": "p", "filters": { "a": [1, { "b": 2 }] } }),
            json!({ "entity": "p", "filters": "x" }),
            json!({ "entity": "p", "search_options": { "provider_options": {} } }),
            json!({ "entity": "p", "search_options": { "facets": [{ "field": "a", "type": "stats", "x": 1 }] } }),
            json!({ "entity": 5 }),
            json!([{ "entity": "p" }]),
        ] {
            assert!(first_entity(&body).is_none(), "{body}");
        }
        let many: Vec<Value> = (0..21).map(|_| json!({ "entity": "p" })).collect();
        assert!(first_entity(&json!({ "queries": many })).is_none());
    }
}
