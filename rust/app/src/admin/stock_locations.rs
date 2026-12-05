//! `GET /admin/stock-locations` and `/admin/stock-locations/:id` (`api/admin/stock-locations`).
//! Medusa's root query joins the address (in the defaults), so `order` is left to Medusa.

use super::{NotFound, Resource};

pub const STOCK_LOCATIONS: Resource = Resource {
    module: "stock_location",
    entity: "StockLocation",
    list_key: "stock_locations",
    one_key: "stock_location",
    list_config: "admin/stock-locations#listTransformQueryConfig",
    one_config: "admin/stock-locations#retrieveTransformQueryConfig",
    default_limit: 20,
    not_found: NotFound::Message("Stock location with id: ", " was not found"),
    lower_case_key: false,
    orderable: false,
    finish: None,
    declines_when: None,
};
