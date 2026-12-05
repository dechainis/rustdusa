# Authentication

Sources (under `node_modules/@medusajs/`):
- `framework/dist/http/middlewares/authenticate-middleware.js`: `authenticate`
- `medusa/dist/api/auth/`: the routes, `middlewares.js`, `utils/generate-jwt-token.js`,
  `utils/validate-token-issued-after-credentials-update.js`, `utils/validate-verification.js`
- `auth/dist/services/auth-module.js`: `authenticate`, `register`, `applyMfaRequirement_`,
  `getAuthIdentityProviderService`
- `auth-emailpass/dist/services/emailpass.js`: the emailpass provider
- `node_modules/scrypt-kdf/scrypt.js` (4.0.0): the hash format
- `framework/dist/config/config.js`, `utils/dist/common/define-config.js`: the `http` defaults
- `framework/dist/http/express-loader.js`: express-session; `framework/dist/http/audit.js`

Facts:
- A request is authenticated by a session (`req.session.auth_context`, cookie `connect.sid`),
  a bearer JWT, or on admin routes a secret API key sent as HTTP Basic.
- The JWT is HS256 with `http.jwtSecret` (jsonwebtoken `verify`: `exp` and `nbf` in whole seconds).
  Claims, in this order: `actor_id`, `actor_type`, `auth_identity_id`, `auth_provider`,
  `mfa_enabled`, `mfa_challenge_completed_at`, `app_metadata`, `user_metadata`, then `iat` and
  `exp` appended by jsonwebtoken. `jwtExpiresIn` defaults to `"1d"` (`exp = iat + 86400`); the
  header is `{"alg":"HS256","typ":"JWT"}`.
- `actor_id` is the auth identity's `app_metadata["<actor_type>_id"]` read from the database,
  `""` without one. `app_metadata` is `{...app_metadata, [key]: id}` (an undefined id adds no key;
  a present one keeps its place). `user_metadata` is the provider identity's, `{}` when null.
- A missing or invalid credential answers `401 {"message":"Unauthorized"}`. A route error
  (`MedusaError.UNAUTHORIZED`) answers `401 {"type":"unauthorized","message":...}`.

## Login: `POST /auth/:actor_type/:auth_provider`

1. `validateScopeProviderAssociation`: the provider must be allowed for the actor
   (`http.authMethodsPerActor`; by default only `user` has a list).
2. `authModule.authenticate` → the provider. emailpass: `email` and `password` must be non-empty
   strings ("Password should be a string" is checked first, then "Email should be a string"); the
   identity is found by `provider_identities: { entity_id: email, provider }` (soft-deleted rows
   excluded); none → "Invalid email or password"; the hash is checked → same message when wrong.
   A thrown error becomes `{ success: false, error: message }`.
3. `applyMfaRequirement_`: with an enabled MFA factor that can verify, an MFA challenge is created
   (in the cache, under a lock) and the answer is `{ mfa_required, mfa_challenge, token }`.
4. `generateJwtTokenWithChecks`: `authVerificationsPerActor` (none by default), then the token
   with `mfa_enabled: false`.
5. A failure answers 401 with the provider's message (or "Authentication failed"; always that
   one when `requireActorAssociation` is set for the provider).
6. The route is audited (`auth.authenticate`), but the audit middleware only runs when the audit
   module is installed: on Medusa Cloud with a license. A plain Medusa writes nothing.

## Registration: `POST /auth/:actor_type/:auth_provider/register`

