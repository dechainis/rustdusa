//! Ported Store API routes.

pub mod cart_actor;
pub mod cart_complete;
pub mod cart_depth;
pub mod cart_items;
pub mod cart_promotions;
pub mod cart_shipping;
pub mod cart_taxes;
pub mod cart_update;
pub mod carts;
pub mod categories;
pub mod collections;
pub mod currencies;
pub mod customer_writes;
pub mod customers;
pub mod locales;
pub mod orders;
pub mod payment_collections;
pub mod payment_providers;
pub mod payment_refresh;
pub mod payment_session_update;
pub mod products;
pub mod regions;
pub mod return_reasons;
pub mod returns;
pub mod search;
pub mod shipping_calculate;
pub mod shipping_options;
pub mod simple;
pub mod store_depth;
pub mod variants;

use crate::{Shared, medusa_http};
use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::Value;
use std::collections::HashMap;

/// The query string as Medusa's `qs` reads it, or `None` when a key repeats (an array in `qs`),
/// uses bracket syntax (`a[b]=`) or does not decode to UTF-8: ported routes only take plain
/// single values.
pub fn plain_query(raw: Option<&str>) -> Option<HashMap<String, String>> {
    let mut out = HashMap::new();
    for (k, v) in form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
        if k.contains(['[', '\u{FFFD}'])
            || v.contains('\u{FFFD}')
            || out.insert(k.into_owned(), v.into_owned()).is_some()
        {
            return None;
        }
    }
    Some(out)
}

/// A non-negative integer written only with digits, as a ported route accepts it. Anything else
/// (signs, decimals, spaces) goes to Medusa, which owns the validation error.
pub fn digits(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// An id as Medusa generates them (`prod_01...`).
pub fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A new id as Medusa generates them: the entity's prefix and a ULID.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", ulid::Ulid::new())
}

/// `limit` and `offset` as a list route takes them.
#[derive(Debug)]
pub struct Page {
    pub limit: i64,
    pub offset: i64,
}

pub const MAX_LIMIT: i64 = 1000;

/// Takes `limit` (1 to [`MAX_LIMIT`]) and `offset` out of the query, or `None` when either is not
/// plain digits in range.
pub fn take_page(q: &mut HashMap<String, String>, default_limit: i64) -> Option<Page> {
    let limit = match q.remove("limit") {
        Some(v) => digits(&v).filter(|n| (1..=MAX_LIMIT).contains(n))?,
        None => default_limit,
    };
    let offset = match q.remove("offset") {
        Some(v) => digits(&v)?,
        None => 0,
    };
    Some(Page { limit, offset })
}

/// Takes `fields` out of the query and returns the field tree Medusa would build for the route
/// whose query config is `route_key` (see [`crate::model::route`]).
pub fn take_fields(q: &mut HashMap<String, String>, route_key: &str) -> crate::fields::Node {
    let fields = q.remove("fields");
    crate::fields::tree(&crate::fields::select(
        fields.as_deref(),
        crate::model::route(route_key),
    ))
}

/// True when the request carries a publishable key that is live and linked to a sales channel.
/// A missing, unknown or revoked key is left to Medusa, which answers it with its own error.
pub async fn valid_publishable_key(db: &sqlx::PgPool, headers: &HeaderMap) -> bool {
    let Some(token) = headers
        .get("x-publishable-api-key")
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let found: Result<Option<(i64,)>, _> = sqlx::query_as(
        r#"select count(l.sales_channel_id)
           from api_key a
           join publishable_api_key_sales_channel l
             on l.publishable_key_id = a.id and l.deleted_at is null
           where a.token = $1 and a.type = 'publishable'
             and a.deleted_at is null and a.revoked_at is null
           group by a.id"#,
    )
    .bind(token)
    .fetch_optional(db)
    .await;
    matches!(found, Ok(Some((n,))) if n > 0)
}

/// Whether a ported route may answer this request at all: ported routes on, no header that only
/// Medusa handles, and a valid publishable key.
pub async fn answerable(state: &Shared, headers: &HeaderMap) -> bool {
    state.ported
        && !medusa_http::needs_medusa(headers)
        && !medusa_http::has_session_cookie(headers)
        && valid_publishable_key(&state.db, headers).await
}

