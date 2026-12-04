//! `GET /store/currencies` and `GET /store/currencies/:code`, as Medusa 2.23 answers them
//! (`@medusajs/medusa/dist/api/store/currencies`): currencies not deleted, ordered by `code`.
//! `rounding` is a JavaScript number in the answer (`0`, `0.05`). Only `limit` and `offset` are
//! taken on the list and nothing on the retrieve, where the code is matched in lower case.

use super::{Page, answerable, or_forward, plain_query, take_page};
use crate::{Shared, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::{Row, postgres::PgRow};

const DEFAULT_LIMIT: i64 = 50;
const SELECT: &str = "select code, name, symbol, symbol_native, decimal_digits, \
     rounding::text as rounding from currency";

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let page = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        q.is_empty().then_some(page)
    });
    let answer = match page {
        Some(page) if answerable(&state, req.headers()).await => list_page(&state.db, page).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "currencies", answer).await
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path(code): Path<String>,
    req: Request<Body>,
) -> Response {
    // Medusa looks the code up in lower case (`PEN` finds `pen`); a non-ASCII code goes to Medusa
    // rather than trust Rust and JavaScript to lower-case it the same way.
    let answer = if req.uri().query().is_none()
        && code.is_ascii()
        && answerable(&state, req.headers()).await
    {
        one(&state.db, code).await
    } else {
        Ok(None)
    };
    or_forward(&state, req, "currency", answer).await
}

async fn list_page(db: &sqlx::PgPool, page: Page) -> Result<Option<Response>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "{SELECT} where deleted_at is null order by code asc limit {} offset {}",
        page.limit, page.offset
    ))
    .fetch_all(db)
    .await?;
    let count: i64 = sqlx::query_scalar("select count(*) from currency where deleted_at is null")
        .fetch_one(db)
        .await?;
    let Some(currencies) = rows.iter().map(currency).collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "currencies": currencies, "count": count, "offset": page.offset, "limit": page.limit }),
    )))
}

async fn one(db: &sqlx::PgPool, code: String) -> Result<Option<Response>, sqlx::Error> {
    let row = sqlx::query(&format!("{SELECT} where deleted_at is null and code = $1"))
        .bind(code.to_ascii_lowercase())
        .fetch_optional(db)
        .await?;
    Ok(match row {
        Some(r) => {
            currency(&r).map(|c| medusa_http::json(StatusCode::OK, &json!({ "currency": c })))
        }
        None => Some(medusa_http::not_found(format!(
            "Currency with code: {code} was not found"
        ))),
    })
}

/// `None` when `rounding` is not a number this port writes the way JavaScript does.
fn currency(r: &PgRow) -> Option<Value> {
    let mut m = Map::new();
    for col in ["code", "name", "symbol", "symbol_native"] {
        m.insert(col.into(), r.get::<String, _>(col).into());
    }
    m.insert(
        "decimal_digits".into(),
        r.get::<i32, _>("decimal_digits").into(),
    );
    m.insert(
        "rounding".into(),
        js_number(&r.get::<String, _>("rounding"))?,
    );
    Some(Value::Object(m))
}

/// A Postgres `numeric` as `JSON.stringify(Number(x))` writes it, for plain decimals: whole
/// numbers without a fraction (`0`, not `0.0`) and short fractions as is (`0.05`).
fn js_number(text: &str) -> Option<Value> {
    let t = text.trim_end_matches('0').trim_end_matches('.');
    let t = if text.contains('.') { t } else { text };
    if let Ok(n) = t.parse::<i64>() {
        return (n.abs() < 1 << 53).then(|| n.into());
    }
    let f: f64 = t.parse().ok()?;
    let v = serde_json::Number::from_f64(f)?;
    // serde_json and JavaScript agree on short decimals; leave anything else to Medusa.
    (v.to_string() == t && t.len() <= 16 && !t.contains(['e', 'E'])).then_some(Value::Number(v))
}

#[cfg(test)]
mod tests {
    use super::js_number;

    #[test]
    fn numbers_as_javascript_writes_them() {
        assert_eq!(js_number("0").unwrap().to_string(), "0");
        assert_eq!(js_number("0.00").unwrap().to_string(), "0");
        assert_eq!(js_number("10").unwrap().to_string(), "10");
        assert_eq!(js_number("0.05").unwrap().to_string(), "0.05");
        assert_eq!(js_number("0.050").unwrap().to_string(), "0.05");
        assert_eq!(js_number("1.5").unwrap().to_string(), "1.5");
    }
}
