# Admin catalog in depth (batch 8)

Read from Medusa 2.23.1's code, then checked on a plain Medusa (a lab copy of the fixture with
`log_statement = 'all'` on that database only, every statement and changed row logged after each
request), the recorded cases of `zzzzzzzzzz-catalog.jsonl` and `scenarios/admin-catalog-depth.json`.
Ported in `rust/app/src/admin_catalog/` and `rust/app/src/store/categories.rs`.

Sources (under `node_modules/@medusajs/`): `medusa/dist/api/admin/{product-tags,product-types,
collections,product-categories,product-options,products}/` (routes, `validators.js`,
`middlewares.js`), `core-flows/dist/product/{steps,workflows}/`, `core-flows/dist/product-category/`,
`product/dist/services/product-module-service.js`, `product/dist/repositories/product-category.js`,
`product/dist/repositories/product.js` (`canDeleteProductOption`),
`product/dist/utils/resolve-allowed-option-values.js`, `utils/dist/dal/mikro-orm/db-error-mapper.js`,
`utils/dist/common/{to-kebab-case,validate-handle}.js`.

## The category read that writes

`GET /store/product-categories` and `/admin/product-categories` (list and `/:id`) with `fields`
that replace the defaults (the category is loaded partially) and ask for both `*parent_category`
and `*category_children`:

- the SQL log shows, between the joined select of the page with its parents and the select of the
  children, `update "product_category" set "parent_category_id" = <the value it has>,
  "updated_at" = <now> where "id" = ...` (a `case when` batch for several rows): MikroORM's flush
  of the page's entities, which it finds dirty after merging the partially loaded rows;
- only the page's rows are written (with `limit=1` one row; a retrieve writes its category, not
  its parent; parents and children outside the page are not written); no event;
- each row gets its own `updated_at` (JavaScript dates, the same millisecond or the next);
- the answer carries the new `updated_at` (`fields=name,updated_at,...` shows it);
- not with the defaults kept (`fields=*parent_category,*category_children`), nor with only the
  parent (`fields=name,*parent_category`), nor with the parent picked field by field.

rustdusa writes the page's `updated_at` (one timestamp, milliseconds), then reads
(`store::categories::writes_on_read`, `touch`).

## Refusals Medusa answers (now answered here)

- Unique indexes (`dbErrorMapper`): `400 <Table> with <column>: <value>, already exists.`, the table
  name with spaces and its first letter upper case, the value as Postgres's detail writes it and
  Medusa splits it back (`(`, `)` and `,` would cut it, `t`/`f` become `true`/`false`: forwarded).
  Tags and types on `value`, collections and categories on `handle`, global options on `title`,
  products on `handle`, variants on `sku`.
- Update of an id that is not live: tags `Product tag with id "<id>" not found`, types `Product
  type with id ...`, collections `Collection with id ...` (the route's `refetchEntity` first), options
  `Product option with id "<id>" not found` (`updateProductOptionsStep`), products `Product with id
  "<id>" not found`; a category update answers `200 {}` with no event (the workflow's selector
  finds nothing, the read finds nothing).
- Delete of an id with no row: tags, types, collections and options answer `200 { id, object,
  deleted: true }` and publish only the workflow's event (`product-tag.deleted`...); a category is
  `404 ProductCategory with id: <id> was not found`, one with live children `400 not_allowed
  Deleting ProductCategory (<id>) with category children is not allowed`.
- Options: `Value "<v>" is assigned a rank but is not defined in the list of values.` (checked before
  the title's unique index; `Object.keys` order, so keys that look like array indexes are
  forwarded); `Cannot delete product options that are associated with products.` (a live pivot of a
  live product); `Cannot delete product option values that are associated with products.` (a live
  `product_product_option_value` row); a value that is not the option's live value: the route's 404.
- Collections: `POST /:id/products` with ids to add or remove retrieves the collection first:
  `404 ProductCollection with id: <id> was not found`.
- Categories: a parent that is not live is `500 {"type": "invalid_argument", "message": "Parent
  category with id: '<id>' does not exist"}` (checked before the handle's index); `POST
  /:id/products` on a category that is not live writes nothing when no live product is named,
  publishes `product.updated` per id and answers `{}`; a product already in the category keeps its
  rows and gets its event.
- Products (`createProductsWorkflow`): no options `Product options are not provided for:
  [<title>].` (the workflow's first step); an invalid handle given `Invalid product handle '<h>'.
  It must contain URL safe characters` (ASCII read as `isValidHandle`); a handle a live product
  has (`Product with handle: <h>, already exists.`). These write nothing. A variant missing an
  option (`Product "<title>" has variants with missing options: [...]`), a value its option does
  not have (`Option value <v> does not exist for option <o>`) and a SKU taken are refused **after**
  the product's new option and its values are written: on a plain Medusa those rows stay (no
  event) — a Medusa quirk, left to Medusa (forwarded).
A variant added to a product id with no row: `Product has 0 option values
  but there were <n> provided option values for the variant: <title>.`; one with the values of a
  live variant: `Variant (<title>) with provided options already exists.` (answered when exactly one
  live variant has them: the module's list has no ORDER BY).

## Category tree writes

- Create with a rank before the end: the live siblings from that rank on move down one
  (`rerankSiblingsAfterCreation`, their `updated_at` too).
- Update with a rank only (`rerankAllSiblings`): clamped to the live siblings' count minus one;
  moving down shifts `(old, new]` up one, moving up shifts `[new, old)` down one.
- Update with a new parent: the new parent must be live (else the 500 above); the rank is the one
  given clamped to the new siblings' count, or that count; siblings from it on move down; the old
  siblings after the old rank move up; `mpath` is the parent's and the id. A category with
  descendants (their paths would be rewritten) is forwarded.
- An update that changes nothing writes no row but publishes both events.

## Other

- `kebabCase` (collections and categories without a handle) for Latin letters below U+0250:
  JavaScript's `\s` there is the space and U+00A0, and Rust's lower case matches.
- Creates of tags, types, collections and options take `metadata` (a type's column is `json`:
  written as `JSON.stringify` writes it); a collection's and a category's `additional_data` is only
  for hooks.
- A new tag asked with `fields=*products` answers `products: []`.
- Admin reads of tags, types and collections accept any credential `authenticate` lets through
  (`auth_answers::verdict`): HS384/HS512 tokens, tokens without `exp`, a secret API key.
- Collections and types lists take their validators' filters (`id`, `value`/`title`/`handle`,
  `external_id`, dates, `q`); the admin categories list `is_active`, `is_internal` and one `handle`.
