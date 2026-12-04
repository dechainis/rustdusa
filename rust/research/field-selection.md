# Field selection

How Medusa turns `fields` into what an answer carries. Read from Medusa 2.23.1's code; ported in
`rust/app/src/fields.rs` and tested on 510 cases produced by that code
(`reference/src/scripts/dump-fields-golden.js`).

Sources (under `node_modules/@medusajs/`):
- `framework/dist/http/utils/field-filtering/field-parser.js`: `FieldParser.parse`
- `framework/dist/http/utils/field-filtering/field-validator.js`: `AllowedFieldFilter`
- `framework/dist/http/utils/get-query-config.js`: `prepareListQuery`
- `utils/dist/common/remote-query-object-from-string.js`: the field tree
- `query/dist/joiner/execute.js`: `filterFields`

Facts:
- A field with no modifier (`+`, a space, `-`, a leading `*`, a trailing `.*`) replaces the
  defaults; otherwise the request edits them. `+` arrives as a space after URL decoding.
- `-x` removes `x` and everything under `x.`. `id` is always added when `fields` is given.
- `*x` and `x.*` are star fields: taken out of the list and appended as `x.*`, after the plain
  fields, in the order they were met.
- With an `allowed` list, a field not in it is dropped silently; it is not an error.
- The tree is built in list order: a relation is created where its first field appears.

Traps:
- `replace(/(^\*|\.\*$)/, "")` has no `g` flag: only the first match is removed.
- A route may change the list after this (`normalizeDataForContext` adds
  `variants.calculated_price.*` when a region is given; `prepareInventoryQuantityFields` swaps
  `variants.inventory_quantity` for `variants.id` and `variants.manage_inventory`, appended last).
