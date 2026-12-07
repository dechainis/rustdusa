//! `GET /admin/workflows-executions`, `/admin/workflows-executions/:id` and
//! `/admin/workflows-executions/:workflow_id/:transaction_id` (`api/admin/workflows-executions`):
//! the rows the workflow engine keeps in `workflow_execution` (a workflow with a retention time,
//! such as `complete-cart`), through `remoteQuery`; and the two server-sent event routes
//! `GET /admin/workflows-executions/:workflow_id/subscribe` and
//! `.../:workflow_id/:transaction_id/subscribe`. Notes: `rust/research/workflows.md`.
//!
//! The entity's primary key is `(workflow_id, transaction_id, run_id)`, so the generic reader
//! (which keys rows by one column) is not used: the rows have only scalar columns, written here
//! in the order of the field list. Facts from Medusa's statement log and answers:
//! - every statement orders by `workflow_id, transaction_id, run_id` ascending; the list has
//!   `limit` 100 by default and a separate `count(*)`;
//! - the list takes `workflow_id`, `transaction_id` and `state` (a string or an array of
//!   strings, `=` / `in`) as the module's `listAndCountWorkflowExecutions` passes them on;
//! - the `:id` route filters by `id`; the `:workflow_id/:transaction_id` route filters **only by
//!   `workflow_id`** (the remote joiner turns into filters only the variables that are primary
//!   keys of its config, `workflow_id` and `id`), so it answers the first execution of that
//!   workflow whatever the transaction id;
//! - neither retrieve has a not found: no row answers `200 {}`;
//! - `fields` adds `id` after the fields asked for, as on every route (`prepareListQuery`);
//! - `created_at`, `updated_at` and `deleted_at` are `timestamp without time zone` columns
//!   (the model says otherwise): MikroORM hands the text to `postgres-date`, which keeps the
//!   first three fraction digits and builds the `Date` in the **local time zone of the Medusa
//!   process** (stored `21:06` answers `02:06Z` at UTC-5). rustdusa reads them the same way in
//!   its own local time zone (`TZ`, else the system's), the one Node would use in its place.
//!
//! Left to Medusa: filters on `q` (with another filter, `prepareFilters` passes the original
//! `q` on as a column: an error not checked), `created_at`, `with_deleted`, `order`, a `0`
//! limit, `fields` with a relation, `*` or a name that is not a column, a local time that falls
//! in a daylight saving gap, `/:workflow_id/run` of a registered workflow (see
//! `workflow_execution_writes.rs`), and the event streams of a registered workflow.

use super::admin_user;
use crate::{
    Shared,
    fields::Node,
    model,
    query_filters::{self, Filter, Shape, Spec},
    store::{or_forward, reply},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use chrono::{LocalResult, NaiveDateTime, TimeZone, Utc};
use serde_json::{Map, Value, json};
use sqlx::Row;

const LIST_CONFIG: &str = "admin/workflows-executions#listTransformQueryConfig";
const ONE_CONFIG: &str = "admin/workflows-executions#retrieveTransformQueryConfig";
const ORDER: &str = "order by workflow_id asc, transaction_id asc, run_id asc";

/// The filters of `AdminGetWorkflowExecutionsParams` taken here.
static FILTERS: Spec<'static> = Spec {
    filters: &[
        Filter {
            key: "workflow_id",
            column: "workflow_id",
            shape: Shape::TextOrList,
        },
        Filter {
            key: "transaction_id",
            column: "transaction_id",
            shape: Shape::TextOrList,
        },
        Filter {
            key: "state",
            column: "state",
            shape: Shape::TextOrList,
        },
    ],
    q: false,
    ignores_with_deleted: false,
};

