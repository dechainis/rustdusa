# Admin API: authentication and the first reads

The start of the Admin API ([ADR-013](../DECISIONS.md)): the admin user's login and the plain
list and retrieve routes of ten resources. Read from Medusa 2.23.1's code and checked on a plain
Medusa (Postgres's statement log on a copy of the fixture; answers compared byte for byte with
`tools/compare_reads.py scenarios/reads-admin.txt --bearer <admin token>`: 94 paths identical,
79 answered by rustdusa). Ported in `rust/app/src/admin/` and `auth_routes.rs` (`login_user`).

Sources (under `node_modules/@medusajs/`):
- `framework/dist/http/router.js`: the auth middleware of `/admin`, the restricted fields
- `framework/dist/http/middlewares/authenticate-middleware.js`: bearer, session, API key
- `framework/dist/http/middlewares/authorize.js`: RBAC policies
- `framework/dist/http/utils/get-query-config.js`: `prepareListQuery` (`order`, defaults)
- `medusa/dist/api/admin/{users,stores,regions,currencies,sales-channels,stock-locations,
  api-keys,tax-regions,shipping-profiles}/`: `route.js`, `[id]/route.js`, `middlewares.js`,
  `query-config.js`, `validators.js`, `helpers.js`
- `medusa/dist/api/auth/`: the login route, `utils/validate-scope-provider-association.js`,
  `utils/auth-methods-per-actor.js`; `utils/dist/common/define-config.js`
- `api-key/dist/services/api-key-module-service.js`: `omitToken`, `authenticate`
- `medusa/dist/commands/user.js`: `medusa user`

## The fixture's admin

The fixture had no user. It now has the one `medusa user -e admin@example.com -p 'admin password
1'` creates (a `user` row, an auth identity with `app_metadata.user_id`, an emailpass provider
identity) and a secret API key (`POST /admin/api-keys`, type `secret`), added by
`tools/make-fixture.sh` and `tools/fixture_steps.py` on a rebuild and, so no id of the other
cases changes, inserted by hand in `rust/fixtures/medusa_plain.sql` in the same shape (the
password hash made by `scrypt-kdf` with the provider's defaults, the key's token by Node's
`crypto.scrypt(token, salt, 64)`). No other case changed when re-recorded.

## Login: `POST /auth/user/emailpass`

Facts:
- The same route and provider as the customer's ([auth.md](auth.md)); only the actor type
  differs. `validateScopeProviderAssociation` checks `http.authMethodsPerActor.user`, which
  `defineConfig` sets to `["emailpass"]` when the project does not (plus `cloud` on Medusa
  Cloud with OAuth). The token's `actor_id` is `app_metadata.user_id`.
- `POST /auth/emailpass/user` is another route (creating a user for an actorless identity), not
  ported.

## Authentication of `/admin`

Facts:
- `router.js` applies `authenticate("user", ["bearer", "session", "api-key"])` to every `/admin`
  route not opted out. With no option, `requireMfa` is true: a token with `mfa_enabled` and no
  `mfa_challenge_completed_at` answers `401 MFA verification is required...`.
- An API key is tried first, only as HTTP Basic: the value (base64 unless it starts with `sk_`,
  a trailing `:` dropped) must start with `sk_`, then `apiKeyModule.authenticate` (lists the
  unrevoked secret keys with the same `redacted`, compares `scrypt(token, salt, 64)` hex); the
  actor is `{ actor_id: <key id>, actor_type: "api-key" }`. `GET /admin/users/me` with it answers
  `404 User with id: apk_... was not found`. Nothing is written (no `last_used_at`).
- A secret key sent as `Bearer sk_...` answers `401` with a hint about Basic.
- The bearer path is the customer's: HS256 with `jwtSecret` (or `jwtPublicKey`), `actor_type`
  must be `user`, and the user row is **not** read: a token of a deleted user still passes.
- `/admin` requests get an empty `RestrictedFields` and no `allowed` list: every field is
  allowed (`AllowedFieldFilter` is skipped when `allowed` is empty).
- The routes carry `authorize(policies)`; it returns at once when the RBAC module is not
  installed. A plain Medusa does not install it (no `rbac_role` table; the link tables
  `user_rbac_role` and `invite_rbac_role` exist anyway).

Ported: a plain bearer token of a `user` with an actor id, no cookie, no `Origin`,
`If-None-Match` or `x-medusa-locale` (`auth::bearer`, `admin::admin_user`). Left to Medusa:
anything else (its 401s, Basic keys, sessions, MFA). All admin routes forward when the
`rbac_role` table exists (checked once per process).

## The reads

All of them are the same code: `remoteQuery` on the entity with `req.filterableFields` and the
pagination of `prepareListQuery`, then `{ <list key>, count, offset: skip, limit: take }`; a
retrieve reads with `variables: { id }` or `filters: { id }` and takes the first row.

Facts (from the statement log):
- The list's statement is `where deleted_at is null order by <pk> asc limit L offset O` and a
  separate `count(*)`. `limit` defaults to the validator's (`createFindParams`): users, stores,
  regions 50; currencies 200; sales channels, stock locations, API keys, tax regions, shipping
  profiles 20. There is no maximum.
- `order=<field>` or `-<field>` replaces the primary key: `order by "<field>" asc|desc`, no tie
  breaker (`/admin/currencies?order=-decimal_digits` lists the three-digit currencies as
  `kwd, lyd, bhd, jod, omr`). With no `allowed` list the field is not validated.
- The stock location's root query left-joins its address (in the defaults); the tax region's
  root query left-joins its parent (`*parent`). Ported `order` only where the root reads one
  table, so the statement run here is planned the same way.
- Not found: users `404 User with id: <id> was not found`; regions `404 Region with id: <id> not
  found` and sales channels `404 Sales channel with id: <id> not found` (no "was"); stock
  locations `... was not found`; API keys `404 API Key with id: <id> was not found`; currencies
  `404 Currency with code: <code as sent> was not found`. **Stores, tax regions and shipping
  profiles answer `200 {}`** (the route writes `res.json({ x: undefined })`).
- `GET /admin/currencies/EUR` finds `eur` (the statement has `code in ('eur')`), as the store
  route.
- `GET /admin/users/me` reads the token's `actor_id` with the retrieve config;
  `404 User with id: <id> was not found` when the user is not there.
- API keys: `listApiKeys` / `listAndCountApiKeys` run `omitToken` on each row before serializing:
  `key.token = key.type === "secret" ? "" : key.token; delete key.salt`. So `salt` never shows,
  and a secret key's `token` is `""` only when the ORM read `type`: **`fields=id,token` answers
  the stored scrypt hash of a secret key** (the ORM selects `id, token` only). The defaults
  have `type`, so the dashboard's lists show `""`. A publishable key's token is the key itself
  (it is public).
- Stores: `*supported_currencies.currency` goes through the store-currency link to the currency
  module (`code in (...)`, ordered by code); `supported_locales` is `[]` in the fixture.

Left to Medusa:
- filters (`id`, `email`, `currency_code`, `type`, `is_disabled`, `country_code`, ...), `q`,
  `with_deleted`, any other query key, `limit` over 1000 or 0;
- `order` on a relation, a field not stored, a `json`/`jsonb` column, or on stock locations and
  tax regions;
- `fields=*` at the root (the reader declines a star field with no relation name, as on the
  Store API);
- relations the generic reader has not been checked against (it declines on its own).

Not ported in these units: the writes, `/admin/users/:id/roles` and `auth-providers`, invites.
