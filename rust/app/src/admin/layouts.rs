//! `GET /admin/layouts/configurations` (`api/admin/layouts/configurations/route.js`): the
//! settings module's layout configurations the user can see, `query.graph` on
//! `layout_configuration` with `$or: [{ user_id: <actor> }, { is_system_default: true }]`.
//!
//! From Medusa's statement log: `where deleted_at is null and (user_id = '<actor>' or
//! is_system_default = true) order by id asc limit L offset O` and the same `count(*)`;
//! `limit` 20 by default (the route writes `metadata?.take ?? 20`).
//!
//! `id` and `zone` given once are `= value` filters next to the `$or`. Left to Medusa: lists of
//! them, `user_id`, `is_system_default` (a `z.boolean()` no query string passes), `$and`/`$or`,
//! `order`. `/admin/layouts/:zone/configuration` is [`super::misc_reads`] and
//! [`super::settings_reads`].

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
        // `id` and `zone` given once: `= value` next to the route's `$or`.
        let id = q.remove("id");
        let zone = q.remove("zone");
        let plain = |v: &Option<String>| v.as_ref().is_none_or(|s| !s.contains('\0'));
        (q.is_empty() && plain(&id) && plain(&zone)).then_some((page, node, id, zone))
    });
    let user = match parsed {
        Some(_) => admin_user(&state, req.headers()).await,
        None => None,
    };
    let answer = match (parsed, user) {
        (Some((page, node, id, zone)), Some(user)) => {
            async {
                let filters = "and ($2::text is null or id = $2) \
                               and ($3::text is null or zone = $3)";
                let ids_sql = format!(
                    "select id from layout_configuration {VISIBLE} {filters} order by id asc \
                     limit {} offset {}",
                    page.limit, page.offset
                );
                let count_sql =
                    format!("select count(*) from layout_configuration {VISIBLE} {filters}");
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql)
                        .bind(&user.actor_id)
                        .bind(&id)
                        .bind(&zone)
                        .fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(&count_sql)
                        .bind(&user.actor_id)
                        .bind(&id)
                        .bind(&zone)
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
