// Writes what Medusa's own code answers for a set of `fields` values on several routes (to
// GOLDEN_OUT): the final field list of prepareListQuery. rustdusa's port of the field selection
// is tested against this file.
//
//   GOLDEN_OUT=../crates/rustdusa-server/fields-golden.json node src/scripts/dump-fields-golden.js
const fs = require("node:fs")
const path = require("node:path")

// The framework does not export this file: reach it next to @medusajs/medusa.
const scope = path.dirname(path.dirname(require.resolve("@medusajs/medusa/package.json")))
const { prepareListQuery } = require(path.join(scope, "framework/dist/http/utils/get-query-config.js"))
const routes = JSON.parse(fs.readFileSync(path.join(__dirname, "../../../crates/rustdusa-server/medusa-routes.json"), "utf8")).routes

const inputs = [
  undefined,
  "",
  "handle,title",
  "title,*images",
  " metadata",
  "+metadata",
  "-variants,-title",
  "*variants.calculated_price, variants.inventory_quantity, metadata, tags,*categories",
  "*variants.calculated_price,+variants.inventory_quantity,*variants.images,*variants.options,+metadata,*tags,*type,*categories",
  "+secret,*sales_channels,+metadata",
  "id,email,*addresses",
  "*countries,-metadata",
  "countries.*,-countries.iso_2",
  "-id,+__proto__.x,name",
  "*products,title",
  " *category_children, *parent_category",
  "+ metadata ,-\thandle",
]
;(async () => {
  const cases = []
  for (const [key, config] of Object.entries(routes)) {
    if (!key.startsWith("store/")) continue
    for (const fields of inputs) {
      const { remoteQueryConfig } = await prepareListQuery({ fields }, { ...config, defaultLimit: config.default_limit, isList: config.is_list })
      cases.push({ route: key, fields: fields ?? null, expect: remoteQueryConfig.fields })
    }
  }
  fs.writeFileSync(process.env.GOLDEN_OUT, JSON.stringify(cases) + "\n")
  console.log(`${cases.length} cases -> ${process.env.GOLDEN_OUT}`)
})()
