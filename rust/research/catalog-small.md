# Small catalog writes (batch 6)

What Medusa 2.23.1 does on the small catalog routes of batch 6, read from
`@medusajs/medusa/dist/api/admin`, `@medusajs/core-flows` and the modules, and seen on the plain
Medusa (`scenarios/catalog-small.json`, `rust/inputs/zzzzzzzz-catalog-small.jsonl`).

## Already ported, now counted

`GET/POST/DELETE /admin/{collections,product-tags,product-types}/:id`
(`admin_catalog/catalog_writes.rs`) and `GET /admin/product-options/:id/values`
(`admin_catalog/product_options.rs`) were answered since batches 4 and 5, but their
`// ported:` comment sat inside the `.route(` call (or was missing), so `tools/map.py` did not
count them. The comments now sit above the route.

## `POST /admin/product-categories/:id/products`

`batchLinkProductsToCategoryWorkflow` → `batchLinkProductsToCategoryStep`: nothing to do when
both lists are empty; else `listProducts({ id: [...add, ...remove] }, { relations:
["categories"] })` (live products, live categories) and `upsertProducts` with each product's
`category_ids`: the current ones plus the category for a product to add, minus it for one in
`remove` (a product in both is removed). The module's update rewrites `product_category_product`
to that list.

Seen on Medusa:

- The product row is not written (`updated_at` stays) and no module event is published.
- The workflow publishes `product.updated` with `{ id }` for every distinct id of
  `[...add, ...remove]`, live or not (`prod_missing` gets one).
- The category is not checked: an unknown category answers `{}` after the workflow (left to
  Medusa).
- Adding a product the category holds already, removing one it does not hold, answer 200 and
  publish the event.
- The answer is `refetchEntity` on the category with `retrieveProductCategoryConfig`.

Not ported: adding a product already in the category (the module's dedup not verified), a product
with rows pointing to deleted categories (the rewrite would drop them: not verified).

## `POST /admin/promotions/:id/buy-rules/batch`

The same workflow as rules and target rules (`batchPromotionRulesWorkflow`, `rule_type:
buy_rules`), creating through `addPromotionBuyRules`: the application method's rules
(`application_method_buy_rules`), refused on a `standard` promotion (`Can't add buy rules to a
standard promotion`). Events and answer as for target rules: `promotion.rules_updated` with
`rule_type: "buy_rules"`, `promotion.promotion-rule.created`, `.promotion-rule-value.created`.
`admin_pricing/promotion_rules.rs` takes it with a third pivot.

## `POST /admin/price-lists/:id/prices/batch` and `/products`

`batchPriceListPricesWorkflow` runs `createPriceListPricesWorkflow`,
`updatePriceListPricesWorkflow` and `removePriceListPricesWorkflow` in parallel.

- Create and update each run `validatePriceListsStep` even with no prices: an unknown or deleted
  list is `404 Price lists with id: <id> was not found` on every batch.
- Remove reads the prices by id with no list filter: any live price, a variant's own price
  included, is soft deleted (`deleted_at`, `updated_at` one millisecond apart, price rules by the
  model's cascade). Events: `pricing.price.deleted` per price, `price-list.prices_removed` with
  `{ id: <price's list>, price_set_ids }` per list (none when nothing was found).
- Empty create or update branches publish nothing (`emitEventStep` with `[]`).
- `prices/batch` answers `{ created, updated, deleted: { ids: <delete as sent>, object: "price",
  deleted: true } }`: an id that matches nothing is listed too.
- `products` refuses an empty `remove` (`400 No product ids passed to remove from price list`),
  then `fetchPriceListPriceIdsForProduct` (the products' live variants, their price sets through
  `product_variant_price_set`, the list's prices in those sets), the same workflow, and answers
  `fetchPriceList` with `listPriceListQueryConfig`.
- A created price has the database's `created_at` (microseconds: the module's
  `upsertWithReplace` inserts natively); `normalizePrices` merges a price into an existing one of
  the list with the same constraints. Creates and updates stay Medusa's.

## Inventory level batches

`batchInventoryItemLevelsWorkflow`: `createInventoryLevelsStep`, `updateInventoryLevelsStep` and
`deleteInventoryLevelsWorkflow` in parallel, then `inventory-level.created` / `.updated` per
level (the delete sub-workflow publishes its own `inventory-level.deleted`).

- Create checks neither item nor location (unlike `createInventoryLevelsWorkflow`); the unique
  index refuses a second live level at one location.
- Update by item and location (`updateInventoryLevels`); with no change nothing is written and
  only the workflow's event is published.
- Delete reads the levels by id (any item's, on the item route too) with `stocked_quantity` and
  `reserved_quantity` only: reservations refuse it, stock refuses it without `force`; incoming
  stock does not count (the check reads a field the query did not select).
- The answers: `created` and `updated` are the module's serialized levels; `deleted` is the
  `delete` list as sent. The item route passes `delete ?? []`; the global route passes its body,
  so without `delete` the key is missing.
- A serialized level: `id, location_id, metadata, inventory_item_id, raw_stocked_quantity,
  raw_reserved_quantity, raw_incoming_quantity, created_at, updated_at, deleted_at,
  stocked_quantity, reserved_quantity, incoming_quantity`. An updated one also has
  `inventory_item: { id, reserved_quantity: null, stocked_quantity: null }` after
  `inventory_item_id`, and `available_quantity` before the numbers, which is the level's
  `stocked - reserved` **before** the update (stocked 5 → 7 answers `available_quantity: 5`).
- The item route's body is not strict at the top (unknown keys stripped), its levels are; the
  global route's body is strict, its levels are not. Unknown keys go to Medusa either way.
