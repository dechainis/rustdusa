# Running without Node (batch 9, infrastructure)

Sources (under `node_modules/@medusajs/`): `medusa/dist/commands/start.js` (`/health`),
`framework/dist/http/express-loader.js` (security headers, express-session), `medusa/dist/api/store/search`
(`StoreSearch`), `medusa/dist/api/auth/middlewares.js` (MFA routes: no query validators),
`auth/dist/services/auth-module.js` (`startAuthMfa_`), `auth/dist/providers/verification/token.js`,
`core-flows/dist/auth/workflows/request-verification.js`, `workflows-sdk/dist/utils/composer/create-workflow.js`
(`sourcePath`), `reference/src/subscribers/record-events.ts`.

## The measure (ADR-014)

`tools/no-node-check.sh` runs every recorded case (`tools/no-node-door.sh`: rustdusa alone, `MEDUSA_URL` on a
port where nothing listens, `RUSTDUSA_WORKER=on` writing the cases' event log) and every scenario
(`tools/scenario_diff.py --no-node`: reference plain Medusa, candidate rustdusa alone), and
`tools/no_node_report.py` writes `rust/no-node.md`. A case fails either because rustdusa forwarded it (the
fallback log names it) or because it answered differently, usually after an earlier forwarded write left the
chained database behind.

Facts that made it possible:

- Without Medusa nothing answers `GET /health`, which `app replay --ready` and the scenario checker poll first.
  Medusa registers it after every loader: `res.status(200).send("OK")` through the app-wide middlewares only
  (security headers, express-session), no CORS: `text/html; charset=utf-8`, ETag `W/"2-nOO9QiTIwXgNtWtBJezz8kv3SLc"`,
  no `Vary`/`Access-Control-Allow-Credentials`. Ported (`health.rs`).
- The cases' event log is written by the reference's `record-events` subscriber, i.e. by whichever worker consumes
  the bus. With Medusa off, rustdusa's worker must run and write it (and `.raw`).
- A `direct` scenario step goes to the candidate's Medusa: without one it answers status 0, and a capture that
  fails no longer stops the scenario (later steps that need it are `skipped`).

## EVENT_LOG.raw

`record-events.ts` appends `JSON.stringify({ line, metadata: event.metadata ?? {}, pid, at })` to
`EVENT_LOG.raw` before the line to `EVENT_LOG`. The worker now does the same (a failed `.raw` append is the
subscriber's error, `{}`, and the line is not written). `tools/worker_check.py` compares the `.raw` logs of the
two runs normalized (metadata values other than source/object/action reduced to `<set>`, events grouped by
`eventGroupId`), checks that each side's `.raw` lines are its log's lines, and leaves out the copies of
Medusa's `@EmitEvents` race as `scenario_diff.py` does.

## scenario_diff.py and non-ASCII paths

`http.client` encodes the request target as ASCII: a step path with `é` (the handle of
`scenarios/admin-catalog-depth.json`) raised `UnicodeEncodeError`. Paths are now percent-encoded as UTF-8 outside
printable ASCII, as a browser or curl sends them.

## Forwarded cases answered

- `POST /store/search` refusals: `StoreSearch` is a top-level union (not made strict by `zodValidator`) of
  `{ queries }` and `StoreSearchQuery`. Both options are generated (`STORE_SEARCH_BATCH`, `STORE_SEARCH_QUERY`)
  and joined as a `Kind::Union` run by `validation::check_kind`: `{}` → `Field 'queries' is required` (both
  options abort), `{entity, q}` → `Unrecognized fields: 'q'` (the only option that did not abort), a page over
  100 → `too big`. Filters (`z.lazy`) and an order (preprocessed) are not judged.
- Login with a `connect.sid` not signed with `COOKIE_SECRET`: express-session starts an unsaved session, sends
  no cookie, and the login route reads no session: answered as without the cookie.
- A repeated verification request of an unverified entity: `token.request` updates the one live row (unique
  index on identity, entity id, entity type): new `token_hash`, `requested_at`, `verified_at` null,
  `code_provider` `token`; `metadata` stays the row's and is what the event carries (`result.metadata ?? {}`);
  the answer is `update`'s entity, with `auth_identity: { id }` after `auth_identity_id`. A verified row still
  goes to Medusa.
- MFA routes validate no query (only `authenticate` and the body): a query string no longer declines them.
- `POST /auth/mfa/factors` for a missing identity: `startAuthMfa_` retrieves it first,
  `404 AuthIdentity with id: <id> was not found`.

## `metadata.sourcePath` of workflow executions

`createWorkflow` stores `getCallerFilePath()`, the real path of the workflow's file under the reference's
`node_modules` (a symlink resolved to this machine's directory), in every `workflow_execution` row, and the
workflow execution routes answer it. `tools/record.sh` now records with a `nodemodules` normalizer
(`/[^"\n]*/node_modules/` → `[..]`), applied to both sides of a replay, so no case carries a local path;
`tools/make-fixture.sh` writes the fixture with `"sourcePath": "reference/node_modules/..."`. The committed
fixture still holds the old path in its one `workflow_execution` row until the fixture is rebuilt (or that
`sed` is applied to it); with the normalizer, the cases pass either way.
