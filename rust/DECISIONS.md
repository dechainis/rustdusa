# Decisions

The decisions this port depends on, as short ADRs: numbered in order, never renumbered. A changed
decision gets a new ADR that supersedes the old one. `Status: accepted` means the user said so;
`Status: proposed` means it is the working assumption until the user answers (see the open
questions in [MAP.md](MAP.md)).

## ADR-001: An HTTP server with workers, ported behind a front door
Status: accepted (2026-12-04)
Context: Medusa is an HTTP backend (Store, Admin and Auth APIs) with background work (event
subscribers, a workflow engine, scheduled jobs). Its logic lives in the `@medusajs/*` packages,
not in the application's own source, so it cannot be bridged function by function.
Decision: A Rust server (`rust/app`, the front door) owns the entry point. It answers the routes
that are ported and forwards everything else to an unmodified Medusa on the same database.
Consequences: The app runs at every step. A unit is a group of routes, not a source file. The
fallback rate is the share of requests Medusa still answers.

## ADR-002: Medusa itself, nothing store-specific
Status: accepted (2026-12-04)
Context: The port started on a real store with its own routes, subscribers and modules (payment
and email providers, custom tables).
Decision: rustdusa ports Medusa's own backend only. A store's own code is wired in by that store
once rustdusa covers Medusa; until then it keeps running in the store's Medusa behind the front
door.
Consequences: No store name, data or key in this repository. Payments are checked with Medusa's
built-in `system` provider. Private recordings of the real store stay in that store's repository.

## ADR-003: The original is a plain Medusa 2.23.1 with seed data
Status: accepted (2026-12-04)
Context: Checking against a customized store would copy its customizations into the port.
Decision: `reference/` holds a plain Medusa 2.23.1 with the official starter's seed plus
`seed-extra.ts`. Every unit from the cart on is checked against it. The one file added to it,
`record-events.ts`, only writes each event to a log.
Consequences: Anyone can reproduce the checks. The model and route configs are dumped from this
Medusa (`dump-model.ts`, `dump-routes.js`), not written by hand.

## ADR-004: Equivalence bar
Status: accepted (2026-12-04)
Context: Storefronts and the admin dashboard read these answers; caches key on ETags.
Decision: Reads: the same status and the same body byte for byte (so the same ETag), and the
headers Medusa's HTTP stack adds. Writes: the same answers after mapping the ids each run
generates and the timestamps it writes; the same rows added, changed and removed; the same events
published. Medusa's bugs are kept (`200 {}` for an unknown category id) and listed in
`docs/routes.md`; fixing one is its own change, with the user's yes.
Consequences: Key order, number formatting and row order without ORDER BY are part of the port.

## ADR-005: Same database, same configuration, same wire
Status: accepted (2026-12-04)
Context: Medusa and rustdusa run side by side for the whole migration.
Decision: rustdusa uses Medusa's Postgres schema as it is, reads Medusa's settings from the same
environment variables (`DATABASE_URL`, `JWT_SECRET`, `COOKIE_SECRET`, `REDIS_URL`), and serves the
same routes, status codes and error bodies. It never migrates the schema.
Consequences: Any route can go back to Medusa by switching it off (`RUSTDUSA_PORTED=off`).

## ADR-006: Stack
Status: accepted (2026-12-04)
Context: See [research/](research/).
Decision: tokio, axum 0.8, sqlx 0.8 on Postgres, serde_json with `preserve_order`, reqwest for the
forward path, hmac/sha2 for JWTs. One binary.
Consequences: No ORM: the reader in `graph.rs` plays that part from the dumped model.

## ADR-007: Answer only what is fully understood
Status: accepted (2026-12-04)
Context: A wrong answer is worse than a forwarded one.
Decision: A ported route answers a request only when it understands every part of it and the
data holds no case it was not checked against; otherwise it forwards the request, at runtime.
Consequences: Each route documents what it declines. The fallback log says what to port next.

## ADR-008: One generic reader instead of a serializer per route
Status: accepted (2026-12-04)
Context: Medusa has 497 endpoints; most read routes select fields, load an entity graph and
write JSON.
Decision: `fields.rs` ports Medusa's field selection and `graph.rs` reads any entity from the
dumped model, with Medusa's key order and query shapes. A read route is a filter, a page and what
is special about it.
Consequences: A rule learned on one route holds for all of them. Relations of another module
are provided per route until the reader follows links.

