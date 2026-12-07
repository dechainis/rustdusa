# MFA with an encryption key; the rest of users, invites and API keys

Read from `@medusajs/auth/dist/{services/auth-module.js,providers/mfa/totp.js,
providers/mfa/recovery-code.js,utils/mfa.js,utils/totp.js}`, `@otplib/{totp,uri}` 13.6.0,
`@medusajs/medusa/dist/api/auth/{mfa,utils/generate-jwt-token.js,
utils/validate-token-issued-after-credentials-update.js}`, `framework/dist/http/middlewares/
authenticate-middleware.js`, the user module (`user-module.js`) and the user, invite and API key
workflows of `core-flows`; then walked on a lab Medusa 2.23.1 (fixture copy, port 9740) with a
test key, computing TOTP codes with Medusa's own `generateTotpCode`. The refusals without a key
are in `mfa-uploads.md`.

## Secrets and codes

- Secret: `generateTotpSecret()` = 20 random bytes in RFC 4648 base32 without padding (32
  letters). Stored in `provider_metadata.secret` as `encryptSecret`: AES-256-GCM, key = SHA-256 of
  the key's UTF-8, random 12-byte IV, `v1:<iv>:<tag>:<ciphertext>` each base64url without padding.
  `provider_metadata.issuer` beside it. A test decrypts a value Medusa encrypted.
- `verifyTotpCode`: `^\d+$` and exactly 6 characters, else false (no error). Then otplib
  `verifySync` with `epochTolerance: window * period` = 30 s: counters
  `floor((now - 30) / 30)` .. `floor((now + 30) / 30)`, HMAC-SHA1, 6 digits. No replay
  protection: the same code verifies twice.
- `otpauth_url` (`@otplib/uri` `generateTOTP`): label `issuer:account` when the issuer is not
  empty, split on `:` and each part `encodeURIComponent`ed; then `secret=`, then `issuer=` when
  not empty; sha1, 6 digits and 30 s are defaults and not written. Account = `label ?? auth
  identity id` (an empty label stays empty).
- Recovery codes: 16 random bytes in hex in groups of four (`xxxx-...-xxxx`, 39 characters); the
  hash is `scrypt-kdf` (logN 15, r 8, p 1), the same 96-byte base64 format as the emailpass
  password (`auth_routes::hash_password`), of the code trimmed and lower-cased. Generating deletes
  the identity's old codes with a **hard** delete; using one deletes it.

## Answers (recorded on the lab)

- Enrol: `{ mfa_factor, secret, otpauth_url }`; the factor as `create` returns it: only `id,
  auth_identity_id, provider, status: "pending", metadata` (no dates). `metadata` is
  `{ ...(metadata ?? {}), label: label ?? undefined }`: a given label keeps the place of a
  `label` key already in metadata; an absent or null one removes it. No event.
- Listed and updated factors: `id, auth_identity_id, auth_identity: { id }, provider, status,
  metadata, created_at, updated_at, deleted_at` (`provider_metadata` deleted). `metadata` comes
  back in jsonb's key order. The list has no ORDER BY: one row is answered, several go to Medusa.
- Verify: disabled → `400 not_allowed Disabled MFA factors cannot be verified` (before the code);
  wrong code → `400 not_allowed Invalid TOTP code`; right code → the factor `enabled`, written
  only when it was pending, `auth.mfa_enabled { auth_identity_id, mfa_id, provider }` then. The
  answer of that update carries the **old** `updated_at` (the row gets the new one).
- Disable (policy `session` by default: no code checked): `disabled`, `auth.mfa_disabled` when
  it was not; an already disabled factor is not rewritten (same `updated_at`), answered alike.
- Recovery codes: `{ recovery_codes: [...] }` (`count` or 10), `auth.mfa_recovery_codes_generated
  { auth_identity_id, count }`. Route events have no `eventGroupId` (`grouped: false`).
- Login of an identity with an enabled factor: `{ mfa_required: true, mfa_challenge, token }`.
  The challenge: `id` (`authmfachal_`), `auth_identity_id`, `auth_provider`, `methods`
  (`["totp"]`, then `"recovery_code"` when the identity has codes), `expires_at` (+300 s),
  `attempts: 0`, `max_attempts: 5`, `completed_at: null`, `metadata: null`. The token is the
  actorless one: `actor_id: ""`, `mfa_enabled: true`, and `app_metadata` without the actor's id
  key (`{ ...app_metadata, user_id: undefined }`).
- Challenge verify: another identity's → 404 `MFA challenge with id "<id>" was not found`;
  completed → `400 not_allowed MFA challenge has already been completed`; expired; 5 failed
  attempts → `too many failed attempts`; a method not offered → `400 invalid_data MFA challenge
  does not support method "<m>"`; a wrong code → attempts + 1 and `Invalid MFA challenge code`
  (the fifth: `too many failed attempts`). Success: `{ token }` with the actor, `mfa_enabled:
  true` and `mfa_challenge_completed_at` (ISO). A token with a completed challenge then passes
  every `authenticate` (`getMfaRequirementError`; no core route sets `maxAgeSeconds`).

## Where challenges live

`createAuthMfaChallenge_` stores the challenge in the cache module (`auth:mfa:challenge:<id>`,
TTL = 300 s; later writes with the time left, rounded up). The reference has no cache module
configured, so the default in-memory one: a challenge exists only in the process that made it.
rustdusa does the same: a login it answers keeps the challenge in its own memory and it answers
every verification of that challenge; a challenge it does not hold goes to Medusa (it may hold
it). Only an identity that never had a factor gets the 404 here without asking.

## Users, invites, API keys (recorded)

- `POST /admin/users/:id` of a missing user: `404 User with id "<id>" not found` (the internal
  service's update), nothing written.
- `DELETE /admin/users/:id` of a missing user: `200 { id, object: "user", deleted: true }` and
  only the workflow's `user.deleted { id }` (grouped); no module event.
- `DELETE /admin/invites/:id` of a missing invite: the same with `invite.deleted`.
- `POST /admin/invites/:id/resend` of a missing invite: `400 The following invites do not exist:
  <id>`.
- `POST /admin/invites` with a live user's email: `400 User account for following email(s)
  already exist: <email>`; zod first (`AdminCreateInvite`, now in `validation.rs`).
- `POST /admin/invites/accept` with no credentials: the route's own `authenticate`: `401
  Unauthorized` (the gate leaves this route alone).
- `POST /admin/api-keys/:id/revoke` of a missing key: `200 {}` whatever number `revoke_in` is.
