//! `POST /admin/campaigns`, `POST` and `DELETE /admin/campaigns/:id`: `createCampaignsWorkflow`,
//! `updateCampaignsWorkflow` and `deleteCampaignsWorkflow` (`@medusajs/core-flows/promotion`) on
//! the promotion module's `createCampaigns`, `updateCampaigns` and `softDeleteCampaigns`.
//!
//! - Create: the campaign row, and its budget when the body has one (`usage` without a currency,
//!   or `spend` with one; `used` 0). Events: the module's `promotion.campaign.created` (and
//!   `promotion.campaign-budget.created`), then the workflow's `campaign.created` with
//!   `{ id }`. The answer is `refetchCampaign` with the request's `fields`.
//! - Update: the route reads the campaign first (`404 Campaign with id "<id>" not found`, left to
//!   Medusa); the columns the body names are written, and the budget's `limit` on a campaign that
//!   has a budget. The ORM writes a row only when one of its values changes (then `updated_at`
//!   too); the module's `promotion.campaign.updated` follows each written row, and
//!   `campaign.updated` always closes.
//! - Delete: the campaign soft-deleted (its budget stays: the model's cascade does not reach
//!   it), whether the id exists or not; `campaign.deleted` with `{ id }`; the answer is
//!   `{ id, object: "campaign", deleted: true }`.
//!
//! Left to Medusa: budgets by attribute, a budget with an attribute, an update creating a budget
//! (Medusa then inserts one without a type), an identifier another live campaign has (the unique
//! index), unknown keys (the update's schema strips them: left to Medusa all the same), and every
//! error of the validators and the module.

use super::{
    Published, now, nullable_date, nullable_text, object_body, raw, text, whole, writable,
};
use crate::admin_customers::{CAMPAIGNS, retrieve_by_id, retrieve_node};
use crate::{Shared, auth_routes, store::reply};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create campaign",
        |state, parts, body| async move { create_campaign(&state, &parts, &body).await },
    )
    .await
}

/// `/admin/campaigns/:id`: the read in [`crate::admin_customers`], the update and the deletion
/// here, every other method forwarded.
pub async fn campaign(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin_customers::retrieve(&CAMPAIGNS)(State(state), Path(id), req).await;
    }
    if method == Method::POST {
        return auth_routes::with_body(
            state,
            req,
            "update campaign",
            |state, parts, body| async move { update_campaign(&state, &parts, &body, &id).await },
        )
        .await;
    }
    if method == Method::DELETE {
        return auth_routes::with_body(
            state,
            req,
            "delete campaign",
            |state, parts, body| async move { delete_campaign(&state, &parts, &body, &id).await },
        )
        .await;
    }
    state.upstream.forward(req).await
}

/// The campaign columns a body sets, in table order.
#[derive(Default)]
struct Columns {
    name: Option<String>,
    description: Option<Option<String>>,
    campaign_identifier: Option<String>,
    starts_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
    ends_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
}

/// A new budget: `usage` (no currency) or `spend` (a currency), with a whole `limit` or none.
struct Budget {
    kind: &'static str,
    currency_code: Option<String>,
    limit: Option<i64>,
}

fn budget(v: &Value) -> Option<Option<Budget>> {
    let m = match v {
        Value::Null => return Some(None),
        Value::Object(m) => m,
        _ => return None,
    };
    let mut kind = None;
    let mut currency_code = None;
    let mut limit = None;
    for (key, value) in m {
        match key.as_str() {
            "type" => {
                kind = match value.as_str()? {
                    "usage" => Some("usage"),
                    "spend" => Some("spend"),
                    _ => return None,
                }
            }
            "currency_code" => currency_code = nullable_text(value)?,
            "limit" => {
                limit = if value.is_null() {
                    None
                } else {
                    Some(whole(value)?)
                }
            }
            _ => return None,
        }
    }
    let kind = kind?;
    // The schema's refinements: a spend budget needs a currency, a usage budget has none.
    let currency_ok = match kind {
        "spend" => currency_code.as_deref().is_some_and(|c| !c.is_empty()),
        _ => currency_code.is_none(),
    };
    currency_ok.then_some(Some(Budget {
        kind,
        currency_code,
        limit,
    }))
}

