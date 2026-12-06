# Authentication answers: Medusa's 401s in Rust

Sources (under `node_modules/`): `@medusajs/framework/dist/http/router.js` (the order of the
global middlewares), `routes-loader.js` (`AUTHENTICATE`, `CORS`), `routes-sorter.js`,
`middlewares/authenticate-middleware.js`, `middlewares/bodyparser.js`,
`middlewares/ensure-publishable-api-key.js`; `@medusajs/medusa/dist/api/auth/middlewares.js`,
`api/store/*/middlewares.js`, `api/auth/utils/validate-token.js`,
`api/auth/utils/validate-scope-provider-association.js`, `api/auth/[actor_type]/[auth_provider]/`;
`@medusajs/api-key/dist/services/api-key-module-service.js` (`authenticate_`);
`@medusajs/auth/dist/services/auth-provider.js` (`retrieveProviderRegistration`);
`jsonwebtoken` 9.0.3 `verify.js`, `decode.js`; `jws` (`decode`, `isValidJws`); `utils/dist/common/
define-file-config.js`.

## Where Medusa authenticates, and what runs first

`ApiLoader.load` registers, in order: the body parsers (json, text, urlencoded, each for its own
content type, on every path), then per namespace CORS and the auth middleware: `/admin`
(`authenticate("user", ["bearer", "session", "api-key"])`), `/rbac`
(`authenticate(rbacActorTypes ?? ["user"], ["bearer", "session"])`), `/store` (the publishable key
check, the locale, then `authenticate("customer", ["bearer", "session"], { allowUnauthenticated })`,
which never refuses). The route middlewares (validators, a route's own `authenticate`) come after.

- The auth middleware skips a route whose file exports `AUTHENTICATE = false`: in Medusa only
  `GET /admin/feature-flags` and `POST /admin/invites/accept`. A path no route matches is still
  authenticated (then 404), but CORS only runs for a matched route (`routesFinder.find(path,
  method)`), so its 401 has no `Vary`/`Access-Control-Allow-Credentials`.
- Route files with `defineFileConfig({ isDisabled })` are not loaded when the module is missing:
  every `/rbac` route (RBAC), `/admin/audit-logs` (audit), `/admin/users/:id/roles` (RBAC). Their
  401s come without CORS headers (recorded: `zzzzzzzz-rbac-034-roles-no-token`).
- Store: `/store/customers/me{*splat}` (method `ALL`) is in the sorter's `regex` bucket (its
  segment has a `*`), which sorts before the `static` validators of `/store/customers/me...`; the
  other store routes list `authenticate` first in their own entry, and no global (method-less)
  middleware matches them. So after the publishable key check, the customer `authenticate` is
  the first thing that can refuse.
- `/auth`: the static routes (`/auth/session`, `/auth/token/refresh`, `/auth/mfa/...`,
  `/auth/verification/request`) sort before the `/auth/:actor_type/:auth_provider` middleware
  that also matches the three-segment ones. `/auth/:auth_provider/user` runs
  `validateScopeProviderAssociation("user")` before `authenticate("user", "bearer",
  { allowUnregistered })`.

## `authenticate`

1. API key (only when the actor types are exactly `["user"]`): `authorization.split(" ")`, a
   `basic` scheme (any case) and a non-empty token; the token base64-decoded (`Buffer.from`)
   unless it starts with `sk_`; one trailing `:` dropped; it must start with `sk_`. Then
   `apiKeyModule.authenticate`: the secret keys with `redacted = token[0..6] + "***" +
   token[-3..]`, not revoked or `revoked_at > now`, not deleted, and `scrypt(token, salt, 64)` (Node
   defaults, hex) equal to the stored token. A match passes with the key as actor.
2. Session: `req.session.auth_context` of a permitted actor type. Any request with express-session's
   cookie is left to Medusa here (it resaves the session even on a 401).
