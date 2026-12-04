# How an answer is written

What decides the keys of an object and their order. Observed on a plain Medusa 2.23.1 and
confirmed in the sources; ported in `rust/app/src/graph.rs`, checked by
`tools/compare_reads.py scenarios/reads-store.txt`.

Sources (under `node_modules/@medusajs/`):
- `query/dist/joiner/execute.js`: `filterFields` (explicit fields, then `Object.keys(expands)`)
- `utils/dist/dal/mikro-orm/mikro-orm-serializer.js`: the serializer of a `*` level
- the product module, `product/dist/services/product-module-service.js`:
  `assignImagesToVariants`, `filterOptionValues`
- the model itself, dumped to `rust/app/medusa-model.json`

Facts:
- A level with explicit fields: those fields in list order, then the relations in the order they
  first appear in the field list. Relations whose subtree reaches another module (a variant's
  `calculated_price`) come before the others.
- A level with `*`: every persisted column and foreign key in the entity's definition order,
  with to-one relations in their place; then the collections asked for, in definition order;
  then what another module or the route adds.
- A to-one relation in a `*` level shows even when nobody asked for it: `null` without a foreign
  key, the row when the request loaded it elsewhere (identity map), `{ "id" }` otherwise. A
  reference to the kind of entity the level hangs from is left out, even when asked for.
- To-many relations are loaded by a second query, `where fk in (...)`, with no ORDER BY unless
  the pivot has an `id` (`fixed_order`) or the module adds one (a product's images by `rank`).
- Dates are `Date.toISOString()`. `jsonb` goes through `JSON.parse`, so `1.0` is `1`.

Traps:
- `product_type.metadata` is `json`, not `jsonb`: its key order is the stored text's.
- Variants picked field by field still carry `id`; other relations do not.
- Rows without ORDER BY come in the plan's order: the statements are written as the ORM writes
  them (keys inlined, the root's pivot queries joined to the root and its to-one relations).