emailpass: an existing identity (same email) is returned again when its `app_metadata` is not
`isPresent` (null or `{}`) and the password matches; otherwise "Identity with email already
exists". A new one is `authIdentityService.create({ provider_identities: [{ entity_id, provider,
provider_metadata: { password: hash } }] })`: an `auth_identity` (`authid_` id, `app_metadata`
null) and a `provider_identity` (a bare ULID id, `user_metadata` null), both at the same
millisecond. No event is published. The token is `generateJwtTokenForAuthIdentity` without
`mfaEnabled`, so it lists the enabled MFA factors (`mfa_enabled` = any); its `actor_id` is `""`.

## Password hashes (scrypt-kdf)

`Scrypt.kdf(password, hashConfig ?? { logN: 15, r: 8, p: 1 })`, stored as base64 of 96 bytes:
`"scrypt"`, a version byte (0), `logN`, `r` and `p` (big-endian u32), a 32-byte random salt, the
first 16 bytes of SHA-256 of bytes 0..48, and HMAC-SHA256 of bytes 0..64 keyed with bytes 32..64
of `scrypt(password, salt, N = 2^logN, r, p, 64)`. `verify` checks the checksum, then the HMAC;
it takes the parameters from the hash. A stored value that is not 96 bytes throws
("invalid key"), which becomes a 401 with that message.

## Refresh: `POST /auth/token/refresh`

`authenticate("*", ["session", "bearer"], { allowUnregistered, requireMfa: false })`, then: no
`auth_provider` → 401; the auth identity (with provider identities) is read; a token issued
before the provider's `getCredentialsUpdatedAt` (emailpass: `provider_metadata.
password_updated_at`) → 401. With an actor id, a new token with the token's `actor_type`,
`auth_provider`, `mfa_enabled` and `mfa_challenge_completed_at`, and the database's
`app_metadata`. Without one, the login checks again (`validateAuthIdentity`, MFA, verification).

## Sessions: `POST /auth/session`, `DELETE /auth/session`

Sources: `medusa/dist/api/auth/session/route.js`, `framework/dist/http/express-loader.js`,
`express-session` 1.19.0 (`index.js`, `session/cookie.js`, `session/store.js`),
`cookie-signature` 1.0.7 (express-session's own copy), `cookie` 0.7.2, `uid-safe` 2.1.5,
`connect-redis` 11.0.0, `express` 5.3.0 (`res.clearCookie`, `res.cookie`).

- express-session runs on every request: `name` `connect.sid`, `resave: true`, `rolling: false`,
  `saveUninitialized: false`, `secret` = `sessionOptions.secret ?? http.cookieSecret`, cookie
  `{ sameSite, secure, maxAge: sessionOptions.ttl ?? 36000000, ...cookieOptions }` with
  `sameSite: false, secure: false` unless `NODE_ENV` is production or staging (then `"lax"`,
  `true`, and the cookie is only set over HTTPS). With `redisUrl` the store is connect-redis with
  the prefix `${redisPrefix ?? ""}sess:`; without it, the in-memory store.
- `POST /auth/session`: `authenticate("*", "bearer", { allowUnregistered, requireMfa: false })`:
  any actor type, a token with an actor id or else an auth identity id, MFA not checked. The
  route sets `req.session.auth_context` to the verified claims (all of them, `iat` and `exp`
  included) and answers `{ user: <claims> }`.
- A new session (no cookie came in): id `uid-safe(24)` = 24 random bytes in base64url, 32
  characters. `new Cookie(options)`: `path "/"`, `httpOnly true`, then the options in order; its
  JSON (`Cookie.prototype.data`, undefined fields dropped) is `{"originalMaxAge":36000000,
  "expires":"<ISO>","secure":false,"httpOnly":true,"path":"/","sameSite":false}`.
  `touch()` before the headers go out sets `expires = now + originalMaxAge`.
- The cookie: `connect.sid=` + `encodeURIComponent("s:" + id + "." + base64(HMAC-SHA256(secret,
  id)) without trailing "=")` + `; Path=/; Expires=<expires.toUTCString()>; HttpOnly` (cookie
  0.7.2's order: Max-Age, Domain, Path, Expires, HttpOnly, Secure, Partitioned, Priority,
  SameSite).
- The store: `SET sess:<id> JSON.stringify(session) EX ceil((expires - now) / 1000)` (36000).
  The session's JSON is `{"cookie":{...},"auth_context":{...}}` (the `Session` has only those two
  enumerable keys; `id` and `req` are hidden).
- Reading a cookie: `cookie.parse` (first pair of a name wins, quotes stripped, decoded only when
  it has a `%`, a decoding error keeps the raw value), `s:` prefix, then `unsign`: the value before
  the last `.` must sign to the same string (compared as SHA-1 hex digests). A bad signature or a
  missing session gives a fresh, unsaved session.
- `DELETE /auth/session`: `authenticate("*", ["session"], { allowUnregistered, requireMfa:
  false })`: the session's `auth_context` with an actor id or an auth identity id, otherwise
  `401 {"message":"Unauthorized"}`. `req.session.destroy` → `DEL sess:<id>`, then
  `res.clearCookie("connect.sid", cookieOptions)` → `connect.sid=; Path=/; Expires=Thu, 01 Jan 1970
  00:00:00 GMT`, and `{ success: true }`. No other cookie is set (the session is gone).
- Any other request with a live session cookie: `touch()` moves `expires`, and `resave` stores the
  session again (`SET` with the new expiry and TTL); the cookie is not sent again (`rolling` off,
  the session unchanged). This is why the ported Store routes still forward every request with a
  cookie.

`medusa start` sets `NODE_ENV=production` when it is unset (`medusa develop`: `development`), so
the reference Medusa, and a deployed one, use the production options: the stored cookie is
`"secure":true,...,"sameSite":"lax"`, and over plain HTTP express-session sends no cookie at all
(`issecure` with `proxy: true` reads `X-Forwarded-Proto`) but still stores the session. rustdusa
takes an unset `NODE_ENV` as production for the same reason.

Checked in a lab (Medusa and rustdusa on one Redis, the same login token, `POST /auth/session`):
both stored values are byte for byte the same but for `expires`, both TTLs are 36000. That run
also showed the production behaviour above (Medusa sent no cookie over HTTP).

`scenarios/auth-sessions.json` checks that Medusa serves `/store/customers/me` (and creates a
customer) with a session rustdusa made, that rustdusa logs out a session Medusa made, and that
the cookies of both have the same shape.

## Password reset: `POST /auth/:actor_type/:auth_provider/reset-password`

Sources: the route, `core-flows/dist/auth/workflows/generate-reset-password-token.js`,
`core-flows/dist/auth/steps/create-password-reset-token.js`, `auth/dist/services/auth-module.js`
(`createPasswordResetToken_`, `consumePasswordResetToken_`, `invalidatePasswordResetTokens_`,
`hashVerificationToken_`), `auth/dist/models/auth-password-reset-token.js`,
`utils/dist/auth/token.js`, `jsonwebtoken/sign.js`.

- Body `ResetPasswordRequest`: `{ identifier: string, metadata?: record }` (`metadata` defaults
  to `{}`).
- The workflow runs with `throwOnError: false` and the route always answers `res.sendStatus(201)`:
  `201`, `text/plain; charset=utf-8`, body `Created`. Whether the email exists is not leaked.
- With RBAC installed (licensed Medusa Cloud only) the workflow first checks roles; not on a
  plain Medusa.
- `createPasswordResetToken_` (one transaction): the provider identity `{ provider, entity_id }`
  (soft-deleted excluded; none → the step throws and nothing else happens: no row, no event);
  its earlier tokens are hard-deleted; `jti = crypto.randomUUID()`; a row
  `auth_password_reset_token` `{ id: authprt_<ULID>, auth_identity_id, provider_identity_id,
  entity_id, token_hash: sha256(jti) hex, expires_at: now + 900 s }`.
- The token: `jsonwebtoken.sign({ entity_id, provider, actor_type, purpose: "reset" }, jwtSecret,
  { ...jwtOptions, jwtid: jti, expiresIn: "900s" })`: claims in the order `entity_id`,
  `provider`, `actor_type`, `purpose`, `iat`, `exp` (iat + 900), `jti`.
- Event `auth.password_reset` (a workflow event: metadata `eventGroupId`), data
  `{ entity_id: identifier, actor_type, token, metadata }`. The token reaches the customer only
  through a subscriber (an email).

## Password update: `POST /auth/:actor_type/:auth_provider/update`

- `validateToken`: the bearer token verified for the route's actor type; no `entity_id`, a
  `purpose` other than `"reset"` or no `jti` → `401 {"type":"unauthorized","message":"Invalid
  token"}`. Then `consumePasswordResetToken` (one transaction): the row by `sha256(jti)` (none →
  Invalid token); expired → the row is deleted and Invalid token; its provider identity must have
  the token's provider and entity id (otherwise Invalid token, the row kept); the row is
  hard-deleted. A token is single use, and a newer reset replaces it.
