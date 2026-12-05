//! Admin reads of tax rates, tax providers and price preferences (`api/admin/tax-rates`,
//! `tax-providers`, `price-preferences`), as Medusa 2.23 answers them. Notes:
//! `rust/research/admin-taxes.md`.
//!
//! Each is Medusa's plain list (and retrieve) on one entity, written by the generic reader with
//! the modules' joiner aliases, through the routes of [`crate::admin_customers`]: rows not
//! deleted, by primary key (or one plain column without repeated values), `limit`, `offset` and
//! any `fields`. The retrieve of a missing tax rate or price preference answers `200 {}` (the
//! routes write `res.json({ tax_rate })` with `undefined`). Filters and `q` go to Medusa.

use crate::admin_customers::{Missing, Resource};

/// `GET /admin/tax-rates`, `/:id` (default `limit` 20; the defaults ask for `*tax_region` and
/// `*rules`).
pub static TAX_RATES: Resource = Resource {
    module: "tax",
    entity: "TaxRate",
    list_key: "tax_rates",
    one_key: "tax_rate",
    list_config: "admin/tax-rates#listTransformQueryConfig",
    one_config: "admin/tax-rates#retrieveTransformQueryConfig",
    default_limit: 20,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/tax-providers` (`query.graph`, default `limit` 20). There is no retrieve route.
pub static TAX_PROVIDERS: Resource = Resource {
    module: "tax",
    entity: "TaxProvider",
    list_key: "tax_providers",
    one_key: "tax_provider",
    list_config: "admin/tax-providers#listTransformQueryConfig",
    one_config: "admin/tax-providers#retrieveTransformQueryConfig",
    default_limit: 20,
    default_order: None,
    missing: Missing::Empty,
};

/// `GET /admin/price-preferences`, `/:id` (`refetchEntities`, default `limit` 300).
pub static PRICE_PREFERENCES: Resource = Resource {
    module: "pricing",
    entity: "PricePreference",
    list_key: "price_preferences",
    one_key: "price_preference",
    list_config: "admin/price-preferences#listPricePreferenceQueryConfig",
    one_config: "admin/price-preferences#retrivePricePreferenceQueryConfig",
    default_limit: 300,
    default_order: None,
    missing: Missing::Empty,
};
