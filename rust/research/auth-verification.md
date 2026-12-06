# The rest of auth, verifications, MFA and the admin user routes

Sources (under `node_modules/@medusajs/`): `medusa/dist/api/auth/` (`middlewares.js`, every
`route.js`, `validators.js`, `utils/`), `medusa/dist/api/admin/users/` (`me`, `[id]/auth-providers`,
`[id]/reset-password`, `middlewares.js`, `validators.js`), `core-flows/dist/auth/`
(`request-verification`, `generate-reset-password-token`, `validate-auth-callback`),
`auth/dist/services/auth-module.js`, `auth/dist/loaders/providers.js`,
`auth/dist/providers/verification/token.js`, `auth/dist/utils/verification-token.js`,
`auth-emailpass/dist/services/emailpass.js`, `framework/dist/http/middlewares/authenticate-middleware.js`.
Checked against a lab Medusa 2.23.1 on the fixture (slot 9) before writing the cases.

## Routing decision

Medusa declares `/auth/:actor_type/:auth_provider[/register|/reset-password|/update|/callback]`,
`/auth/:actor_type/providers` and `/auth/:auth_provider/user`. rustdusa used to register the
concrete paths (`/auth/customer/emailpass`, ...), which `tools/map.py` could not match to Medusa's
shapes. Now the router has the parameterized paths and each handler decides
(`auth_routes::emailpass_actor`): `emailpass` with the `customer` or `user` actor, read from the
raw path, is answered; any other actor type or provider is forwarded untouched. Reasons:

- Other providers (OAuth, a store's own) keep their state outside Postgres (in the provider, the
  cache module): Rust cannot answer them.
- Another actor type works with emailpass in Medusa (no `authMethodsPerActor` list), but a store
  that adds an actor type may also give it settings; only the two built-in actors are answered.
- matchit (axum) gives static segments priority, as Medusa's router does: `/auth/token/refresh`,
  `/auth/session`, `/auth/verification/*`, `/auth/mfa/factors` and `/auth/{x}/providers`,
  `/auth/{x}/user` win over `/auth/{actor_type}/{auth_provider}`. Every route under `/auth/{x}/`
  names that parameter `actor_type` (matchit refuses two names at one position); in
  `/auth/{actor_type}/user` it holds Medusa's `:auth_provider`.
- Checked in the lab: `POST /auth/customer/user` is Medusa's `[auth_provider]/user` route
  (`400 The actor type user is not allowed to use the auth provider customer`), not a login with
  provider `user`; the static `user` segment wins in both routers.

## Facts per route

- `GET /auth/:actor_type/providers`: `listAuthProviders`, filtered by the actor's
  `authMethodsPerActor` list. Default module: only `emailpass`
  (`{"id":"emailpass","identifier":"emailpass","display_name":"Email/Password Authentication",
  "flow":"credentials"}`), for every actor type (`user`'s list is `["emailpass"]`). No credential,
  the query is not read.
- `GET /auth/:actor_type/emailpass`: the login route with `req.body` empty: emailpass checks the
  password first → `401 {"type":"unauthorized","message":"Password should be a string"}`, query
  string or not (the provider reads only the body).
- emailpass on POST: `!password || !isString(password)` → `Password should be a string`, then the
  same for the email → `Email should be a string`. Extra keys are ignored by Medusa (rustdusa still
  forwards a body with other keys).
- `GET|POST .../emailpass/callback`: `validateAuthCallbackWorkflow` → the abstract provider's
  `validateCallback` throws `Callback authentication not implemented for provider emailpass`,
  turned into `401 unauthorized` with that message. Nothing is written.
- `POST /auth/:auth_provider/user`: `validateScopeProviderAssociation("user")` first (a provider
  other than emailpass → `400 not_allowed The actor type user is not allowed to use the auth
  provider <p>`, with or without a token), then `authenticate("user", "bearer",
  { allowUnregistered })` (`401 {"message":"Unauthorized"}`; a customer token too), then the route:
  `actor_id` → `400 invalid_data The user is already registered and cannot create a new account.`;
  no `user_metadata.email` → `400 invalid_data Email is required to create a user account.` (every
  emailpass token: the provider identity's user metadata is null); otherwise it links or creates a
  user (left to Medusa).
- `POST /auth/verification/request`: `authenticate("*", ["session","bearer"], { allowUnregistered,
  requireMfa: false })`, strict `VerificationRequest`, `requestVerificationWorkflow`. The `token`
  provider: the first verification of (identity, entity id, entity type) is created with
  `provider_metadata.token_hash = sha256(code)`, `code = randomBytes(32).base64url`; event
  `auth.verification_requested` `{ entity_id, entity_type, code_provider, auth_identity_id, code,
  expires_at: requested_at + 900 s, metadata }`; answer `201 { verification }` with the entity's keys
  in the order `auth_identity_id, entity_id, entity_type, code_provider, verified_at, requested_at,
  provider_metadata, metadata, created_at, updated_at, deleted_at, id`. A second request rewrites
  the row and the answer gains `auth_identity: { id }` (forwarded); a verified one is returned as
  it is (forwarded). An unknown identity: `404 You tried to set relationship auth_identity_id: ...`
  (forwarded). Another `code_provider` is resolved from the container: `500` (forwarded).
- `POST /auth/verification/confirm`: `allowUnauthenticated`, so the credential does not matter and
  the `token` provider ignores the identity. A code whose hash matches no live row → `400
  not_allowed Verification code is invalid or already used`. A match (verify, already used,
  expired, another provider) is forwarded: the code only travels in an event, no case can name it.
- MFA (`/auth/mfa/...`, since 2.15.3) is **not** behind a feature flag: the auth module always
  registers the `totp` and `recovery_code` providers. Only `GET /auth/mfa/factors` is answered, for
  an identity with no live factor (`{ "mfa_factors": [] }`); with factors (their serialization
  without `provider_metadata`) and every MFA write (TOTP secrets, challenges in the cache module
  under a lock, recovery codes) stay Medusa's. Its `authenticate` requires MFA when enabled
  (`requireMfa` defaults to `!allowUnauthenticated`): tokens with `mfa_enabled` other than `false`
  are forwarded.
- `GET /admin/users/:id/auth-providers` (2.20): the providers of the live auth identities whose
  `app_metadata.user_id` is the id; no user check (`[]` for an unknown id).
- `POST /admin/users/:id/reset-password` (2.20): `404 User with id: <id> was not found`; otherwise
  `generateResetPasswordTokenWorkflow` (no RBAC: the role checks are skipped) for the user's email,
  `emailpass`, actor `user`: the reset token row, `auth.password_reset` with metadata `{}`, and
  `200 { token }`. A user without a live emailpass identity makes the step throw (forwarded). The
  body is not read.
- `POST /admin/users/me`: `updateUsersWorkflow` on `auth_context.actor_id` then the refetch, the
  same as `POST /admin/users/:id` without `authorize` (RBAC). `users_writes::update_user` serves it.
- `/admin/users/:id/roles`: RBAC routes; a plain 2.23.1 answers Express's `404 Cannot GET` (the
  RBAC feature flag is off). Forwarded.

## Not ported

MFA writes and lists with factors, verification confirm with a matching code, repeated
verification requests, `POST /auth/:auth_provider/user` with an email (link or create a user),
OAuth providers, actor types other than `customer` and `user`.
