# Locking

How Medusa 2.23.1 serializes the writes of a cart, and how rustdusa's cart writes take the same
lock. Ported in `rust/app/src/locking.rs`; checked by `cargo test` (with `RUSTDUSA_TEST_REDIS`,
against a real Redis) and `tools/locking-check.sh`.

Sources (under `reference/node_modules/@medusajs/`):
- `core-flows/dist/locking/steps/{acquire-lock,release-lock}.js`
- `locking/dist/services/locking-module.js`, `locking/dist/loaders/providers.js`,
  `locking/dist/providers/in-memory.js`
- `locking-redis/dist/{loaders/index.js,services/redis-lock.js}`
- `locking-postgres/dist/services/advisory-lock.js`
- every `acquireLockStep(` under `core-flows/dist/` (listed below)

## The steps

`acquireLockStep({ key, timeout, ttl, ownerId?, provider?, retryInterval?, executeOnSubWorkflow? })`:
- skipped (`StepResponse.skip()`) inside a sub-workflow unless `executeOnSubWorkflow`: the
  refresh workflows a cart workflow runs as steps (`refreshCartItemsWorkflow`,
  `refreshPaymentCollectionForCartWorkflow`, ...) do not lock again;
- loops `locking.acquire(key, { expire: ttl, ownerId, provider })`; on an error, if
  `Date.now() >= start + timeout * 1000` it rethrows, else waits `retryInterval` (default 0.3 s)
  and tries again. So the attempts are at 0, 0.3, 0.6 ... until past the timeout;
- its compensation releases the keys with the same owner.

`releaseLockStep({ key, ownerId?, provider? })`: `locking.release(keys, { ownerId })`, also
skipped in a sub-workflow.

The cart workflows (all with no `ownerId`, so the owner is `undefined`, which the providers read as
`*` or `null`):

| Workflow | Route(s) rustdusa ports | key | timeout | ttl |
|---|---|---|---|---|
| `updateCartWorkflow` | `POST /store/carts/:id` | cart id | 2 | 10 |
| `addToCartWorkflow` | `POST /store/carts/:id/line-items` | cart id | 2 | 10 |
| `updateLineItemInCartWorkflow` | `POST /store/carts/:id/line-items/:line_id` | cart id | 2 | 10 |
| `deleteLineItemsWorkflow` | `DELETE /store/carts/:id/line-items/:line_id` | cart id | 2 | 10 |
| `addShippingMethodToCartWorkflow` | `POST /store/carts/:id/shipping-methods` | cart id | 2 | 10 |
| `updateTaxLinesWorkflow` (after `validateCartStep`) | `POST /store/carts/:id/taxes` | cart id | 2 | 10 |
| `updateCartPromotionsWorkflow` | `POST`, `DELETE /store/carts/:id/promotions` | cart id | 2 | 10 |
| `transferCartCustomerWorkflow` (only when the customer changes) | `POST /store/carts/:id/customer` | cart id | 2 | 10 |
| `createPaymentCollectionForCartWorkflow` | `POST /store/payment-collections` | body `cart_id` | 2 | 10 |
| `completeCartWorkflow` | `POST /store/carts/:id/complete` | cart id | 30 | 120 |
| `processPaymentWorkflow` (payment webhooks) | none | the session's cart id | 30 | 120 |

Not locked: `createCartWorkflow` (a new cart), `createPaymentSessionsWorkflow`. The order, draft
order, order edit and fulfillment workflows lock the order id (2/10); `createUsersWorkflow` and
`unassignRolesWorkflow` a super-admin guard key with `executeOnSubWorkflow`.

When the lock is not free within the timeout the step throws a `CONFLICT`
`Failed to acquire lock for key "<key>"`, which Medusa's error handler answers as
`409 {"type": "conflict", "message": "The request conflicted with another request. You may retry
the request with the provided Idempotency-Key."}` (seen in `tools/locking-check.sh`).

## The providers

The module's default is the in-memory provider, registered first and replaced as default by the
only configured provider or the one with `is_default`.

- In memory (`in-memory`): a `Map` in each Node process; `expire` sets an expiry checked when
  someone else asks. Nothing outside that process can see or take it: two Medusa processes (a
  cluster) do not serialize each other either.
