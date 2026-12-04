//! Ported Store API routes.

pub mod categories;

use axum::http::HeaderMap;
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
}
