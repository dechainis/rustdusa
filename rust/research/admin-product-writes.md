# Admin catalog writes

The Admin API writes of tags, types, collections and products, read from Medusa 2.23.1's code and
checked on a plain Medusa (a lab copy of the fixture, every row and event logged after each
request; then `scenarios/admin-products.json` and the cases of `zzzzzz-admin-products.jsonl`).
Ported in `rust/app/src/admin_catalog/catalog_writes.rs` and `product_writes.rs`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/{product-tags,product-types,collections,products}/` (`route.js`,
  `[id]/route.js`, `[id]/variants/[variant_id]/route.js`, `validators.js`, `middlewares.js`)
- `core-flows/dist/product/workflows/` (`create-products.js`, `create-product-variants.js`,
  `update-products.js`, `update-product-variants.js`, `create-|update-|delete-product-tags.js`,
  `...-product-types.js`, `...-collections.js`), `core-flows/dist/product/utils/
  create-default-inventory-item.js`, `core-flows/dist/inventory/workflows/create-inventory-items.js`,
  `core-flows/dist/common/steps/emit-event.js`
- `product/dist/services/product-module-service.js` (`createProducts_`,
  `normalizeCreateProductInput`, `validateProductCreatePayload`, `updateProducts_`,
  `createProductTags`, `updateProductTags`, `normalizeCreateProductCollectionInput`)
- `utils/dist/common/to-handle.js`, `to-kebab-case.js`, `validate-handle.js`
- `link-modules/dist/services/link-module-service.js`, `utils/dist/modules-sdk/
  event-builder-factory.js` (`moduleEventBuilderFactory`)

## Who may ask

As the admin reads (`admin-catalog.md`): a bearer token of a `user`, the user not looked up, no
RBAC module. Writes also leave a cookie to Medusa.

## Tags, types, collections

- Create: the module inserts the row; events `product.product-tag.created` (module: source
  `product`, object `product_tag`) then `product-tag.created` (workflow). Same names with
  `product-type` and `product-collection`.
- A tag's or type's dates come from the ORM (milliseconds); a collection's from the column
  defaults (`now()`, microseconds, written as milliseconds in the answer). An update or delete
  writes ORM dates.
- A collection without `handle` (or with `""`) gets `kebabCase(title)`: a dash between a lower
  case letter and an upper case one, runs of white space and `_` to one dash, lower case
  (`"LabCase Title"` → `lab-case-title`). Its unique index is on live handles: a taken handle is
  a database error (forwarded). A taken tag or type value: `400 Product tag with value: x, already
  exists.` (forwarded).
- Update: the route answers `404 Product tag with id "x" not found` for an id that is not live.
  An update that changes nothing writes no row (the ORM computes no change set): forwarded,
  because whether the events still go out was not checked. The collection's handle stays when
  its title changes.
- Delete: soft delete (`updated_at`, `deleted_at`); `{ id, object: "product_tag", deleted: true }`
  (`"collection"` for a collection). An id that is not live still answers 200 (forwarded). The
  workflows' `removeRemoteLinkStep` on types and collections finds no link in a plain Medusa.
  Deleting a tag, type or collection a product uses is forwarded (cascade not checked).
- `metadata`, `additional_data` and unknown keys are forwarded (the tag and type validators are
  strict; the collection ones strip unknown keys).

## Creating a product

`createProductsWorkflow`, for the simple product: own options (`{ title, values }`), variants
naming a value of every option, prices `{ currency_code, amount }`, sales channels, a shipping
profile. What it writes, in order:

1. `product`: `handle` = the one given (must pass `isValidHandle`: lower case letters and digits
   joined by single dashes, else 400) or `toHandle(title)` (lower case, keep letters, digits,
   white space, `_`, `-`; runs of white space and `_` to `-`; runs of `-` to one; no `-` at the
   ends; a random `product-xxxxxx` when empty). `status` `draft` when not given, `discountable`
   true, `is_giftcard` false. A taken handle: `400 Product with handle: x, already exists.`
2. `product_option` per option with `is_exclusive: true` ("always default to true for options
   created from product creation"), `product_option_value` per value (`rank` null), then the
   pivots `product_product_option` (`prodopt_`) and `product_product_option_value`
   (`prodoptval_`), a few milliseconds later.
3. `product_sales_channel` (`prodsc_`) and `product_shipping_profile` (`prodsp_`), link rows with
   the table's default dates (microseconds). **Neither id is checked**: `sc_nope` makes a link.
4. `createProductVariantsWorkflow`: `product_variant` (`variant_rank` 0, `manage_inventory` true
   and `allow_backorder` false by default) with `product_variant_option` rows; for each variant
   that manages inventory and names no `inventory_items`, an `inventory_item` built by
   `createDefaultInventoryItem` (`sku`, `title` and `description` = the variant's title,
   `requires_shipping` true, the rest null) and a `product_variant_inventory_item` link
   (`required_quantity` 1); a `price_set` per variant with its `price` rows (`title` null,
   `rules_count` 0, `raw_amount` `{"value": String(amount), "precision": 20}`), and the
   `product_variant_price_set` link. A currency code is stored in lower case (`EUR` → `eur`).
   A variant SKU taken: `400 Product variant with sku: x, already exists.`
5. Errors seen: no options `400 Product options are not provided for: [title].`; a variant
   naming an unknown value `400 Option value X does not exist for option Size`; a variant
   missing an option `500 unknown_error`; two variants with the same values `400 Variant (...)
   with provided options already exists.` A product without variants is created (no variant
   events).

Events (all in one group; the scenario log compares them sorted):
- product module, one per row: `product.product.created`, `product.product-option.created`,
  `product.product-option-value.created`, `product.product-product-option.created`,
  `product.product-product-option-value.created`, `product.product-variant.created`;
- inventory module `inventory.inventory-item.created` and the workflow's `inventory-item.created`;
- pricing module `pricing.price-set.created`, `pricing.price.created`, one per row;
- links: **one event per link step**, `LinkProductSalesChannel.attached` (source
  `ProductProductSalesChannelSalesChannelLink`), `LinkProductShippingProfile.attached`
  (`ProductProductFulfillmentShippingProfileLink`), `LinkProductVariantInventoryItem.attached`
  (`ProductVariantInventoryInventoryItemLink`), `LinkProductVariantPriceSet.attached`
  (`ProductVariantPricingPriceSetLink`). `moduleEventBuilderFactory` writes `{ id }` for one row
  and `{ id: [ids in creation order] }` for several. Internal (module) priority.
- workflow: `product-variant.created` per variant, `product.created`.

The answer is `refetchEntity` of the product with the request's fields (`retrieveProductQuery
Config`), through `remapKeysForProduct` / `remapProductResponse`: the same as `GET
/admin/products/:id`, which `products.rs` already answers.

A quirk of Medusa's own: a product's options are read in the order of their
`product_product_option` pivot ids, and the pivots of one creation are made in one millisecond,
so the order of two or more options in the answer (and in every later read) is random, on Medusa
as on this port. The scenario therefore creates products with one option (several values and
variants, which keep their insertion order); several options were compared by hand on a lab copy
(same rows and events, options in either order).

## Updating

- `POST /admin/products/:id` with `title`, `subtitle`, `description`, `status`: the product row
  only (`updated_at`), `product.product.updated` and `product.updated`; the handle stays (update
  normalization does not regenerate it). An unknown id: `404 Product with id "x" not found`.
  `options` in the body: 400 (removed in 2.16).
- `POST /admin/products/:id/variants/:variant_id` with `title`: the variant row,
  `product.product-variant.updated`, `product-variant.updated`; the answer is the **product**.

## Left to Medusa

Deleting products (it cascades to variants, options, values, pivots, price sets and prices, with
`product-option.deleted` but no module event for the options or values, and dismisses links),
deleting and adding variants, the option routes, categories, images, tags, type, collection,
metadata, dimensions, codes, inventory items named by the variant, price rules and quantities,
`additional_data`, non-ASCII titles that make a handle (`Café Größe` → `café-grösse`, Unicode
case rules), and every error above.

## A checker fix

`tools/scenario_diff.py` numbered the ids that only appear in changed rows by sorting rows with
every id blanked. Two link rows of one request (two `product_variant_price_set` rows) then sort
by their own ULIDs, made in one millisecond in no stable order, on both sides: the numbering
differed between runs although the rows pointed at the same variants and price sets. Rows now sort
with the ids already numbered written as their numbers (`Normalizer.sort_key`), so they sort by
what they point at.
