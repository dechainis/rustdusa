//! `GET /admin/tax-regions` and `/admin/tax-regions/:id` (`api/admin/tax-regions`). The retrieve
//! of an unknown id answers `200 {}`. Medusa's root query joins the parent region (`*parent` in
//! the defaults), so `order` is left to Medusa.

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
    // A province region's `parent` is written with the parent's own `tax_rates` when the parent
    // was loaded at the root (the ORM's identity map); the generic reader writes it without.
    declines_when: Some(
        "select exists(select 1 from tax_region where parent_id is not null and deleted_at is null)",
    ),
};
