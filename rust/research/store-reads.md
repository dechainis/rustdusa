# Store reads: one product, product variants, return reasons, orders

The Store API reads left after the catalog, read from Medusa 2.23.1's code and checked on a plain
Medusa (Postgres's statement log on a copy of the fixture, answers compared byte for byte with
`tools/compare_reads.py scenarios/reads-store-2.txt`). Ported in
`rust/app/src/store/products.rs` (`retrieve`), `variants.rs`, `return_reasons.rs`, `orders.rs`.

Sources (under `node_modules/@medusajs/medusa/dist/api/store/`):
- `products/[id]/route.js`, `products/middlewares.js`, `products/helpers.js`
- `product-variants/route.js`, `[id]/route.js`, `middlewares.js`, `query-config.js`
- `return-reasons/route.js`, `[id]/route.js`, `query-config.js`
- `orders/route.js`, `[id]/route.js`, `middlewares.js`, `query-config.js`
- `../utils/middlewares/products/*` (sales channels, pricing, tax context, inventory)
- `framework/dist/http/utils/apply-cross-module-filter.js`, `middlewares/apply-params-as-filters.js`
- `product/dist/services/product-module-service.js`: `listProductVariants`, `getVariantImages`

## `GET /store/products/:id`

Facts:
- Middlewares as the list, but the sales channel filter is `applyCrossModuleFilter` with no
  count check: the product must be linked to one of the key's channels even in a store with one
  channel. With `applyDefaultFilters({ status: published })`. Not found: `404 Product with id:
  <id> was not found`.
- The route pushes `categories.is_internal` to the fields after `prepareInventoryQuantityFields`,
  whatever the request asked. So **every answer has `categories`**: with `fields=id,title` it is
  `[{"is_internal": false}, ..., {"is_internal": true}]`, internal categories included.
- `filterOutInternalProductCategories` runs only when a field of the list (before the push)
  starts with `categories`. `categories.name` is not an allowed field (only `categories`), so it
  is dropped and does not count. Inactive categories are kept.
- Prices, inventory quantity, variant images and option values: the same code as the list.

## `GET /store/product-variants`, `/:id`

Facts:
- Filters: variant not deleted, `product.status = published` (a left join to the product, not
  deleted), and an `exists` on `product_sales_channel` for the key's channels (from the SQL log:
  `applyCrossModuleFilter` on `product.sales_channels.id` becomes a nested `exists`). Ordered by
  `id`; `limit` 20 by default. Not found: `404 Product variant with id: <id> was not found`.
- Pricing with `priceFieldPaths: ["calculated_price"]`; inventory with no relation prefix.
- When the request loads `product` with the variant's fields picked one by one, Medusa writes
  `product_id` after the variant's fields and the product's `id` after its own (the ORM selects
  the foreign key and the key to join it). Return reasons and categories do not show this for
  their parent: they were checked separately.
- When `product` is loaded, the pivot query of `options` joins `product_variant` and `product`
  (`inner join product_variant p2 ... left join product p3 ... deleted_at is null`); without it,
  no join. Postgres returns the option values in that plan's order (no ORDER BY).

Traps (left to Medusa):
- `images` (in the defaults as `*images`): `listProductVariants` builds them from
  `listProductImages` in the same ORM context, so each image carries the product as that request
  loaded it: `{id, type_id, type}` with the defaults, the whole product with `fields=id,*images`,
  and `variants: []`. The order is not by `rank`. Not ported: any tree with `images` declines,
  which includes the request with no `fields`.
- `fields=*product`, `product.title`: not allowed fields, dropped.

## `GET /store/return-reasons`, `/:id`

Facts:
- `remoteQuery` on `return_reason` (order module), no filter of its own: not deleted, by `id`,
  `limit` 20. Parent and children through the generic reader; a deleted child is not listed
  among its parent's children. A child whose parent is deleted was compared too (same bytes).
- **`/:id` of an unknown id answers `200 {}`**: the route writes `res.json({ return_reason })`
  with `undefined`.
- Filters (`value=...`) answer 400 in Medusa (not in the validator); forwarded.

The fixture has no return reason; they were compared on a copy with five (parent, children, a
deleted one, an orphan), 16 paths identical.

## `GET /store/orders`, `/:id`

Facts:
- The list needs a customer (`authenticate("customer", ["session", "bearer"])`), filters
  `customer_id` = actor, `is_draft_order = false`, through `getOrdersListWorkflow`; `limit` 50.
- `/:id` is unauthenticated (the id is the secret) and runs `getOrderDetailWorkflow`.
- An order's answer: the order module's versioned items (`order_item` → `order_line_item`), the
  stored `order_summary`, `decorateOrderTotals`, `payment_status` and `fulfillment_status`
  computed by the workflow from payment collections and fulfillments.

Ported: only the list for a customer with no order (the answer is an empty page whatever the
fields). The rest is open: it needs the order totals (`utils/dist/totals/order` is not the cart's
`decorateCartTotals`), the item versions and the statuses; it is the next unit after cart
completion, which creates the orders it would read.
