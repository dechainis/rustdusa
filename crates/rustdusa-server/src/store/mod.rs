//! Ported Store API routes.

pub mod categories;
pub mod collections;
pub mod currencies;
pub mod regions;

use crate::{Shared, medusa_http};
use axum::{body::Body, extract::Request, http::HeaderMap, response::Response};
use serde_json::Value;
use sqlx::{Row, postgres::PgRow};
use std::collections::HashMap;

/// The query string as Medusa's `qs` reads it, or `None` when a key repeats (an array in `qs`) or
/// uses bracket syntax (`a[b]=`): ported routes only take plain single values.
pub fn plain_query(raw: Option<&str>) -> Option<HashMap<String, String>> {
    let mut out = HashMap::new();
    for (k, v) in form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
        if k.contains('[') || out.insert(k.into_owned(), v.into_owned()).is_some() {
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

/// `limit` and `offset` as a list route takes them.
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

pub fn opt_str(r: &PgRow, col: &str) -> Value {
    r.get::<Option<String>, _>(col).into()
}

pub fn ts(r: &PgRow, col: &str) -> Value {
    medusa_http::iso(r.get(col)).into()
}

pub fn opt_ts(r: &PgRow, col: &str) -> Value {
    r.get::<Option<chrono::DateTime<chrono::Utc>>, _>(col)
        .map(medusa_http::iso)
        .into()
}

pub fn json_col(r: &PgRow, col: &str) -> Value {
    r.get::<Option<Value>, _>(col).into()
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
    fn page_bounds() {
        let mut q = plain_query(Some("limit=0")).unwrap();
        assert!(take_page(&mut q, 10).is_none());
        let mut q = plain_query(Some("offset=3")).unwrap();
        let p = take_page(&mut q, 10).unwrap();
        assert_eq!((p.limit, p.offset), (10, 3));
        assert!(q.is_empty());
    }
}
