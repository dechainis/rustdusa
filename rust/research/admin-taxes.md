# Admin taxes and price preferences

The Admin API routes of tax rates, tax regions, tax providers and price preferences, and the
generic reader's identity map, read from Medusa 2.23.1's code and checked on a plain Medusa
(`rust/inputs/zzzzzz-admin-taxes.jsonl`, `scenarios/admin-taxes.json`). Ported in
`rust/app/src/graph.rs`, `rust/app/src/admin/taxes.rs` and `rust/app/src/admin/tax_writes.rs`.

Sources (under `node_modules/@medusajs/`): `medusa/dist/api/admin/{tax-rates,tax-regions,
tax-providers,price-preferences}` (`route.js`, `[id]/route.js`, `middlewares.js`,
`query-config.js`, `validators.js`, `helpers.js`); `core-flows/dist/tax` and `core-flows/dist/pricing`
(workflows and steps); `tax/dist/services/tax-module-service.js`, `tax/dist/models`;
`pricing/dist/services/pricing-module.js`; `utils/dist/dal/mikro-orm/mikro-orm-serializer.js`,
`mikro-orm-repository.js` (`prepareFindOptions`); `@mikro-orm/core/serialization/SerializationContext.js`;
`utils/dist/modules-sdk/medusa-service.js` (`interceptEntityMutationEvents`).

## The identity map (generic reader)

Facts:
- A module's list/retrieve runs one MikroORM `find` with one entity manager: the root query, the
  to-one relations joined into it, each to-many relation with a query of its own
  (`LoadStrategy.BALANCED`, set by `prepareFindOptions`). Every row read lands in the same
  identity map, so a row reached twice is one entity object.
- The module serializes with `populate: true` (`baseRepository.serialize(models)`, no options):
  every property of the entity that is set is written, every collection that is initialized is
  written in full, to-one references are written as objects (`forceObject`). A property whose
  type is the type of **any** entity above it in the path is skipped (`preventCircularRef`, the
  `parents` array), not only the direct parent.
- So a row reached through a relation is written with every collection the request loaded on
  it anywhere: `GET /admin/tax-regions` (defaults `*parent`, `*tax_rates`, `*tax_rates.rules`,
  `*children...`) writes a province's `parent` with the parent's `tax_rates` and their `rules`
  when the parent is a root row of the same page, but without them when the page does not hold
  the parent (`limit`/`offset`, the retrieve of the province). The parent's `children` are left
  out: `TaxRegion` is above it.
- `filterFields` keeps everything of a `*` level; an explicit level keeps only its fields and
  relations, so the extra collections show only in `*` levels.
- An inverse one-to-one (`Campaign.budget`, owned by the budget) is set on the entity only for
  rows a query of their own read (MikroORM's `autoJoinOneToOneOwner` joins the owner into the
  query's own entity): the root's rows, a to-many relation's rows, a link's rows. A row joined
  in through a to-one relation does not get it, so `fields=id,*campaign` on promotions writes the
  campaign without `budget`, where `payment_sessions.*` writes `payment: { id }`.

Ported: `Graph::collections` (collections loaded per row, per module call), `Graph::query_rows`
(rows read by a query of their own), `Level::joined`, `Graph::write_loaded` (a row of the identity
map written as the serializer writes it), the ancestors list in `serialize`. A collection loaded
field by field somewhere, or twice with different rows, makes the reader decline. The
`declines_when` of `admin/tax_regions.rs` and `unchecked_star` of `admin_customers` are gone.

## Reads

| Route | Missing id | Notes |
| --- | --- | --- |
| `GET /admin/tax-rates`, `/:id` | **`200 {}`** | limit 20; defaults `*tax_region`, `*rules` |
| `GET /admin/tax-providers` | | `query.graph`, limit 20; no retrieve route |
| `GET /admin/price-preferences`, `/:id` | **`200 {}`** | `refetchEntities`, limit **300** |

`tax_rate`, `tax_region`, `tax_rate_rule`, `tax_provider` (and plurals) are joiner aliases of
the tax module: `fields=id,tax_region.country_code` on a rate adds `tax_region_id` after the
rate's fields and `id` to the region (`admin_customers::JOINER_ALIASES`).

## Writes

Facts (recorded cases and the scenario):
- Errors are the module's or the database's: a second default rate in a region answers
  `400 Tax rate with tax_region_id: <id>, already exists.`, a taken country
  `400 Tax region with country_code: pt, already exists.`, a taken preference
  `400 Price preference with attribute: currency_code, value: usd, already exists.`, a missing
  region or rate behind a foreign key `404 You tried to set relationship tax_region_id: <id>, but
  such entity does not exist`. All of them are left to Medusa (checked before writing).
- Deleting a rate, region or preference that is not there (or is deleted) answers
  `{ id, object, deleted: true }` and publishes nothing; so does deleting a missing rule, with
  `parent` the rate read again (left out when there is none). Updating a missing preference
  answers `200 {}` (the selector is `{ id: [id] }`, so nothing throws); updating a missing rate
  answers `404 Tax rate with id "<id>" not found` (the route checks first).
- An update that changes nothing publishes nothing (MikroORM has no change set).
- Soft delete (`mikroOrmUpdateDeletedAtRecursively`) loads every row of a cascade **with
  deleted ones** and sets the new `deleted_at` on all of them: a live row publishes
  `<object>.deleted`, a row already deleted `<object>.updated` (its `deleted_at` changed, it was
  not "soft deleted" by this change set). Events come grouped by type (regions, rates, rules),
  each type in the order its rows were loaded (no ORDER BY). Each row's own cascade is a
  separate `findOne`, run concurrently (`promiseAll`): rules of two rates, or two provinces, come
  in an order that depends on which query returns first, so those requests go to Medusa.

See the module doc of `admin/tax_writes.rs` for what each route does and what it leaves to
Medusa. Events are the module's own (`tax.tax-rate.created`, `tax.tax-rate-rule.created`,
`tax.tax-region.created`, `pricing.price-preference.created`, `...updated`, `...deleted`), from the
ORM's hooks (`interceptEntityMutationEvents`); none of these workflows emits an event of its own.
