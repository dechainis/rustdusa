//! `GET /admin/sales-channels` and `/admin/sales-channels/:id` (`api/admin/sales-channels`).

use super::{NotFound, Resource};

pub const SALES_CHANNELS: Resource = Resource {
    module: "sales_channel",
    entity: "SalesChannel",
    list_key: "sales_channels",
    one_key: "sales_channel",
    list_config: "admin/sales-channels#listTransformQueryConfig",
    one_config: "admin/sales-channels#retrieveTransformQueryConfig",
    default_limit: 20,
    not_found: NotFound::Message("Sales channel with id: ", " not found"),
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};
