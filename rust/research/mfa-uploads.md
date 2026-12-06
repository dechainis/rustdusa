# MFA, cloud auth, files, imports, exports, payment webhook

Read from `@medusajs/medusa/dist/api/{auth/mfa,cloud,admin/uploads,admin/products/import*,
admin/*/export,hooks}`, the auth module (`services/auth-module.js`, `providers/mfa/totp.js`,
`services/mfa-provider.js`), `framework/dist/http/middlewares/authenticate-middleware.js` and
`framework/dist/zod/zod-helpers.js`, and checked on a lab copy of the fixture (plain Medusa
2.23.1, port 9790) before recording.

## Middlewares

- MFA routes: `authenticate("*", ["session", "bearer"], { allowUnregistered })`; the challenge
  verify adds `requireMfa: false`. `requireMfa` defaults to `!allowUnauthenticated`, so a token
  with `mfa_enabled` and no `mfa_challenge_completed_at` gets `401 MFA verification is required
  to complete this request` before the actor check. Then `validateAndTransformBody` (strict zod).
- `POST /cloud/auth/users`: `authenticate("user", ...)`: another actor type makes the context
  null, so `401 Unauthorized` (and no MFA check). `GET /cloud/auth` has no middleware.
- Uploads, imports and exports: the admin `authenticate` plus `authorize(...)` RBAC (a no-op
  without the RBAC module), `multer` for `POST /admin/uploads` (`array("files")`) and
  `POST /admin/products/import` (`single("file")`), zod for presigned URLs, chunked imports and
  the customer export body, `validateAndTransformQuery` for the exports.
- `/hooks/payment/:provider`: no auth, `preserveRawBody`.

## What the default configuration makes deterministic

- **No MFA encryption key.** The auth module passes `options.mfa.encryption_key` to the `totp`
  provider; the reference sets none. `start` checks for an active TOTP factor, then evaluates
  `encryptSecret(secret, getEncryptionKey_())` inside the `create` arguments: `400 invalid_data
  MFA encryption key is required to use MFA methods`, nothing written. So no factor can exist,
  and every MFA route answers its refusal. With a key, enrolment returns a random secret and
  verification needs a TOTP code: not recordable on the reference as it is (it would need a key
  in `reference/medusa-config.ts`); left to Medusa.
- `recovery_code` has no `start` and unknown providers do not resolve: a plain `Error`, so
  `500 {code, type: "unknown_error", message: "An unknown error occurred."}`.
- `retrieveAuthMfa({ id, auth_identity_id })` lists with both filters: `404 MFA factor with id
  "<id>" was not found` (the delete validates its body first; an empty body is `{}`).
- Challenges are kept in the cache module (`auth:mfa:challenge:<id>`), created only at login for
  identities with enabled factors; one of another identity is a 404 too. Answered here only for
  identities without any factor row (deleted included).
- `GET /cloud/auth` is `{ enabled: false }` unless `authMethodsPerActor.user` has `cloud`.
- File module: the local provider by default. A multipart upload writes
  `static/<Date.now()>-<name>`; `GET /admin/uploads/:id` reads the disk (`File with key <id> not
  found`); `DELETE` answers `{ id, object: "file", deleted: true }` even for a missing file but
  removes it from Medusa's disk; presigned URLs answer `url: "/admin/uploads"` with a new ULID
  file name. Only what happens before the provider is answered here.
- Exports answer `202 { transaction_id: "auto-<ULID>" }` and the background workflow writes
  `static/private-<ms>-<ms>-<entity>-exports.{csv,json}` and a notification
  (`notification.notification.created/updated`). Not recordable (new ids and file names per run);
  left to Medusa, as are the import confirmations (`setStepSuccess` on the workflow engine:
  `404 Transaction <id> could not be found.` for an unknown one).
- Webhook: an enabled provider (`pp_system_default`) emits `payment.webhook_received` with the
  request headers (host included) and the raw body as a Buffer, `delay: 5000, attempts: 3`; the
  front door's bus helper has no delayed jobs and the host differs behind it: left to Medusa. A
  provider that is not enabled: `res.status(400).send("Webhook Error: ...")`, `text/html`.

## zod messages (recorded)

`Invalid request: ` then up to three issues joined by `; `, in the schema's key order:
`Field 'x' is required`, `Value for field 'x' too small, expected at least: '1'`,
`... too big, expected at most: '50'`, `Expected type: 'number' for field 'count', got: 'x'`,
`Expected type: 'int' ...` for a fraction, `Unrecognized fields: 'x'`, enum
`Expected: 'csv, json' for field 'format', but got: 'xml'`. Where the strict object's issue goes
among other issues, fractions outside the bounds, and wrong types that are arrays or objects
were not recorded: forwarded.
