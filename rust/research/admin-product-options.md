# Admin product options, adding and deleting variants

Read from Medusa 2.23.1's code and checked on a plain Medusa (a lab copy of the fixture, every row
and event logged after each request; then `scenarios/admin-product-options.json` and the cases of
`zzzzzzz-admin-product-options.jsonl`). Ported in `rust/app/src/admin_catalog/product_options.rs`
and `variant_writes.rs`; the variant writing shared with the product creation is
`product_writes::write_variants`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/product-options/` (`route.js`, `[id]/route.js`, `[id]/values/route.js`,
  `[id]/values/[value_id]/route.js`, `validators.js`, `query-config.js`, `middlewares.js`)
- `medusa/dist/api/admin/products/[id]/options/route.js`, `[id]/variants/route.js`,
  `[id]/variants/[variant_id]/route.js`, `query-config.js` (`listOptionConfig`)
- `core-flows/dist/product/workflows/` (`create-|update-|delete-product-options.js`,
  `update-|delete-product-option-values.js`, `create-product-variants.js`,
  `delete-product-variants.js`), `core-flows/dist/inventory/workflows/delete-inventory-items.js`
- `product/dist/services/product-module-service.js` (`createOptions_`, `updateProductOptions`,
  `updateOptions_`, `softDeleteProductOptions_`, `softDeleteProductOptionValues_`,
  `createVariants_`, `assignOptionsToVariants`, `checkIfVariantWithOptionsAlreadyExists`,
  `loadOptionsAndValuesByProductId_`), `product/dist/repositories/product.js`
  (`canDeleteProductOption`)

## Reads

- `GET /admin/product-options` (`query.graph`, limit 20) and `/:id`: defaults `id`, `title`,
  `is_exclusive`, `values.*`, `products.*`, dates, `metadata`. An unknown id answers `200 {}`.
  Products picked field by field under an option carry their `id` after the fields asked for
  (the many-to-many relation is joined by key); values (one-to-many) do not.
- `GET /admin/product-options/:id/values` (limit 20): the option's live values; an unknown option
  gives an empty page. `/:id/values/:value_id`: `404 Product option value with id "<v>" was not
  found for option with id "<o>"` when the value is not a live value of that option.
- `GET /admin/products/:id/options` (`refetchEntities` with `products: { id }`, limit 50, defaults
  `id`, `title`).
- All ordered by `id`. Filters, `q`, `order` and relations deeper than one level go to Medusa.

## Option writes

- Create (`createProductOptionsWorkflow`): `is_exclusive` false unless given (a product creation
  sets true); values in body order with `rank` from `ranks` (null otherwise); a rank naming no
  value is a 400. A title a live **global** option has is refused by the unique index
  `IDX_product_option_global_title_unique` (forwarded). Events: `product-option.created`,
  `product.product-option.created`, one `product.product-option-value.created` per value. The
  values' ORM dates can be a millisecond after the option's.
- Update (`updateProductOptionsWorkflow`), `title` and `is_exclusive`: the option row only,
  `product-option.updated` and `product.product-option.updated`. Global to exclusive: `400 Cannot
  change product option: <id> from global to exclusive.` (forwarded). `values` on an update goes
  through `upsertWithReplace`: new value rows take the column defaults (microsecond dates), kept
  ones are rewritten, removed ones deleted with module events; left to Medusa, as are `ranks` and
  `metadata`.
- Delete (`deleteProductOptionsWorkflow`): refused (400) while a live product has a live pivot to
  it. The soft delete cascades to **every** value of the option, already deleted ones too, which
  get the option's `deleted_at` (their own is overwritten) and a new `updated_at`. Events:
  `product-option.deleted`, `product.product-option.deleted`, nothing for the values. Ported only
  for options no pivot ever pointed at (the pivots' own soft delete is not ported).
- Value update: `product-option-value.updated`, `product.product-option-value.updated`. A value the
  option already has (unique index) is forwarded.
- Value delete: refused (400) while a pivot of a product holds it; the soft delete goes through the
  base service, which emits **no module event**: only `product-option-value.deleted`.

## Adding a variant

`POST /admin/products/:id/variants` runs `createProductVariantsWorkflow` for one variant, the same
steps as a product creation's variants (rows and events of `admin-product-writes.md`, step 4),
then answers the product. The variant gets `variant_rank` 0 whatever the product has. The options
are the product's (through live pivots) and a value must be one the product's pivot allows
(`resolveAllowedOptionValues`). Errors left to Medusa: an option missing (`Product has N option
values but there were M provided...`), an unknown value, a combination a live variant already has
(`Variant (<title>) with provided options already exists.`), a SKU taken. A variant naming **no**
option at all is created by Medusa without option rows (not ported).

## Deleting a variant

`DELETE /admin/products/:id/variants/:variant_id`: a variant of another product is a 404; an
unknown one runs the workflow on nothing. `deleteProductVariantsWorkflow`:
1. `removeRemoteLinkStep` on the variant: its inventory and price set link rows are soft deleted
   (`LinkProductVariantInventoryItem.detached`, `LinkProductVariantPriceSet.detached`), and the
   price set link's cascade soft deletes the price set and its prices (the prices take the set's
   `deleted_at`): `pricing.price-set.deleted`, `pricing.price.deleted`.
2. `deleteInventoryItemWorkflow` for the items only this variant uses, when it manages inventory:
   refused while reserved; soft delete, `inventory.inventory-item.deleted`,
   `inventory-item.deleted`.
3. The variant's soft delete, `product.product-variant.deleted`, `product-variant.deleted`. Its
   `product_variant_option` rows stay.

The answer is `{ id, object: "variant", deleted: true, parent }`, `parent` the product read with
the request's fields. Ported only for a variant with one live price set without rules or price
list prices, at most one inventory item that no other variant uses and that has no level or
reservation, no images and no soft deleted link row.

## Linking an inventory item to a variant

`POST /admin/products/:id/variants/:variant_id/inventory-items` (`{ inventory_item_id,
required_quantity }`) runs `createLinksWorkflow`: one `product_variant_inventory_item` row (the
table's default dates) and `LinkProductVariantInventoryItem.attached`, then answers the variant as
`refetchVariant` reads it (the same as `GET /admin/products/:id/variants/:variant_id`). The route
checks neither the product in the path nor that the variant or the item exist: for an unknown
variant Medusa still writes a link row and answers `200 {}` (a recorded case). Ported only for a
live variant of that product and a live item never linked to it, with a whole quantity of at least
1. Updating (`updateLinksWorkflow`) and dismissing the link (`dismissLinksWorkflow`, whose answer's
`id` is the workflow's result) stay Medusa's.

## Left to Medusa

Deleting products (it touches already deleted variants: `product.product-variant.updated` for a
deleted variant, and deletes price sets without pricing events), the batch routes
(`/admin/products/batch`, `/:id/variants/batch`, `/:id/options/batch`,
`/:id/variants/inventory-items/batch`), updating or dismissing a variant's inventory item link, the image routes, import and export.
