# List filters

How Medusa 2.23.1 turns a list route's query string into SQL, read from its code; ported in
`rust/app/src/query_filters.rs` and used by the admin and store lists that took only `fields`,
`limit` and `offset` before.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/loaders/api.js`: `req.query = qs.parse(query, { arrayLimit: Infinity })`.
- `medusa/dist/api/utils/validators.js`: `createFindParams`, `createOperatorMap`.
- `framework/dist/http/utils/get-query-config.js`: `prepareListQuery` (pagination, order,
  `withDeleted`).
- `utils/dist/modules-sdk/medusa-internal-service.js`: `applyDefaultOrdering`,
  `applyFreeTextSearchFilter`.
- `utils/dist/dal/mikro-orm/mikro-orm-free-text-search-filter.js`: the `q` filter.
- each route's `validators.js`, `middlewares.js` and `route.js`.

Facts:
- `qs` makes a repeated key or `key[]` an array and `key[$op]` an object; Medusa validates the
  result with zod, strictly (an unknown key is a 400).
- `limit` and `offset` go through `parseInt` and `z.number()`: `limit=0` is valid and answers no
  rows, with the count (seen on customers, locales, variants, rule values).
- A filter value is a string (`=`), an array (`in`), or operators (`$eq`, `$ne`, `$in`, `$nin`,
  `$like`, `$ilike`, `$gt`, `$gte`, `$lt`, `$lte`; `$re`, `$contains` exist too). Every key is
  joined with `and`.
- `order` given: `ORDER BY <column> <dir>` and nothing else; not given: the primary key ascending
  (`applyDefaultOrdering`, which also orders the rows of `query.graph` without pagination, as the
  order line items route reads them).
- `q`: the value split on white space; every token must match one searchable column
  (`ilike '%token%'`; a non-text column is cast to text) of the entity or of a searchable relation
  (joined). An empty `q`, or an entity with nothing searchable, filters nothing.
- `with_deleted` is only honored by routes that pass `req.queryConfig.withDeleted`; most pass only
  `req.queryConfig.pagination`, so it is validated (`true`/`false`) and ignored.
- `fields=*` becomes the field `.*`, an expand named "" that the planner keeps on the root's own
  service (`query/dist/joiner/compile.js`): the answer has the root's fields and nothing more.
- Enum columns (`order.status`, `return.status`, `order_claim.type`, `order_claim_item.reason`)
  are Postgres enums: the driver sends values untyped; here they are cast to the enum.
- The store shipping options list config has no defaults: without `fields` the route passes none
  to the workflow, `fields=+metadata` passes `["metadata", "id"]`, which go before the workflow's
  own fields. `limit`/`offset` are validated and unused.
- `/store/products/:id` validates with the list's params and a non-list config: `limit` and
  `offset` are checked and unused.
- The rule value options route ignores `fields`, renames a truthy `value` to the source's value
  column and passes `q` to the source entity.

Left to Medusa: searchable relations (orders, draft orders, products, variants), filters through
links or relations (`groups`, `tag_id`, `sales_channel_id` of orders...), `$and`/`$or`, `$re`,
`$contains`, `order` on a relation, a `json` or numeric column, or with repeated values (their
order is the plan's), and `with_deleted` where the route honors it.
