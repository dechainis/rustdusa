# Product, inventory item, order and customer exports (batch 8)

Follows [files-background.md](files-background.md) (local files, the customer export without
orders). Read from `@medusajs/medusa/dist/api/admin/{products,inventory-items,orders}/export`,
their middlewares and query configs, `@medusajs/core-flows/dist/{product,inventory,order,
customer}` (the export workflows, `export-*` steps, `normalize-for-export` helpers,
`product-export-keys.js`, `order/utils/aggregate-status.js`), `json-2-csv` 5.6.0 (`json2csv.js`,
`utils.js`), `deeks`, `doc-path`, and `@medusajs/utils` (`MedusaInternalService.list`,
`applyDefaultOrdering`). Checked on a lab Medusa (slot 3, port 9730) on copies of the fixture:
every file rustdusa writes for the fixture is byte for byte Medusa's, and by
`scenarios/exports.json`.

## What every export does

- The route runs its workflow and answers `202 { transaction_id: "auto-<ULID>" }`. The first
  step is `async` with `backgroundExecution`: the answer comes before the file exists. No
  `workflow_execution` row is left.
- The file goes through `getUploadStream({ filename: "<Date.now()>-<name>.csv" })`: with the
  local provider, the key is `private-<Date.now()>-<filename>`.
- Then `useQueryGraphStep` on the file and `sendNotificationsStep`: one `feed` notification to
  the admin user (`to` = `actor_id`, template `admin-ui`, provider `local`), created `pending`
  then `success`, with `data { title, description: "<title> completed successfully!", file:
  { filename, url, mimeType: "text/csv" } }`; events `notification.notification.created` and
  `.updated`. Titles: `Product export`, `Inventory export`, `Order export`, `Customer export`.
- **Roots come by `id`.** `MedusaInternalService.list` and `listAndCount` call
  `applyDefaultOrdering` when the caller gives no `order`: the primary key ascending. So the
  pages of `query.graph` without an order (inventory items, orders, customers' ids) and the
  re-reads by `id: [...]` (products, customers) are in `id` order, though the tables' physical
  order differs (the fixture's products and inventory items do).
- Pages of 50 (`DEFAULT_BATCH_SIZE`; the routes pass no `batch_size`). The inventory and order
  exports call `json2csv` per page without `keys`: each page's header is its own records' keys,
  written only for the first page; pages are joined by `\n`.

## `json2csv` details that matter

- A `Date` is written by `toString()` (no `useDateIso8601Format`): `Fri Dec 04 2026 15:05:32
  GMT-0500 (Peru Standard Time)`, the Node process's local zone and ICU's long name. The product
  and inventory exports hand `Date`s over; the order and customer exports go through
  `JSON.parse(JSON.stringify(...))` first, so theirs are ISO strings. rustdusa writes the
  `toString` form for `UTC` and `America/Lima` (read from `TZ`, else `/etc/localtime`, as Node
  does) and forwards the export in any other zone.
- A key that is a leaf in one record and an object in another (`Variant Metadata`: `null` for
  most variants, `{ n, color }` for one) gives both columns: the leaf column holds
  `JSON.stringify` of the object (`{"n":2,"color":"red"}`, keys in jsonb's order), and the
  expanded `Variant Metadata.n`, `Variant Metadata.color` columns hold the values.
- Empty values (`undefined`, `null`, `""`) are `""`; strings that do not read as numbers lose a
  leading formula character (`=Tools` → `Tools`, `+KIT-M` → `KIT-M`, `@loose` → `loose`).

## Products

`exportProductsStep`: regions (for region-rule prices), pass 1 over pages ordered by `id`
collecting `deepKeysFromList` of every normalized row (`appendProductExportKeys`, options
`arrayIndexesAsKeys`, `expandNestedObjects`, `expandArrayObjects`,
`ignoreEmptyArraysWhenExpanding`, `escapeNestedDots`), pass 2 re-reading each page by ids and
writing `json2csv` with those `keys`. Fields: `deduplicate(["id", "handle", ...select])`, the
select being the list route's defaults remapped by `remapKeysForProduct`
(`variants.price_set.prices.*`). `normalizeForExport`: per variant one row of
`Product <Field>` (product fields, `beautifyKey` of `product_<key>`), then `Product Image n`
(url), `Product Tag n` (value), `Product Sales Channel n` (id), `Product Category n` (id); the
product's images, tags, channels, categories, metadata, type, collection and options deleted;
then `Variant <Field>`, `Variant Price <CUR>` (prices sorted by currency descending; a region
rule names the region instead), `Variant Option n Id/Name/Value`, `Variant Image n`; the
variant's price set, options and images deleted, and `Product Variants` for products with
variants. rustdusa reads the products with the admin product reader
(`admin_catalog::products`), whose rebuilt `prices` are the price set's prices without rules,
so a price with rules or of a price list declines the export.

## Inventory items

`exportInventoryItemsStep`: stock locations sorted by `name.localeCompare` (rustdusa: ASCII
letters, digits and spaces only, ICU's order), fields `id`, `sku`, the variant's `id`, `title`,
`barcode`, `ean`, `upc`, then the list route's defaults (`*location_levels` among them).
`normalizeForExport`: `Item <Field>` without levels, metadata and variants; one row per linked
variant (`Variant Id/Title/Barcode/Ean/Upc`, `""` without one), and per location `Location
[<name>] Stocked/Reserved/Available Quantity` (`""` without a level). rustdusa reads the items
with the inventory reader (formulas, `available_quantity`) and the variants from the link
table; an item with several variants (their order not checked) declines.

## Orders

`exportOrdersStep`: `status: { $ne: "draft" }` plus the route's filters, the export defaults
plus `items.*`, `customer.*`, `shipping_address.*` and the payment collection and fulfillment
fields; `getLastPaymentStatus`, `getLastFulfillmentStatus`, then `normalizeOrderForExport`
through a JSON round trip, which drops `gift_card_total` (nothing sets it) and
`refunded_total` (not a selected field). rustdusa reads each order with the order reader
(`store::orders::read`, list mode), the customer and the shipping address; whatever the order
reader declines (fulfillments, several payment collections, tax lines, adjustments) declines the
export.

## Customers with orders

`DEFAULT_FIELDS` has `orders.id, display_id, status, email, currency_code, total, created_at`;
the link adds `customer_id`. Each customer's orders come by `id` (one `listOrders` for the batch,
default order). rustdusa reads them with the order reader (`total` computed) and declines a
draft order. Batch 7 collected the ids with no ORDER BY; they are now collected by `id`, as the
customer module lists them.

## Left

- Filters, `fields` and other queries on every export (`?status=`, `?sku=`, `?fields=`).
- Product imports (CSV parsing, the chunked workflow waiting in the workflow engine for its
  confirmation, which only finds a transaction Medusa's engine stored) and the confirmation of a
  waiting import: forwarded.
- Region-rule prices, price lists, several prices in one currency; items with several variants;
  location names outside ASCII letters, digits and spaces; time zones other than UTC and Lima.
