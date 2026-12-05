# Admin API: the remaining reads (locales, translations, payments, workflow executions, layouts)

The admin reads that are not orders nor taxes, after [admin.md](admin.md) and
[admin-customers.md](admin-customers.md). Read from Medusa 2.23.1's code and checked on a plain
Medusa: Postgres's statement log on a copy of the fixture, and the answers compared byte for byte
with `tools/compare_reads.py scenarios/reads-admin-misc.txt --bearer <admin token>`, once on a
plain copy of the fixture and once on a copy with layout configurations (the admin's, another
user's, a system default, a deleted one), two translations, two captures and two refunds (one
with a reason) added. Ported in `rust/app/src/admin/{locales,translations,payments,
workflow_executions,layouts}.rs`, all behind `crate::admin::admin_user` (or
`admin_customers::admin_actor` for payments): a plain bearer token of a `user`, no RBAC module.

Sources (under `node_modules/@medusajs/medusa/dist/api/admin/`): `locales/`, `translations/`,
`payments/`, `workflows-executions/`, `layouts/`, `feature-flags/`, `plugins/`, `modules/`,
`property-labels/`, `views/`, `index/`, `uploads/`, `draft-orders/`, `payment-collections/`,
`fulfillments/`; `workflow-engine-redis/dist/{models,services}/`;
`utils/dist/modules-sdk/joiner-config-builder.js` (`defineJoinerConfig`, primary keys);
`utils/dist/common/define-config.js` (default modules and plugins);
`medusa/dist/feature-flags/`.

## Ported

### `GET /admin/locales`, `/admin/locales/:code`

- `query.graph` on `locale` (translation module, a default module; 52 seeded rows).
  `where deleted_at is null order by id asc limit L offset O` and `count(*)`; `limit` 200 by
  default; `order=<column>` replaces `id`.
- The retrieve filters `code = '<code as sent>'` (case-sensitive: `EN-US` is not found) and
  takes the first row; none: `404 Locale with code: <code> was not found`.
- `cache: { enable: true }` only acts with the `caching` feature flag (off by default). No route
  writes locales.
- `fields=*` answers `code, name, id` (the defaults, then `id`; the star itself selects nothing):
  left to Medusa, as the reader declines a root `*`.

### `GET /admin/translations`

- `query.graph` on `translation`, `limit` 20, ordered by `id`. Left to Medusa: filters
  (`reference_id`, `reference`, `locale_code`, `q`), and `/settings`, `/statistics`, `/entities`
  (they read the module's translatable fields, built at startup from the other modules' models,
  and count rows of any entity named).

### `GET /admin/payments`, `/admin/payments/:id`

- `remoteQuery` on `payment`; defaults with `captures.*` and `refunds.refund_reason.*` fields.
  `limit` 20. The retrieve (`refetchPayment`, `filters: { id }`) answers `200 {}` for an unknown
  id.
- The payment module's joiner aliases apply (`capture(s)`, `refund_reason`,
  `payment_collection`, `payment_session`...): `captures.amount` answers `{amount, id}`,
  `refunds.refund_reason.label` adds `refund_reason_id` to the refund and `id` to the reason,
  `payment_collection.id` adds `payment_collection_id` to the payment. Served by
  `admin_customers`' reader, which already follows them (`with_joiner_aliases`) and leaves an
  `order` on `amount` (numeric) to Medusa.

### `GET /admin/workflows-executions`, `/:id`, `/:workflow_id/:transaction_id`

- `workflow_execution` has the composite primary key `(workflow_id, transaction_id, run_id)`;
  every statement orders by those three ascending. The list's `limit` is 100.
- `defineJoinerConfig` makes the joiner's primary keys `workflow_id` (the linkable key of the
  model) and `id`; `remoteQuery` turns into filters only the variables that are primary keys.
  So **`/:workflow_id/:transaction_id` filters only by `workflow_id`**:
  `/admin/workflows-executions/complete-cart/nope` answers the first `complete-cart` execution.
  Ported as it is.
- Neither retrieve has a not found: `200 {}`.
- `fields` gets `id` after the fields asked for, as on every route (`fields=workflow_id` answers
  `{workflow_id, id}`); the composite key columns the ORM selects are not written.
- **`created_at`, `updated_at`, `deleted_at` are `timestamp without time zone`** (the model's
  DML says `timestamptz`): node-postgres reads them in the Node process's local time zone. On
  this machine (UTC-5) the stored `2026-12-04 21:06:01.592` answers `2026-12-05T02:06:01.592Z`.
  rustdusa cannot know Medusa's time zone, so it answers only when every timestamp written is
  null: the default fields (with `created_at`) go to Medusa; `fields=id,state,...` without them
  is answered here.
- Rows come only from workflows stored with a retention time (`complete-cart`, and the
  import/export workflows): a cart completed by Medusa adds one, one completed by rustdusa does
  not (it does not run the engine). The recorded cases read only the fixture's row; the list,
  whose `count` depends on what ran before, is in the scenario file only.
- Left to Medusa: filters (`workflow_id`, `transaction_id`, `state`, `created_at`), `q` (an
  `$ilike` over several columns and `execution.runId`), `order`, `/:workflow_id/subscribe` (an
  event stream), `/:workflow_id/run` and the `steps` routes.

### `GET /admin/layouts/configurations`

- `query.graph` on `layout_configuration` with `$or: [{ user_id: <actor> }, { is_system_default:
  true }]`: `where deleted_at is null and (user_id = '<actor>' or is_system_default = true)
  order by id asc limit L offset O`, `limit` 20.
- Left to Medusa: filters, `order`, and `/admin/layouts/:zone/configuration` (the settings
  service's personal and default configurations and the active scope kept in the user's
  preferences).

## Left to Medusa, and why

- `GET /admin/feature-flags`: the feature flag router (defaults, `MEDUSA_FF_*` variables and
  `featureFlags` in `medusa-config`). Not authenticated (`AUTHENTICATE = false`).
- `GET /admin/plugins`: `configModule.plugins` (the plain Medusa answers `@medusajs/draft-order`
  and `@medusajs/cloud`, added by `defineConfig`).
- `GET /admin/modules`: `MedusaModule.getModuleKeys()`, the modules loaded from the config.
- `/admin/property-labels`, `/admin/views/*`: behind `ensureViewConfigurationsEnabled`
  (`view_configurations` flag, off: `404 Route not found`).
- `/admin/index/details`: `404 Trying to access '/admin/index/*' route but the index module is
  not configured` unless the index module and its flag are on.
- `GET /admin/uploads/:id`: the file module's provider (`404 File with key <id> not found` with
  the local provider); the URL depends on the provider's options.
- `GET /admin/draft-orders`, `/:id`: `getOrdersListWorkflow` / `getOrderDetailWorkflow` with
  `total` and `summary` in the defaults (order totals, another unit), and the
  `@medusajs/draft-order` plugin is loaded by default (the list answers `limit: 50`, not the
  route's 20). Not ported.
- `/admin/payment-collections` and `/admin/fulfillments` have no GET route; store locales are
  read through `/admin/stores/:id?fields=*supported_locales` ([admin.md](admin.md)).
