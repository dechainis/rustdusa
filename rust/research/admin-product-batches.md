# Admin products: deletes, batches, variant inventory links, variant images

Read from Medusa 2.23.1's code and checked on a plain Medusa (a lab copy of the fixture, every row
and every published event logged after each request; then `scenarios/admin-product-batches.json`
and the cases of `zzzzzzzz-admin-products.jsonl`). Ported in
`rust/app/src/admin_catalog/product_batches.rs`, reusing `product_writes.rs` (creation, the
product row's update) and `variant_writes.rs` (`prepare_variant`, `delete_variant_rows`).

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/products/` (`[id]/route.js`, `batch/route.js`, `[id]/variants/batch/`,
  `[id]/variants/inventory-items/batch/`, `[id]/variants/[variant_id]/inventory-items/
  [inventory_item_id]/`, `[id]/images/[image_id]/variants/batch/`,
  `[id]/variants/[variant_id]/images/batch/`, `helpers.js`, `validators.js`, `middlewares.js`)
- `core-flows/dist/product/workflows/` (`delete-products.js`, `batch-products.js`,
  `batch-product-variants.js`, `delete-product-variants.js`, `batch-image-variants.js`,
  `batch-variant-images.js`, `create-and-link-product-options-to-product.js`),
  `core-flows/dist/product/steps/` (`delete-products.js`, `add-image-to-variants.js`, ...)
- `core-flows/dist/common/workflows/` (`update-links.js`, `dismiss-links.js`, `batch-links.js`)
  and `steps/` (`update-remote-links.js`, `dismiss-remote-links.js`, `create-remote-links.js`)
- `link-modules/dist/services/link-module-service.js`, `link.js`, `repositories/link.js`
- `product/dist/models/product.js` (`cascades: delete variants, images; detach options`),
  `product/dist/services/product-module-service.js` (`softDeleteProductOptions_`,
  `addImageToVariant_`, `removeImageFromVariant_`)

## A note on the lab

`tools/db.py dump` lists events as a set: an event identical to an earlier one (the same name and
id, `product.updated` twice for one product) disappears from a diff of two dumps. The lab here
read the event log's new lines instead; several conclusions of a first pass were wrong because of
it (the option batch's `product.updated`, the deleted variant's `updated` event).

## Variant inventory item links

- `POST .../variants/:variant_id/inventory-items/:inventory_item_id` (`updateLinksWorkflow`):
  `link.list` must find the link (a dismissed one does not count), else `404 Could not find all
  existing links from data`, written before anything. Then `link.create`, which is an **upsert**
  (`upsertMany` on the primary key `(variant_id, inventory_item_id)`): the repository gives every
  row a **new `pvitem_` id** and `deleted_at: null`; `created_at` and `updated_at` stay. One
  `LinkProductVariantInventoryItem.attached` with the new id. The answer is `refetchVariant`
  (the variant read with `retrieveVariantConfig`). The product in the path is not looked at (an
  unknown product id answers the same).
- `DELETE` of the same path (`dismissLinksWorkflow`): soft deletes the live link (`updated_at` =
  `deleted_at`, ORM time) with `...detached`; a dismissed or missing link writes nothing and
  publishes nothing. The answer's `id` is the workflow's input, the object
  `{ product: { variant_id }, inventory: { inventory_item_id } }`; `parent` is `refetchVariant`,
  absent (undefined) when the variant does not exist.
- `required_quantity` is `z.number()` on a `numeric` column: fractions, zero and negatives are
  stored as sent. Ported: whole numbers from 0.
- `POST .../variants/inventory-items/batch` (`batchLinksWorkflow`): three steps in parallel.
  `create` is the same upsert (a new link takes the table's default dates; an existing one, live or
  dismissed, gets a new id, `deleted_at` cleared, its dates kept); neither the variant nor the item
  is checked (`variant_nope` gets a link row). `update` needs every link live (else the 404, and the
  parallel steps are compensated). `delete` dismisses. One event per step, `{ id }` or `{ id: [...] }`:
  creations and updates in input order (the event carries the input objects), dismissals in the
  order the soft delete returns the rows (physical order: more than one live dismissal goes to
  Medusa). The answer echoes the input as `buildBatchVariantInventoryData` built it.

## Variant batches

`batchProductVariantsWorkflow` runs `createProductVariantsWorkflow`, `updateProductVariantsWorkflow`
and `deleteProductVariantsWorkflow` in parallel, each with its list; empty lists publish nothing.
Each does what its own route does (`admin-product-options.md`), with the `product_id` of the path
set on creations and updates. A delete of an id that is no live variant only publishes
`product-variant.deleted`. A delete does not check the product: a variant of another product
would be deleted (left to Medusa). The answer reads the created and updated variants with
`retrieveVariantConfig` (`refetchBatchVariants`, filtered by id: several are left to Medusa) and
writes `deleted: { ids, object: "variant", deleted: true }`. An update of an unknown variant is
`400 Cannot update non-existing variants with ids: ...`.

## Product batches

`batchProductsWorkflow`: `createProductsWorkflow`, `updateProductsWorkflow` (after
`processProductOptionsForImportStep`) and `deleteProductsWorkflow`, each behind a `when`. A
creation is exactly `POST /admin/products`. An update through the batch passes a **list** of
products to the product module: the row and its `updated_at` change, and only the workflow's
`product.updated` is published (no `product.product.updated`, which `POST /admin/products/:id`,
a selector update, does publish).

## Deleting a product

`deleteProductsWorkflow`, in order:
1. a graph query of the product's live variants, their inventory items and the items' variants,
   and its options;
2. `deleteInventoryItemWorkflow` for the items whose every variant is being deleted, of variants
   that manage inventory (`inventory.inventory-item.deleted`, `inventory-item.deleted`); a
   variant that does not manage inventory keeps its item;
3. in parallel, `removeRemoteLinkStep` on the variants and the product (variant inventory and
   price set links, the product's sales channel and shipping profile links: `...detached`, the
   price set cascade with `pricing.price-set.deleted` / `pricing.price.deleted`) and
   `softDeleteProducts` (the product, its variants and images through the model's cascade:
   `product.product.deleted`, `product.product-variant.deleted`, `product.product-image.deleted`);
   **already deleted variants are rewritten** (new `updated_at` and `deleted_at`) and get
   `product.product-variant.updated`;
4. `deleteProductOptionsWorkflow` on the product's exclusive options: the pivots
   (`product_product_option`, `_value`), the option and all its values soft deleted, only the
   workflow's `product-option.deleted`. Options shared with other products are not touched, nor
   their pivots to this product (the model's `detach` does not write them);
5. `product.deleted`.

The answer is `{ id, object: "product", deleted: true }`. An unknown or already deleted product
writes nothing and still publishes `product.deleted`. Link steps publish one event per step for
all their rows, in the order the soft delete returns them: a product with several live variants
(two price set links in one event) or several sales channels goes to Medusa. Tags, categories,
soft deleted images, links or pivots, and variant image pivots are left to Medusa too (not
checked).

## Variant images

- `POST /admin/products/:id/images/:image_id/variants/batch` (`batchImageVariantsWorkflow`):
  `addImageToVariant` inserts `product_variant_product_image` rows (`pvpi_`, ORM dates, no module
  event, no uniqueness: adding a pair twice makes two rows), `removeImageFromVariant` hard deletes
  every row of each pair (none is fine). When something is removed, variants whose `thumbnail` is
  the image's URL get it cleared (`updateProductVariantsStep`: left to Medusa, Rust only answers
  removals from variants without a thumbnail). Then `product-variant.updated` per distinct
  variant (added first). Answered `{ added, removed }`, the lists as sent.
- `POST /admin/products/:id/variants/:variant_id/images/batch` (`batchVariantImagesWorkflow`): the
  same with images for one variant, one `product-variant.updated` when either list is non-empty.
- Neither checks that the variant and the image belong to the product in the path (a TODO in the
  module); Rust only answers for live variants and images of that product.

## A product's options

`POST /admin/products/:id/options/batch` (`createAndLinkProductOptionsToProductWorkflow`,
`setProductProductOptionsWorkflow`): an `add` object creates a **global** option
(`createProductOptionsStep`: `is_exclusive` false, `product.product-option.created`, one
`product.product-option-value.created` per value, no workflow event); an option (created or named
by id) is linked with every live value (`addProductOptionToProduct_`: the `product_product_option`
and `_value` pivots, ORM dates, their module `...created` events); a `remove` hard deletes the
pivots (module `...deleted` events), first stripping the option's values from the product's
variants (`detachOptionFromVariants_`) and soft deleting an exclusive option left orphaned. The
workflow always publishes `product.updated`; the answer is the product (`query.graph`, the same
read as `GET /admin/products/:id`). An option already linked to the product is `400 Product
options are already linked to products`. Ported: one option to add (new, or global by id) and
one global option to remove that no variant of the product uses. Left to Medusa: several entries
per list (pivots of one millisecond read back in no stable order), `{ id, value_ids }`, `update`,
exclusive options, empty bodies. Import and export stay Medusa's.
