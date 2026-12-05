# Workers

What a Medusa 2.23.1 process does in the background, besides answering HTTP, and what rustdusa's
worker (`rust/app/src/worker/`, `RUSTDUSA_WORKER=on`) takes over. Phase 5 of the map: the part that
has to move before Node can be switched off.

Sources (all under `reference/node_modules/`):
- `@medusajs/framework/dist/config/config.js` (`workerMode`), `@medusajs/medusa/dist/loaders/index.js`,
  `@medusajs/medusa/dist/commands/start.js` (cluster mode)
- `@medusajs/utils/dist/event-bus/index.js` (`AbstractEventBusModuleService`),
  `@medusajs/event-bus-redis/dist/services/event-bus-redis.js`
- `@medusajs/medusa/dist/subscribers/*.js`, `@medusajs/utils/dist/common/define-config.js` (default
  modules and plugins), `@medusajs/medusa/dist/loaders/search.js`
- `@medusajs/workflow-engine-redis/dist/{loaders/redis.js,utils/workflow-orchestrator-storage.js}`,
  `@medusajs/orchestration/dist/transaction/*.js`
- `bullmq/dist/cjs/classes/{worker.js,redis-queue-backend.js,lock-manager.js,job.js}` and
  `bullmq/dist/cjs/scripts/{moveToActive-11,moveToFinished-14,extendLock-2,moveStalledJobsToWait-9}.js`
  (BullMQ 6.7.6, the only copy in the tree)

## Worker mode

`MEDUSA_WORKER_MODE` (or `projectConfig.workerMode`, which wins) is `shared` (default), `server` or
`worker`. A value outside the three leaves `workerMode` undefined: the HTTP API loads, scheduled
jobs do not, and the modules behave as in worker mode (they test `!== "server"`).

| | shared | server | worker |
|---|---|---|---|
| HTTP API (`loadEntrypoints`) | yes | yes | no |
| subscribers registered on the bus | yes | yes | yes |
| event bus BullMQ `Worker` (runs subscribers) | yes | **no** | yes |
| scheduled jobs (`src/jobs`, `JobLoader`) | yes | no | yes |
| workflow engine workers (3 queues below) | yes | no | yes |
| `workflow.schedule()` (job queue exists) | yes | no-op | yes |
| index module sync | yes | no | yes |

`medusa start --cluster --servers N --workers M` forks processes: the first N `server`, the next M
`worker`, the rest `shared`. Commands (`exec`, `db:migrate`, `user`) force `server`.

Subscribers are registered in every mode, so a `server` still publishes the jobs: the event bus
adds a job only for an event that has a subscriber (or a `*` one) **in the publishing process**.

## The event bus queue

- Queue `events-queue`, prefix `RedisEventBusService` (the class name): keys
  `RedisEventBusService:events-queue:{wait,active,prioritized,delayed,paused,completed,failed,
  stalled,stalled-check,limiter,meta,events,pc,marker,id,de,repeat,<jobId>,<jobId>:lock}`.
  Published as in [events.md](events.md) (`addPrioritizedJob`).
- Worker options: `eventBusRedisWorkerOptions` (default `{}`), so BullMQ's defaults:
  `concurrency 1`, `lockDuration 30000`, `lockRenewTime 15000`, `stalledInterval 30000`,
  `maxStalledCount 1`, `drainDelay 5`, `runRetryDelay 15000`, no limiter, no name.
  `autorun: false`; `run()` is called on `onApplicationStart`, `close()` on prepare-shutdown.
