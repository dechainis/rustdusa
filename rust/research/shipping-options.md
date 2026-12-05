# Shipping options and payment providers

The checkout's two reads. Read from Medusa 2.23.1's code, checked against a plain Medusa on the
fixture and on hand-edited copies of it; ported in `rust/app/src/store/shipping_options.rs` and
`rust/app/src/store/payment_providers.rs`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/store/shipping-options/` (route, validators, query config) and
  `medusa/dist/api/store/payment-providers/`
- `core-flows/dist/cart/workflows/list-shipping-options-for-cart.js`
- `fulfillment/dist/services/fulfillment-module-service.js`: `listShippingOptionsForContext`,
  `normalizeListShippingOptionsForContextParams`, `buildGeoZoneConstraintsFromAddress`;
  `fulfillment/dist/utils/utils.js`: `isContextValid`
- `pricing/dist/repositories/pricing.js` (`calculatePrices`, the SQL) and
  `pricing/dist/services/pricing-module.js` (`calculatePrices`, `isTaxInclusive`)
- `query/dist/joiner/compile.js` (`injectJoinKeys`) and `catalog.js` (`indexAliases`)
- `core-flows/dist/common/steps/get-translated-shipping-option.js`, `utils/dist/translations/`

## `GET /store/shipping-options?cart_id=`

Facts:
- The list config has no `defaults`: without `fields` the route passes `[]` and the workflow's
  own list decides the answer. `fields` are put first, then the workflow's list (deduplicated).
- `limit`, `offset` and `order` validate but are not used: the workflow lists everything.
- The cart is read with `throwIfKeyNotFound`: `404 {"type":"not_found","message":"Cart id not
  found: <id>"}`. A completed cart is listed like any other.
- Fulfillment sets: the sales channel's stock locations' fulfillment sets, through two link
  tables.
- Options: `shipping_option` of those sets (through `service_zone.fulfillment_set`), ordered by
  `id` (the module's default order), no limit (`take: null` with a context).
- Address: the cart's shipping address becomes `{country_code, province_code: province, city,
  postal_expression: postal_code}`. One constraint per level present (zip, city, province,
  country), each with the parts that are present (`isPresent`: `""` is absent), OR'ed on the
  zone's geo zones. No part present: no filter at all.
- Rules: an option without rules passes; otherwise every rule must hold for
  `{is_return: "true"|"false", enabled_in_store: "true"}`; values are compared as strings
  (`eq`, `ne`, `in`, `nin`, `gt`...).
- Price: the price set through `shipping_option_price_set`; candidates are the set's live
  prices in the cart's currency with `min_quantity <= 1` or none; a price with rules applies
  when all its rules match the context (`pr.attribute = key and pr.value in (value)`, the
  operator ignored for strings); order: price list first, most rules, lowest amount. The
  default price is the first without a list. `is_calculated_price_tax_inclusive`: the region's
  preference when the price has a `region_id` rule for the cart's region and the region has a
  preference, else the currency's, else false.
- `amount` = `calculated_price.calculated_amount`, `is_tax_inclusive` =
  `!!is_calculated_price_tax_inclusive`, `insufficient_inventory`: some item whose variant has
  `manage_inventory` and not `allow_backorder`, with an inventory item that `requires_shipping`
  and no level at the option's location or `stocked - reserved < quantity`.
- Translations are applied only when the cart has a `locale`.

Key order of the answer (generic reader, `rust/app/src/graph.rs`):
- `service_zone` is `{fulfillment_set_id, id, fulfillment_set}` and `fulfillment_set` is
  `{type, id, location}`: the `id` is not asked for. Cause: the joiner indexes every alias of a
  module (`service_zone`, `fulfillment_set`, `shipping_methods`...) as a relationship
  `{foreignKey: "<alias>_id", primaryKey: "id"}`, and `injectJoinKeys` adds the child's `id`
  when a field path walks through a property with that name. `rules` (no alias) gets no `id`.
  The same cause explains the cart's shipping methods always carrying `id` (`ALWAYS_KEYED`).
- `calculated_price` and `prices` come after the own relations, as links; `amount`,
  `is_tax_inclusive`, `insufficient_inventory` last.
- `prices.*` is written as the pricing module writes prices under their price set (no
  `price_set` back-reference, `price_list: null`).

Ported: no `fields`, `is_return` `true`/`false`, flat options, rules on `is_return` and
`enabled_in_store` with `eq`/`ne`, prices without lists or tiers whose rules are `region_id eq`,
any address except a postal code where a candidate zone has a `zip` geo zone (the ORM compares
the `jsonb` `postal_expression` in a way not checked).
Left to Medusa: `fields` and pagination parameters, a cart with a locale or without region,
sales channel or currency, `calculated` options (the provider prices them), other rules or
operators, price lists, tiers, other price rules, a tie between two prices (Postgres may return
either), soft-deleted rows on the way (links, locations, zones, geo zones, variants, inventory
items).

Checked beyond the recorded cases (hand-edited copy of the fixture, both servers): stock short
and missing level, region and currency tax preferences, address outside every zone, address
with only a country or only a city, a `ne` rule, cheaper price without rules, region rule for
another region, a decimal amount, a disabled provider; a `zip` geo zone and a price list
decline.

## `GET /store/payment-providers?region_id=`

Facts:
- No `region_id`: `400 invalid_data` (zod). Empty: `400 not_allowed`.
- Reads `region_payment_provider` live rows for the region with `limit`/`offset` and no ORDER
  BY (the link module has no default order), counts them, and fetches each provider from the
  payment module; the answer keeps the links' order. An unknown region is an empty page; a
  disabled provider is listed. A link to a provider that is gone would be written `null`.
- `fields` are mapped to `payment_provider.<field>`; keys follow Medusa's final field list
  (`fields=is_enabled` answers `{is_enabled, id}`).

Ported: `region_id`, `limit`, `offset`, `fields` within `id` and `is_enabled`.
Left to Medusa: both errors, `order`, star fields, a page with a provider that is gone.

## `POST /store/shipping-options/:id/calculate`

Exists in 2.23 (`calculateShippingOptionsPricesWorkflow`): it asks the fulfillment provider to
price a `calculated` option. Not ported; it stays with Medusa with the providers.
