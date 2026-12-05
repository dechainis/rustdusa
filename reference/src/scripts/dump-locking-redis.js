// Writes the Lua scripts of Medusa's Redis locking provider (`@medusajs/locking-redis`) to
// LOCKING_OUT, exactly as the provider hands them to ioredis (no header: the bytes decide the SHA1
// Redis caches them under, which rustdusa shares). rustdusa runs the same scripts to take and
// release Medusa's cart locks (rust/app/src/locking.rs).
//
//   LOCKING_OUT=../rust/app/locking node src/scripts/dump-locking-redis.js
const fs = require("node:fs")
const path = require("node:path")

const { version } = require("@medusajs/locking-redis/package.json")
const { RedisLockingProvider } = require("@medusajs/locking-redis/dist/services/redis-lock")
const scripts = {}
new RedisLockingProvider(
  {
    redisClient: {
      defineCommand(name, { numberOfKeys, lua }) {
        if (numberOfKeys !== 1) throw new Error(`${name} takes ${numberOfKeys} keys, not 1`)
        scripts[name] = lua
      },
    },
  },
  {}
)
for (const want of ["acquireLock", "releaseLock"]) {
  if (!scripts[want]) throw new Error(`locking-redis ${version} has no ${want} script`)
}
fs.mkdirSync(process.env.LOCKING_OUT, { recursive: true })
for (const want of ["acquireLock", "releaseLock"]) {
  const file = path.join(process.env.LOCKING_OUT, want.replace(/[A-Z]/g, (c) => "-" + c.toLowerCase()) + ".lua")
  fs.writeFileSync(file, scripts[want])
  console.log(`locking-redis ${version}: ${want} ${scripts[want].length} chars -> ${file}`)
}
