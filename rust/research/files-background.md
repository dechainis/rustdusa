# Files, exports, delayed webhook events and the MFA key (batch 7)

Follows [mfa-uploads.md](mfa-uploads.md), which ported the refusals. Read from
`@medusajs/file-local/dist/services/local-file.js`, `@medusajs/file/dist/services/file-module-service.js`,
`@medusajs/core-flows/dist/{file,customer,notification}`, `json-2-csv` 5.6.0 (with `deeks` and
`doc-path`), `@medusajs/notification` and `notification-local`, `event-bus-redis`,
BullMQ 6.7.6 (`redis-queue-backend.js`: `addJobToTransaction`, `optsAsJSON`),
`@medusajs/orchestration` (`retrieveExistingTransaction`), `workflow-engine-redis`
(`workflow-orchestrator-storage.js` `get`), `@medusajs/auth` (`providers/mfa/totp.js`,
`utils/mfa.js`) and `@medusajs/utils` `define-config.js`; checked on a lab Medusa on a copy of
the fixture (slot 10, port 9800) and by `scenarios/files-background.json` and
`scenarios/auth-mfa-key.json`.

## Local file provider

- Directory: `upload_dir` and `private_upload_dir` both default to `<cwd>/static`; URL
  `backend_url` (`http://localhost:9000/static`) + `/` + key. rustdusa needs the directory:
  `RUSTDUSA_FILE_DIR` (`tools/rust-server.sh` points it at `reference/static`). Unset: every
  route that touches a file is forwarded.
- `POST /admin/uploads` (multer `array("files")`, memory storage): each file's buffer as base64
  to `uploadFilesWorkflow`; `decodeFileContent` re-encodes and compares, so the bytes written are
  the uploaded bytes. Key `<Date.now()>-<originalname>` (public), answer
  `{ files: [{ id: key, url }] }` in input order. No rows, no events.
- `GET /admin/uploads/:id`: `listFiles({ id })` → `getPresignedDownloadUrl`: `fs.access` the
  path; missing → `404 File with key <id> not found`; outside the directory →
  `400 Invalid file key: <id>`. `fields=url` gives `{ url, id }` (left to Medusa).
- `DELETE /admin/uploads/:id`: `fs.access(W_OK)` + `unlink`, `ENOENT` ignored; always
  `{ id, object: "file", deleted: true }`.
- rustdusa answers only plain keys (`[A-Za-z0-9._-]`, not `.`/`..`), files (not directories),
  multipart bodies whose parts are all files of the field `files`, no query. `Date.now()` differs
  between runs, so uploads are checked by the scenario with an `opaque_patterns` entry, not by
  recorded cases.

## Payment webhook of an enabled provider

`eventBus.emit({ name: "payment.webhook_received", data: { provider, payload: { data: req.body,
rawData: req.rawBody, headers: req.headers } } }, { delay: 5000, attempts: 3 })`, then
`res.sendStatus(200)` (`OK`, `text/plain`). `provider` is the path segment as given (not the
`pp_` id). No body: `data` is `{}` and `rawData` is absent (`verify` never ran). The job options
are `buildEvents`' `{ removeOnComplete: true, attempts: 1, priority: 100 }` overridden by the emit
options (`attempts` keeps its place, `delay` is appended), `jobId`/`deduplication`/`telemetry`
undefined and dropped by `optsAsJSON`; with `delay > 0` BullMQ uses `addDelayedJob` (6 keys:
marker, meta, id, delayed, completed, events). The event log shows `metadata.grouped: false`.
rustdusa adds the same job (`background::emit_delayed`, script dumped by
`reference/src/scripts/dump-bullmq-delayed.js`). The headers are the request's as received
(a scenario step sets `host` so both runs log the same); rustdusa declines repeated header names,
non-ASCII values and bodies with non-integer numbers (whose re-serialization could differ).
The Rust worker completes the system provider's webhook (`[null]`, see workers.md); retries
(`attempts: 3`) only matter when a subscriber fails.

## Product import confirmations

