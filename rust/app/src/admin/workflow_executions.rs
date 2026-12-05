//! `GET /admin/workflows-executions`, `/admin/workflows-executions/:id` and
//! `/admin/workflows-executions/:workflow_id/:transaction_id` (`api/admin/workflows-executions`):
//! the rows the workflow engine keeps in `workflow_execution` (a workflow with a retention time,
//! such as `complete-cart`), through `remoteQuery`.
//!
//! The entity's primary key is `(workflow_id, transaction_id, run_id)`, so the generic reader
//! (which keys rows by one column) is not used: the rows have only scalar columns, written here
//! in the order of the field list. Facts from Medusa's statement log and answers:
//! - every statement orders by `workflow_id, transaction_id, run_id` ascending; the list has
//!   `limit` 100 by default and a separate `count(*)`;
//! - the `:id` route filters by `id`; the `:workflow_id/:transaction_id` route filters **only by
//!   `workflow_id`** (the remote joiner turns into filters only the variables that are primary
//!   keys of its config, `workflow_id` and `id`), so it answers the first execution of that
//!   workflow whatever the transaction id;
//! - neither retrieve has a not found: no row answers `200 {}`;
//! - `fields` adds `id` after the fields asked for, as on every route (`prepareListQuery`);
//! - `created_at` and `updated_at` are `timestamp without time zone` columns: node-postgres reads
//!   them as local time of the Medusa process (stored `21:06` answers `02:06Z` on a machine at
//!   UTC-5), so the answer depends on a time zone this port cannot know.
//!
//! Left to Medusa: any answer with a non-null `created_at` or `updated_at` (the default fields
//! included: only a `fields` without them is answered here), filters, `q`, `order`, `fields`
//! with a relation, `*` or a name that is not a column, `/:workflow_id/subscribe` (a server-sent
//! event stream) and `/:workflow_id/run`.

use super::admin_user;
use crate::{
    Shared,
    fields::Node,
    model,
    store::{or_forward, plain_query, reply, take_fields, take_page},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

const LIST_CONFIG: &str = "admin/workflows-executions#listTransformQueryConfig";
const ONE_CONFIG: &str = "admin/workflows-executions#retrieveTransformQueryConfig";
const ORDER: &str = "order by workflow_id asc, transaction_id asc, run_id asc";

/// `GET /admin/workflows-executions`.
pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 100)?;
        let node = take_fields(&mut q, LIST_CONFIG);
        q.is_empty().then_some((page, node))
    });
    let answer =
        match parsed {
            Some((page, node)) if admin_user(&state, req.headers()).await.is_some() => async {
                let sql = format!(
                    "select to_jsonb(t) as j from workflow_execution t where deleted_at is null \
                     {ORDER} limit {} offset {}",
                    page.limit, page.offset
                );
                let (rows, count) = tokio::try_join!(
                    sqlx::query(&sql).fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(
                        "select count(*) from workflow_execution where deleted_at is null"
                    )
                    .fetch_one(&state.db)
                )?;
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
            .await,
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
    // Other routes of Medusa share the shape: leave them to it.
    let answer = if matches!(transaction_id.as_str(), "subscribe" | "run" | "steps") {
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
            // otherwise): Node reads them in the Medusa process's local time zone, which this
            // port cannot know. Only a null one (`deleted_at` of a live row) is written here.
            ("timestamptz", Value::Null) => Value::Null,
            ("timestamptz", _) => return None,
            ("text" | "integer" | "jsonb", v) => v,
            _ => return None,
        };
        out.insert(field.clone(), v);
    }
    Some(Value::Object(out))
}
