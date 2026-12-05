# Admin API: writes of the settings resources

Regions, sales channels, the store, shipping profiles, shipping option types and API keys: what
Medusa 2.23.1 writes and publishes for each, read from its code and checked on a plain Medusa (a
lab copy of the fixture: every answer, the rows each request added or changed, the events in
order, and Postgres's statement log where the physical order of rows mattered). Ported in
`rust/app/src/admin/{writes,settings_writes,api_key_writes,region_writes}.rs`; checked by
`rust/inputs/zzzzzz-admin-settings.jsonl` and `scenarios/admin-settings.json`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/{regions,sales-channels,stores,shipping-profiles,shipping-option-types,
  api-keys}/`: `route.js`, `[id]/route.js`, `[id]/products`, `[id]/revoke`,
  `[id]/sales-channels`, `middlewares.js`, `validators.js`, `helpers.js`, `query-config.js`
- `core-flows/dist/{region,sales-channel,store,shipping-profile,shipping-options,api-key,
  pricing,common}/`: the workflows and steps named below
- `region/dist/services/region-module.js`, `api-key/dist/services/api-key-module-service.js`,
  `store/dist/services/store-module-service.js`, `fulfillment/dist/services/
  fulfillment-module-service.js`
- `utils/dist/modules-sdk/medusa-internal-service.js` (`update`: `mergeMetadata` when
  `isPresent(update.metadata)`), `utils/dist/common/merge-metadata.js`,
  `utils/dist/dal/mikro-orm/mikro-orm-repository.js` (`update` only persists; one flush per
  module call)

## What every write shares

Facts:
- Authentication and RBAC as the reads ([admin.md](admin.md)); the writes take a bearer token of a
  `user`, `fields` in the query (the answer is refetched with it), a JSON body validated by zod.
  The strict validators (regions, shipping profiles, option types) refuse unknown keys; the
  others (sales channels, API keys, store) drop them.
- A module's own events come from MikroORM's change sets: an update that changes no column
  writes nothing (no `updated_at`) and publishes no module event, while the workflow's own event
  (`sales-channel.updated`, `region.updated`, `shipping-option-type.updated`) is still published.
- `metadata` in an update: `null` is written as is; a non-empty object is merged into the stored
  one (`""` removes a key); `{}` is assigned (`isPresent({})` is false). On creation the object
  is stored as given, `{}` included.
- Link tables (`defineLink`) have a composite primary key: creating a link whose pair exists,
  even soft deleted, is an upsert. Their `created_at` and `updated_at` come from the table's
  default (`now()`, microseconds); a dismissed link gets `deleted_at` and `updated_at` from
  JavaScript (milliseconds). A link event's `data.id` is a string for one link and a list for
  several, in creation order for `.attached` and in the order the rows are read for
  `.detached`. Event names and metadata: `LinkProductSalesChannel` /
  `ProductProductSalesChannelSalesChannelLink`, `LinkPublishableApiKeySalesChannel` /
  `ApiKeyApiKeySalesChannelSalesChannelLink`, `LinkSalesChannelStockLocation` /
  `SalesChannelSalesChannelStockLocationLocationLink`, `LinkRegionPaymentProvider` /
  `RegionRegionPaymentPaymentProviderLink`.
- A DELETE route reads no query and no body and answers `{ id, object, deleted: true }`.

Ported: one transaction per request, then the events, then the answer read by the generic
reader. If the reader declines the answer after the commit, Medusa's own `GET` of the same
resource and `fields` answers it (the write must not run twice).

## Sales channels

Facts:
- Create: `sales_channel` row (`is_disabled` false unless given, the name not trimmed);
  `sales_channel.sales-channel.created` (`source`/`object` `sales_channel`) and
  `sales-channel.created`.
- Update: `404 Sales channel with id "<id>" not found` (quoted, unlike the read's) for an id
  not live; `sales_channel.sales-channel.updated` and `sales-channel.updated`.
- Delete: `400 Cannot delete default sales channels: <id>` when a store has it as default; the
  channel soft deleted (`sales_channel.sales-channel.deleted`), then `removeRemoteLink` soft
  deletes its links to products, publishable keys and stock locations (one `.detached` per
  table), then `sales-channel.deleted`. An id with no channel publishes `sales-channel.deleted`
  alone (and detaches any link naming it).
- `POST /admin/sales-channels/:id/products` (`linkProductsToSalesChannelWorkflow`): links created
  for `add`, dismissed for `remove`, then `product.updated` for every product named, each once,
  even one with no link to remove. **Nothing checks the channel or the products**: an unknown
  product gets a link, and an unknown channel too (the answer is then `200 {}`). `{}` writes and
  publishes nothing.

## Shipping profiles

Facts:
- Create: the row and `fulfillment.shipping-profile.created` only (no workflow event). A taken
  name breaks the unique index `IDX_shipping_profile_name_unique` (live rows):
  `400 Shipping profile with name: <name>, already exists.`
- Update: the route passes `req.body` (validated strictly first). A profile not live is updated
  nowhere and answers `200 {}`; `fulfillment.shipping-profile.updated` only.
- Delete: `404 ShippingProfile with id: <id> was not found` (the route's retrieve); refused when
  products are linked (`400 Cannot delete following shipping profiles because they are linked to
  products: ...`) or shipping options use it; the soft delete publishes **nothing**.

## Shipping option types

Facts:
- List and retrieve use `query.graph`; the validator's `limit` default is 10 (the config's
  `defaultLimit` 20 is not used); an unknown id answers `200 {}`.
- Create: `description` optional, not nullable; no uniqueness on `code`.
  `fulfillment.shipping-option-type.created` and `shipping-option-type.created`.
- Update: `404 Shipping option type with id "<id>" not found`.
- Delete: refused while a shipping option uses the type (`400 Cannot delete shipping option type
  because some shipping options are using it.`); a live type is soft deleted with its module
  event; `shipping-option-type.deleted` is published for any id.

## The store

Facts:
- `updateStores` writes with `upsertWithReplace`: the row is written and `store.store.updated`
  published **even when nothing changes**, and `metadata` is **replaced**, not merged. `name`
  is trimmed. No workflow event. `404 Store with id "<id>" not found`.
- `supported_currencies` also writes the store's currencies and their price preferences: left
  to Medusa, as `supported_locales` and the three defaults.

## Regions

Facts (`createRegionsWorkflow`, `updateRegionsWorkflow`, `deleteRegionsWorkflow`):
- `normalizeInput`: `name` trimmed, `currency_code` and `countries` in lower case. No check that
  the currency exists.
- Countries are validated after the region's own are unassigned: repeated (`... are already
  assigned to a region`), unknown (`... do not exist`) or taken by another region.
- Create: region row (`automatic_taxes` true unless given), then **one** statement setting
  `region_id` on the countries, a price preference `region_id = <id>` with `is_tax_inclusive`
  (false unless given; `pricing.price-preference.created`, no workflow event), the provider links
  (unknown or disabled providers: `404 Payment providers with ids <ids> not found or not
  enabled`), `region.region.created`, one `region.country.updated` per country,
  `region.created`.
- Update: `404 Region with id "<id>" not found`. With `countries`, two statements (two flushes):
  every country of the region set to `region_id = null`, then the given ones set to the region.
  A country kept gets two row versions; Postgres then returns the region's countries in another
  physical order (`ar, pe` rather than `pe, ar`), which every read without ORDER BY shows, so the
  port runs the same two statements. One `region.country.updated` per country touched, once.
  `is_tax_inclusive` updates the price preference only when it changes. `payment_providers`
  dismisses the links not given and creates the missing ones. `region.region.updated` only when
  a column changes; `region.updated` always.
- Delete: region soft deleted, its countries unassigned (events), its provider links soft
  deleted (`.detached`), `region.region.deleted`, `region.deleted`. The price preference stays.
  Any id answers `deleted: true` and publishes `region.deleted`.

## API keys

Facts:
- Create (`createApiKeys`): a publishable token is `pk_` + 32 random bytes in hex, stored as is
  with `salt ""`; a secret one `sk_` + 32 bytes, stored as `scrypt(token, salt, 64)` in hex with
  a 16-byte hex salt (Node's defaults N 16384, r 8, p 1; the salt string's bytes).
  `redacted` = first 6 characters + `***` + last 3. `created_by` is the user. The answer is the
  module's result (all columns in model order, `salt` removed, the raw token): the only time the
  token is shown; `fields` is validated and ignored. `api_key.api-key.created` only.
- Update: the title only (`api_key.api-key.updated`); an unknown id answers `200 {}`.
- Revoke: `revoked_at = now (+ revoke_in seconds when > 0)`, `revoked_by` the user,
  `api_key.api-key.updated`. A secret key revoked in the past: `400 There are 1 secret keys that
  are already revoked.`; a publishable one is revoked again. An unknown id answers `200 {}`.
- Delete: `400 Cannot delete api keys that are not revoked - <id>` while `revoked_at` is null
  or in the future; otherwise the row is **deleted** (`delete`, not soft), then the key's sales
  channel links are soft deleted. `api_key.api-key.deleted`, `.detached`. An unknown id answers
  `deleted: true` with nothing written or published.
- Sales channels: the route reads the key (an unknown key throws a TypeError: 500), refuses a
  secret one (`400 Sales channels can only be associated with publishable API keys`), checks the
  channels to add exist (`400 Sales channels with IDs <ids> do not exist`), creates and dismisses
  links. No workflow event.

Ported: all of the above except what the module headers list as left to Medusa (errors of the
workflows that need more than one lookup, upserted links, updates that change nothing).

## Checks

- `scenarios/admin-settings.json` chains everything on entities it creates: a channel, a
  region, a publishable key linked to the channel, a product linked to it; then the Store API
  with that key (the region, the products of the channel, a cart in the region), a secret key
  used as HTTP Basic on `/admin/users/me` (Medusa accepts the hash written here), revocations,
  deletions, the store, profiles and option types. Tokens are random on both sides: the scenario
  lists them in `opaque_patterns` (a pattern compared as present, added to
  `tools/scenario_diff.py` for this) and the stored hash and salt in `opaque_columns`.
- `rust/inputs/zzzzzz-admin-settings.jsonl`: creations, unknown ids, refusals on the fixture's
  keys and default channel, and the requests left to Medusa.

Not ported in this unit: `/admin/shipping-options` writes (creation and update with prices,
rules and a service zone, deletion with its price set, rules in batch), store currencies and
locales, `/admin/regions` filters on writes.