- The route: `updateProvider(provider, { ...body, entity_id })`. emailpass: no password string →
  `{ success: true }` without an identity, which the route turns into `401 Unauthorized` (the
  token is consumed anyway). Otherwise the provider identity's `provider_metadata` becomes
  `{ ...old, password: <scrypt hash>, password_updated_at: <ISO now> }` (`updated_at` set), and
  the answer is `200 {"success":true}`. No event.
- After an update, `POST /auth/token/refresh` refuses tokens issued before
  `password_updated_at` (the refresh port leaves any identity with that key to Medusa).

## The auth switch: `RUSTDUSA_AUTH=off`

With it, every `/auth` route rustdusa ports (login, registration, refresh, password reset and
update, sessions) is forwarded to Medusa as it came; without it nothing changes. The rest of the
ported routes stay on, including the bearer verification of the customer routes (`auth.rs`).
For a store whose auth settings are not Medusa's defaults (the list under "Assumed" below), or to
take auth back to Medusa at once. `RUSTDUSA_PORTED=off` still switches everything off.

## Ported (`rust/app/src/auth_routes.rs`, `auth_reset.rs`, `auth_session.rs`)

- Verifying a plain bearer JWT for the customer routes (`auth.rs`).
- `POST /auth/customer/emailpass`: a JSON body of exactly `email` and `password` (non-empty
  strings), no cookie, `Authorization` or query string. Answered: the token, and the 401 for an
  unknown email or a wrong password (or no stored hash). Left to Medusa: an identity with an
  enabled MFA factor, soft-deleted identities, an auth identity with several emailpass provider
  identities, a stored hash that is not canonical base64 of 96 bytes or would need over 256 MiB.
