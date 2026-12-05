# Admin reads: customers and marketing

The Admin API reads of customers, customer groups, promotions, campaigns, return and refund
reasons, notifications, fulfillment and payment providers and shipping options, read from Medusa
2.23.1's code and checked on a plain Medusa: answers compared byte for byte with
`tools/compare_reads.py scenarios/reads-admin-customers.txt --bearer <admin token>` on a copy of
the fixture seeded through the admin API (two customer groups and a deleted one, three
promotions with rules, buy and target rules, two campaigns with budgets, return reasons with a
parent, a child and a deleted one, a refund reason, five notifications on three channels).
Ported in `rust/app/src/admin_customers/`.

Sources (under `node_modules/@medusajs/medusa/dist/api/admin/`): for each of `customers`,
`customer-groups`, `promotions`, `campaigns`, `return-reasons`, `refund-reasons`,
`notifications`, `fulfillment-providers`, `payments`, `shipping-options`: `route.js`,
`[id]/route.js`, `middlewares.js`, `query-config.js`, `validators.js`, `helpers.js`. And
`framework/dist/http/`: `middlewares/authenticate-middleware.js`, `middlewares/authorize.js`,
`utils/validate-query.js`, `utils/get-query-config.js`, `utils/refetch-entities.js`, `router.js`
(`assignRestrictedFields`, the audit middleware); `utils/dist/modules-sdk/medusa-internal-service.js`
(`applyDefaultOrdering`); `query/dist/joiner/compile.js` and `catalog.js` (join keys).

## What every route does

Facts:
- Auth: `authenticate("user", ["session", "bearer", "api-key"])` on `/admin`. A bearer JWT is
  verified with `http.jwtSecret` and **the user is not looked up**: a valid token for a user id
  that does not exist reads everything. A secret API key goes in `Authorization: Basic`; a
  `Bearer sk_...` answers a 401 with its own hint. Ported: only a plain bearer of actor type
  `user` ([`crate::auth::bearer`]); a cookie, Basic, any other token goes to Medusa.
- `authorize(...)` (RBAC) and the audit middleware are no-ops unless the RBAC / audit modules are
  installed. `defineConfig` installs them only for Medusa Cloud (`isLicensed`). The port assumes
  a plain Medusa; a store with them must turn the routes off (`RUSTDUSA_PORTED=off`). Same kind
  of assumption as the auth settings (MAP.md, open question 6).
