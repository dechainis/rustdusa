# Admin settings reads: views, property labels, layouts, translations, index, audit, search

Unit of batch 6 (slot 8), code in `rust/app/src/admin/settings_reads.rs`. Read from
`@medusajs/medusa/dist/api/admin/{views,property-labels,layouts,translations,feature-flags,
modules,plugins,search,index,audit-logs,search-indexes}`, `@medusajs/core-flows/dist/settings`,
`@medusajs/settings/dist/services/settings-module-service.js` and
`@medusajs/utils/dist/common/define-config.js` (the default modules).

## What a default Medusa 2.23.1 installs

- Feature flags (`medusa/dist/feature-flags`): `backend_hmr`, `caching`, `index_engine`,
  `view_configurations`, all `false` by default (`MEDUSA_FF_<KEY>` or
  `projectConfig.featureFlags` turn them on). `GET /admin/feature-flags` is unauthenticated
  (`AUTHENTICATE = false`) and lists the flag router's values.
- Modules: the settings, translation and search modules are installed by default (the search
  module with the Postgres provider). The index module and the audit module are not (the audit
  module only on Cloud). The RBAC module neither (see `admin/mod.rs`).
- `GET /admin/plugins` of the reference answers `@medusajs/draft-order` and `@medusajs/cloud`
  (`defineConfig` adds them); `GET /admin/modules` lists `MedusaModule.getModuleKeys()`.

## Reading a flag

rustdusa cannot read `medusa-config` nor Medusa's environment, so it asks Medusa: `GET
/admin/feature-flags` (no credentials), cached 30 seconds (`settings_reads::flag`). Any failure
or a non-boolean value makes the route forward. This is the same flag router
`ensureViewConfigurationsEnabled` reads (`featureFlagRouter.isFeatureEnabled`).

## Views and property labels (`view_configurations`)

Every route's middleware chain starts with `ensureViewConfigurationsEnabled` (the labels after an
`authorize` that is a no-op without RBAC; the views' `ensureViewEntityReadable` comes after it):
flag off → `404 {"type":"not_found","message":"Route not found"}` before any validation, after
the global `/admin` authenticate (no credential: Medusa's 401, forwarded). The JSON body parser
runs first, so a POST is answered only with a JSON object body.

Flag on (scenario `scenarios/view-configurations.json`, both Medusas started with
`MEDUSA_FF_VIEW_CONFIGURATIONS=true` through the scenario's new `medusa_env`):

- `GET /admin/property-labels` (+ `/:id`): `query.graph` on `property_label`, the generic list
  and retrieve of `admin/mod.rs`. The list validator has no `limit` default and
  `prepareListQuery` falls back to 50. Unknown id: `404 Property label with id: <id> not found`.
- `GET /admin/views/:entity/configurations`: `filters: { entity, $or: [{ user_id }, {
  is_system_default: true }] }`, ordered by id, `limit` 20.
- `GET /admin/views/:entity/configurations/:id`: filters `{ id, entity }`; `404 View
  configuration with id: <id> not found`; another user's configuration is refused unless the
  token's `app_metadata.admin` (forwarded).
- `GET /admin/views/:entity/configurations/active`: `getActiveViewConfiguration` (see the doc
  comment of `view_active`): the preference `active_view.<entity>`, then the first personal view
  by `created_at`, then the system default (a list with no ORDER BY: more than one → forwarded).
  The configuration is the service's serialized row (every column, `deleted_at` included).
- Forwarded: `/admin/views/entities` and `/columns` (built from every module's joiner config at
  startup), every write (create, update, delete, set active; label create, update, delete,
  batch), filters.

## Layouts

`POST /admin/layouts/:zone/configuration` (`setLayoutConfigurationWorkflow`):
`setLayoutConfigurationStep` lists the previous row (for compensation), then
`setLayoutConfiguration` / `setSystemDefaultLayoutConfiguration` → `upsertLayoutConfiguration_`:
the live row with `{ zone, user_id }` (`user_id` null for the default) is updated with
`configuration = { widgets }` (replaced, not merged), or created with `lyconf_` id. Then
`setActiveLayoutScopeStep`: `setUserPreference(user, "active_layout.<zone>", { scope })` with
`personal` or `default` (update or create, `usrpref_` id). Answer: the route's `GET`.

`DELETE`: `clearLayoutConfiguration` deletes (hard) the user's rows of the zone, then
`setActiveLayoutScope(..., null)`: the preference becomes `{"scope": null}`, created if missing,
even for a zone never set. Answer `{"success": true}`.

`AdminSetLayoutConfiguration`: `is_default` boolean (default false), `configuration.widgets` a
record of `{ hidden?: boolean, section?: string, order?: number }`. Recorded: an unknown key at
the top answers `400 Invalid request: Unrecognized fields: 'other'` (the body validator is
strict there); unknown keys below are not checked by the port (forwarded). The route reads no
query, so `?fields=id` still writes (forwarded here). Ported for integer `order`s only (a float
such as `1.0` would be written as `1` by JavaScript and `1.0` by serde; `1.5` is stored).

Events (recorded): the settings module's ORM events, `settings.layout-configuration.created`,
`.updated` (also when the configuration is the same: `upsertWithReplace` always writes; checked
by `scenarios/layouts.json`), `.deleted`, and `settings.user-preference.created` / `.updated`.
The preference publishes nothing and keeps its `updated_at` when the value does not change
(MikroORM finds no change set): saving a personal layout twice publishes one event the second
time, a second clear none.

## Translations

`GET /admin/translations/entities?type=<t>`: `query.graph` on `translation_settings` with
`{ entity_type: t, is_active: true }`; none → `{"data":[],"count":0,"offset":0,"limit":0}`
(ported; the cache option only acts with the `caching` flag, checked off). Every type of a plain
Medusa has an active settings row, so the other branch (the entity's rows with their
translatable fields and translations) is the common one: forwarded for now. `settings` and
`statistics` read `getTranslatableFields()` (built from the models at startup) and go to Medusa,
as do the batch writes.

## Index, audit, search

- `/admin/index/details`, `POST /admin/index/sync`: `isIndexEnabledMiddleware` →
  `404 Trying to access '/admin/index/*' route but the index module is not configured` when the
  module is not registered or `index_engine` is off. rustdusa: `index_data` table absent, or the
  flag off.
- `/admin/audit-logs` (+ `/:id`): `defineFileConfig({ isDisabled: () => !isInstalled(AUDIT) })`:
  the route is not registered, but its middlewares are (authenticate, authorize, the query
  validator). Recorded: Express's final handler, `404` `text/html` `<pre>Cannot GET
  /admin/audit-logs</pre>`, with helmet's headers only (no ETag, Vary or CORS headers).
  rustdusa: `audit_log` table absent, no query string, a plain path.
- `/admin/search`, `/admin/search-indexes` (+ delete, reindex): the search module is installed
  by default; its index definitions come from code (`this.indexes_`), which rustdusa cannot see.
  Recorded on the reference: `{"search_indexes":[],"enabled":true}`, and a delete answers
  `404 No search index registered for "product". Registered indexes: (none)`; `/admin/search`
  falls back to `query.graph` over the default entities. Forwarded.
- `GET /admin/modules` lists `MedusaModule.getModuleKeys()` in an order that changes between
  runs (the recorder masked part of it and a replay still differed): not recorded.