3. Bearer: `/(\S+)\s+(\S+)/` on the header (the first two words), `bearer` in any case, then
   `jsonwebtoken.verify(token, jwtPublicKey ?? jwtSecret, jwtVerifyOptions ?? jwtOptions)`
   (`jwtOptions` is `{ expiresIn }` by default, which `verify` does not read). Failures throw and
   count as no context. Then `isActorTypePermitted` (`"*"` or the token's `actor_type`).
4. `requireMfa ?? !allowUnauthenticated`: with a truthy `mfa_enabled` and no
   `mfa_challenge_completed_at`, `401 {"message":"MFA verification is required to complete this
   request"}`.
5. A truthy `actor_id` passes; with `allowUnregistered`, a truthy `auth_identity_id` passes.
6. On the admin routes, `Bearer sk_...` (split on single spaces) answers the hint
   `401 {"message":"A secret API key was passed as a Bearer token. ..."}`.
7. Otherwise `401 {"message":"Unauthorized"}`.

`jsonwebtoken.verify` with a string secret: three parts; jws's `isValidJws`
(`/^[a-zA-Z0-9\-_]+?\.[a-zA-Z0-9\-_]+?\.([a-zA-Z0-9\-_]+)?$/`); the header decoded as Latin-1 and
parsed, falsy → null; `typ: "JWT"` makes jws `JSON.parse` the payload (a throw), otherwise
jsonwebtoken keeps the string unless it parses to an object; an empty signature throws; the
algorithms default to `HS256/384/512` for a secret (`createPublicKey` fails first); the signature
is the base64url HMAC compared as a string; `nbf` must be a number not after now, `exp` a number
after now (whole seconds of `Date.now()`, no tolerance). A token without `exp` is valid.

## Bodies

`express.json` (`application/json` only, `strict`: the first character `{` or `[`, then
`JSON.parse`; charset `utf-*`; 100 kB), `express.text` (`text/plain`), `express.urlencoded`
(`extended`: `qs` with depth and parameter limits). A body they refuse is a 400/413/415 before any
`authenticate`. Routes with a `bodyParser` config only raise the size limit.

## Login, registration, reset (variants answered now)

- `validateScopeProviderAssociation`: only `user` has an `authMethodsPerActor` list by default
  (`["emailpass"]`): `user` with another provider is `400 not_allowed "The actor type user is not
  allowed to use the auth provider <p>"` on login, registration, callback, reset and update.
- Any other actor type with `emailpass` behaves as `customer` (the token's `actor_type` and the
  `<actor>_id` of `app_metadata` are the only differences; no verification is configured).
- Another provider for another actor on login (GET or POST) and registration: the module cannot
  resolve it (`AwilixResolutionError`), the call returns `{ success: false, error }` and the route
  answers `401 unauthorized` with `"\nUnable to retrieve the auth provider with id: <p>\nPlease
  make sure that the provider is registered in the container and it is configured correctly in
  your project configuration file."`.
- The login and registration routes read only `req.body.email` and `.password` (other keys and
  the query string are ignored); no body is `{}`: `Password should be a string`.
- `ResetPasswordRequest` is `{ identifier: z.string(), metadata: z.record(...).optional()
  .default({}) }`, strict: missing, wrong types (`Expected type: 'record' for field 'metadata',
  got: 'null'`) and unknown keys (`Unrecognized fields: 'x, y'`), in that order. An empty
  identifier is valid (no identity: 201). The query string is not read.
- `validateToken` (update): no token, one that does not verify or of another actor type, no
  `entity_id`, a `purpose` other than `reset` or no `jti` → `401 Invalid token`, before the body is
  read.
- `DELETE /auth/session` without a session (no cookie, an unsigned cookie, a bad signature, or a
  signed id with nothing stored): express-session makes a fresh session it does not save and
  sends no cookie, and the route's `authenticate("*", ["session"])` answers 401.

## Ported (`auth_answers.rs`, a middleware before every route)

The 401s above on the paths Medusa routes (its route list, exact case, no trailing slash) for the
admin routes (but the ones left out), the store routes that authenticate a customer (after the
publishable key check, `store::answerable`) and the `/auth` routes with an `authenticate`, when
the body passes the parsers (no body; JSON object or array with no charset or UTF-8; `text/plain`;
no or another content type) and declares its length. A token is judged exactly as jsonwebtoken
does (any `HS*` algorithm, `nbf`, a missing `exp`, non-object payloads) or left to Medusa (JSON
that `serde_json` refuses but JavaScript reads: lone surrogates). A Basic secret key is checked
against the database (scrypt only for keys with the same redaction).

Left to Medusa: a session cookie, an `Origin`, `JWT_PUBLIC_KEY`, a token without a configured
`JWT_SECRET`, a Basic token that is not plain base64, several `Authorization` or `Cookie` headers,
URL-encoded or encoded bodies, `/rbac`, audit logs and user roles, and everything that passes
`authenticate` (the route answers or forwards as before).

Assumed (Medusa's defaults, as for the other auth routes): no `jwtVerifyOptions`/`jwtOptions`
beyond `expiresIn`, `rbacActorTypes` unset, the default auth module (`emailpass` alone), no
`sessionOptions`, no audit module.