- `/admin` has no restricted fields and no relations limit (`router.js`); the admin query
  configs have no `allowed` list, so any field of the entity or its relations can be asked for.
  `fields::select` gives the same list as `prepareListQuery` on every admin config of this unit
  (`fields-golden-admin-customers.json`, 320 cases, dumped with Medusa's own function).
- Default `limit` comes from each validator's `createFindParams({ limit })`, not from the query
  config: customers, addresses, groups, promotions, campaigns, notifications and fulfillment
  providers 50; return reasons 20; payment providers 20; shipping options 20; refund reasons
  **15**.
- Order: with no `order`, `MedusaInternalService.applyDefaultOrdering` orders by the primary key
  ascending; with `order=x` / `order=-x` only by that column (no tiebreak). Notifications default
  to `-created_at`.
- Lists: `remoteQuery` / `query.graph` with `filters: req.filterableFields` and the pagination;
  `count` is the count of live rows with the same filter.

## Per route

| Route | Missing id | Notes |
| --- | --- | --- |
| `GET /admin/customers`, `/:id` | `404 Customer with id: <id> not found` | |
| `GET /admin/customers/:id/addresses` | | filter `customer_id`; an unknown customer has an empty page |
| `GET /admin/customers/:id/addresses/:address_id` | **`200 {}`** | `res.json({ address })` with `undefined`; another customer's address is "missing" too |
| `GET /admin/customer-groups`, `/:id` | `404 Customer group with id: <id> not found` | |
| `GET /admin/promotions`, `/:id` | `404 Promotion with id or code: <id> was not found` | `/:id` matches the id **or the code** (`$or`) |
| `GET /admin/campaigns`, `/:id` | `404 Campaign with id: <id> was not found` | |
| `GET /admin/return-reasons`, `/:id` | `404 Return reason with id: <id> was not found` | list defaults have no relations; one has parent and children |
| `GET /admin/refund-reasons`, `/:id` | **`200 {}`** | `res.json({ refund_reason })` with `undefined` |
| `GET /admin/notifications`, `/:id` | `404 Notification with id: <id> was not found` | `scopeFeedToActor`: `channel <> 'feed' or to in (<user id>, '')`; the same for `/:id` (another user's feed notification is missing) |
| `GET /admin/fulfillment-providers` | | |
| `GET /admin/payments/payment-providers` | | |
| `GET /admin/shipping-options`, `/:id` | `404 Shipping Option with id: <id> not found` | defaults ask for `*prices` (pricing module, through a link) |

## Join keys (what the generic reader had to learn)

Facts (`@medusajs/query`, `compile.js`): every model of a module gets two joiner aliases, its
snake-case name and its plural (`campaign`, `campaigns`, `customer`, `customers`...,
`defineJoinerConfig`). When a path of the fields goes through a relation **named like an alias
of its module**, the planner adds the alias's join keys: `<alias>_id` to the parent's fields and
`id` to the child's. So:
- `fields=id,customer.email` on an address answers `{"id", "customer_id", "customer": {"email",
  "id"}}`;
- the promotions defaults (`*campaign`) put `campaign_id` after the promotion's fields;
- `promotions.code` under a campaign answers `{"code", "id"}`;
- `return_reason_children.label` does not get an `id` (`return_reason_children` is no alias).
  The store routes' `ALWAYS_KEYED` in `graph.rs` (cart shipping methods, service zones,
  fulfillment sets) is the same rule seen from a few cases.

## Two more serializer facts

- In a `*` level under its parent, a key that is not stored itself and belongs to the relation
  back to that parent (`campaign_id` of a campaign budget under its campaign, `promotion_id` of
  an application method under its promotion) comes **after the other columns**, before the
  collections and the big numbers. At the root (a cart's `shipping_address_id`) it stays in
  definition order. `graph.rs`: `keys_parent`.
- A `*` level reached through a to-one relation leaves out a one-to-one owned by the other side
  that the fields do not ask for: `fields=id,*campaign` on promotions has no `budget` in the
  campaign. Under a to-many relation (`payment_sessions.*`, serialization.md) it is `{ "id" }`.
  The cause was not found (the ORM's loading strategy?); such trees are left to Medusa
  (`unchecked_star`).

## Shipping option prices

`prices` is the link's field alias `price_set_link.price_set.prices`: read from the pricing
module as `PriceSet { prices }` with the request's tree under `prices` and the pricing module's
aliases (`prices` is one: a price picked field by field carries its `id`), and written as a link
after the option's own relations, as in `GET /store/shipping-options`. An option without exactly
one live price set, or two options sharing one, go to Medusa; so does `calculated_price`.

## Ordering by a column

`order=<column>` runs Medusa's statement order (`order by "<column>" asc|desc`, nothing more).
Rows with the same value come in the order of the plan, and Medusa's statement (joins,
selected columns) is not this one: when the column has a repeated value among the rows the
filter keeps (NULLs count as one value), the request goes to Medusa.

## Left to Medusa

Filters and `q` on every list (customers' `q` searches several columns, groups' `name`, the
providers' `is_enabled`...), `with_deleted`, an `order` on a relation, a `jsonb` column or a big
number, `/admin/promotions/:id/:rule_type` (rule attributes and labels from other modules), the
rule batches, `customers/:id/customer-groups`, every write.

## Open

- On the lab copy, see the comparison results in the final report of the unit.
