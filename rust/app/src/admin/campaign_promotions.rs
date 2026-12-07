//! `POST /admin/campaigns/:id/promotions`, as Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/admin/campaigns/[id]/promotions`,
//! `addOrRemoveCampaignPromotionsWorkflow` of `@medusajs/core-flows/promotion` and the promotion
//! module's `addPromotionsToCampaign` / `removePromotionsFromCampaign`). See
//! `rust/research/admin-small-writes.md`.
//!
//! Ported: a body that adds one promotion or removes one, not both. Adding sets the promotion's
//! `campaign_id` (and `updated_at`); removing sets it to `null`. Events: the ORM's
//! `promotion.promotion.updated`, then the workflow's `campaign.promotions_updated` with
//! `{ id, added_promotion_ids, removed_promotion_ids }`. The answer is `refetchCampaign` with the
//! request's `fields`.
//!
//! Left to Medusa: a session cookie or any credential other than an admin bearer token; a query
//! other than `fields`; a body with anything else (both lists, several ids, an empty body, unknown
//! keys); a campaign that is not live or that has a `spend` budget (the module compares currencies
//! then); adding a promotion that is not live or already in a campaign (Medusa then answers 200 and
//! writes nothing, a quirk not ported); removing a promotion that is not live or in no campaign.
//! The add and remove steps run in parallel in Medusa: with both lists, the order of their events
//! is not fixed.

use super::reason_writes::answer;
use super::writes::{Published, object_body, prelude};
use crate::admin_customers::CAMPAIGNS;
use crate::{
    Shared,
    auth_routes::with_body,
    store::is_id,
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::request::Parts,
    response::Response,
};
use serde_json::{Map, Value, json};

type Answer = Result<Option<Response>, sqlx::Error>;

/// `{ add: [id] }` or `{ remove: [id] }`: `(true, id)` to add, `(false, id)` to remove.
fn one_change(body: &Map<String, Value>) -> Option<(bool, String)> {
    let mut found = None;
    for (k, v) in body {
        let add = match k.as_str() {
            "add" => true,
            "remove" => false,
            _ => return None,
        };
        match v.as_array()?.as_slice() {
            [] => {}
            [id] => {
                if found.is_some() {
                    return None;
                }
                found = Some((add, super::writes::string(id)?));
            }
            _ => return None,
        }
    }
    found
}

pub async fn promotions(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "campaign promotions", |s, p, b| async move {
        change(&s, &p, &b, &id).await
    })
    .await
}

async fn change(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if let Some(answer) =
        crate::admin_pricing::pricing_depth::campaign_promotions(state, parts, body, id).await?
    {
        return Ok(Some(answer));
    }
    if !is_id(id) {
        return Ok(None);
    }
    let Some((add, promotion)) = object_body(parts, body).and_then(|b| one_change(&b)) else {
        return Ok(None);
    };
    if !is_id(&promotion) {
        return Ok(None);
    }
    let Some(p) = prelude(state, parts, CAMPAIGNS.one_config).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let campaign: Option<bool> = sqlx::query_scalar(
        "select exists(select 1 from promotion_campaign_budget b where b.campaign_id = c.id \
         and b.deleted_at is null and b.type = 'spend') from promotion_campaign c \
         where c.id = $1 and c.deleted_at is null",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if campaign != Some(false) {
        return Ok(None);
    }
    let current: Option<Option<String>> = sqlx::query_scalar(
        "select campaign_id from promotion where id = $1 and deleted_at is null for update",
    )
    .bind(&promotion)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current) = current else {
        return Ok(None);
    };
    // Adding: the promotion is in no campaign. Removing: it is in one (any one: the module does
    // not check it is this campaign's).
    if current.is_some() == add {
        return Ok(None);
    }
    sqlx::query("update promotion set campaign_id = $2, updated_at = $3 where id = $1")
        .bind(&promotion)
        .bind(add.then_some(id))
        .bind(super::writes::now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "promotion.promotion.updated",
        ("promotion", "promotion", "updated"),
        &promotion,
    );
    published.workflow("campaign.promotions_updated", id);
    let (added, removed): (Vec<&str>, Vec<&str>) = if add {
        (vec![promotion.as_str()], vec![])
    } else {
        (vec![], vec![promotion.as_str()])
    };
    if let Some(event) = published.events.last_mut() {
        event.data = json!({
            "id": id,
            "added_promotion_ids": added,
            "removed_promotion_ids": removed,
        });
    }
    published
        .publish(p.events, &format!("campaign {id} promotions updated"))
        .await;
    Ok(Some(
        answer(state, parts, &CAMPAIGNS, "campaigns", id, &p.node).await,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_promotion_added_or_removed() {
        let b = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(
            one_change(&b(json!({"add": ["p1"]}))),
            Some((true, "p1".into()))
        );
        assert_eq!(
            one_change(&b(json!({"add": [], "remove": ["p1"]}))),
            Some((false, "p1".into()))
        );
        assert!(one_change(&b(json!({"add": ["p1"], "remove": ["p2"]}))).is_none());
        assert!(one_change(&b(json!({"add": ["p1", "p2"]}))).is_none());
        assert!(one_change(&b(json!({}))).is_none());
        assert!(one_change(&b(json!({"add": ["p1"], "x": 1}))).is_none());
    }
}