- `POST /auth/customer/emailpass/register`: the same request rules. Answered: a new identity, the
  same identity again, and "Identity with email already exists".
- `POST /auth/token/refresh`: a valid bearer token with an actor id, `auth_provider` emailpass,
  `mfa_enabled: false`, no MFA completion, an empty body or a JSON object; left to Medusa when the
  identity is missing or its password was ever changed.
- Metadata with keys JavaScript would reorder (array indices) or numbers it would print
  differently is left to Medusa.

Assumed (Medusa's defaults, which rustdusa cannot read from the environment): no
`requireActorAssociation`, `authVerificationsPerActor`, `authMethodsPerActor.customer`,
`jwtOptions` or `jwtExpiresIn`, provider `hashConfig`, no audit module; no `JWT_PUBLIC_KEY`
(checked: with it set, everything here is forwarded). A store that sets any of them must switch
these routes off.

- `POST /auth/customer/emailpass/reset-password` (`auth_reset.rs`): a JSON body of `identifier`
  (a non-empty string) and optionally `metadata` (an object whose key order and numbers
  JavaScript keeps), no `Authorization`, cookie or query string. Answered: the 201 for an unknown
  email (or one whose provider identity is soft-deleted), and for a known one the token row, the
  token and the event. Left to Medusa: other bodies (its 400s), a soft-deleted auth identity.
- `POST /auth/customer/emailpass/update` (`auth_reset.rs`): a JSON body of exactly `password`, a
  non-empty string, and a bearer token rustdusa verifies. Answered: the update, and `Invalid
  token` for a token of another actor or purpose or without `entity_id` or `jti`, and for an
  unknown, consumed, replaced or expired reset token or one whose identity does not match. Left
  to Medusa: an expired or unverifiable JWT, no password (Medusa consumes the token, then 401), a
  soft-deleted or ambiguous identity, `provider_metadata` that is not an object.
- `POST /auth/session` (`auth_session.rs`): a bearer token rustdusa verifies, with an actor id or
  an auth identity id, claims JavaScript keeps in order, no cookie, no query string, an empty
  body or a JSON object, `NODE_ENV` neither production nor staging, `COOKIE_SECRET` and
  `REDIS_URL` set. Answered: the session in Redis, the cookie and `{ user }`.
- `DELETE /auth/session`: one `Cookie` header whose `connect.sid` is signed with `COOKIE_SECRET`
  and names a stored session with an actor or an auth identity. Answered: the session deleted,
  the cookie cleared, `{ success: true }`. Left to Medusa: everything else (its 401s).

Assumed for sessions: no `sessionOptions` (name, ttl, secret, store), `cookieOptions` or
`redisPrefix`; Medusa's session store is the Redis of `REDIS_URL`. A store that sets any of them
must switch auth off (`RUSTDUSA_AUTH=off`).

## The `user` actor (admin users)

The `/auth/:actor_type/:auth_provider/...` routes take the actor from the path; for `emailpass`
nothing in them depends on it but `validateScopeProviderAssociation` and the token:

- `authMethodsPerActor.user` defaults to `["emailpass"]` (`defineConfig`: `DEFAULT_USER_AUTH_METHODS`,
  plus `cloud` on Medusa Cloud with OAuth set up); `customer` has no list, so every provider is
  allowed. emailpass passes for both.
- Registration (`POST /auth/user/emailpass/register`) runs the same provider `register`: the
  identity is found by email whatever actor it belongs to, so an email that already has any actor
  (`app_metadata` present, e.g. a customer's) answers `401 Identity with email already exists`, and
  a new one gets the actorless token with `actor_type: "user"`. An admin user is then created by
  accepting an invite with that token (`POST /admin/invites/accept`, left to Medusa).
- Password reset and update (`/auth/user/emailpass/reset-password`, `/update`): the same workflow
  and provider; `actor_type` goes into the reset token and the `auth.password_reset` event, and the
  update's `validateToken` verifies the bearer token for the route's actor (a customer's reset
  token on the user route is `Invalid token`, and the other way round).
- `POST /auth/token/refresh` and the sessions use `authenticate("*", ...)`: any actor, the token's
  own `actor_type`. They were already written for any actor; the cases now include a user's token.
- `authenticate` hard-codes `user` only for secret API keys (HTTP Basic on admin routes).

Ported (`auth_routes.rs`, `auth_reset.rs`): register, reset-password and update under
`/auth/user/emailpass`, with the customer routes' request rules; refresh and sessions answer a
user's token as a customer's.

## Other providers and OAuth

`GET /auth/:actor_type/:auth_provider` (start an OAuth login: a redirect to the provider),
`GET|POST /auth/:actor_type/:auth_provider/callback` (`validateAuthCallbackWorkflow`, the
provider's `validateCallback`, then the token), `GET /auth/:actor_type/providers`,
`POST /auth/:auth_provider/user` and the MFA and verification routes are forwarded: their state
lives in the provider (Google, GitHub, a store's own) or in Medusa's cache and locking modules,
and `emailpass` is not an OAuth provider.

Open: secret API keys, MFA, verification, sessions in production mode (a
`Secure`, `SameSite=Lax` cookie set only over HTTPS), and session authentication on the other
ported routes (they would have to resave the session as express-session does).
