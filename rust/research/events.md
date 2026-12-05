# Events

How Medusa publishes an event, and how rustdusa publishes the same one. Ported in
`rust/app/src/events.rs`; checked by every recorded write (the events are part of each case's
effects) and by the scenarios.

Sources:
- `node_modules/@medusajs/event-bus-redis/dist/services/event-bus-redis.js`: `emit`,
  `buildEvents`, `groupEvents`, `releaseGroupedEvents`, `addJobs`
- `node_modules/bullmq/dist/cjs/classes/redis-queue-backend.js`: `addJobToTransaction`,
  `addPrioritizedJobArgs`; `dist/cjs/scripts/addPrioritizedJob-9.js` (BullMQ 6.7.6)
- Redis `MONITOR` while Medusa created a cart (the ground truth for the arguments)

Facts:
- The bus is a BullMQ queue named `events-queue` with the key prefix `RedisEventBusService`, in
  the Redis database of `REDIS_URL`. A worker in each Medusa process runs the subscribers.
- During a workflow, events are staged in a Redis list (`staging:<eventGroupId>`) and released
  when it ends, in the order they were staged: the module's own events first
  (`cart.cart.created`), then the workflow's (`cart.created`).
- A job is added with BullMQ's `addPrioritizedJob` script: 9 keys (`marker`, `meta`, `id`,
  `prioritized`, `delayed`, `completed`, `active`, `events`, `pc`) and three arguments: a
  msgpack array `[prefix, "", name, timestamp, nil x 6]` (the timestamp as a float64), the JSON
  `{"data": ..., "metadata": ...}`, and the msgpack options.
- Options: `{removeOnComplete: true, attempts: 1, priority: 100}` for a workflow event; a
  module's own event has `priority: 2097151` and `internal: true`.
- Metadata: a module event carries `source`, `object`, `action`; both carry `eventGroupId`,
  `created_at` and `published_at`.

Differences that do not reach a subscriber:
- Medusa only adds a job when its own process has a subscriber for the event (or a wildcard
  one). rustdusa cannot know that and always adds it; a worker with no subscriber drops it.
- rustdusa does not stage events in Redis: it adds the jobs after its transaction commits.
- Medusa's workflow engine also keeps transaction state in Redis (`dtrx:*`). rustdusa has no
  such state: its writes are one database transaction.

The script is dumped from the BullMQ version Medusa uses
(`reference/src/scripts/dump-bullmq.js` → `rust/app/bullmq/add-prioritized-job.lua`); the
msgpack is written by hand in `events.rs` and tested against the bytes Medusa sent.

Event metadata, checked since 2026-12-04: a module event's `object` is the model's class name in
snake case (`line_item`, `shipping_method`, `payment_collection`), while its name is kebab case
(`cart.line-item.created`): `camelToSnakeCase(className)` in `@medusajs/utils`
`medusa-service.js`. The scenario event log (`reference/src/subscribers/record-events.ts`) writes
each event's `source`, `object`, `action` and whether it was grouped, so the recorded cases and
the scenarios compare them.
