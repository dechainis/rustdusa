# Medusa's configuration, read by rustdusa (batch 7)

Proposed ADR (for `rust/DECISIONS.md`, the integrator's call):

> **ADR-0xx: rustdusa reads Medusa's configuration from a generated file.**
> Context: some answers depend on Medusa's configuration (feature flags, plugins, modules, search
> indexes, translatable models). Until batch 7 rustdusa asked a running Medusa
> (`GET /admin/feature-flags`, cached 30 s), which ADR-014/023 rule out.
> Decision: `reference/src/scripts/dump-config.ts`, a `medusa exec` script run with the store's
> medusa-config and environment, writes a JSON file; rustdusa reads it at start from
> `RUSTDUSA_MEDUSA_CONFIG`. The feature flag *values* are not frozen in the file: rustdusa resolves
> them itself from its own environment as Medusa does, so the file only has to change when the
> configuration code changes (a plugin, a module, a flag definition), not when an operator flips a
> `MEDUSA_FF_*` variable. Without the variable, every answer built from the configuration goes to
> Medusa (the front door's default).
> Consequences: deploying rustdusa adds one step (run the script after changing medusa-config or
> upgrading Medusa); rustdusa must run with Medusa's `MEDUSA_FF_*` variables; the reference's file
> is `rust/app/medusa-config.json` and `tools/rust-server.sh` points at it.

Why a file and not environment variables only: most of medusa-config is code (`defineConfig`
adds the draft-order and cloud plugins and a dozen modules depending on other variables; plugins
and modules can be objects with options), so rustdusa would have to re-implement `defineConfig`
and every module loader. The script asks Medusa's own loaders once, offline.

## What Medusa does

### Feature flags (`@medusajs/utils/feature-flags`, `@medusajs/framework/feature-flags`)

- `initializeContainer` (every `medusa start`, `exec`, ...) calls `featureFlagsLoader` on the
  project root, then loads medusa-config, then `featureFlagsLoader` on `@medusajs/medusa/dist`;
  each module's loader (`loadResources` in modules-sdk) discovers flags in the module's own folder
  (depth 1). Discovery reads every `feature-flags` folder (depth 2 under the root given), imports
  each file and keeps the exports with a string `key` and `env_key`.
- `registerFeatureFlag`: `isTruthy(default_val)`; when `process.env[env_key]` is defined (even
  empty), `isTruthy(env)` (a string is true only when it reads `true` in any case), and with more
  than one comma-separated part `objectFromStringPath(parts)` (nested flags); else when
  `featureFlags[key]` is defined, `isTruthy(value)` or the object itself. `router.setFlag` keeps the
  first insertion's position, so `listFlags()` (and `GET /admin/feature-flags`) lists flags in
  registration order. `initializeContainer` runs more than once per process, so project flags get
  the configuration's overrides as the others do.
- Medusa 2.23.1 defines four flags, all `false` by default: `backend_hmr`, `caching`,
  `index_engine`, `view_configurations` (no module or plugin of the reference adds any).
- rustdusa (`rust/app/src/config.rs`): the same resolution; a value that would not be a plain
  boolean (commas in the variable, an object in `featureFlags`) makes `config::flag` `None` and
  `GET /admin/feature-flags` forward. Integer-like keys (which JavaScript lists first) forward.

### `GET /admin/feature-flags`, `/admin/plugins`, `/admin/modules`

- feature-flags: `AUTHENTICATE = false`, no validator: any credential and query get
  `{"feature_flags": {...}}`.
- plugins: authenticated; `configModule.plugins` mapped to `{name}` (`resolve` of an object).
  `defineConfig` adds `@medusajs/draft-order` and `@medusajs/cloud` (the latter dropped when its
  options say `disabled`).
- modules: `MedusaModule.getModuleKeys()`, the keys of `modules_` without links, in the order the
  modules **finished loading** (`bootstrap_` loads them in parallel and registers each when its
  loader resolves). Three dumps of the same reference gave three orders (`cache`, `locking`,
  `search`, `event_bus` first each time, the rest shuffled). rustdusa keeps the set in the file but
  does not answer the route: no order it could give is Medusa's for a given start. To answer it,
  the user would have to accept that the order is not part of the contract (it is not stable in
  Medusa either).

### Search (`@medusajs/search`, `api/admin/search*`)

- The search module is a default module; its indexes come only from its options
  (`resolveIndexDefinitions`), none by default. `listIndexes()` returns `[]` without reading the
  database when no index is defined. `GET /admin/search-indexes`: `{"search_indexes": [],
  "enabled": true}` (without the module: `enabled: false`).
- `DELETE /admin/search-indexes/:id`: without the module `404 The Search Module is not enabled`;
  with it, `deleteSearchIndexWorkflow` starts with `validateSearchIndexesExistStep`, which throws
  `404 No search index registered for "<id>". Registered indexes: <names joined by ", " or
  (none)>` before writing anything. rustdusa answers both for an id the options do not define.
- Left to Medusa: `GET /admin/search` (without indexes it runs `q` searches on 22 entities through
  `query.graph`, the `q` semantics of each module), reindex (`reindexSearchIndexesWorkflow` has an
  async step), and every route while the options define indexes (their versions live in tables).

### Translations (`@medusajs/translation`, `api/admin/translations`)

- `getTranslatableFields(type?)`: the settings rows (filtered by type), ordered by `id` (the
  internal service's default order, `applyDefaultOrdering`), `is_active ? fields : []`.
  `getInactiveTranslatableFields`: per row, the model's translatable fields
  (`DmlEntity.getTranslatableEntities()`, in the file as `translatable_entities`) not among them;
  no entry for a type no model declares.
- `GET /admin/translations/settings` (`entity_type`, `is_active` as `"true"`/`"false"` in any
  case): the rows of the type that also pass `is_active`, keyed by type in `id` order.
- `GET /admin/translations/statistics`: per entity type a `query.graph` count (cache asked: needs
  the `caching` flag off), then `getStatistics`: types without active fields are all zeros and come
  first; the others expect `count × fields` per locale (locales through `normalizeLocale`) and add
  `SUM(translated_field_count)` of the live translations grouped by reference and locale. rustdusa
  takes one locale and one type given as plain values, the type naming exactly one model class
  (snake case of the class name), and the translation module among the modules.
- `GET /admin/translations/entities` for an active type: `query.graph` of the type (`id` and the
  setting's fields, `id` order, `limit` 20), then the translations of those rows (`*`, `id`
  order). The module's `listTranslations` filters each translation's `translations` object to the
  active fields of its `reference` (`filterTranslationFields`), in the setting's order: a key the
  setting does not list is dropped from the answer (it stays in the row).
- Left to Medusa: the batch writes (`/admin/translations/batch`, `/settings/batch`), the `id`
  filter of entities, and lists of locales or types in statistics.

### Views and property labels with `view_configurations` on

See the module comment of `rust/app/src/admin/view_writes.rs`. Quirks kept:

- `POST /admin/views/:entity/configurations` passes the **raw** body to the workflow, so a key zod
  strips inside `configuration` is stored anyway (scenario step "create a personal view").
- `POST /admin/property-labels/:id` passes `description ?? undefined`: `null` cannot clear a
  description.
- `DELETE /admin/views/.../:id` calls the settings module directly (no workflow): its event has no
  `eventGroupId`.
- `DELETE /admin/property-labels/:id` of a missing label answers `200 deleted` (left to Medusa).
- `POST .../configurations/active` and view updates are left to Medusa: the `:id` routes'
  middlewares also match the `active` path, which has not been checked.
- `GET /admin/views/entities` and `/columns` stay Medusa's: they are built at start from every
  module's joiner config (`EntityDiscoveryService`), a large part of Medusa's runtime.

## Batch 8: the rest of the configuration routes

### `GET /admin/search` (`api/admin/search/route.js`, `fallback-search.js`, `search-entities.js`)

- Validator (strict): `q`, `entity` (a string split on `,`, trimmed, empties dropped, or
  `entity[]`), `limit` (`z.coerce.number().int().positive().max(100)`), `offset`. Defaults: take
  20, skip 0.
- With the search module installed and no index: an `entity` list goes to the second branch,
  `searchWithGraphFallback` over every name. It maps all names to their config first: the first
  unknown name is `404 No search entity registered for "<name>". Registered entities: <22 names>`
  before any query. Each group is `query.graph({ entity, fields, filters: {...config.filters,
  q}, pagination })` → `{entity, data, count, offset, limit}`; the answer keeps the names asked,
  a repeated name repeating its group (`resultsByEntity.get`). No `entity` (or one that splits to
  nothing): all 22 defaults.
- `query.graph` of a plain module entity: `applyDefaultOrdering` (`id` ASC) and the free text
  filter (`mikro-orm-free-text-search-filter.js`: `q.split(/\s+/)`, each token must `ilike
  '%token%'` one searchable scalar column or a searchable relation). rustdusa answers 15 of the 22
  (`SEARCH_ENTITIES`), those with no searchable relation and no `list` of their own; `order`,
  `product`, `product_variant` (searchable relations), `product_category` (tree repository),
  `inventory_item`, `promotion`, `price_list` (module lists not checked) and the default list go
  to Medusa.

### `POST /admin/search-indexes/:id/reindex`

- `authenticate`, `authorize` (no-op), `AdminReindexSearchIndex` (strict: `since` an ISO datetime,
  `filters` a record, `strategy` `swap`/`in_place`), then `404 The Search Module is not enabled`
  without the module, else `reindexSearchIndexesWorkflow`, whose first step throws the same 404
  as the delete for an index the options do not define. Recorded: nothing written (no workflow
  execution row) for an undefined index. The body's 400s are `crate::validation`'s now
  (`SEARCH_REINDEX`); `since` is opaque to it (a format), checked by the route for the plain UTC
  form.
- `GET /admin/search-indexes` and `DELETE /admin/search-indexes/:id` read no query (no
  validator): any query string gets the same answer.

### Translations batch (`batchTranslationsWorkflow`)

- `create`, `update`, `delete` run as three nested workflows in parallel. Recorded:
  - an empty body: `{"created": [], "updated": [], "deleted": {"ids": [], "object":
    "translation", "deleted": true}}`, nothing written, no event;
  - a create: one row, `translation.translation.created` (module) and `translation.created`
    (workflow); `locale_code` normalized, `translated_field_count` from the active fields,
    `translations` stored with keys the settings do not list, the answer filtered to the active
    fields (`{}` for a reference with none);
  - two creates in one request: their ids are made in one millisecond, and the answer's order
    (`id` order) changes between runs: left to Medusa;
  - a duplicate: `400 Translation with reference_id: <id>, locale_code: <locale>, already exists.`;
  - deleting a missing id: `translation.deleted {id}` per id given, nothing written;
  - updating a missing id: `404 Translation with id "<id>" not found`.
- The route ignores the query (`?fields=id` changes nothing).
- `GET /admin/translations` goes through the module's `listTranslations`, which filters each
  row's `translations` (`filterTranslationFields`); rustdusa's list reads rows as stored, so it
  declines while any live translation would be filtered or reordered (`declines_when`).

### Translation settings batch (`batchTranslationSettingsWorkflow`)

- `createTranslationSettings`/`updateTranslationSettings` run `ensureEntityType_` (an update
  without `entity_type` takes the row's) and `validateSettings`: `400 Invalid translation
  settings:\n- <type> is not a translatable entity` or `- <type> doesn't have the following
  fields set as translatable: <fields>` (one line per invalid item). A create of a type with a
  row: `400 Translation settings with entity_type: <type>, already exists.`
- An update writes the row (`translation.translation-settings.updated`), then recounts
  `translated_field_count` of every live translation of the type, with
  `translation.translation.updated` for the rows that change. Recorded oddity: reactivating
  `product_tag` changed four translation rows but published three update events; until that is
  understood, updates of a type with live translations go to Medusa.
- Deleting a missing id writes nothing and publishes nothing.

### `POST /admin/views/:entity/configurations/active`

- Express runs the routes in `RoutesSorter` order (static before params): `/active`'s handler
  answers before the `:id` routes' middlewares are reached, so only the flag check,
  `authenticate` and `AdminSetActiveViewConfiguration` run. `null` → `clearActiveViewConfiguration`,
  an id → `setActiveViewConfiguration` (retrieve, same entity, same user or system default);
  both `setUserPreference`, called outside a workflow (events without a group).

### `GET /admin/modules`

Still no route (see above): three dumps gave three orders. Answering needs the user to accept
that the order is not part of the contract.

### Layouts

- `GET /admin/layouts/:zone/configuration` has no validator: a query string is ignored.
- `POST` passes the raw body's `configuration` to the workflow and the module stores
  `{widgets: configuration.widgets}` raw: a widget key zod strips is stored, fractions too
  (`order: 1.5`). The body's 400s are `crate::validation`'s (`LAYOUT_SET`).
- `GET /admin/layouts/configurations`: `id` and `zone` given once filter next to the `$or`.

## Checked by

- `cargo test` (`config::tests`, `configuration::tests`, `view_writes::tests`,
  `translation_writes::tests`).
- Recorded cases `rust/inputs/zzzzzzzzzz-config.jsonl` and `scenarios/config-batch.json` (batch 8).
- Recorded cases `rust/inputs/zzzzzzzzz-config.jsonl` (flags off: the reference's defaults).
- `scenarios/config-views.json`: both Medusas and rustdusa start with
  `MEDUSA_FF_VIEW_CONFIGURATIONS=true` (`tools/scenario_diff.py` now passes `medusa_env` to
  rustdusa too, since it reads the flags itself): label and view writes, feature flags, the
  translation reads after Medusa writes two translations.
