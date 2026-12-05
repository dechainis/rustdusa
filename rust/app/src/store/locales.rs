//! `GET /store/locales`, as Medusa 2.23 answers it (`@medusajs/medusa/dist/api/store/locales`).
//!
//! The route reads the first store with `supported_locales.*` and `supported_locales.locale.*`
//! (`query.graph`, `take: 1`, no order) and answers `{ locales: [{ code, name }] }`: each
//! supported locale's `locale_code` and the name of the locale it links to (the translation
//! module's `locale` table, joined on its `code`). No store at all answers `{}` (`locales` is
//! `undefined`).
//!
//! Answered here for a database with exactly one live store and at most one live supported
//! locale whose code names a live locale: with several, the order of the list is the order the
//! ORM loads them in (no `ORDER BY`), and a supported locale without its locale makes Medusa's
//! route throw (a 500). Those, several stores, and any query string go to Medusa.

use super::{answerable, or_forward, reply};
use crate::Shared;
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let answer = if req.uri().query().is_none() && answerable(&state, req.headers()).await {
        locales(&state.db).await
    } else {
        Ok(None)
    };
    or_forward(&state, req, "locales", answer).await
}

async fn locales(db: &sqlx::PgPool) -> Result<Option<Response>, sqlx::Error> {
    let stores: Vec<String> =
        sqlx::query_scalar("select id from store where deleted_at is null limit 2")
            .fetch_all(db)
            .await?;
    let [store] = stores.as_slice() else {
        // No store: `res.json({ locales: undefined })`.
        return Ok(stores
            .is_empty()
            .then(|| reply(StatusCode::OK, json!({})))
            .flatten());
    };
    // The locale's name, and how many live locales have that code (one, or the link is unclear).
    let rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(
        "select s.locale_code, \
                (select min(l.name) from locale l \
                  where l.code = s.locale_code and l.deleted_at is null), \
                (select count(*) from locale l \
                  where l.code = s.locale_code and l.deleted_at is null) \
         from store_locale s where s.store_id = $1 and s.deleted_at is null limit 2",
    )
    .bind(store)
    .fetch_all(db)
    .await?;
    let locales: Vec<Value> = match rows.as_slice() {
        [] => Vec::new(),
        [(code, Some(name), 1)] => vec![json!({ "code": code, "name": name })],
        _ => return Ok(None),
    };
    Ok(reply(StatusCode::OK, json!({ "locales": locales })))
}
