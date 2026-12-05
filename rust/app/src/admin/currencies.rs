//! `GET /admin/currencies` and `/admin/currencies/:code` (`api/admin/currencies`): currencies
//! ordered by `code`; the retrieve finds `EUR` as `eur` (the currency module matches codes in
//! lower case) and names the code as it was sent when there is none.

use super::{NotFound, Resource};

pub const CURRENCIES: Resource = Resource {
    module: "currency",
    entity: "Currency",
    list_key: "currencies",
    one_key: "currency",
    list_config: "admin/currencies#listTransformQueryConfig",
    one_config: "admin/currencies#retrieveTransformQueryConfig",
    default_limit: 200,
    not_found: NotFound::Message("Currency with code: ", " was not found"),
    lower_case_key: true,
    orderable: true,
    finish: None,
    declines_when: None,
};
