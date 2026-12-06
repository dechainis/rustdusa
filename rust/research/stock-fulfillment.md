# Stock locations, fulfillment sets, shipping options and reservations

The Admin API writes on one stock location and its links, fulfillment sets and service zones,
shipping options and their rules, reservations, the levels of an item and the manual provider's
options, read from Medusa 2.23.1's code and checked on a plain Medusa (a lab run of
`scenarios/stock-fulfillment.json` on a copy of the fixture: every answer, every row written and
every event; then the scenario against rustdusa, and `rust/inputs/zzzzzzz-stock-fulfillment.jsonl`).
Ported in `rust/app/src/admin_inventory/{location_writes,reservation_writes}.rs` and
`rust/app/src/admin/{fulfillment_set_writes,shipping_option_writes}.rs`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/{stock-locations,fulfillment-sets,shipping-options,reservations,
  fulfillment-providers,inventory-items}/` (routes, `validators.js`, `middlewares.js`, `helpers.js`)
- `core-flows/dist/stock-location/` (`update-stock-locations`, `delete-stock-locations`,
  `link-sales-channels-to-stock-location`, `create-location-fulfillment-set`,
  `upsert-stock-location-addresses`, `associate-locations-with-fulfillment-sets`),
  `core-flows/dist/sales-channel/steps/{associate-locations-with-channels,detach-locations-from-channels}.js`,
  `core-flows/dist/common/{workflows/batch-links,steps/remove-remote-links,steps/dismiss-remote-links}.js`
- `core-flows/dist/fulfillment/` (`create-service-zones`, `update-service-zones`,
  `delete-service-zones`, `delete-fulfillment-sets`, `create-shipping-options`,
  `update-shipping-options`, `delete-shipping-options`, `batch-shipping-option-rules`,
  `validate-fulfillment-providers`, `validate-shipping-option-prices`, `upsert-shipping-options`,
  `add-shipping-options-prices`, `set-shipping-options-prices`)
- `core-flows/dist/reservation/` (create, update, delete)
- `fulfillment/dist/services/fulfillment-module-service.js`, `fulfillment/dist/models/`,
  `fulfillment/dist/utils/utils.js` (`validateAndNormalizeRules`),
  `fulfillment-manual/dist/services/manual-fulfillment.js`
- `inventory/dist/services/inventory-module.js` (`ensureInventoryLevels`,
  `createReservationItems_`, `updateReservationItems_`, `softDeleteReservationItems_`)
- `stock-location/dist/services/stock-location-module.js`, `link-modules/dist/definitions/`
  (`fulfillment-provider-location`, `fulfillment-set-location` with `deleteCascade` on the set,
  `shipping-option-price-set` with `deleteCascade` on the price set)

## Stock locations

Facts:
- Update: the strict body (`name`, `address`, `address_id`, `metadata`). `name` goes through
  `preprocess(val => val.trim())`. The workflow reads the live location (none: nothing written,
  the answer is `200 {}`), upserts the address — **updates** the location's address by id
  (internal `update`: only what changes, `stock_location.stock-location-address.updated`), or,
  for a location without one, **creates** an address that nothing links to the location (the
  answer still has `address: null`) — then updates the location with a selector (`metadata`
  merged, `stock_location.stock-location.updated` only when a column changes). No workflow event.
- Delete: the location soft deleted (`.stock-location.deleted`) with its address
  (`.stock-location-address.deleted`), then `removeRemoteLinkStep` on the location: its sales
  channel and provider links soft deleted (`.detached`), and its fulfillment set links, which
  cascade to the sets (left to Medusa). Inventory levels and reservations at the location are not
  touched. Any id answers `deleted: true`; one not live publishes nothing.
- Sales channels (`createLinkBody`): `associateLocationsWithSalesChannelsStep` then
  `detachLocationsFromSalesChannelsStep`; fulfillment providers: `batchLinksWorkflow` (create and
  dismiss in parallel). Nothing checks the location, channels or providers.
- Fulfillment sets: strict `{ name, type }`; the set (`fulfillment.fulfillment-set.created`; names
  unique among live sets) and its link (`LinkLocationFulfillmentSet.attached`), whatever the
  location.
- Link event names: `LinkLocationFulfillmentProvider` /
  `StockLocationStockLocationFulfillmentFulfillmentProviderLink` (`locfp_`),
  `LinkLocationFulfillmentSet` / `StockLocationStockLocationFulfillmentFulfillmentSetLink`
  (`locfs_`), `LinkShippingOptionPriceSet` / `FulfillmentShippingOptionPricingPriceSetLink`
  (`sops_`).

## Fulfillment sets and service zones

Facts:
- Zone names are unique among **all** live zones (`IDX_service_zone_name_unique`), not per set:
  `400 Service zone with name: <name>, already exists.`
- Create: the zone and its geo zones in one flush (`fulfillment.service-zone.created`,
  `fulfillment.geo-zone.created` each, no workflow event), answered with the set read again
  (defaults: the set's columns, `*service_zones`, `*service_zones.geo_zones`; zones and geo
  zones in physical order).
- Update and delete check the zone is one of the set's live zones:
  `404 Service zone with id: <zone> not found on fulfillment set`. An update with `geo_zones`
  hard deletes the geo zones not named and reassigns the rest through the ORM (left to Medusa);
  an existing geo zone must be sent whole (`{ id }` alone is a 400 of the validator).
- Soft deletes cascade as the models declare (`fulfillment_set` → `service_zones` →
  `geo_zones`, `shipping_options` → `rules`) over every child row, live or not: each child gets
  the parent's `deleted_at` (a child deleted earlier is stamped again), a later `updated_at`, and
  `<entity>.deleted` when it was live, `<entity>.updated` when it was not. The options' price
  sets and links are not touched. A set's delete then detaches its location links. The zone's
  delete answers the set as the route read it before (`retrieveFulfillmentSet` with
  `service_zones`: the set's columns in model order, then its live zones).

## Shipping options

Facts:
- Create: `validateFulfillmentProvidersStep` (the provider linked to a stock location of the
  zone's set, else `400 Providers (<id>) are not enabled for the service location`),
  `validateShippingOptionPricesStep` (regions must exist; `calculated` asks the provider), the
  option, its type (`type`, new, or `type_id`) and its rules in one flush, a price set with one
  price per entry (currency prices: `rules_count` 0; region prices: the region's currency and a
  `region_id` price rule), the link, `shipping-option.created` (`{ id }`).
- Update: `name`, `metadata` (merged) and `data` (the ORM assigns objects with
  `mergeObjectProperties`). Prices given are replaced (old prices hard deleted, new ones created);
  `shipping-option.updated` carries the bare id as its `data` (`emitEventStep` on `[id]`).
- Delete: option soft deleted with its rules, the price set link dismissed with
  `deleteCascade`: the price set and its prices soft deleted (`pricing.price-set.deleted`,
  `pricing.price.deleted`), `shipping-option.deleted` (bare id) for any id; a second delete
  publishes only that.
- Rules batch: created rules validated (`in`/`nin` need a list, the rest a non-empty string),
  deleted rules **hard** deleted, no workflow event. The answer's created rules hold only the
  default fields that exist (`id`, `attribute`, `operator`: `description` and `values.value` are
  not fields of the rule). Without `delete` in the body, `deleted.ids` is
  `{ "__type": "Symbol(WorkflowWorkflowData)" }`, the unresolved workflow data serialized
  (kept as it is).

## Reservations

Facts:
- `ensureInventoryLevels`: no live level is `404 Item <item> is not stocked at location
  <location>`, `stocked - reserved` below the quantity
  `400 Not enough stock available for item <item> at location <location>`.
- Update: unknown id `400 Reservation item with id <id> not found`. The availability check uses
  only the increase (`max(new - old, 0)`), at the new location when it moves; the moved
  reservation's quantity leaves the old level whole. `reservation-item.updated` always.
- Delete: soft delete, quantity taken off the level, `reservation-item.deleted` for any id.
- The steps hold `locking.execute` on the items: rustdusa answers only with the in-memory
  locking (nothing outside Node can share it), locking the level rows.

## Other routes

- `GET /admin/inventory-items/:id/location-levels`: live levels by `id`, `limit` 50;
  `available_quantity` is set by the level's `onInit` only when the stocked and reserved
  quantities were loaded (`fields=id,location_id,available_quantity` answers no
  `available_quantity`): only the defaults are answered.
- `GET /admin/fulfillment-providers/:id/options`: the provider's `getFulfillmentOptions()`; the
  manual provider's are fixed. No query validation.
- `POST /admin/tax-regions/:id` (`updateTaxRegionsWorkflow`, in `admin/tax_writes.rs`): the tax
  module's internal `update` of `province_code` (stored as given) and `metadata` (merged),
  `tax.tax-region.updated` only when a column changes, no workflow event, answered with
  `query.graph` (`throwIfKeyNotFound`). `provider_id` on a province region is a 500 on a plain
  Medusa (left to Medusa, as every `provider_id`).
- Batch routes of levels (`/admin/inventory-items/location-levels/batch`,
  `/admin/inventory-items/:id/location-levels/batch`) and the export stay Medusa's.

## Checks

- `scenarios/stock-fulfillment.json` (74 steps): locations, links, sets, zones with every geo zone
  type, options with new and existing types, rules, reservations created, moved and deleted, the
  cascading deletes, the provider options.
- `rust/inputs/zzzzzzz-stock-fulfillment.jsonl`: refusals, unknown ids and no-op updates on the
  fixture's rows, and the requests left to Medusa.
