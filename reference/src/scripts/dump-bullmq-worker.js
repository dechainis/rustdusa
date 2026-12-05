// Writes the Lua scripts a BullMQ worker runs (to the directory BULLMQ_WORKER_OUT), from the BullMQ
// version this Medusa uses. Medusa's Redis event bus consumes `events-queue` with a BullMQ Worker;
// rustdusa's worker (rust/app/src/worker/) runs the same scripts, so the queue's keys, locks and
// events stream stay exactly as BullMQ keeps them.
//
//   BULLMQ_WORKER_OUT=../rust/app/bullmq node src/scripts/dump-bullmq-worker.js
const fs = require("node:fs")
const path = require("node:path")

const root = path.dirname(require.resolve("bullmq/package.json"))
const { version } = require("bullmq/package.json")
// [BullMQ's script file, its export, the number of keys the Rust caller passes, output file]
const scripts = [
  ["moveToActive-11", "moveToActive", 11, "move-to-active.lua"],
  ["moveToFinished-14", "moveToFinished", 14, "move-to-finished.lua"],
  ["extendLock-2", "extendLock", 2, "extend-lock.lua"],
  ["moveStalledJobsToWait-9", "moveStalledJobsToWait", 9, "move-stalled-jobs-to-wait.lua"],
]
fs.mkdirSync(process.env.BULLMQ_WORKER_OUT, { recursive: true })
for (const [file, name, keys, out] of scripts) {
  const script = require(path.join(root, "dist/cjs/scripts", `${file}.js`))[name]
  if (script.keys !== keys) {
    throw new Error(`${name} takes ${script.keys} keys, not ${keys}: the caller must change too`)
  }
  const header = `-- BullMQ ${version}, scripts/${name} (MIT, Copyright (c) Taskforce.sh Inc. and contributors).\n-- Dumped by reference/src/scripts/dump-bullmq-worker.js; do not edit.\n`
  const target = path.join(process.env.BULLMQ_WORKER_OUT, out)
  fs.writeFileSync(target, header + script.content)
  console.log(`bullmq ${version}: ${name} ${script.content.length} chars -> ${target}`)
}
