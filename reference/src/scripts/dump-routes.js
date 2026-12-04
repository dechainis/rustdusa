// Writes the query configuration of every Medusa API route as JSON (to ROUTES_OUT): the default
// fields, the allowed fields and the default limit each route passes to validateAndTransformQuery.
// rustdusa reads this file instead of repeating the lists by hand:
//
//   ROUTES_OUT=../rust/app/medusa-routes.json node src/scripts/dump-routes.js
const fs = require("node:fs")
const path = require("node:path")

const api = path.join(path.dirname(require.resolve("@medusajs/medusa/package.json")), "dist", "api")
const out = {}
// Every endpoint Medusa serves, from its file-based routes: `METHOD /path/:param`.
const endpoints = []
const walk = (dir) => {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) {
      walk(full)
    } else if (entry.name === "route.js") {
      const route = "/" + path.relative(api, dir).split(path.sep).join("/").replace(/\[([^\]]+)\]/g, ":$1")
      for (const method of ["GET", "POST", "PUT", "PATCH", "DELETE"]) {
        if (typeof require(full)[method] === "function") {
          endpoints.push(`${method} ${route}`)
        }
      }
    } else if (entry.name === "query-config.js") {
      const route = path.relative(api, dir).split(path.sep).join("/")
      for (const [name, value] of Object.entries(require(full))) {
        if (value && typeof value === "object" && Array.isArray(value.defaults)) {
          out[`${route}#${name}`] = {
            defaults: value.defaults,
            allowed: value.allowed ?? [],
            default_limit: value.defaultLimit,
            is_list: !!value.isList,
          }
        }
      }
    }
  }
}
walk(api)
if (!process.env.ROUTES_OUT) {
  throw new Error("set ROUTES_OUT to the file to write")
}
endpoints.sort()
fs.writeFileSync(process.env.ROUTES_OUT, JSON.stringify({ medusa: "2.23.1", endpoints, routes: out }, null, 1) + "\n")
console.log(`routes: ${endpoints.length} endpoints, ${Object.keys(out).length} query configs -> ${process.env.ROUTES_OUT}`)