## ADR-009: Write flows are checked as scenarios, single requests as recorded cases
Status: accepted (2026-12-04)
Context: `rust-anything app record` replays independent requests. A write flow needs the id an
earlier answer generated (a cart id), which differs in every run.
Decision: Single requests (reads, and writes on rows that exist in the fixture) are recorded
and replayed with `rust-anything app record` and `app replay`, with the database dumped after
each request. Chained flows are scenarios in `scenarios/`, run by `tools/check.sh`, which
compares answers, changed rows and events of Medusa and of rustdusa from two copies of the same
database.
Consequences: Both must pass before a unit is done.

## ADR-010: Events go to Medusa's bus
Status: accepted (2026-12-04)
Context: Subscribers, a store's own included, react to events (`cart.created`, `order.placed`).
Decision: A write served by Rust publishes the events Medusa would, on the same Redis bus
(BullMQ), until the workers themselves are ported.
Consequences: The checker compares the events of every scenario.

## ADR-011: The repository root is the port; the original is in `reference/`
Status: accepted (2026-12-04)
Context: rust-anything keeps a port's files in `<repo>/rust/`.
Decision: `rust/` holds the map, the decisions, the cases, the research and the front door
(`rust/app`). The original is `reference/`.
Consequences: `rust-anything` commands run from the root.

## ADR-012: Checkpoints
Status: superseded by ADR-023 (2026-12-06)
Context: The port spans many sessions.
Decision: Stop for the user at the end of each unit of the map (a route group), with the replay
result, the scenarios, the fallback rate and the endpoint count.
Consequences: `HANDOFF.md` is rewritten at each checkpoint.

## ADR-013: Scope of the Admin API and of features outside commerce
Status: superseded by ADR-023 (2026-12-06)
Context: 395 of the 497 endpoints are the Admin API. Some serve features a store may not use:
MFA, RBAC, translations, views and layouts of the dashboard, the index and search modules, the
`cloud` routes.
Decision: Port all of the Admin API the dashboard needs for products, orders, customers,
inventory, pricing, promotions, regions, shipping and settings. Leave MFA, RBAC, translations,
search indexes and `cloud` forwarded until the rest is done, then decide.
Consequences: Node cannot be switched off before that decision.

## ADR-014: Cutover
Status: accepted (2026-12-06)
Context: The user decides when a deployment switches.
Decision: No deployment switches to rustdusa before the whole port is done (ADR-023) and it is
validated that rustdusa alone is Medusa: every endpoint, worker, job and subscriber answered by
Rust, every recorded case and scenario identical with the fallback log empty, and Medusa's own
behavior checked against rustdusa without a Node process behind it.
Consequences: Until then rustdusa runs only locally and in the checks. `rust-anything app shadow`
on live traffic is part of that validation, before the switch.

## ADR-015: Recorded cases normalize dates
Status: accepted (2026-12-04)
Context: A write sets `created_at` to now. rust-anything turns into wildcards only what differed
between its two recording runs (minutes and seconds), so a case recorded at 21:xx failed at
22:xx.
Decision: `tools/record.sh` records with `--normalize timestamps` and a normalizer for the dates
of the database dump. That reads are exact to the byte, dates included, stays checked by
`tools/compare_reads.py`; the dates a write sets, by the scenarios (`tools/check.sh`), which
blank only dates written during the run.
Consequences: A recorded case alone does not prove a date's format; the other two checks do.

## ADR-016: An auth switch, and sessions shared with Medusa
Status: accepted (2026-12-05)
Context: The auth routes assume Medusa's default settings (`jwtOptions`, `hashConfig`,
`authMethodsPerActor`, `sessionOptions`, `cookieOptions`, `redisPrefix`, no RBAC or audit module),
which rustdusa cannot read. Sessions live in express-session's Redis store, shared by both servers.
Decision: `RUSTDUSA_AUTH=off` forwards every `/auth` route rustdusa ports; without it nothing
changes. rustdusa writes and deletes sessions in Medusa's own format (`sess:<id>`, `connect.sid`
signed with `COOKIE_SECRET`, express-session's cookie options for the `NODE_ENV` Medusa runs with,
an unset one counting as production as with `medusa start`). Every other route forwards a request
with `connect.sid`, since Medusa resaves the session on each request.
Consequences: A store with non-default auth settings switches auth off and keeps the rest ported.
Session interop is checked by `scenarios/auth-sessions.json`.

## ADR-017: The event bus is consumed with BullMQ's own scripts
Status: accepted (2026-12-05)
Context: Consuming Medusa's `events-queue` means speaking BullMQ's protocol (locks, stalled jobs,
priorities, completion) exactly.
Decision: rustdusa runs the Lua scripts dumped from the BullMQ version Medusa uses
(`reference/src/scripts/dump-bullmq-worker.js` → `rust/app/bullmq/`) instead of reimplementing the
queue. A BullMQ upgrade means dumping them again.
Consequences: The worker is as correct as BullMQ's scripts; `tools/worker-check.sh` compares it with
Medusa's worker scenario by scenario.