/// The keys `CreateCampaign` and `UpdateCampaign` share, into `cols`.
fn column(cols: &mut Columns, key: &str, value: &Value) -> Option<()> {
    match key {
        "name" => cols.name = Some(text(value)?),
        "campaign_identifier" => cols.campaign_identifier = Some(text(value)?),
        "description" => cols.description = Some(nullable_text(value)?),
        "starts_at" => cols.starts_at = Some(nullable_date(value)?),
        "ends_at" => cols.ends_at = Some(nullable_date(value)?),
        _ => return None,
    }
    Some(())
}

async fn create_campaign(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    let (Some(node), Some(body)) = (
        retrieve_node(parts.uri.query(), &CAMPAIGNS),
        object_body(&parts.headers, body),
    ) else {
        return Ok(None);
    };
    let mut cols = Columns::default();
    let mut new_budget = None;
    for (key, value) in &body {
        let ok = match key.as_str() {
            "budget" => budget(value).map(|b| new_budget = b),
            k => column(&mut cols, k, value),
        };
        if ok.is_none() {
            return Ok(None);
        }
    }
    let (Some(name), Some(identifier)) = (cols.name, cols.campaign_identifier) else {
        return Ok(None);
    };

    let mut tx = state.db.begin().await?;
    let taken: bool = sqlx::query_scalar(
        "select exists(select 1 from promotion_campaign \
         where campaign_identifier = $1 and deleted_at is null)",
    )
    .bind(&identifier)
    .fetch_one(&mut *tx)
    .await?;
    if taken {
        return Ok(None);
    }
    let id = crate::store::new_id("procamp");
    let at = now();
    sqlx::query(
        "insert into promotion_campaign (id, name, description, campaign_identifier, starts_at, \
           ends_at, created_at, updated_at) values ($1, $2, $3, $4, $5, $6, $7, $7)",
    )
    .bind(&id)
    .bind(&name)
    .bind(cols.description.flatten())
    .bind(&identifier)
    .bind(cols.starts_at.flatten())
    .bind(cols.ends_at.flatten())
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let mut published = Published::new();
    published.module(
        "promotion.campaign.created",
        "promotion",
        "campaign",
        "created",
        &id,
    );
    if let Some(b) = new_budget {
        let budget_id = crate::store::new_id("probudg");
        sqlx::query(
            "insert into promotion_campaign_budget (id, type, campaign_id, \"limit\", raw_limit, \
               used, raw_used, created_at, updated_at, currency_code, attribute) \
             values ($1, $2, $3, $4::numeric, $5, 0, $6, $7, $7, $8, null)",
        )
        .bind(&budget_id)
        .bind(b.kind)
        .bind(&id)
        .bind(b.limit.map(|l| l.to_string()))
        .bind(b.limit.map(raw))
        .bind(raw(0))
        .bind(at)
        .bind(&b.currency_code)
        .execute(&mut *tx)
        .await?;
        published.module(
            "promotion.campaign-budget.created",
            "promotion",
            "campaign_budget",
            "created",
            &budget_id,
        );
    }
    tx.commit().await?;
    published.workflow("campaign.created", json!({ "id": id }));
    published.emit(events, "campaign created").await;
    answer(state, parts, &id, &node).await
}

/// The campaign read again with the request's fields (`refetchCampaign`). The write is done:
/// when the reader declines, Medusa's own read of it answers.
async fn answer(
    state: &Shared,
    parts: &Parts,
    id: &str,
    node: &crate::fields::Node,
) -> Result<Option<Response>, sqlx::Error> {
    Ok(Some(
        match retrieve_by_id(&state.db, &CAMPAIGNS, id, node).await? {
            Some(res) => res,
            None => super::medusa_read(state, parts, &format!("/admin/campaigns/{id}")).await,
        },
    ))
}

type Date = chrono::DateTime<chrono::Utc>;
type CampaignRow = (String, Option<String>, String, Option<Date>, Option<Date>);

