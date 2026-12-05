//! `GET /admin/locales` and `/admin/locales/:code` (`api/admin/locales`): the translation
//! module's locales (a default module; the fixture has the 52 it seeds).
//!
//! The list is the plain list of [`super::list`]: `query.graph` on `locale`, ordered by `id` (or
//! `order`), `limit` 200 by default. The retrieve filters by `code`, exactly as sent (`EN-US`
//! is not `en-US`), takes the first row ordered by `id`, and answers `404 Locale with code:
//! <code> was not found` when there is none.
//!
//! Both routes pass `cache: { enable: true }` to `query.graph`, which only does something with
//! the caching feature flag (off by default, `MEDUSA_FF_CACHING`). No route writes locales, so a
//! cached answer is the stored one.

use super::{NotFound, Resource, admin_user, only_fields};
use crate::{
    Shared,
    graph::Graph,
    medusa_http,
    store::{or_forward, reply},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

pub const LOCALES: Resource = Resource {
    module: "translation",
    entity: "Locale",
    list_key: "locales",
    one_key: "locale",
    list_config: "admin/locales#listTransformQueryConfig",
    one_config: "admin/locales#retrieveTransformQueryConfig",
    default_limit: 200,
    // Not used: the retrieve is by code (`retrieve` below).
    not_found: NotFound::Message("Locale with code: ", " was not found"),
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};

/// `GET /admin/locales/:code`.
pub async fn retrieve(
    State(state): State<Shared>,
    Path(code): Path<String>,
    req: Request<Body>,
) -> Response {
    let node = only_fields(req.uri().query(), LOCALES.one_config);
    let answer = match node {
        Some(node) if admin_user(&state, req.headers()).await.is_some() => {
            async {
                let found: Option<String> = sqlx::query_scalar(
                    "select id from locale where deleted_at is null and code = $1 \
                     order by id asc limit 1",
                )
                .bind(&code)
                .fetch_optional(&state.db)
                .await?;
                let Some(id) = found else {
                    return Ok(Some(medusa_http::json(
                        StatusCode::NOT_FOUND,
                        &json!({
                            "type": "not_found",
                            "message": format!("Locale with code: {code} was not found"),
                        }),
                    )));
                };
                let Some(mut rows) = Graph::new(&state.db, LOCALES.module)
                    .fetch(LOCALES.entity, &[id], &node)
                    .await?
                else {
                    return Ok(None);
                };
                let Some(locale) = rows.pop() else {
                    return Ok(None);
                };
                Ok(reply(StatusCode::OK, json!({ "locale": locale })))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "locale", answer).await
}