- Redis (`@medusajs/locking-redis`, options `redisUrl`, `redisOptions`, `namespace`, and the retry
  settings `waitLockingTimeout` 5, `defaultRetryInterval` 20 ms, `maximumRetryInterval` 1000 ms,
  `backoffFactor` 2, which only `execute` uses): its own ioredis connection, no client name.
  - key: `namespace` (default `medusa_lock:`) + the lock key, e.g. `medusa_lock:cart_01...`;
  - value: the owner, `*` when none is given (every cart workflow);
  - `acquire` with `awaitQueue` false (the steps' case) runs the `acquireLock` script once per
    key: `SET key owner NX EX ttl` (`EX` only when `expire` was given: the steps always give it);
    when the key exists, `0` if its value is `*`, re-`SET ... XX EX` and `1` if it is the caller's
    owner, else `0`. `0` is the `CONFLICT` above; the step's loop retries;
  - `release` runs `releaseLock`: `DEL` when the value is still the owner (`1`), else `0`;
  - `execute` (not used by the cart workflows) takes a unique `execute:<uuid>` owner, retries
    with backoff and renews the lease every third of its 60 s.
  Because the cart workflows all use the owner `*`, a lock taken by one request is not
  re-entrant for another (`*` is refused explicitly), but any `release` with `*` deletes it.
- Postgres (`@medusajs/locking-postgres`): rows of a `locking` table (`id`, `owner_id`,
  `expiration`). Not ported.

## What rustdusa does

`RUSTDUSA_LOCKING` says which provider Medusa uses, since rustdusa cannot read `medusa-config`:
- unset or `memory`: nothing to share; the cart writes keep only their row lock
  (`select ... from cart ... for update of c`), which Medusa never takes. Two writes on the same
  cart, one in each server, are not serialized (`tools/locking-check.sh --control` shows lost
  quantity updates in that setup);
- `redis`: every route in the table above (all but the webhook) takes Medusa's lock before it
  opens its transaction, with the provider's own scripts (dumped byte for byte by
  `reference/src/scripts/dump-locking-redis.js` into `rust/app/locking/`), the same key
  (`RUSTDUSA_LOCKING_PREFIX`, default `medusa_lock:`), `EX` 10 (120 for the completion), and
  `acquireLockStep`'s loop (every 0.3 s until 2 s, 30 s for the completion). It releases the key
  after the commit and the events, and before a declined request is forwarded, so Medusa never
  waits on rustdusa for a request rustdusa hands it. When the lock stays taken past the timeout
  the request is forwarded: Medusa then waits on the lock itself and answers (a 200 if it frees
  in time, else its 409). A cancelled request releases in the background; the TTL is the last
  resort. The Redis is `RUSTDUSA_LOCKING_REDIS_URL` (the provider's `redisUrl`), default
  `REDIS_URL`;
- anything else (`postgres`, a custom provider): those routes forward everything.

rustdusa's owner is `rustdusa:<ulid>`, not `*`. Medusa's `acquireLock` refuses any value that is
not its own owner, so the lock is just as exclusive; and a Medusa `releaseLockStep` (owner `*`,
e.g. a compensation) cannot delete a lock rustdusa holds.

Small differences, none visible in an answer:
- rustdusa takes the lock before its own checks, so it also holds it for requests it then
  declines, and in the cases where Medusa does not lock (`transferCartCustomerWorkflow` with the
  same customer, `updateTaxLinesWorkflow` on a completed cart, refused before the lock). It only
  serializes more, never less.
- The timeout counts from rustdusa's first attempt; a forwarded request then waits up to the
  timeout again in Medusa.

Detection: the Redis provider leaves keys only while a lock is held and connects without a client
name, so there is nothing reliable to detect at start. When `RUSTDUSA_LOCKING` is unset and
`REDIS_URL` is, rustdusa warns at start if Medusa's `acquireLock` script is in the Redis script
cache (`SCRIPT EXISTS <sha1>`: ioredis loads it on the first lock of any Medusa using that
Redis server).

## Checked

- `cargo test` (`locking::tests`, with `RUSTDUSA_TEST_REDIS`): a key held by owner `*` makes
  rustdusa wait and give up at the timeout, rustdusa takes it as soon as Medusa's script releases
  it (TTL set), Medusa's script refuses rustdusa's key and its release leaves it, a dropped lease
  is released, `hold` forwards when the lock stays taken.
- `tools/locking-check.sh` (Medusa with `LOCKING_REDIS_URL`, an optional setting of
  `reference/medusa-config.ts`, and rustdusa with `RUSTDUSA_LOCKING=redis`): (1) a key held as
  `acquireLockStep` holds it delays a write sent to rustdusa, which answers it itself only after
  the key is deleted; (2) a key that stays held makes rustdusa forward after 2 s and Medusa answer
  409 after its own 2 s (so Medusa does lock in Redis); (3) 20 rounds of an add to Medusa and an
  add to rustdusa started together on one line item end with the quantity equal to the start plus
  every add answered 200 (61 of 61). With `--control` (rustdusa without `RUSTDUSA_LOCKING`) the same
  rounds lost updates (48 of 61 in the run of 2026-12-05).
