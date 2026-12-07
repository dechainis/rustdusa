# Admin catalog writes in depth (batch 9)

What `POST /admin/products`, `POST /admin/products/:id` and
`POST /admin/products/:id/variants/:variant_id` write past the simple product of
`admin-product-writes.md`, read from Medusa 2.23.1's code and checked on a plain Medusa (a lab
copy of the fixture, every changed row and every event logged after each request; then
`scenarios/catalog-writes-depth.json` and the cases of `zzzzzzzzzzz-catalog.jsonl`). Ported in
`rust/app/src/admin_catalog/product_depth.rs`.

Sources (under `node_modules/@medusajs/`): `medusa/dist/api/admin/products/validators.js`
(`CreateProduct`, `UpdateProduct`, `CreateProductVariant`, `UpdateProductVariant`),
`core-flows/dist/product/workflows/{create-products,update-products,update-product-variants}.js`,
`core-flows/dist/product/steps/{create-product-variants-default-inventory,dismiss-product-variants-inventory}.js`,
`core-flows/dist/product/utils/create-default-inventory-item.js`,
`product/dist/services/product-module-service.js` (`createProducts_`, `updateProducts_`,
`normalizeCreateProductInput`, `normalizeUpdateProductInput`),
`product/dist/repositories/product.js` (`deepUpdate`), `utils/dist/common/merge-metadata.js`,
`utils/dist/modules-sdk/medusa-internal-service.js` (the update's `mergeMetadata`),
`link-modules/dist/services/link-module-service.js`.

## Creating

- Product columns: `thumbnail`, `is_giftcard`, `discountable`, `external_id`, `type_id`,
  `collection_id`, `weight`/`length`/`height`/`width` (`real`), `hs_code`, `mid_code`,
  `origin_country`, `material`, `metadata` (stored as given, `{}` included).
  `normalizeUpdateProductInput`: `is_giftcard: true` forces `discountable: false`.
  `normalizeCreateProductInput`: no thumbnail (missing, `null` or `""`) and images → the first
  image's URL; images ranked by position.
- Images: `image` rows (`img_`, `rank`, the product's dates), `product.product-image.created` each.
- Tags: `createProducts_` lists the tags (`Tag with id x not found` otherwise) and attaches the
  **entities**; on flush the ORM rewrites the ones whose `metadata` is not null (`updated_at`,
  `product.product-tag.updated`). The fixture's `cotton` tag shows it. Pivot `product_tags`.
- Categories go by id (`product.categories = ids`): pivot `product_category_product`, nothing
  rewritten.
- Variant columns: `ean`, `upc`, `barcode` (unique among live variants), `hs_code`, `mid_code`,
  `origin_country`, `material`, dimensions, `metadata`, `variant_rank` (kept as given).
  `createDefaultInventoryItem` copies `sku`, `origin_country`, `mid_code`, `material`, the four
  dimensions (`integer` columns on the item) and `hs_code`, with `title` and `description` the
  variant's title.

## Updating a product (`updateProductsWorkflow` with a selector)

- Columns as above plus `handle`. `metadata`: `isPresent` (a non-empty object) → `mergeMetadata`
  (shallow; a key set to `""` is removed); `null` clears it; `{}` was not checked (forwarded).
  Only a changed column writes the row (`updated_at`) and `product.product.updated`;
  `product.updated` always.
- `tags`/`categories`: `deepUpdate` loads the product with the relation, then assigns ids. The
  pivots are replaced; the product row is not written. Rows loaded **before** the update (the
  product's current tags or categories) whose metadata is not null are rewritten by the ORM
  (kept or removed alike: `updated_at`, `product.product-tag.updated` /
  `product.product-category.updated`); added ones are references and are not touched. Seen:
  adding `cotton` touches nothing, keeping or removing it rewrites it; same with the `apparel`
  category. A list equal to the current one (no metadata) only publishes `product.updated`.
- `sales_channels` (`[]` too) and `shipping_profile_id`: `dismissRemoteLinkStep` of the
  product's live links (`deleted_at = updated_at = now`, one `Link...detached` with their ids),
  then `createRemoteLinkStep` of the new pairs: the link module's upsert on the table's primary
  key `(product_id, <other>_id)`, which writes a new `id` and clears `deleted_at` on an existing
  row (live or dismissed; its dates are kept) or inserts one; one `Link...attached`. `null` as the
  shipping profile only dismisses.
- `images`: ranked by position; a listed image (by `id`) is rewritten when its URL or rank
  changes (`product.product-image.updated`), an image without `id` is created
  (`product.product-image.created`), an unlisted one is **hard deleted**
  (`product.product-image.deleted`). The thumbnail is not touched.
- Unknown `type_id` or tag: 404 (left to Medusa).

## Updating a variant (`updateProductVariantsWorkflow`, selector `{ id, product_id }`)

- Columns (`metadata` merged as above) and the variant's `updated_at`, written even when the body
  has only `prices`; `product.product-variant.updated` and `product-variant.updated`.
- `manage_inventory: false` → `dismissProductVariantsInventoryStep` (the variant's live links
  soft deleted, `LinkProductVariantInventoryItem.detached`); `true` → for a variant without a
  live link, a default inventory item from the updated variant (only the module's
  `inventory.inventory-item.created`, no workflow event) and its link (`required_quantity` 1).
- `prices` → `updatePriceSetsStep` on the variant's price set: a price named by `id` is updated
  in place (`amount`, `raw_amount`, `currency_code` if given; `pricing.price.updated`), a price
  without `id` is created (`pricing.price.created`), and every price of the set not named is
  **hard deleted** (`pricing.price.deleted`): `[{ currency_code: "eur", amount: 12 }]` on a set
  holding a eur price deletes it and creates a new one.

## Left to Medusa

Fractional dimensions (the item's integer columns, a `real`'s text), an update that changes
nothing, more than one loaded tag or category with metadata (the ORM's event order), an unchanged
list holding one, link dismissals of other than exactly one live link, images with metadata or
variant images, nested `variants` and `option_ids`, a variant's `options` or `variant_rank` on
update, price sets with rules, quantities or price list prices, several prices updated or deleted
at once, a price named by id that does not change.
