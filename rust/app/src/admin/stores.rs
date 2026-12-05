//! `GET /admin/stores` and `/admin/stores/:id` (`api/admin/stores`): the store module's stores.
//! The retrieve of an unknown id answers `200 {}` (the route writes `res.json({ store })` with
//! `undefined`).

use super::{NotFound, Resource};

pub const STORES: Resource = Resource {
    module: "store",
    entity: "Store",
    list_key: "stores",
    one_key: "store",
    list_config: "admin/stores#listTransformQueryConfig",
    one_config: "admin/stores#retrieveTransformQueryConfig",
    default_limit: 50,
    not_found: NotFound::Empty,
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};
