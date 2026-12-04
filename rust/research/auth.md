# Authentication

Sources (under `node_modules/@medusajs/`):
- `framework/dist/http/middlewares/authenticate-middleware.js`: `authenticate`
- `medusa/dist/api/auth/`: the routes, `utils/generate-jwt-token.js`
- `auth/dist/`: the auth module and its emailpass provider (scrypt-kdf hashes)

Facts:
- A request is authenticated by a session (`req.session.auth_context`, cookie `connect.sid`),
  a bearer JWT, or on admin routes a secret API key sent as HTTP Basic.
- The JWT is HS256 with `http.jwtSecret` (jsonwebtoken `verify`: `exp` and `nbf` in whole seconds).
  Claims: `actor_id`, `actor_type`, `auth_identity_id`, `auth_provider`, `mfa_enabled`,
  `mfa_challenge_completed_at`, `app_metadata`, `user_metadata`, `iat`, `exp` (one day).
- Registration returns a token with an empty `actor_id`; it is only good for creating the actor.
- A missing or invalid credential answers `401 {"message":"Unauthorized"}`.

Ported today: verifying a plain bearer JWT (`rust/app/src/auth.rs`). Open: sessions (they need
the Redis store of express-session), issuing tokens (login, register, refresh), password hashes,
secret API keys, MFA, verification.
