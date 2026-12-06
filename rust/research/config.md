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

## Checked by

- `cargo test` (`config::tests`, `configuration::tests`, `view_writes::tests`).
- Recorded cases `rust/inputs/zzzzzzzzz-config.jsonl` (flags off: the reference's defaults).
- `scenarios/config-views.json`: both Medusas and rustdusa start with
  `MEDUSA_FF_VIEW_CONFIGURATIONS=true` (`tools/scenario_diff.py` now passes `medusa_env` to
  rustdusa too, since it reads the flags itself): label and view writes, feature flags, the
  translation reads after Medusa writes two translations.