- Job options: `{removeOnComplete: true, attempts: 1, priority}` (100 for a workflow's event,
  2097151 and `internal: true` for a module's own). `removeOnFail` is unset: failed jobs are kept.
- The processor (`worker_`): runs the subscribers of the job's name, then the `*` ones, skipping
  ids in `job.data.completedSubscriberIds`; logs `Processing <name> (priority: N) which has K
  subscribers` (K counts only the named ones) unless `internal`. A subscriber that throws is
  logged and its result is the error; with `attempts: 1` (every Medusa event) the job is still
  **completed**, never failed. Only with `attempts > 1` does it save `completedSubscriberIds`
  (`updateData`) and throw to retry. The return value is the subscribers' results
  (`JSON.stringify([undefined])` = `[null]`; no subscriber: `[]`).

### BullMQ's protocol (what a worker sends)

All state changes are BullMQ's Lua scripts; a worker only calls them. Per job:

1. `moveToActive` (11 keys: wait, active, prioritized, events, stalled, limiter, delayed, paused,
   meta, pc, marker; args: key prefix, `Date.now()`, msgpack `{token, lockDuration, limiter,
   name}`): promotes due delayed jobs, pops `wait` (RPOPLPUSH) or else the lowest score of
   `prioritized`, sets `<job>:lock = token PX lockDuration`, `processedOn`, `ats += 1`, XADDs
   `active`, answers `[HGETALL job, id, rateLimitDelay, delayUntil]` or `[0, 0, ttl, nextDelayed]`.
   The token is `<worker uuid>:<n>`.
2. While the processor runs, the `LockManager` renews every lock each `lockRenewTime`
   (`extendLocks`, or `extendLock` per job: `SET lock token PX`, `SREM stalled`).
3. `moveToFinished` (14 keys: the 10 above but marker, then completed|failed, the job key,
   `metrics:<target>`, marker; args: id, timestamp, `returnvalue`|`failedReason`, value, target,
   fetch-next `1`, prefix, msgpack `{token, name, keepJobs, limiter, lockDuration, attempts,
   maxMetricsSize: "", fpof, cpof, idof, rdof}`, for a failure also msgpack
   `[failedReason, ..., stacktrace, ...]`): checks and removes the lock (`-2` missing, `-6`
   not owned), LREMs `active`, `atm += 1`, with `keepJobs.count == 0` deletes the job's keys, else
   ZADDs it to the target set; XADDs `completed`/`failed` (and `retries-exhausted`), `drained` when
   all is empty, and with fetch-next answers the next job already moved to active.
   `keepJobs` is `getKeepJobs(job.opts.removeOnComplete|removeOnFail, worker's)`: `true` →
   `{count: 0}`, unset → `{count: -1}`.
4. When drained, the worker blocks on `BZPOPMIN marker timeout` on a second connection
   (`drainDelay` 5 s, or until the next delayed job, between 1 ms and 10 s) and fetches again.
   A producer's `addPrioritizedJob` ZADDs the marker with score 0, waking it.
5. Stalled jobs: every `stalledInterval`, `moveStalledJobsToWait` (guarded by `stalled-check PX
   30000` so one worker in the cluster does it): jobs in `stalled` (the `active` list as it was
   at the previous run) with no lock go back to `wait` (`stalled` event, `stc += 1`); past
   `maxStalledCount` they get `defa` ("job stalled more than allowable limit") and the next
   worker that takes them fails them without running them. Delivery is therefore at least once:
   a job whose worker died after running the subscribers but before `moveToFinished` runs again.

## Subscribers and jobs of a plain Medusa

Default plugins: `@medusajs/draft-order` (admin only) and `@medusajs/cloud` (one workflow, no
subscribers, no jobs). Default modules with a worker side: event bus, workflow engine, search
(`search-postgres`). Not loaded by default: index (feature flag), caching (cloud with
`CACHE_REDIS_URL`), analytics. Locking defaults to the in-memory provider (no Redis keys);
notification-local and file-local have no background work.

| Subscriber (`subscriberId`) | Events | Effect |
|---|---|---|
| `configurable-notifications-handler` | `order.created` | `notificationService.createNotifications` (template `order-created-template`, channel email, `to` = `data.order.email`), errors caught and logged. No core workflow of 2.23 emits `order.created` (only `order.placed`): dead in practice. Without `order.email` MikroORM refuses the row (`Value for Notification.to is required`) and nothing is written; with it a `notification` row is written and marked `failure` (no provider for `email`; the local one is on `feed`). |
| `payment-webhook-handler` | `payment.webhook_received` | provider's `getWebhookActionAndData`, then `processPaymentWorkflow` unless the action has no `session_id` or is one it ignores. Emitted by `POST /hooks/payment/:provider` for any enabled provider (delay 5 s, 3 attempts), `system_default` included; the system provider answers `{action: "not_supported"}` with no data, so nothing runs. |
| `search-ingestion` | the events of the indexes declared in `src/search/` (`MedusaModule.getSearchIndexes()`) | `searchModule.ingest(event)`. None in a plain Medusa: subscribes to nothing. |
| `record-events` (reference only) | `*` | appends the event to `EVENT_LOG` |
| caching module strategy | `*` | only when the caching module is loaded |
| index module | entity events | only when the index module is loaded |

Scheduled jobs: none (`@medusajs/medusa/dist/jobs` does not exist; plugins have none).

So in a plain Medusa the queue only ever holds jobs whose events have a subscriber: payment
webhooks, the reference's `*`, and every event rustdusa publishes (it cannot see Node's subscriber
map and always adds the job; see events.md).

## The workflow engine (Redis)

