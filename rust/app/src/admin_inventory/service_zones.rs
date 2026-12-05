//! `GET /admin/fulfillment-sets/:id/service-zones/:zone_id`
//! (`api/admin/fulfillment-sets/[id]/service-zones/[zone_id]/route.js`): `remoteQuery` on the
//! fulfillment module's `service_zones` with `variables: { id: zone_id }`. The fulfillment set in
//! the path is not read: a zone of another set, or a set id that does not exist, answers the zone
//! all the same (kept). A zone that does not exist or is deleted:
//! `404 Service zone with id: <zone_id> not found`.
//!
//! The defaults are the fulfillment set's (`type` and `deleted_at` included: a zone has no `type`,
//! so it is dropped) and `*geo_zones`. Answered: the zone's own fields and its geo zones (with `*`
//! or field by field), through the generic reader with the module's joiner aliases (geo zones
//! picked field by field carry their `id` last, as Medusa's planner injects it). Left to Medusa: `fulfillment_set`, shipping
//! options and anything else under the zone, every write on the path.

use crate::admin::only_fields;
use crate::store::{is_id, or_forward, reply};
use crate::{Shared, fields::Node, graph::Graph, medusa_http, model};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::json;

const CONFIG: &str = "admin/fulfillment-sets#retrieveServiceZoneTransformQueryConfig";

/// The zone's own fields and its geo zones, nothing deeper; a plain field naming a relation is
/// left to Medusa.
fn checked(node: &Node) -> bool {
    let plain = |entity: &str, n: &Node| {
        let e = model::entity("fulfillment", entity);
        n.fields.iter().all(|f| {
            f == "*"
                || e.prop(f)
                    .is_none_or(|p| p.is_scalar() || p.is_foreign_key())
        })
    };
    !node.star()
        && plain("ServiceZone", node)
        && node.children.iter().all(|(name, child)| {
            name == "geo_zones" && child.children.is_empty() && plain("GeoZone", child)
        })
}

pub async fn retrieve(
    State(state): State<Shared>,
    Path((set, zone)): Path<(String, String)>,
    req: Request<Body>,
) -> Response {
    let node = only_fields(req.uri().query(), CONFIG).filter(checked);
    let answer = match node {
        Some(node)
            if is_id(&set)
                && is_id(&zone)
                && crate::admin::admin_user(&state, req.headers())
                    .await
                    .is_some() =>
        {
            async {
                let found: Option<String> = sqlx::query_scalar(
                    "select id from service_zone where id = $1 and deleted_at is null",
                )
                .bind(&zone)
                .fetch_optional(&state.db)
                .await?;
                let Some(found) = found else {
                    return Ok(Some(medusa_http::not_found(format!(
                        "Service zone with id: {zone} not found"
                    ))));
                };
                let rows = Graph::new(&state.db, "fulfillment")
                    .with_joiner_aliases(crate::admin_customers::JOINER_ALIASES)
                    .fetch("ServiceZone", &[found], &node)
                    .await?;
                Ok(rows
                    .and_then(|mut rows| rows.pop())
                    .and_then(|row| reply(StatusCode::OK, json!({ "service_zone": row }))))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin service zone", answer).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;

    fn tree(f: Option<&str>) -> Node {
        fields::tree(&fields::select(f, model::route(CONFIG)))
    }

    #[test]
    fn what_is_answered() {
        assert!(checked(&tree(None)));
        assert!(checked(&tree(Some("id,name,geo_zones.country_code"))));
        assert!(!checked(&tree(Some("*"))));
        assert!(!checked(&tree(Some("id,fulfillment_set.id"))));
        assert!(!checked(&tree(Some("id,geo_zones"))));
        assert!(!checked(&tree(Some("id,*shipping_options"))));
    }
}