## ADR-018: The Rust worker is the queue's only consumer
Status: accepted (2026-12-05)
Context: BullMQ cannot hand a job to another worker: a Rust worker beside a Medusa worker would take
jobs from each other.
Decision: `RUSTDUSA_WORKER=on` is used only with Medusa in `MEDUSA_WORKER_MODE=server`. An event
whose subscriber is not ported is failed with a reason, never completed silently; a Medusa worker
can retry it.
Consequences: Turning the worker on is a deployment decision taken with Medusa's worker mode.

## ADR-019: The workflow engine and scheduled jobs come later
Status: accepted (2026-12-05)
Context: A plain Medusa has no scheduled jobs and three subscribers, none triggered by the system
payment provider; the workflow engine's own queues serve workflows with asynchronous steps.
Decision: Port them when rustdusa runs workflows with asynchronous steps. Until then, switching Node
off needs a store that does not use them, or a Medusa kept in `worker` mode.
Consequences: [research/workers.md](research/workers.md) lists what is left.

## ADR-020: The cart lock is shared with Medusa
Status: accepted (2026-12-05)
Context: Medusa serializes the writes on one cart with its locking module. Its default provider
lives in memory and cannot be shared; with `@medusajs/locking-redis` it is a Redis key. rustdusa
cannot read which provider Medusa uses. Without a shared lock, concurrent writes on one cart, one
served by each, lose updates (`tools/locking-check.sh`).
Decision: With `RUSTDUSA_LOCKING=redis`, every cart write Medusa locks takes `medusa_lock:<cart>`
with the provider's own scripts, TTL and retry loop before its transaction; past the timeout the
request is forwarded. Unset or `memory`: row lock only. Any other value: those writes go to Medusa.
Consequences: Running rustdusa in front of Medusa in production needs Medusa on
`@medusajs/locking-redis` and `RUSTDUSA_LOCKING=redis`.

## ADR-021: rustdusa's locks have their own owner
Status: accepted (2026-12-05)
Context: Medusa's cart workflows lock with the owner `*`, and any release with `*` deletes the key.
Decision: rustdusa locks as `rustdusa:<ulid>`: as exclusive against Medusa, and a compensating
Medusa workflow cannot release it.
Consequences: None for Medusa; rustdusa releases only its own locks.

## ADR-022: Subscribers are ported case by case
Status: accepted (2026-12-05)
Context: A plain Medusa's two subscribers write nothing in some cases (the system provider's
webhook, an order without email) and write rows in others.
Decision: The Rust worker completes the cases verified to write nothing; the others fail with a
reason for a Node worker to retry (refines ADR-018).
Consequences: [research/workers.md](research/workers.md) lists which cases each subscriber covers.

## ADR-023: Rust does all of it
Status: accepted (2026-12-06)
Context: ADR-012 and ADR-013 left open whether some features (MFA, RBAC, translations, search
indexes, `cloud`, workflow runs, a read that writes) could stay with Medusa, and whether the port
stops after each unit. The user's answer: it is a migration, so Rust does it.
Decision: Every endpoint, worker, job and subscriber of a plain Medusa ends answered by Rust,
the optional features included. Forwarding to Medusa is a step of the port, not a place to stay:
a request Rust does not yet understand is forwarded until its unit is ported. Where Medusa's
behavior is odd (a read that writes, a secret key's hash in a response), Rust reproduces it, as
the port keeps Medusa's behavior. The work goes on batch after batch without a stop between units;
it stops only for a decision that is the user's.
Consequences: Open questions 1, 2, 4 and 8 of [MAP.md](MAP.md) are decided. The port is done when
the fallback log stays empty for every recorded case and scenario, and Node can be switched off.


## ADR-024: Medusa Enterprise modules are out of scope
Status: accepted (2026-12-06)
Context: `@medusajs/rbac`, `@medusajs/audit` and `@medusajs/auth-oidc` are Medusa Enterprise Edition:
proprietary, loaded only with a Medusa license key, so they cannot be recorded or checked here.
Decision: ADR-023 covers Medusa's open source (MIT) code. For those modules rustdusa answers as a
Medusa without them installed; a store that installs one gets those requests forwarded.
Consequences: Validation without Node (ADR-014) is for a store without Enterprise modules.
