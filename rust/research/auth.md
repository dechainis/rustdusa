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

POST stores the bearer token's claims in `req.session.auth_context` and answers
`{ user: <claims> }`; DELETE destroys the session and clears the cookie. The session is
express-session's (`connect.sid`, signed with `cookieSecret`, `resave: true`, `rolling: false`,
`saveUninitialized: false`, ten hours), stored in Redis (connect-redis) when `redisUrl` is set,
in memory otherwise. Not ported: rustdusa would have to write the store's format, sign the
cookie and keep express-session's touch and resave rules; every request with a cookie is left to
Medusa anyway.

## Ported (`rust/app/src/auth_routes.rs`)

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

Open: sessions, secret API keys, MFA, verification, password reset, the `user` actor.
