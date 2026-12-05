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

Across modules (seen on the cart; `query/dist/joiner/compile.js` and `execute.js`):
- A relation to an entity of another module goes through a link: a foreign key on the entity
  (`cart.customer_id`) or a link table (`cart_promotion`). Both are in the dumped model.
- The planner adds the keys a link needs: the foreign key to the fields of the level that holds
  it, and the target's key to the level it leads to, after the fields asked for.
- A level writes its own relations first, then the links by foreign key, then the ones through
  a link table, each group in field order. A link that leads nowhere is left out (no key at
  all), where an own to-one relation would be `null`.
- A level named only on the way to a relation (`items.product.title` with no field of `items`)
  has no field of its own: just those keys and the relations.
- Each link is a separate call to the target module, with a fresh identity map: a variant read
  through `items.variant` shows its product as `{ "id" }` even when `items.product` loaded it.
- A key kept beside a relation without being stored itself (`cart.shipping_address_id`) is only
  written when it has a value.
- A one-to-one relation owned by the other side (`payment_session.payment`) shows in a `*` level
  as `{ "id" }` when the other row exists, `null` otherwise.
- Big number columns read through a getter (`amount`, `unit_price`) come last in a `*` level,
  after the collections.
- A cart's shipping methods always carry `id`, like a product's variants; the cause was not
  found in the source, so it is a list in `graph.rs` (`ALWAYS_KEYED`).

Traps:
- `product_type.metadata` is `json`, not `jsonb`: its key order is the stored text's.
- Variants picked field by field still carry `id`; other relations do not.
- Rows without ORDER BY come in the plan's order: the statements are written as the ORM writes
  them (keys inlined, the root's pivot queries joined to the root and its to-one relations).

## A null one-to-one left out

An owned one-to-one whose foreign key is not a stored property (`Cart.billing_address`,
`billing_address_id` with `persist: false`) is left out of the answer when it points at nothing,
if the level asks for it only as `*billing_address` and does not select the key. Asking for one
of its fields (`billing_address.id`) or for `billing_address_id`, or a star root, gives `null`; a
many-to-one (`Product.collection`) always gives `null`. Seen on Medusa 2.23.1 (120 field shapes
over every cart of the cases database, identical); `omitted_when_null` in `graph.rs`.
