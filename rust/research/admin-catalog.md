# Admin catalog reads

The Admin API reads of the catalog, read from Medusa 2.23.1's code and checked on a plain Medusa
(answers compared byte for byte with `tools/compare_reads.py scenarios/reads-admin-catalog.txt
--header "authorization: Bearer <user token>"`, on a copy of the fixture, and on a copy with price
lists made through the API). Ported in `rust/app/src/admin_catalog/`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/{product-tags,product-types,collections,product-categories,
  inventory-items,price-lists,products,product-variants}/` (`route.js`, `[id]/route.js`,
  `middlewares.js`, `validators.js`, `query-config.js`, `helpers.js`, `price-lists/queries/`)
- `framework/dist/http/middlewares/authenticate-middleware.js`, `authorize.js`
- `framework/dist/http/utils/refetch-entities.js`
- `inventory/dist/utils/apply-decorators.js` (formulas and the level's `onInit`)
- `utils/dist/pricing/builders.js` (`buildPriceListRules`, `buildPriceSetPricesForCore`)

## Who may ask

- Every `/admin` route: `authenticate("user", ["session", "bearer", "api-key"])`. A bearer JWT
  of a `user` actor is enough: **the user is not looked up** on these reads, so a token for a
  user id that does not exist reads the catalog. The recorded cases use such a token (the
  fixture has no user).
- A secret API key (Basic), a session cookie, a customer token or a bad token are left to Medusa
  (its 401s).
- `authorize(...)` is a no-op unless the RBAC module is installed (`MedusaModule.isInstalled`);
  a plain Medusa has no RBAC tables. With RBAC these reads would also check roles and filter
  fields: not ported (rustdusa cannot read `medusa-config`).

## Facts common to the routes

- Query configs have **no `allowed` list**: any field passes, and a field the entity does not
  have is dropped silently (`fields=nonexistent` answers `{ id }`).
- Default order: `id` ascending (no `order` default in the admin validators; the collections of
  the Store API sort by `-created_at`, the admin's do not). Default limits: tags 20, types 10,
  collections 10, categories 50, inventory items 20, price lists 50, products and variants 50.
- Unknown id: `200 {}` on tags, types, collections and a product's variant
  (`res.json({ x: undefined })`); 404 on categories (`Product category with id: <id> was not
  found`), inventory items (`Inventory item with id: ...`), price lists (`Price list with id:
  ...`) and products (`Product not found`).

## Categories

As the Store API's (`store-reads`, `store/categories.rs`) without `is_active`/`is_internal`
filters. The same read writes: `fields` replacing the defaults with both `*parent_category` and
`*category_children` sets every category's `updated_at` (seen on the admin route too: two
consecutive reads answer different `updated_at`). Forwarded.

## Inventory items

- `reserved_quantity`, `stocked_quantity`: lazy, hidden `@Formula`s,
  `(SELECT SUM(x) FROM inventory_level il WHERE il.inventory_item_id = item.id AND il.deleted_at
  IS NULL)`, serializer `Number`: an item with no level gets `0`. Written where the field list
  names them.
- A level read with `*` gets `available_quantity` (stocked − reserved, `onInit`) after its
  columns and before the getters `stocked_quantity`, `reserved_quantity`, `incoming_quantity`.
- Not checked, so forwarded: `*` on the item, levels picked field by field, `stock_locations`.

## Price lists

`transformPriceList` after the query: `rules` appended from `price_list_rules` (`attribute ->
value || []`), `prices` mapped (or `undefined`), `price_list_rules` deleted. `prices` needs each
price's `variant_id` through the price set's link to the product module: forwarded.

## Products and variants

- `remapKeysForProduct` / `remapKeysForVariant`: pricing fields (`variants.prices…`, `prices…`)
  go **last** in the field list and become `price_set.prices…`; this moves `variants` after the
  other relations when only prices name it (`*variants.prices,*images` answers `images` first).
- `remapVariantResponse`: `prices` rebuilt from `price_set.prices` as `{ id, amount,
  currency_code, min_quantity, max_quantity, variant_id, created_at, updated_at, rules }`,
  undefined keys dropped (`prices.amount` answers `{ id, amount, variant_id, rules }`),
  `price_set` deleted. `rules` from the price's rules, `{}` without them. Prices are the raw
  prices of the set (every currency, price lists included), not calculated.
- Variants picked field by field under a product carry `id`.
- Variant images, option values, image ranks: the product module's code, as on the Store API.
- `/admin/products/:id/variants` and `/admin/product-variants` take `inventory_quantity`
  (`wrapVariantsWithTotalInventoryQuantity`): forwarded.

Left to Medusa, besides the above: every filter, `q`, `order`, `with_deleted`; a variant's
`images` on the variant routes; `price_set`, `calculated_price`, `inventory_items` and other
links; prices with rules or of a price list; variants without exactly one live price set.

Open: the fixture has no price list, no price rule on a variant price, no variant image and no
user; price lists were compared on a lab copy only (`fields` with rules, two lists, one with a
customer-group rule).