async fn update_campaign(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if let Some(answer) = super::pricing_depth::campaign_update(state, parts, body, id).await? {
        return Ok(Some(answer));
    }
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    let (Some(node), Some(body)) = (
        retrieve_node(parts.uri.query(), &CAMPAIGNS),
        object_body(&parts.headers, body),
    ) else {
        return Ok(None);
    };
    let mut cols = Columns::default();
    let mut budget_limit: Option<Option<i64>> = None;
    for (key, value) in &body {
        let ok = match key.as_str() {
            "budget" => budget_update(value).map(|l| budget_limit = Some(l)),
            k => column(&mut cols, k, value),
        };
        if ok.is_none() {
            return Ok(None);
        }
    }

    let mut tx = state.db.begin().await?;
    let found: Option<CampaignRow> = sqlx::query_as(
        "select name, description, campaign_identifier, starts_at, ends_at \
         from promotion_campaign where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((name, description, identifier, starts_at, ends_at)) = found else {
        return Ok(None);
    };
    let budget: Option<(String, Option<String>)> = sqlx::query_as(
        "select id, \"limit\"::text from promotion_campaign_budget \
         where campaign_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if budget_limit.is_some() && budget.is_none() {
        return Ok(None);
    }
    if let Some(new) = &cols.campaign_identifier
        && *new != identifier
    {
        let taken: bool = sqlx::query_scalar(
            "select exists(select 1 from promotion_campaign \
             where campaign_identifier = $1 and deleted_at is null and id <> $2)",
        )
        .bind(new)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if taken {
            return Ok(None);
        }
    }
    let changed = cols.name.as_ref().is_some_and(|v| *v != name)
        || cols.description.as_ref().is_some_and(|v| *v != description)
        || cols
            .campaign_identifier
            .as_ref()
            .is_some_and(|v| *v != identifier)
        || cols.starts_at.is_some_and(|v| v != starts_at)
        || cols.ends_at.is_some_and(|v| v != ends_at);
    let at = now();
    let mut published = Published::new();
    if changed {
        sqlx::query(
            "update promotion_campaign set name = $2, description = $3, campaign_identifier = $4, \
               starts_at = $5, ends_at = $6, updated_at = $7 where id = $1",
        )
        .bind(id)
        .bind(cols.name.unwrap_or(name))
        .bind(cols.description.unwrap_or(description))
        .bind(cols.campaign_identifier.unwrap_or(identifier))
        .bind(cols.starts_at.unwrap_or(starts_at))
        .bind(cols.ends_at.unwrap_or(ends_at))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "promotion.campaign.updated",
            "promotion",
            "campaign",
            "updated",
            id,
        );
    }
    if let (Some(limit), Some((budget_id, current))) = (budget_limit, budget)
        && limit.map(|l| l.to_string()) != current.map(|c| normalize_numeric(&c))
    {
        sqlx::query(
            "update promotion_campaign_budget set \"limit\" = $2::numeric, raw_limit = $3, \
               updated_at = $4 where id = $1",
        )
        .bind(&budget_id)
        .bind(limit.map(|l| l.to_string()))
        .bind(limit.map(raw))
        .bind(at)
        .execute(&mut *tx)
        .await?;
        published.module(
            "promotion.campaign-budget.updated",
            "promotion",
            "campaign_budget",
            "updated",
            &budget_id,
        );
    }
    tx.commit().await?;
    published.workflow("campaign.updated", json!({ "id": id }));
    published.emit(events, "campaign updated").await;
    answer(state, parts, id, &node).await
}

/// A `numeric` read as text, without trailing zeros (`100.000` is `100`).
fn normalize_numeric(s: &str) -> String {
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        s.to_owned()
    }
}

/// `UpdateCampaignBudget`: `{ limit }` only.
fn budget_update(v: &Value) -> Option<Option<i64>> {
    let m: &Map<String, Value> = v.as_object()?;
    if m.len() != 1 {
        return None;
    }
    let limit = m.get("limit")?;
    if limit.is_null() {
        Some(None)
    } else {
        whole(limit).map(Some)
    }
}

async fn delete_campaign(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(events) = writable(state, parts) else {
        return Ok(None);
    };
    if parts.uri.query().is_some() || !body.is_empty() || !crate::store::is_id(id) {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let at = now();
    let deleted: Vec<String> = sqlx::query_scalar(
        "update promotion_campaign set deleted_at = $2, updated_at = $2 \
         where id = $1 and deleted_at is null returning id",
    )
    .bind(id)
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    let mut published = Published::new();
    if !deleted.is_empty() {
        published.module(
            "promotion.campaign.deleted",
            "promotion",
            "campaign",
            "deleted",
            id,
        );
    }
    tx.commit().await?;
    published.workflow("campaign.deleted", json!({ "id": id }));
    published.emit(events, "campaign deleted").await;
    Ok(reply(
        StatusCode::OK,
        json!({ "id": id, "object": "campaign", "deleted": true }),
    ))
}
