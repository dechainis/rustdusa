//! `GET /admin/regions` and `/admin/regions/:id` (`api/admin/regions`): the region module's
//! regions, `404 Region with id: <id> not found` (no "was") for an unknown id.

use super::{NotFound, Resource};

pub const REGIONS: Resource = Resource {
    module: "region",
    entity: "Region",
    list_key: "regions",
    one_key: "region",
    list_config: "admin/regions#listTransformQueryConfig",
    one_config: "admin/regions#retrieveTransformQueryConfig",
    default_limit: 50,
    not_found: NotFound::Message("Region with id: ", " not found"),
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};