/// Sends the route's answer, or forwards the request to Medusa when the route declined it
/// (`Ok(None)`) or the database failed.
pub async fn or_forward(
    state: &Shared,
    req: Request<Body>,
    what: &str,
    answer: Result<Option<Response>, sqlx::Error>,
) -> Response {
    match answer {
        Ok(Some(res)) => res,
        Ok(None) => state.upstream.forward(req).await,
        Err(err) => {
            eprintln!("rustdusa: {what}: {err}");
            state.upstream.forward(req).await
        }
    }
}

/// A JSON answer, or `None` when it holds a number this port cannot write the way JavaScript
/// would (`JSON.stringify` after `JSON.parse`): then the request goes to Medusa.
pub fn reply(status: StatusCode, mut v: Value) -> Option<Response> {
    js_numbers(&mut v).then(|| medusa_http::json(status, &v))
}

/// Rewrites numbers as a JavaScript number would print: whole floats lose their `.0` (`1.0` from a
/// `jsonb` column is `1` once Node parses it). False for what JavaScript would print differently
/// (integers past 2^53, exponents).
pub fn js_numbers(v: &mut Value) -> bool {
    const SAFE: u64 = 1 << 53;
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return i.unsigned_abs() <= SAFE;
            }
            if let Some(u) = n.as_u64() {
                return u <= SAFE;
            }
            let Some(f) = n.as_f64() else { return false };
            if f.fract() == 0.0 && f.abs() <= SAFE as f64 {
                *v = Value::from(f as i64);
                return true;
            }
            !n.to_string().contains(['e', 'E'])
        }
        Value::Array(a) => a.iter_mut().all(js_numbers),
        Value::Object(m) => m.values_mut().all(js_numbers),
        _ => true,
    }
}

/// A Postgres number read as text (`numeric`, `real`), as `JSON.stringify(parseFloat(x))` writes
/// it, for plain decimals: whole numbers without a fraction (`0`, not `0.0`), short fractions as
/// is (`0.05`). `None` for anything else (exponents, long digits), which goes to Medusa.
pub fn js_number(text: &str) -> Option<Value> {
    let t = if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text
    };
    if let Ok(n) = t.parse::<i64>() {
        return (n.unsigned_abs() < 1 << 53).then(|| n.into());
    }
    let f: f64 = t.parse().ok()?;
    let v = serde_json::Number::from_f64(f)?;
    (v.to_string() == t && t.len() <= 16).then_some(Value::Number(v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_query_refuses_arrays_and_brackets() {
        assert!(plain_query(Some("a=1&a=2")).is_none());
        assert!(plain_query(Some("created_at[$gt]=x")).is_none());
        let q = plain_query(Some("fields=%2Aa%2C+%2Ab&limit=5")).unwrap();
        assert_eq!(q["fields"], "*a, *b");
        assert_eq!(q["limit"], "5");
    }

    #[test]
    fn digits_only() {
        assert_eq!(digits("50"), Some(50));
        assert_eq!(digits("-1"), None);
        assert_eq!(digits("1.5"), None);
        assert_eq!(digits(""), None);
    }

    #[test]
    fn numbers_as_node_prints_them() {
        let mut v: Value = serde_json::from_str(r#"{"a":1.0,"b":[2.5,-0.0],"c":3}"#).unwrap();
        assert!(js_numbers(&mut v));
        assert_eq!(v.to_string(), r#"{"a":1,"b":[2.5,0],"c":3}"#);
        let mut big: Value = serde_json::from_str("9007199254740993").unwrap();
        assert!(!js_numbers(&mut big));
        let mut tiny: Value = serde_json::from_str("0.0000001").unwrap();
        assert!(!js_numbers(&mut tiny));
    }

    #[test]
    fn numbers_from_postgres_text() {
        for (pg, js) in [
            ("0", "0"),
            ("0.00", "0"),
            ("10", "10"),
            ("0.05", "0.05"),
            ("0.050", "0.05"),
            ("1.5", "1.5"),
            ("-2.50", "-2.5"),
        ] {
            assert_eq!(js_number(pg).unwrap().to_string(), js, "{pg}");
        }
        assert!(js_number("1e+06").is_none());
    }

    #[test]
    fn page_bounds() {
        let mut q = plain_query(Some("limit=0")).unwrap();
        assert!(take_page(&mut q, 10).is_none());
        let mut q = plain_query(Some("offset=3")).unwrap();
        let p = take_page(&mut q, 10).unwrap();
        assert_eq!((p.limit, p.offset), (10, 3));
        assert!(q.is_empty());
    }
}
