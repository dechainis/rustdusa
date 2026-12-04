// Writes the Lua script BullMQ runs to add a prioritized job (to BULLMQ_OUT), from the BullMQ
// version this Medusa uses. Medusa's Redis event bus adds every event with it; rustdusa runs the
// same script to publish the events of the writes it serves.
//
//   BULLMQ_OUT=../rust/app/bullmq/add-prioritized-job.lua node src/scripts/dump-bullmq.js
const fs = require("node:fs")
const path = require("node:path")

const root = path.dirname(require.resolve("bullmq/package.json"))
const { version } = require("bullmq/package.json")
const { addPrioritizedJob } = require(path.join(root, "dist/cjs/scripts/addPrioritizedJob-9.js"))
if (addPrioritizedJob.keys !== 9) {
  throw new Error(`addPrioritizedJob takes ${addPrioritizedJob.keys} keys, not 9: the caller must change too`)
}
const header = `-- BullMQ ${version}, scripts/addPrioritizedJob (MIT, Copyright (c) Taskforce.sh Inc. and contributors).\n-- Dumped by reference/src/scripts/dump-bullmq.js; do not edit.\n`
fs.mkdirSync(path.dirname(process.env.BULLMQ_OUT), { recursive: true })
fs.writeFileSync(process.env.BULLMQ_OUT, header + addPrioritizedJob.content)
console.log(`bullmq ${version}: ${addPrioritizedJob.content.length} chars -> ${process.env.BULLMQ_OUT}`)
