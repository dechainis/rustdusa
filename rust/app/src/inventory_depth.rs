//! Depth of the admin customer, inventory and logistics routes (batch 8): the answers those
//! routes still left to Medusa when they only need a check the route already has the data for.
//! Notes: `rust/research/inventory-depth.md`.
//!
//! Here: the `400 invalid_data` of a list route whose query has one filter of a shape its
//! validator refuses (`validateAndTransformQuery` with `zodValidator`,
//! `framework/dist/zod/zod-helpers.js`), written as `formatError` writes it:
//!
//! - a `booleanString()` filter whose value is not `true` or `false` in any case: its refinement
//!   fails, `Invalid input`;
//! - `with_deleted` that is not `true` or `false` (`createFindParams` preprocesses only those):
//!   `Expected type: 'boolean' for field 'with_deleted', got: '<value>'`;
//! - a `z.union([z.string(), z.array(z.string())])` filter given operators (`key[$op]=...`): both
//!   options fail on type, `Expected type: 'string, array' for field '<key>', got: '[object
//!   Object]'`;
//! - a `z.string()` filter given an array: `Expected type: 'string' ..., got: '<a,b>'`.
//!
//! Only one such key is taken, with every other key one the route answers itself (so there is no
//! second issue whose order this would have to know); anything else goes on to the route.

use crate::query_filters::{self, Shape};
use axum::{http::StatusCode, response::Response};
use serde_json::{Value, json};

/// Medusa's answer for a write Postgres refused with a unique (`23505`) or foreign key (`23503`)
/// violation, as the module's `dbErrorMapper` writes it (`utils/dist/dal/mikro-orm/
/// db-error-mapper.js`): the keys and values parsed from the error's detail (`Key (a, b)=(x, f)
/// already exists.`), `t`/`f` written `true`/`false` for a unique violation, the table name with
/// spaces. `None` for any other error, or one whose detail it would not parse.
///
/// The routes using this run the same statement Medusa's module runs, in a transaction rolled
/// back on the error, so Postgres reports the same constraint.
pub fn db_error(err: &sqlx::Error) -> Option<Response> {
    let sqlx::Error::Database(db) = err else {
        return None;
    };
    let pg = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()?;
    let (keys, values) = constraint_info(pg.detail()?)?;
    match pg.code() {
        "23505" => {
            let table = pg.table()?.split('_').collect::<Vec<_>>().join(" ");
            let pairs: Vec<String> = keys
                .iter()
                .zip(values.iter().map(|v| match v.as_str() {
                    "t" => "true",
                    "f" => "false",
                    v => v,
                }))
                .map(|(k, v)| format!("{k}: {v}"))
                .collect();
            Some(crate::validation::invalid(&format!(
                "{} with {}, already exists.",
                upper_case_first(&table),
                pairs.join(", ")
            )))
        }
        "23503" => {
            // `info.keys.map(...)` interpolated: the array's `toString`, joined with `,`.
            let pairs: Vec<String> = keys
                .iter()
                .enumerate()
                .map(|(i, k)| format!("{k}: {}", values.get(i).map_or("undefined", |v| v)))
                .collect();
            Some(crate::medusa_http::json(
                StatusCode::NOT_FOUND,
                &json!({
                    "type": "not_found",
                    "message": format!(
                        "You tried to set relationship {}, but such entity does not exist",
                        pairs.join(",")
                    ),
                }),
            ))
        }
        _ => None,
    }
}

/// Medusa's error handler for an error that is not a `MedusaError` (a `TypeError` in a route):
/// `500 {"code": "unknown_error", "type": "unknown_error", "message": ...}`.
pub fn unknown_error() -> Response {
    crate::medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({
            "code": "unknown_error",
            "type": "unknown_error",
            "message": "An unknown error occurred.",
        }),
    )
}

/// `upperCaseFirst`.
fn upper_case_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// `getConstraintInfo`: the first two matches of `/\([^\(]*\)/g` in the detail, split on `,`
/// and trimmed.
fn constraint_info(detail: &str) -> Option<(Vec<String>, Vec<String>)> {
    let groups = paren_groups(detail);
    let (keys, values) = (groups.first()?, groups.get(1)?);
    let split = |g: &str| -> Vec<String> {
        g[1..g.len() - 1]
            .split(',')
            .map(|p| p.trim().to_owned())
            .collect()
    };
    Some((split(keys), split(values)))
}