Not on the event bus; three more BullMQ queues with the default prefix `bull`:
- `bull:medusa-workflows`: jobs `retry` (async step continuation and retry intervals),
  `step_timeout`, `transaction_timeout` (delayed jobs, ids `<type>|<workflow>|<transaction>|...`,
  `removeOnComplete`). Added only for async steps, `retryInterval` or timeouts of async flows
  (imports and exports, `reindex-search-indexes`; `timeout` on a synchronous step adds nothing).
  The worker resumes the transaction (`workflowOrchestratorService.run`).
- `bull:medusa-workflows-jobs`: job schedulers `schedule_<jobId>` for scheduled workflows and
  `src/jobs` (cron or interval), `removeOnComplete {age: 86400, count: 1000}`.
- `bull:workflows-cleaner`: job scheduler `clear-expired-executions` every 30 min: deletes
  `workflow_execution` rows past their `retention_time` (done, failed or reverted).

State: `dtrx:<workflowId>:<transactionId>` (JSON `{errors, flow}`, TTL 30 s for synchronous
flows, none with async steps; unlinked when finished), `dtrx:...:lock` (`SET NX EX 2` while
merging checkpoints of async flows), pub/sub channel `orchestrator:<workflowId>` for
`subscribe()`. Postgres `workflow_execution` (`workflow_id`, `transaction_id`, `run_id`,
`execution`, `context`, `state`, `retention_time`): written when a flow starts with async steps,
finishes with a retention time (`completeCartWorkflow`: `store: true`, 3 days), or waits to
compensate; deleted when it finishes without retention. rustdusa's writes are single database
transactions and touch none of this.

## What rustdusa's worker does

- Off by default; `RUSTDUSA_WORKER=on` starts it next to the HTTP server, on `REDIS_URL`.
- Runs BullMQ's own scripts (dumped by `reference/src/scripts/dump-bullmq-worker.js` into
  `rust/app/bullmq/`), with the same keys, tokens, msgpack options (byte for byte, tested against
  msgpackr's output), lock renewal, fetch-next, marker blocking and stalled checks, with
  concurrency 1 and BullMQ's default timings, as Medusa's worker.
- Subscribers (`worker/subscribers.rs`): an event without a plain-Medusa subscriber is completed
  (`[]`); with `EVENT_LOG` set it runs the port of the reference's `record-events` (`[null]`).
  The two plain-Medusa subscribers are ported where they write nothing: `payment.webhook_received`
  for the system provider, and `order.created` without an `order.email` (both `[null]`, then the
  wildcard's result). The rest of their cases (another payment provider, a notification with an
  address) are **failed** with a reason naming the subscriber, so they stay in the failed set for
  a Node worker to retry, instead of being completed without their work. This is where it departs
  from Medusa, which would run them. Checked by `tools/subscribers-check.sh` (both webhooks and
  two address-less notifications give the same jobs and return values as Medusa's worker and
  write nothing; the one with an address is a failure row in Medusa and a failed job here).
- Must be the queue's only consumer: Medusa in `server` mode. BullMQ has no way to leave a job to
  another worker; next to a Medusa worker, each would take jobs meant for the other.
- Does not consume the workflow engine's queues, run scheduled jobs or clean
  `workflow_execution`. A deployment that needs them keeps a Medusa `worker` for them.

Checked by `cargo test` (protocol and subscriber units; with `RUSTDUSA_TEST_REDIS` also against a
real Redis: priority order, removal on complete, the failed set, no lock left, a stalled job
recovered and completed once) and by `tools/worker-check.sh`: each scenario run with Medusa
`shared` and with Medusa `server` + rustdusa's worker gives the same answers, rows and event log,
and in both every job BullMQ added is completed exactly once.

The order in which events are processed can differ between two runs (the checker reports it as a
note, not a failure): BullMQ orders by priority only the jobs already in the queue, and an idle
worker woken by the first job of a request (a module's own event, published first) takes it
before the request's workflow event is added. Which one wins depends on timing, for Medusa's worker
as for this one; subscribers cannot rely on that order.

## Plan for the rest of phase 5

1. The rest of the two plain-Medusa subscribers: the notification with an address (a
   `notification` row marked `failure`, needs Postgres in the worker) and the webhooks of other
   providers (`processPaymentWorkflow`, under the cart lock: see [locking.md](locking.md)).
2. A subscriber registry a store can extend (its own subscribers in Rust), and for stores that
   still have Node subscribers, a way to hand their events over (a second queue fed by the Rust
   worker, consumed by a Node `worker` whose bus listens to it).
3. The workflow engine's queues, once rustdusa runs workflows with async steps (imports, exports)
   or scheduled jobs; the cleaner (one SQL statement every 30 minutes) can come first.
4. `attempts > 1` (retries with `completedSubscriberIds`), only if a ported route emits with it.