`setStepSuccess` → `registerStepSuccess` → `getTransactionAndStepFromIdempotencyKey`: the Redis
engine's storage lists `workflow_execution` by `(workflow_id, transaction_id)` (and reads the
Redis checkpoint only next to a row). No row → `404 Transaction <id> could not be found.`
(workflows `import-products-as-chunks` and, deprecated, `import-products`). A row (a waiting
import) is forwarded.

## Customer export

`exportCustomersWorkflow`: `notifyOnFailureStep`, `collectCustomerIdsToExportStep` (async,
background: pages of `batch_size` or 200, `query.graph` with no ORDER BY), the
`customerDataExport` hook (nothing in a plain Medusa), `exportCustomersStep` (batches of
`batch_size` or 50, fields `DEFAULT_FIELDS` + the route's `deleted_at`, JSON or CSV), the file
by `getUploadStream({ filename: "<ms>-customer-exports.<ext>" })` (private: key
`private-<ms>-<filename>`), `useQueryGraphStep` on the file (its URL), `sendNotificationsStep`.
Observed on the lab Medusa:

- The answer is `202 { transaction_id: "auto-<ULID>" }`; no `workflow_execution` row is left.
- JSON: `[` + records joined by `,` + `]`; a record is the customer with `id, email, first_name,
  last_name, company_name, phone, has_account, created_by, created_at, updated_at, metadata,
  deleted_at`, then `addresses` (every column), `groups` (`id`, `name`), `orders` (`[]`, or with
  `total` and the link's `customer_id`). The default format is JSON.
- CSV: `json2csv` with `arrayIndexesAsKeys`, `expandNestedObjects`, `expandArrayObjects`,
  `preventCsvInjection`, `emptyFieldValue: ""`: header = union of the deep keys of the batch's
  records in first-seen order (`addresses.0.city`, `metadata.vip`; empty arrays give no key), a
  missing path or `null`/`""` is empty, strings that do not read as a number lose leading
  `= + - @ \t \r` (after blanks): `+49 30 000000` becomes `49 30 000000`; values with `,` `"` or
  a line break are quoted. Only the first batch writes the header; batches are joined by `\n`.
- Notification: one row `channel feed, template admin-ui, to <actor_id>, provider_id local`,
  `data { title: "Customer export", description: "Customer export completed successfully!",
  file: { filename, url, mimeType } }`, created `pending` then updated `success`
  (`external_id` stays null); events `notification.notification.created` and `.updated`
  (module events, grouped).

rustdusa (`background::plan_customer_export`) answers no filter or one `email`, when no exported
customer has an order (order totals are not computed there), the reader can write every record,
and the `feed` channel has exactly one enabled provider; the reads happen before the `202`, the
file, the notification and its events after it, in a spawned task. Records keep Postgres' order
for the same statements Medusa runs (no ORDER BY), as the graph reader does elsewhere.

## MFA with an encryption key

Medusa reads `AUTH_MFA_ENCRYPTION_KEY` itself: `defineConfig` gives the default auth module
`mfa.encryption_key` from it. So the switch is that variable (no `medusa-config.ts` change;
a comment there says so), and `tools/scenario_diff.py` lets `medusa_env` set it, for Medusa and
rustdusa. rustdusa reads the same variable (`auth_mfa::mfa_key`): with it, enrolment (a random
secret, AES-256-GCM with a SHA-256 of the key, `v1:iv:tag:data` in `provider_metadata.secret`)
goes to Medusa; `start` with an active factor (`400 not_allowed An active TOTP factor already
exists for this auth identity`, before the key is read) is answered with or without a key.
Verification needs the secret decrypted (the GCM tag decides whether it throws), so it stays
with Medusa.

## Left

- Product, order and inventory item exports (product CSV columns, order totals), customer
  exports with orders or with other filters.
- Product imports (CSV parsing, the chunked workflow waiting for confirmation in the workflow
  engine) and their confirmation once a transaction exists.
- MFA enrolment and verification with a key (AES-256-GCM, TOTP, recovery codes hashed with
  `scrypt-kdf`), challenges (kept in the cache module, in memory by default).
- Files of another provider (S3) or with provider options.