/// The matches of `/\([^\(]*\)/g`: from each `(`, the longest run without `(` that ends in
/// `)`, scanning on after each match.
fn paren_groups(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let run_end = bytes[i + 1..]
                .iter()
                .position(|b| *b == b'(')
                .map_or(bytes.len(), |p| i + 1 + p);
            if let Some(close) = bytes[i + 1..run_end].iter().rposition(|b| *b == b')') {
                let end = i + 1 + close;
                out.push(&s[i..=end]);
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The issue of one query key, when it is one of the shapes above.
fn issue(spec: &query_filters::Spec, key: &str, value: &Value) -> Option<String> {
    if key == "with_deleted" {
        return match value {
            Value::String(s) if s != "true" && s != "false" && spec.ignores_with_deleted => Some(
                format!("Expected type: 'boolean' for field 'with_deleted', got: '{s}'"),
            ),
            _ => None,
        };
    }
    let filter = spec.filters.iter().find(|f| f.key == key)?;
    match (filter.shape, value) {
        (Shape::Bool, Value::String(s))
            if !s.eq_ignore_ascii_case("true") && !s.eq_ignore_ascii_case("false") =>
        {
            Some("Invalid input".to_owned())
        }
        (Shape::TextOrList, Value::Object(ops)) if !ops.is_empty() => Some(format!(
            "Expected type: 'string, array' for field '{key}', got: '[object Object]'"
        )),
        (Shape::Text, Value::Array(items)) if !items.is_empty() => {
            let joined = items
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?
                .join(",");
            Some(format!(
                "Expected type: 'string' for field '{key}', got: '{joined}'"
            ))
        }
        _ => None,
    }
}

/// The raw query without the pairs of `key` (as `key`, `key[]`, `key[...]`).
fn without(raw: &str, key: &str) -> String {
    form_urlencoded::parse(raw.as_bytes())
        .filter(|(k, _)| {
            let name = k.split('[').next().unwrap_or_default();
            name != key
        })
        .fold(
            form_urlencoded::Serializer::new(String::new()),
            |mut s, (k, v)| {
                s.append_pair(&k, &v);
                s
            },
        )
        .finish()
}

/// The `400` of the list route `config` for this query, when it holds exactly one issue above
/// and the route takes the rest (`takes`, the route's own query parser, on the query without
/// that key).
pub fn invalid_list_query(
    raw: Option<&str>,
    config: &str,
    takes: impl Fn(Option<&str>) -> bool,
) -> Option<Response> {
    let raw = raw?;
    let spec = query_filters::spec(config)?;
    let query = query_filters::parse(Some(raw))?;
    let mut issues = query
        .iter()
        .filter_map(|(k, v)| issue(spec, k, v).map(|m| (k.clone(), m)));
    let (key, message) = issues.next()?;
    if issues.next().is_some() {
        return None;
    }
    let rest = without(raw, &key);
    takes((!rest.is_empty()).then_some(rest.as_str()))
        .then(|| crate::validation::invalid(&format!("Invalid request: {message}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CUSTOMERS: &str = "admin/customers#listTransformQueryConfig";

    fn message(raw: &str) -> Option<String> {
        let spec = query_filters::spec(CUSTOMERS).unwrap();
        let q = query_filters::parse(Some(raw)).unwrap();
        q.iter().find_map(|(k, v)| issue(spec, k, v))
    }

    #[test]
    fn issues_as_format_error_writes_them() {
        assert_eq!(message("has_account=yes").unwrap(), "Invalid input");
        assert!(message("has_account=TRUE").is_none());
        assert_eq!(
            message("with_deleted=yes").unwrap(),
            "Expected type: 'boolean' for field 'with_deleted', got: 'yes'"
        );
        assert_eq!(
            message("email[$like]=a").unwrap(),
            "Expected type: 'string, array' for field 'email', got: '[object Object]'"
        );
        assert!(message("email[]=a").is_none());
        assert!(message("id[$like]=a").is_none(), "id takes operators");
    }

    #[test]
    fn constraint_details_as_medusa_parses_them() {
        let (k, v) =
            constraint_info("Key (email, has_account)=(zz@example.com, f) already exists.")
                .unwrap();
        assert_eq!(k, ["email", "has_account"]);
        assert_eq!(v, ["zz@example.com", "f"]);
        let (k, v) = constraint_info(
            "Key (customer_id)=(cus_missing) is not present in table \"customer\".",
        )
        .unwrap();
        assert_eq!(
            (k[0].as_str(), v[0].as_str()),
            ("customer_id", "cus_missing")
        );
        // "a (b) c (d (e) f) g".match(/\([^\(]*\)/g)
        assert_eq!(paren_groups("a (b) c (d (e) f) g"), ["(b)", "(e) f)"]);
        assert_eq!(upper_case_first("customer group"), "Customer group");
    }

    #[test]
    fn drops_one_key() {
        assert_eq!(without("a=1&b[$x]=2&b=3&c=4", "b"), "a=1&c=4");
    }

    #[test]
    fn only_one_issue() {
        let takes = |_: Option<&str>| true;
        assert!(invalid_list_query(Some("has_account=yes"), CUSTOMERS, takes).is_some());
        assert!(
            invalid_list_query(Some("has_account=yes&with_deleted=x"), CUSTOMERS, takes).is_none()
        );
        assert!(invalid_list_query(Some("has_account=yes"), CUSTOMERS, |_| false).is_none());
    }
}
