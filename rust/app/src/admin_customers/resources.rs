//! The resources of this unit, from each route's `route.js`, `query-config.js` and
//! `validators.js` (default `limit` and `order`) and the error it throws for a missing id.

use super::{Missing, Resource};

/// The joiner aliases of the modules these routes read (`defineJoinerConfig`: each model's
/// snake-case name and its plural, or the module's own list), dumped from each module's
/// `joinerConfig` (customer, order, payment, fulfillment) or from the models it registers
/// (promotion, notification). See [`crate::graph::Graph::with_joiner_aliases`].
pub static JOINER_ALIASES: &[(&str, &str)] = &[
    ("customer", "customer_address"),
    ("customer", "customer_addresses"),
    ("customer", "customer_group_customer"),
    ("customer", "customer_group_customers"),
    ("customer", "customer_group"),
    ("customer", "customer_groups"),
    ("customer", "customer"),
    ("customer", "customers"),
    ("promotion", "promotion"),
    ("promotion", "promotions"),
    ("promotion", "application_method"),
    ("promotion", "application_methods"),
    ("promotion", "campaign"),
    ("promotion", "campaigns"),
    ("promotion", "campaign_budget"),
    ("promotion", "campaign_budgets"),
    ("promotion", "campaign_budget_usage"),
    ("promotion", "campaign_budget_usages"),
    ("promotion", "promotion_rule"),
    ("promotion", "promotion_rules"),
    ("promotion", "promotion_rule_value"),
    ("promotion", "promotion_rule_values"),
    ("order", "order"),
    ("order", "orders"),
    ("order", "order_address"),
    ("order", "order_addresses"),
    ("order", "order_change"),
    ("order", "order_changes"),
    ("order", "order_claim"),
    ("order", "order_claims"),
    ("order", "order_exchange"),
    ("order", "order_exchanges"),
    ("order", "order_item"),
    ("order", "order_items"),
    ("order", "order_line_item"),
    ("order", "order_line_items"),
    ("order", "order_shipping_method"),
    ("order", "order_shipping_methods"),
    ("order", "order_transaction"),
    ("order", "order_transactions"),
    ("order", "return"),
    ("order", "returns"),
    ("order", "return_reason"),
    ("order", "return_reasons"),
    ("payment", "payment_method"),
    ("payment", "payment_methods"),
    ("payment", "account_holder"),
    ("payment", "account_holders"),
    ("payment", "capture"),
    ("payment", "captures"),
    ("payment", "payment_collection"),
    ("payment", "payment_collections"),
    ("payment", "payment_provider"),
    ("payment", "payment_providers"),
    ("payment", "payment_session"),
    ("payment", "payment_sessions"),
    ("payment", "payment"),
    ("payment", "payments"),
    ("payment", "refund_reason"),
    ("payment", "refund_reasons"),
    ("payment", "refund"),
    ("payment", "refunds"),
    ("fulfillment", "fulfillment_address"),
    ("fulfillment", "fulfillment_addresses"),
    ("fulfillment", "fulfillment_item"),
    ("fulfillment", "fulfillment_items"),
    ("fulfillment", "fulfillment_label"),
    ("fulfillment", "fulfillment_labels"),
    ("fulfillment", "fulfillment_provider"),
    ("fulfillment", "fulfillment_providers"),
    ("fulfillment", "fulfillment_set"),
    ("fulfillment", "fulfillment_sets"),
    ("fulfillment", "fulfillment"),
    ("fulfillment", "fulfillments"),
    ("fulfillment", "geo_zone"),
    ("fulfillment", "geo_zones"),
    ("fulfillment", "service_zone"),
    ("fulfillment", "service_zones"),
    ("fulfillment", "shipping_option_rule"),
    ("fulfillment", "shipping_option_rules"),
    ("fulfillment", "shipping_option_type"),
    ("fulfillment", "shipping_option_types"),
    ("fulfillment", "shipping_option"),
    ("fulfillment", "shipping_options"),
    ("fulfillment", "shipping_profile"),
    ("fulfillment", "shipping_profiles"),
    ("notification", "notification"),
    ("notification", "notifications"),
    ("notification", "notification_provider"),
    ("notification", "notification_providers"),
    ("tax", "tax_rate"),
    ("tax", "tax_rates"),
    ("tax", "tax_region"),
    ("tax", "tax_regions"),
    ("tax", "tax_rate_rule"),
    ("tax", "tax_rate_rules"),
    ("tax", "tax_provider"),
    ("tax", "tax_providers"),
];

/// `GET /admin/customers`, `/:id` (`Customer with id: <id> not found`).
pub static CUSTOMERS: Resource = Resource {
    module: "customer",
    entity: "Customer",
    list_key: "customers",
    one_key: "customer",
    list_config: "admin/customers#listTransformQueryConfig",
    one_config: "admin/customers#retrieveTransformQueryConfig",
    default_limit: 50,
    default_order: None,
    missing: Missing::NotFound("Customer with id: {id} not found"),
};

