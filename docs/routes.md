# Ported routes

Each route here was checked against responses recorded from Medusa 2.23.1 with
[rust-anything](https://github.com/erkamyaman/rust-anything) (`app record --http`, then
`app replay --build <rustdusa>`), on a sanitized copy of a real store. Behavior was read from
Medusa's source (`@medusajs/medusa/dist/api/store/...`) and from Postgres's statement log while
Medusa answered, not guessed.

## `GET /store/product-categories`, `GET /store/product-categories/:id`

Code: [`crates/rustdusa-server/src/store/categories.rs`](../crates/rustdusa-server/src/store/categories.rs).
Recorded cases: 14, all passing. Planting a wrong order for the children makes 5 of them fail,
which is how we know the check catches it.

**Answered in Rust when** the request has a live publishable key linked to a sales channel, no
`Origin`, `If-None-Match` or `x-medusa-locale` header, and only these query parameters, each once:

| Parameter | Accepted values |
| --- | --- |
| `fields` | absent, or the storefront's `*category_children, *parent_category, *parent_category.parent_category` |
| `limit` | digits, 1 to 1000 (default 50) |
| `offset` | digits (default 0) |
| `handle` | one non-empty value |
| `parent_category_id` | `null` (root categories) or one `pcat_…` id |

Only `fields` is accepted on `/:id`. Everything else is forwarded to Medusa: `q`, `order`,
`include_ancestors_tree`, `include_descendants_tree`, operators (`created_at[$gt]`), arrays,
`locale`, and malformed values, whose validation errors stay Medusa's.

**Medusa behavior kept on purpose:**

- Only `is_active = true` and `is_internal = false` categories are listed, ordered by `id`, then
  `rank`.
- The parent (`parent_category`) is joined with no `is_active`/`is_internal` filter, and nested
  with every column (`mpath`, `is_active`, `is_internal`, `deleted_at`).
- Children (`category_children`) come from a second query with **no `ORDER BY`** and no
  `is_active`/`is_internal` filter, so they arrive in the table's physical order. rustdusa runs the
  same query to get the same order.
- `GET /store/product-categories/<unknown id>` answers **`200 {}`**, not 404: the route checks
  `if (!category)` on the array `query.graph` returns.
- Dates are `Date.toISOString()`: milliseconds, truncated, UTC.
- Headers: `X-Content-Type-Options`, `X-Frame-Options`, `Content-Security-Policy`, `Vary: Origin`,
  `Access-Control-Allow-Credentials` and Express's weak `ETag`.

**Not checked, so forwarded at runtime:** a category whose parent has a parent (three levels), or
whose parent row is missing. The store this was recorded on has two levels; when the data has a
deeper tree, that request goes to Medusa until a recording covers it.
