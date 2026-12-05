//! `GET /admin/tax-regions` and `/admin/tax-regions/:id` (`api/admin/tax-regions`). The retrieve
//! of an unknown id answers `200 {}`. Medusa's root query joins the parent region (`*parent` in
//! the defaults), so `order` is left to Medusa. A province region's `parent` is written with the
//! collections the same request loaded on the parent (its `tax_rates` when the parent is a root
//! row too): the generic reader's identity map ([`crate::graph`]).

use super::{NotFound, Resource};

pub const TAX_REGIONS: Resource = Resource {
    module: "tax",
    entity: "TaxRegion",
    list_key: "tax_regions",
    one_key: "tax_region",
    list_config: "admin/tax-regions#listTransformQueryConfig",
    one_config: "admin/tax-regions#retrieveTransformQueryConfig",
    default_limit: 20,
    not_found: NotFound::Empty,
    lower_case_key: false,
    orderable: false,
    finish: None,
    declines_when: None,
};