/// `GET /admin/workflows-executions`.
pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = query_filters::parse(req.uri().query()).and_then(|mut q| {
        let page = query_filters::take_page(&mut q, 100).filter(|p| p.limit > 0)?;
        let node = query_filters::take_fields(&mut q, LIST_CONFIG)?;
        let filters =
            query_filters::filters(&mut q, &FILTERS, "workflows", "WorkflowExecution", None, 1)?;
        q.is_empty().then_some((page, node, filters))
    });
    let answer = match parsed {
        Some((page, node, filters)) if admin_user(&state, req.headers()).await.is_some() => {
            async {
                let filter = filters
                    .joined()
                    .map_or(String::new(), |sql| format!(" and {sql}"));
                let sql = format!(
                    "select to_jsonb(t) as j from workflow_execution t where deleted_at is null\
                     {filter} {ORDER} limit {} offset {}",
                    page.limit, page.offset
                );
                let count_sql = format!(
                    "select count(*) from workflow_execution where deleted_at is null{filter}"
                );
                let mut rows = sqlx::query(&sql);
                let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
                for v in &filters.values {
                    rows = rows.bind(v);
                    count = count.bind(v);
                }
                let (rows, count) =
                    tokio::try_join!(rows.fetch_all(&state.db), count.fetch_one(&state.db))?;
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    let Some(v) = write(&row.get::<Value, _>("j"), &node) else {
                        return Ok(None);
                    };
                    out.push(v);
                }
                Ok(reply(
                    StatusCode::OK,
                    json!({
                        "workflow_executions": out,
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
    or_forward(&state, req, "workflow_executions", answer).await
}

/// `GET /admin/workflows-executions/:id`.
pub async fn by_id(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let answer = one(&state, req.uri().query(), req.headers(), "id", id).await;
    or_forward(&state, req, "workflow_execution", answer).await
}

/// `GET /admin/workflows-executions/:workflow_id/:transaction_id`: the transaction id is not
/// used (see the module docs).
pub async fn by_workflow(
    State(state): State<Shared>,
    Path((workflow_id, transaction_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    // Other routes of Medusa share the shape: `subscribe` is the event stream (Medusa's router
    // takes the literal segment first), the others are not GET routes.
    if transaction_id == "subscribe" {
        return stream(state, req, workflow_id).await;
    }
    let answer = if matches!(transaction_id.as_str(), "run" | "steps") {
        Ok(None)
    } else {
        one(
            &state,
            req.uri().query(),
            req.headers(),
            "workflow_id",
            workflow_id,
        )
        .await
    };
    or_forward(&state, req, "workflow_execution", answer).await
}

/// `GET /admin/workflows-executions/:workflow_id/:transaction_id/subscribe`.
pub async fn subscribe_transaction(
    State(state): State<Shared>,
    Path((workflow_id, _transaction_id)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    stream(state, req, workflow_id).await
}

/// Both `subscribe` routes. Medusa answers with `res.writeHead(200, { "Content-Type":
/// "text/event-stream", ... })` and subscribes to the workflow engine; Node sends the head only
/// with the first `res.write`, an event of the workflow. A workflow id `MedusaWorkflow` does not
/// know never runs (`run` answers 404), so no event ever comes: the client gets nothing, not even
/// the head, until it closes the connection. That is answered here by never answering.
///
/// A registered workflow's events cannot be reproduced here: the Redis engine publishes only
/// the events of async flows (`isFlowAsync`) to other instances, the rest reach only the
/// subscribers of the process that runs the workflow, so the stream goes to Medusa.
async fn stream(state: Shared, req: Request<Body>, workflow_id: String) -> Response {
    let unknown = req.uri().query().is_none()
        && !req.uri().path().contains('%')
        && !req.headers().contains_key(axum::http::header::COOKIE)
        && crate::config::get().and_then(|c| c.workflow_registered(&workflow_id)) == Some(false)
        && admin_user(&state, req.headers()).await.is_some();
    if !unknown {
        return state.upstream.forward(req).await;
    }
    // Dropped (and the connection closed) when the client goes away.
    std::future::pending::<Response>().await
}

/// The first execution whose `column` is `value`, in the order of every statement.
async fn one(
    state: &Shared,
    query: Option<&str>,
    headers: &HeaderMap,
    column: &str,
    value: String,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(node) = super::only_fields(query, ONE_CONFIG) else {
        return Ok(None);
    };
    if admin_user(state, headers).await.is_none() {
        return Ok(None);
    }
    let sql = format!(
        "select to_jsonb(t) as j from workflow_execution t \
         where deleted_at is null and \"{column}\" = $1 {ORDER} limit 1"
    );
    let found = sqlx::query(&sql)
        .bind(&value)
        .fetch_optional(&state.db)
        .await?;
    let Some(row) = found else {
        return Ok(reply(StatusCode::OK, Value::Object(Map::new())));
    };
    let Some(execution) = write(&row.get::<Value, _>("j"), &node) else {
        return Ok(None);
    };
    Ok(reply(
        StatusCode::OK,
        json!({ "workflow_execution": execution }),
    ))
}

/// The row with the fields of `node`, in its order; `None` for a relation, `*`, or a name
/// that is not a stored column.
fn write(raw: &Value, node: &Node) -> Option<Value> {
    if !node.children.is_empty() || node.star() {
        return None;
    }
    let entity = model::entity("workflows", "WorkflowExecution");
    let mut out = Map::new();
    for field in &node.fields {
        let prop = entity.prop(field)?;
        if !prop.is_scalar() || !prop.persist || prop.hidden {
            return None;
        }
        let v = raw
            .get(prop.columns.first()?)
            .cloned()
            .unwrap_or(Value::Null);
        let v = match (prop.column_types.first()?.as_str(), v) {
            // The table's timestamps are `timestamp without time zone` (the model says
            // otherwise): read in the local time zone, as Node reads them.
            ("timestamptz", Value::Null) => Value::Null,
            ("timestamptz", Value::String(raw)) => Value::String(node_local_time(&raw)?),
            ("timestamptz", _) => return None,
            ("text" | "integer" | "jsonb", v) => v,
            _ => return None,
        };
        out.insert(field.clone(), v);
    }
    Some(Value::Object(out))
}

/// A `timestamp without time zone` as `to_jsonb` writes it (`2026-12-04T21:06:01.592`), read
/// the way MikroORM's `parseDate` (`postgres-date`) reads it and written as `Date#toJSON`
/// writes it: the first three fraction digits, the time taken in the local time zone, printed
/// in UTC with milliseconds. `None` for what Node would read otherwise (years before 100, which
/// `new Date(y, ...)` maps to 19xx, or after 9999; `BC`, `infinity`) or a local time in a
/// daylight saving gap. An ambiguous local time (the hour repeated when clocks go back) takes
/// the earlier instant, as `new Date` does.
fn node_local_time(raw: &str) -> Option<String> {
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let naive = NaiveDateTime::parse_from_str(whole, "%Y-%m-%dT%H:%M:%S").ok()?;
    let year = chrono::Datelike::year(&naive);
    if !(100..=9999).contains(&year) {
        return None;
    }
    let millis: i64 = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(3)
        .fold(0, |acc, b| acc * 10 + i64::from(b - b'0'));
    let naive = naive + chrono::Duration::milliseconds(millis);
    let local = match chrono::Local.from_local_datetime(&naive) {
        LocalResult::Single(t) => t,
        LocalResult::Ambiguous(earlier, _) => earlier,
        LocalResult::None => return None,
    };
    Some(
        local
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_read_as_node_reads_them() {
        let n = NaiveDateTime::parse_from_str("2026-12-04T21:06:01", "%Y-%m-%dT%H:%M:%S").unwrap();
        let at = chrono::Local.from_local_datetime(&n).unwrap();
        let utc = at
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string();
        assert_eq!(
            node_local_time("2026-12-04T21:06:01.592").unwrap(),
            format!("{utc}.592Z")
        );
        // postgres-date keeps three digits and pads shorter fractions.
        assert_eq!(
            node_local_time("2026-12-04T21:06:01.82").unwrap(),
            format!("{utc}.820Z")
        );
        assert_eq!(
            node_local_time("2026-12-04T21:06:01.123999").unwrap(),
            format!("{utc}.123Z")
        );
        assert_eq!(
            node_local_time("2026-12-04T21:06:01").unwrap(),
            format!("{utc}.000Z")
        );
        assert_eq!(node_local_time("0099-01-01T00:00:00"), None);
        assert_eq!(node_local_time("infinity"), None);
        assert_eq!(node_local_time("2026-12-04T21:06:01.5x"), None);
    }
}