/// `GET /admin/customers/:id/addresses`.
pub static CUSTOMER_ADDRESSES: Resource = Resource {
    module: "customer",
    entity: "CustomerAddress",
    list_key: "addresses",
    one_key: "address",
    list_config: "admin/customers#listAddressesTransformQueryConfig",
    one_config: "admin/customers#retrieveAddressTransformQueryConfig",
    default_limit: 50,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/customers/:id/addresses/:address_id`: `res.json({ address })` with whatever the
/// query found, so `200 {}` for none.
pub static CUSTOMER_ADDRESS: Resource = Resource {
    module: "customer",
    entity: "CustomerAddress",
    list_key: "addresses",
    one_key: "address",
    list_config: "admin/customers#listAddressesTransformQueryConfig",
    one_config: "admin/customers#retrieveAddressTransformQueryConfig",
    default_limit: 50,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/customer-groups`, `/:id`.
pub static CUSTOMER_GROUPS: Resource = Resource {
    module: "customer",
    entity: "CustomerGroup",
    list_key: "customer_groups",
    one_key: "customer_group",
    list_config: "admin/customer-groups#listTransformQueryConfig",
    one_config: "admin/customer-groups#retrieveTransformQueryConfig",
    default_limit: 50,
    default_order: None,
    missing: Missing::NotFound("Customer group with id: {id} not found"),
};

/// `GET /admin/promotions`, `/:id` (by id or code, see [`super::promotion`]).
pub static PROMOTIONS: Resource = Resource {
    module: "promotion",
    entity: "Promotion",
    list_key: "promotions",
    one_key: "promotion",
    list_config: "admin/promotions#listTransformQueryConfig",
    one_config: "admin/promotions#retrieveTransformQueryConfig",
    default_limit: 50,
    default_order: None,
    missing: Missing::NotFound("Promotion with id or code: {id} was not found"),
};

/// `GET /admin/campaigns`, `/:id`.
pub static CAMPAIGNS: Resource = Resource {
    module: "promotion",
    entity: "Campaign",
    list_key: "campaigns",
    one_key: "campaign",
    list_config: "admin/campaigns#listTransformQueryConfig",
    one_config: "admin/campaigns#retrieveTransformQueryConfig",
    default_limit: 50,
    default_order: None,
    missing: Missing::NotFound("Campaign with id: {id} was not found"),
};

/// `GET /admin/return-reasons`, `/:id`.
pub static RETURN_REASONS: Resource = Resource {
    module: "order",
    entity: "ReturnReason",
    list_key: "return_reasons",
    one_key: "return_reason",
    list_config: "admin/return-reasons#listTransformQueryConfig",
    one_config: "admin/return-reasons#retrieveTransformQueryConfig",
    default_limit: 20,
    default_order: None,
    missing: Missing::NotFound("Return reason with id: {id} was not found"),
};

/// `GET /admin/refund-reasons`, `/:id` (`res.json({ refund_reason })`: `200 {}` for none).
pub static REFUND_REASONS: Resource = Resource {
    module: "payment",
    entity: "RefundReason",
    list_key: "refund_reasons",
    one_key: "refund_reason",
    list_config: "admin/refund-reasons#listTransformQueryConfig",
    one_config: "admin/refund-reasons#retrieveTransformQueryConfig",
    default_limit: 15,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/notifications`, `/:id`, scoped to the user (see [`super::notifications`]).
pub static NOTIFICATIONS: Resource = Resource {
    module: "notification",
    entity: "Notification",
    list_key: "notifications",
    one_key: "notification",
    list_config: "admin/notifications#listTransformQueryConfig",
    one_config: "admin/notifications#retrieveTransformQueryConfig",
    default_limit: 50,
    default_order: Some("-created_at"),
    missing: Missing::NotFound("Notification with id: {id} was not found"),
};

/// `GET /admin/fulfillment-providers` (list only).
pub static FULFILLMENT_PROVIDERS: Resource = Resource {
    module: "fulfillment",
    entity: "FulfillmentProvider",
    list_key: "fulfillment_providers",
    one_key: "fulfillment_provider",
    list_config: "admin/fulfillment-providers#listTransformQueryConfig",
    one_config: "admin/fulfillment-providers#retrieveTransformQueryConfig",
    default_limit: 50,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/payments/payment-providers` (list only).
pub static PAYMENT_PROVIDERS: Resource = Resource {
    module: "payment",
    entity: "PaymentProvider",
    list_key: "payment_providers",
    one_key: "payment_provider",
    list_config: "admin/payments#listTransformPaymentProvidersQueryConfig",
    one_config: "admin/payments#listTransformPaymentProvidersQueryConfig",
    default_limit: 20,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/shipping-options`, `/:id`.
pub static SHIPPING_OPTIONS: Resource = Resource {
    module: "fulfillment",
    entity: "ShippingOption",
    list_key: "shipping_options",
    one_key: "shipping_option",
    list_config: "admin/shipping-options#listTransformQueryConfig",
    one_config: "admin/shipping-options#retrieveTransformQueryConfig",
    default_limit: 20,
    default_order: None,
    missing: Missing::NotFound("Shipping Option with id: {id} not found"),
};

#[cfg(test)]
pub static ALL: [&Resource; 12] = [
    &CUSTOMERS,
    &CUSTOMER_ADDRESSES,
    &CUSTOMER_ADDRESS,
    &CUSTOMER_GROUPS,
    &PROMOTIONS,
    &CAMPAIGNS,
    &RETURN_REASONS,
    &REFUND_REASONS,
    &NOTIFICATIONS,
    &FULFILLMENT_PROVIDERS,
    &PAYMENT_PROVIDERS,
    &SHIPPING_OPTIONS,
];
