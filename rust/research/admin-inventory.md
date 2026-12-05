# Admin inventory writes

The Admin API writes of inventory items, their levels and stock locations, and the reservation
reads, read from Medusa 2.23.1's code and checked on a plain Medusa (a lab copy of the fixture,
every row and event of each request; then `scenarios/admin-inventory.json` and
`rust/inputs/zzzzzz-admin-inventory.jsonl`). Ported in `rust/app/src/admin_inventory/`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/{inventory-items,stock-locations,reservations}/` (`route.js`,
  `[id]/route.js`, `[id]/location-levels/...`, `helpers.js`, `validators.js`, `middlewares.js`,
  `query-config.js`)
- `core-flows/dist/inventory/{workflows,steps}/`: `create-inventory-items`,
  `update-inventory-items`, `delete-inventory-items`, `create-inventory-levels`,
  `update-inventory-levels`, `delete-inventory-levels`, `validate-inventory-locations`
- `core-flows/dist/stock-location/{workflows,steps}/create-stock-locations.js`
- `core-flows/dist/common/steps/emit-event.js` (one event per element of `data`; none for `[]`)
- `inventory/dist/services/inventory-module.js`, `inventory/dist/models/`
- `stock-location/dist/services/stock-location-module.js`, `stock-location/dist/models/`
- `utils/dist/modules-sdk/create-medusa-mikro-orm-event-subscriber.js` (the module events are the
  ORM's `afterCreate` / `afterUpdate` / `afterDelete` hooks: one per row that changed)
- `utils/dist/dal/mikro-orm/mikro-orm-repository.js` (`update`: `assign(..., {
  mergeObjectProperties: true })`)

## Common

- Every route: the common admin check (bearer token of a `user`; `authorize` and the audit
  middleware are no-ops without their modules). Bodies go through strict validators: an unknown
  key is a 400 (`Invalid request: Unrecognized fields: 'foo'`), on the stock location body too.
  Queries take only `fields` (any other key: the same 400).
- Answers: the entity read again with the request's `fields` (`refetchInventoryItem`, with
  `skip: 0, take: 1`, so the lazy formulas are loaded as on `GET /admin/inventory-items/:id`;
  `refetchStockLocation` as `GET /admin/stock-locations/:id`).
- Events (`grouped`, one group per request): the module's own, for rows that changed, and the
  workflow's, always. No change, no row written and no module event, `updated_at` untouched.
  `inventory.inventory-item.{created,updated,deleted}`, `inventory.inventory-level.{...}`
  (`source: inventory`, `object: inventory_item | inventory_level`), `inventory-item.*`,
  `inventory-level.*`; `stock_location.stock-location.created` and
  `stock_location.stock-location-address.created` (no workflow event).
- Big numbers: `stocked_quantity` 7 is written `7` and `{"value": "7", "precision": 20}`.
  Decimals are taken (`2.5` is stored as is): left to Medusa here.
- `weight`, `length`, `height`, `width` are `integer` columns: `2.5` is stored as `3` by Postgres
  and answered `3`. Left to Medusa.

## Items

- Create: `sku` unique among live items (`Inventory item with sku: X, already exists.`, 400).
  `location_levels: []` is the same as none. A level is created after the item (its own
  millisecond); its location must be live (`Stock locations with ids: X was not found`, 404).
- Update: `metadata` is **merged** into what is stored (`{a:1}` then `{b:2}` stores
  `{a:1,b:2}`). A deleted or unknown item: `InventoryItem with id "X" not found` (404).
- Delete: answers `{ id, object: "inventory_item", deleted: true }` and publishes
  `inventory-item.deleted` **for any id**, also one that does not exist or is already deleted
  (no row written then). The soft delete cascades to levels and reservations; the link to variants
  is removed (`removeRemoteLinkStep`). A reserved quantity above 0 is a 400.

## Levels

- Create: the item is not checked: on a deleted item Medusa creates the level and answers `{}`;
  on an unknown item `You tried to set relationship inventory_item_id: X, but such entity does
  not exist` (404). An existing level: `Inventory level with inventory_item_id: X, location_id: Y,
  already exists.` (400). Created levels have `created_at` and `updated_at` one millisecond apart
  at times (ORM hooks); the checks blank dates.
- Update: `reserved_quantity` is not in the validator (400). No level: `Item X is not stocked at
  location Y` (404).
- Delete: the route refuses `reserved_quantity > 0`
  (`Cannot remove Inventory Level ... because there are reservations at location`); the workflow
  then refuses `stocked_quantity > 0` (`... because there are stocked items at the locations. Use
  force flag to delete anyway.`): the route never passes `force`. The workflow reads the level
  without `incoming_quantity`, so its `incoming_quantity > 0` check never fires: a level with only
  incoming stock is deleted. Soft delete; `deleted_at` and `updated_at` can differ by a
  millisecond. Answer `{ id: <level id>, object: "inventory-level", deleted: true, parent: <item> }`.

## Stock locations

- `name` is trimmed (`val.trim()`); `country_code` stored as given (`PE` stays `PE`). The address
  and the location are one flush: same timestamps.
- `fields=id,*address` on a location without an address answers no `address` key (the defaults,
  picked field by field, answer `address: null`): left to Medusa.

## Reservations

- Defaults: the reservation's columns and `inventory_item.<item defaults>`. The item's formulas
  are answered as numbers; `inventory_item.*location_levels` is a plain field name for the parser
  and is dropped (no levels in the answer).
- `fields=*inventory_item`: the item with every column, `deleted_at` included, and the formulas
  as `null`. Left to Medusa.

## Left to Medusa

Batch routes (`/admin/inventory-items/batch`, `/location-levels/batch`, the item's own batch),
reservation writes (they move `reserved_quantity`), stock location updates and deletion, its
links (sales channels, fulfillment providers, fulfillment sets), `/admin/fulfillment-sets` and its
service zones; on the routes here: decimals, two or more levels in one create, `metadata` on an
item that has some, items with levels, reservations or variant links on delete, `address_id` on a
location, and every refusal above.
