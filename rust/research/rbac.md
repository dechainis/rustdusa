# RBAC routes (`/rbac/*`, `/admin/users/:id/roles`)

Medusa 2.23.1, `@medusajs/medusa/dist/api/rbac/**` and `api/admin/users/[id]/roles{,/[role_id]}`.
28 endpoints: GET/POST `/rbac/policies`, GET/POST/DELETE `/rbac/policies/:id`, GET
`/rbac/policies/:id/roles`, GET `/rbac/policies/assignable`, GET/POST `/rbac/roles`,
GET/POST/DELETE `/rbac/roles/:id`, GET `/rbac/roles/assignable`, GET/POST/DELETE
`/rbac/roles/:id/{policies,users,assignments}`, DELETE `/rbac/roles/:id/policies/:policy_id`,
GET `/rbac/me/permissions`, GET/POST/DELETE `/admin/users/:id/roles`, DELETE
`/admin/users/:id/roles/:role_id`. All `@since 2.22.3`.

## The switch: the RBAC module, not a feature flag

Every one of these route files ends with
`defineFileConfig({ isDisabled: () => !MedusaModule.isInstalled(Modules.RBAC) })`. There is no
feature flag (`medusa/dist/feature-flags` has `backend_hmr`, `caching`, `index_engine`,
`view_configurations` only). The module `@medusajs/medusa/rbac` is installed:

- by naming it in `medusa-config`: `modules: [{ resolve: "@medusajs/medusa/rbac" }]` (its loaders
  seed the `Super Admin` role `RBAC_SUPER_ADMIN_ROLE_ID` with the `*:*` policy, and the core
  policies; nobody is assigned the role), then `medusa db:migrate` for its tables (`rbac_role`,
  `rbac_policy`, `rbac_role_policy`, `rbac_role_assignment`); or
- on Medusa Cloud (`EXECUTION_CONTEXT=medusa-cloud`) when `MEDUSA_LICENSE_KEY` verifies and lists
  the `rbac` feature (`utils/dist/common/define-config.js`, `isLicensed(LicenseFeature.RBAC)`).

The plain reference Medusa has neither: no `rbac_role` table (the link tables `user_rbac_role`,
`invite_rbac_role` exist anyway).

## Without the module (what is ported)

`framework/dist/http/router.js`: `dynamicImport` skips disabled files, and
`#registerExpressHandler` skips a middleware whose matcher's route file is disabled
(`#isRouteFileDisabled`). So nothing is registered under these paths, and a request meets:

1. The body parsers on `/` (`json`, `text`, `urlencoded`, express 5 / body-parser 2): a JSON body
   that does not parse (strict: object or array) is a `400`; over `100kb` a `413`; an unknown
   `Content-Encoding` a `415`.
2. Restricted fields, then the namespace's CORS and authentication. `/admin`:
   `authenticate("user", ["bearer", "session", "api-key"])`. `/rbac`:
   `authenticate(http.rbacActorTypes ?? DEFAULT_RBAC_ACTOR_TYPES (["user"]), ["bearer",
   "session"])`, CORS from `http.rbacCors || http.adminCors`. The routes finder finds no route,
   so nothing opts out of auth (no token: `401 Unauthorized`) and the CORS middleware adds no
   header.
3. Express's final handler (finalhandler 2.1.1): `404`, body
   `createHtmlDocument("Cannot " + method + " " + encodeUrl(pathname))` (the pathname of
   `originalUrl`, no query string; `escape-html` on the message), headers
   `Content-Security-Policy: default-src 'none'`, `X-Content-Type-Options: nosniff`,
   `Content-Type: text/html; charset=utf-8`, plus Medusa's `X-Frame-Options: SAMEORIGIN`. No ETag
   (`If-None-Match` changes nothing, but is left to Medusa with the rest of the ported routes).

Ported (`rust/app/src/rbac.rs`): that 404 for the 28 method/path pairs, when
`admin::admin_user` accepts the request (bearer of a `user`, no cookie/Origin/If-None-Match/
locale, no `rbac_role` table), the path is made of `[A-Za-z0-9/._~-]` (nothing to encode or
escape), there is no `Content-Encoding`, and the body is empty or a JSON object sent as JSON within
100kb. Forwarded: everything else (401s, other bodies, other methods such as POST on
`/rbac/me/permissions`, which Medusa also answers with the 404 page), and every request once the
module is installed.

Recorded: `rust/inputs/zzzzzzzz-rbac.jsonl` (43 requests) and the earlier
`zzzzzzz-auth-users-061-admin-roles`, now served here.

## With the module (not ported yet: next unit)

What a port has to reproduce, read from the code:

- `authorize(policies)` (`framework/dist/http/middlewares/authorize.js`) on these routes and on
  every other admin route: no `actor_id` → `403 Forbidden`; roles from `resolveRoles`
  (`http/utils/resolve-roles.js`: `rbacModule.retrieveActorAuthzContextConfig(actor_type)`,
  `buildAuthzContext` → grantees, then `rbac_role_assignment` rows of those grantees, unscoped or
  of `req.rbac_context.scope`); none → `403 Forbidden`; permissions from `listRolePermissions`
  (the roles' policies, sorted); each required `(resource, operation)` granted by itself,
  `resource:*`, `*:operation` or `*:*` (`isGranted`), else `403 Insufficient permissions.
  Required policies: <keys>`. Reads are cached (`RBAC_CACHE_TTL`, tags cleared on the module's
  mutation events): a port reading Postgres directly agrees only while invalidation is exact.
- The query config middlewares read `req.rbac_context.policies` to filter the requested fields.
- `/rbac/me/permissions`: the universe of persisted `(resource, operation)` pairs without
  wildcards, the actor's expanded grants, assigned roles sorted by name, covered roles.
- Writes through `createRbacRolesWorkflow`, `updateRbacRolesWorkflow`, `deleteRbacRolesWorkflow`,
  `assignRolesWorkflow` / `unassignRolesWorkflow` (granting actor checks: an actor may only grant
  what it holds), with their events.
- `/admin/users/:id/roles` GET: `listAndCountRbacRoleAssignments({ reference: "user",
  reference_id })` with `relations: ["role"]`, answer `{ roles: [{...role, scope}], count, offset,
  limit }`.

To record it the checks need a second reference: the RBAC module enabled by an env toggle in
`reference/medusa-config.ts`, a template database migrated with it, and an admin user assigned
the super admin role (or a narrower one) by the scenario. Until then, Rust forwards every RBAC
request on such a Medusa, as it forwards every admin route there (`admin::rbac_installed`).
