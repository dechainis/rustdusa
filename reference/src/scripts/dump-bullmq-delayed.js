// Writes the Lua script BullMQ runs to add a delayed job (to BULLMQ_OUT), from the BullMQ version
// this Medusa uses. Medusa's Redis event bus adds an event emitted with a `delay` with it (the
// payment webhook's `payment.webhook_received`); rustdusa runs the same script.
//
//   BULLMQ_OUT=../rust/app/bullmq/add-delayed-job.lua node src/scripts/dump-bullmq-delayed.js
const fs = require("node:fs")
const path = require("node:path")

const root = path.dirname(require.resolve("bullmq/package.json"))
const { version } = require("bullmq/package.json")
const { addDelayedJob } = require(path.join(root, "dist/cjs/scripts/addDelayedJob-6.js"))
if (addDelayedJob.keys !== 6) {
  throw new Error(`addDelayedJob takes ${addDelayedJob.keys} keys, not 6: the caller must change too`)
}
const header = `-- BullMQ ${version}, scripts/addDelayedJob (MIT, Copyright (c) Taskforce.sh Inc. and contributors).\n-- Dumped by reference/src/scripts/dump-bullmq-delayed.js; do not edit.\n`
fs.mkdirSync(path.dirname(process.env.BULLMQ_OUT), { recursive: true })
fs.writeFileSync(process.env.BULLMQ_OUT, header + addDelayedJob.content)
console.log(`bullmq ${version}: ${addDelayedJob.content.length} chars -> ${process.env.BULLMQ_OUT}`)
