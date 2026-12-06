//! `GET /admin/payments` and `/admin/payments/:id` (`api/admin/payments`): the payment module's
//! payments, with their captures and refunds, through `remoteQuery`. The retrieve is
//! `refetchPayment` (`filters: { id }`, the first row): an unknown id answers `200 {}`.
//!
//! Served by the generic admin reader of [`crate::admin_customers`], which follows the payment
//! module's joiner aliases: `captures.amount` comes with the capture's `id`, `refunds.refund_reason`
//! with the refund's `refund_reason_id` and the reason's `id`, `payment_collection.id` with the
//! payment's `payment_collection_id`, as Medusa's planner adds them. It also leaves an `order` on
//! `amount` (a big number) to Medusa. (`/admin/payments/payment-providers` is in
//! `admin_customers` too.)
//!
//! One shape is left to Medusa: a relation level that has a relation under it and does not ask
//! for its own `id` (`fields=id,refunds.note,refunds.refund_reason.*`). Medusa's planner adds the
//! join keys top-down (the refund's `id`, then its `refund_reason_id`); the reader adds them the
//! other way round. The default fields ask for `refunds.id`, so they are answered here.

use crate::{
    Shared,
    admin_customers::{self, Missing, Resource},
    fields::Node,
    store::{plain_query, take_fields},
};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    response::Response,
};

pub static PAYMENTS: Resource = Resource {
    module: "payment",
    entity: "Payment",
    list_key: "payments",
    one_key: "payment",
    list_config: "admin/payments#listTransformQueryConfig",
    one_config: "admin/payments#retrieveTransformQueryConfig",
    default_limit: 20,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/payments`.
pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    if keys_out_of_order(req.uri().query(), PAYMENTS.list_config) {
        return state.upstream.forward(req).await;
    }
    admin_customers::list(&PAYMENTS)(State(state), req).await
}

/// `GET /admin/payments/:id`.
pub async fn retrieve(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if keys_out_of_order(req.uri().query(), PAYMENTS.one_config) {
        return state.upstream.forward(req).await;
    }
    admin_customers::retrieve(&PAYMENTS)(State(state), Path(id), req).await
}

/// Whether the field tree has a relation level with a relation under it and without its own
/// `id`, whose join keys the reader would write in another order than Medusa.
pub(crate) fn keys_out_of_order(raw: Option<&str>, config: &str) -> bool {
    fn bare(node: &Node) -> bool {
        node.children.iter().any(|(_, c)| {
            (!c.children.is_empty() && !c.fields.iter().any(|f| f == "id")) || bare(c)
        })
    }
    plain_query(raw).is_some_and(|mut q| bare(&take_fields(&mut q, config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_levels_with_relations_go_to_medusa() {
        let config = PAYMENTS.list_config;
        assert!(keys_out_of_order(
            Some("fields=id,refunds.refund_reason.*"),
            config
        ));
        assert!(keys_out_of_order(
            Some("fields=id,refunds.note,refunds.refund_reason.*"),
            config
        ));
        assert!(!keys_out_of_order(
            Some("fields=id,refunds.id,refunds.refund_reason.*"),
            config
        ));
        assert!(!keys_out_of_order(None, config));
        assert!(!keys_out_of_order(
            Some("fields=*captures,*refunds"),
            config
        ));
    }
}
