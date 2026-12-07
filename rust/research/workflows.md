# Workflow engine routes and the remaining subscriber (batch 8)

Medusa 2.23.1, `@medusajs/medusa/dist/api/admin/workflows-executions`, the Redis workflow engine
(`@medusajs/workflow-engine-redis`, what the reference uses with `REDIS_URL`) and
`@medusajs/notification`. Code: `rust/app/src/admin/workflow_executions.rs`,
`admin/workflow_execution_writes.rs`, `worker/subscribers.rs`.

## Reads: timestamps and filters

- `workflow_execution.created_at`, `updated_at`, `deleted_at` are `timestamp without time zone`
  (the DML model says `dateTime`). MikroORM's Postgres driver keeps OIDs 1114/1184 as text
  (`PostgreSqlConnection`: `types.setTypeParser(oid, str => str)`), and the platform's
  `parseDate` calls `postgres-date`: the first three fraction digits become the milliseconds (the
  rest dropped, shorter fractions padded), and with no offset the `Date` is built from local
  fields (`new Date(y, m, d, h, mi, s, ms)`), so in the Medusa process's time zone. `toJSON`
  prints it in UTC with three digits. The fixture's row stored `2026-12-04 21:06:01.592` answers
  `2026-12-05T02:06:01.592Z` at UTC-5. rustdusa does the same in its own local time zone (`TZ`,
  else the system's: `chrono::Local`), the one a Node process would use in its place. Years
  before 100 (which `new Date` maps to 19xx), `BC`, `infinity` and local times in a daylight
  saving gap go to Medusa; an ambiguous local time takes the earlier instant, as `new Date` does.
  Checked byte for byte at `America/Lima` and `Asia/Kolkata` by `tools/workflows-check.sh` (the
  recorded cases mask timestamps).
- `GET /admin/workflows-executions` filters: `AdminGetWorkflowExecutionsParams` takes `q`,
  `transaction_id`, `workflow_id`, `state` (string or array) and `created_at` (operator map).
  `WorkflowsModuleService.listAndCountWorkflowExecutions` runs `prepareFilters`: without `q` the
  filters go to MikroORM as they are (`=`, `in`); ported for the three string filters. With `q`
  it builds an `$or` of `ilike` on `transaction_id`, `workflow_id`, `state` and
  `execution.runId`, and with another filter returns `{ $and: [filters, textSearch] }` with the
  **original** `filters` (which still holds `q`): left to Medusa, as `created_at` (a timestamp
  compared in the driver's time zone), `order`, `with_deleted` and a `0` limit.

## `POST /admin/workflows-executions/:workflow_id/run`

`validateAndTransformBody(AdminCreateWorkflowsRun)` (`{ input?: any, transaction_id?: string }`,
strict), now in `validation::layer` (`WORKFLOW_RUN`, generated). Then
`workflowEngineService.run(workflow_id, { input, transactionId, context: { requestId } })`:
`WorkflowsModuleService.run` copies the options through JSON and calls the orchestrator, which
builds the event handlers (closures only) and looks the id up in `MedusaWorkflow.workflows`:
unknown, `MedusaError(NOT_FOUND, 'Workflow with id "<id>" not found.')` → `404 { type:
"not_found", message }`, before anything is written or published.

The registered ids are the deployment's: `reference/src/scripts/dump-config.ts` now writes
`workflows` (`Object.keys(MedusaWorkflow.workflows)`, sorted; 343 in the reference) into
`rust/app/medusa-config.json`. `medusa exec` loads the project's and plugins' `workflows` folders,
the subscribers and core-flows; it skips the API routes and (in server mode) the jobs, and no
route or job of Medusa 2.23.1 or of `@medusajs/draft-order` defines a workflow (checked with
`grep createWorkflow(`). Without `workflows` in the file the route forwards. Running a registered
workflow is the workflow engine itself: forwarded.

## `steps/success`, `steps/failure`

Their 400s now come from `validation::layer` (`WORKFLOW_STEP`; `action` is a `z.preprocess`,
opaque to the generator, so a body with `action` reaches the route's own judge as before). The
routes have no query validator: a query string is ignored by Medusa and by the port (it made the
port decline before).

## The event streams (`subscribe`)

Both routes `res.writeHead(200, { "Content-Type": "text/event-stream", "Cache-Control":
"no-cache", Connection: "keep-alive" })` and `workflowEngineService.subscribe(...)`, writing
`event: <type>\ndata: <json>\n\n` per event. Node sends the head only with the first `write`, so
until an event comes the client receives nothing (seen: 0 bytes in 3 s). Medusa's router takes
`[workflow_id]/subscribe` before `[workflow_id]/[transaction_id]` (seen).

- Unregistered workflow id: no workflow runs under it (`run` 404s), so no event ever comes.
  rustdusa answers by never answering (a pending future, dropped when the client closes). No
  query (the `:workflow_id/:transaction_id` query validator also matches `/x/subscribe`), no
  cookie, an admin token.
- Registered workflow: the Redis engine's `notify` publishes to `orchestrator:<workflow_id>`
  only when `isFlowAsync`; the events of a synchronous run reach only the subscribers of the
  process that runs it. A subscriber outside Medusa (Rust listening on Redis) would miss them, so
  the stream goes to Medusa.

## `order.created` → `configurable-notifications-handler` with an address

`createNotifications({ template: "order-created-template", channel: "email", to:
pickValueFromObject("order.email"), trigger_type: "order.created", resource_id:
pickValueFromObject("order.id"), data: { order_id: <same> } })`:

1. in a transaction: list by idempotency keys (none), `getProviderForChannels(["email"])` (a
   cache of the **enabled** providers by channel; a plain Medusa has only `local` on `feed`),
   insert `notification` (`noti_<ULID>`, `status` `pending`, `provider_id` null);
2. outside it: no provider → `status = failure`, a `MedusaError(NOT_FOUND, "Could not find a
   notification provider for channel: email for notification id <id>")`; the `finally` updates
   the row; the error reaches the handler, which logs `Failed to send notification for
   order.created` and returns `undefined`.

No event is emitted (`notificationService_` is the internal service). Ported in the worker
(`notify_without_provider`), which now has Medusa's database. An enabled provider on `email`, a
`to` that is not a non-empty string, or an `order.id` that is not a string, `null` or missing →
the job is failed for a Medusa worker, as before. Checked by `tools/subscribers-check.sh` (same
job outcomes, same `notification` rows, same event log).
