//! `GET /admin/layouts/configurations` (`api/admin/layouts/configurations/route.js`): the
//! settings module's layout configurations the user can see, `query.graph` on
//! `layout_configuration` with `$or: [{ user_id: <actor> }, { is_system_default: true }]`.
//!
//! From Medusa's statement log: `where deleted_at is null and (user_id = '<actor>' or
//! is_system_default = true) order by id asc limit L offset O` and the same `count(*)`;
//! `limit` 20 by default (the route writes `metadata?.take ?? 20`).
//!
//! Left to Medusa: filters (`id`, `zone`, `user_id`, `is_system_default`, `$and`/`$or`),
//! `order`, and `/admin/layouts/:zone/configuration` (the settings service's personal and
//! default configurations and the scope kept in the user's preferences).

use super::admin_user;
use crate::{
    Shared,
    graph::Graph,
    store::{or_forward, plain_query, reply, take_fields, take_page},
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

const CONFIG: &str = "admin/layouts/configurations#retrieveLayoutConfigurationList";
const VISIBLE: &str = "where deleted_at is null and (user_id = $1 or is_system_default = true)";

/// `GET /admin/layouts/configurations`.
pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 20)?;
        let node = take_fields(&mut q, CONFIG);
        q.is_empty().then_some((page, node))
    });
    let user = match parsed {
        Some(_) => admin_user(&state, req.headers()).await,
        None => None,
    };
    let answer = match (parsed, user) {
        (Some((page, node)), Some(user)) => {
            async {
                let ids_sql = format!(
                    "select id from layout_configuration {VISIBLE} order by id asc \
                     limit {} offset {}",
                    page.limit, page.offset
                );
                let count_sql = format!("select count(*) from layout_configuration {VISIBLE}");
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql)
                        .bind(&user.actor_id)
                        .fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(&count_sql)
                        .bind(&user.actor_id)
                        .fetch_one(&state.db)
                )?;
                let Some(rows) = Graph::new(&state.db, "settings")
                    .fetch("LayoutConfiguration", &ids, &node)
                    .await?
                else {
                    return Ok(None);
                };
                Ok(reply(
                    StatusCode::OK,
                    json!({
                        "layout_configurations": rows,
                        "count": count,
                        "offset": page.offset,
                        "limit": page.limit,
                    }),
                ))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "layout_configurations", answer).await
}
