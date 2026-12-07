import { defineConfig } from "@medusajs/framework/utils"

// A plain Medusa: no custom modules, routes, workflows or links. With REDIS_URL it uses the Redis
// event bus and workflow engine, as a deployed Medusa does; rustdusa publishes its events there.
const REDIS_URL = process.env.REDIS_URL
// Optional, for tools/locking-check.sh: with LOCKING_REDIS_URL the locking module uses the Redis
// provider (`@medusajs/locking-redis`) instead of the in-memory default.
const LOCKING_REDIS_URL = process.env.LOCKING_REDIS_URL
// Optional, for tools/locking-check.sh --provider postgres: with LOCKING_POSTGRES=true the locking
// module uses the Postgres provider (`@medusajs/locking-postgres`, its `locking` table, created by
// `medusa db:migrate` run with the same variable).
const LOCKING_POSTGRES = process.env.LOCKING_POSTGRES === "true"
// MFA: with AUTH_MFA_ENCRYPTION_KEY set, defineConfig gives the default auth module that key
// (`mfa.encryption_key`) and TOTP factors can be enrolled; unset, every MFA route refuses
// (scenarios/auth-mfa-key.json sets it through "medusa_env"). Nothing to declare here.
// Optional, for the RBAC scenarios: with MEDUSA_RBAC=true the RBAC module (`@medusajs/medusa/rbac`)
// is installed, which turns on the `/rbac` routes and every route's `authorize(...)` check. Its
// tables come from `medusa db:migrate` run with the same variable (tools/scenario_diff.py does it).
// The module is Medusa Enterprise Edition (`@medusajs/rbac`, not MIT): it loads only when
// MEDUSA_LICENSE_KEY holds a Medusa license covering `rbac`; without one Medusa refuses to start.
const RBAC = process.env.MEDUSA_RBAC === "true"

module.exports = defineConfig({
  projectConfig: {
    databaseUrl: process.env.DATABASE_URL,
    redisUrl: REDIS_URL,
    http: {
      storeCors: process.env.STORE_CORS || "http://localhost:8000",
      adminCors: process.env.ADMIN_CORS || "http://localhost:9000",
      authCors: process.env.AUTH_CORS || "http://localhost:8000,http://localhost:9000",
      jwtSecret: process.env.JWT_SECRET || "supersecret",
      cookieSecret: process.env.COOKIE_SECRET || "supersecret",
    },
  },
  admin: { disable: true },
  modules: [
    ...(REDIS_URL
      ? [
          { resolve: "@medusajs/medusa/event-bus-redis", options: { redisUrl: REDIS_URL } },
          { resolve: "@medusajs/medusa/workflow-engine-redis", options: { redis: { redisUrl: REDIS_URL } } },
        ]
      : []),
    ...(LOCKING_REDIS_URL
      ? [
          {
            resolve: "@medusajs/medusa/locking",
            options: {
              providers: [
                {
                  resolve: "@medusajs/medusa/locking-redis",
                  id: "locking-redis",
                  is_default: true,
                  options: { redisUrl: LOCKING_REDIS_URL },
                },
              ],
            },
          },
        ]
      : []),
    ...(LOCKING_POSTGRES
      ? [
          {
            resolve: "@medusajs/medusa/locking",
            options: {
              providers: [
                {
                  resolve: "@medusajs/medusa/locking-postgres",
                  id: "locking-postgres",
                  is_default: true,
                },
              ],
            },
          },
        ]
      : []),
    ...(RBAC ?[{ resolve: "@medusajs/medusa/rbac" }] : []),
  ],
})
