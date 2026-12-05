//! `GET /admin/shipping-profiles` and `/admin/shipping-profiles/:id` (`api/admin/shipping-profiles`):
//! the fulfillment module's profiles. The retrieve of an unknown id answers `200 {}`.

use super::{NotFound, Resource};

pub const SHIPPING_PROFILES: Resource = Resource {
    module: "fulfillment",
    entity: "ShippingProfile",
    list_key: "shipping_profiles",
    one_key: "shipping_profile",
    list_config: "admin/shipping-profiles#listTransformQueryConfig",
    one_config: "admin/shipping-profiles#retrieveTransformQueryConfig",
    default_limit: 20,
    not_found: NotFound::Empty,
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};
