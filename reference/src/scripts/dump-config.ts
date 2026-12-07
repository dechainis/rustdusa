import { writeFileSync } from "node:fs"
import { dirname, join, resolve } from "node:path"
import { ExecArgs } from "@medusajs/framework/types"
import { MedusaModule } from "@medusajs/framework/modules-sdk"
import { MedusaWorkflow } from "@medusajs/framework/workflows-sdk"
import {
  ContainerRegistrationKeys,
  DmlEntity,
  FeatureFlag,
  Modules,
  discoverFeatureFlagsFromDir,
  toSnakeCase,
} from "@medusajs/framework/utils"

// Writes the part of Medusa's configuration rustdusa answers from (to CONFIG_OUT), so the Rust
// server never has to ask a running Medusa for it (ADR-014/023, rust/research/config.md):
//
// - `flag_definitions`: every feature flag Medusa registers, in its registration order (the order
//   of `featureFlagRouter.listFlags()`), with its default and its environment variable. Medusa
//   finds them in the project's `feature-flags` folders, in `@medusajs/medusa/dist/feature-flags`
//   and in each loaded module's folder. rustdusa resolves each value itself when it starts, as
//   `registerFeatureFlag` does: the environment variable, then `featureFlags`, then the default.
// - `feature_flags`: the `featureFlags` of medusa-config.
// - `plugins`: the names `GET /admin/plugins` lists (`defineConfig` adds `@medusajs/draft-order`
//   and `@medusajs/cloud`).
// - `modules`: `MedusaModule.getModuleKeys()` of this boot (its order is the order the modules
//   finished loading, not fixed: see rust/research/config.md).
// - `search`: whether the search module is installed and the indexes its options define.
// - `translatable_entities`: `DmlEntity.getTranslatableEntities()` (the fields each model marks
//   `.translatable()`), what the translation module compares its settings against.
// - `workflows`: the ids registered with `MedusaWorkflow` (sorted), the workflows
//   `POST /admin/workflows-executions/:workflow_id/run` can run: core-flows, the project's and the
//   plugins' `workflows` folders. `medusa exec` skips only the API routes and (in server mode) the
//   jobs, and no route or job of Medusa 2.23.1 defines a workflow of its own.
//
//   CONFIG_OUT=../rust/app/medusa-config.json npx medusa exec ./src/scripts/dump-config.ts
export default async function dumpConfig({ container }: ExecArgs) {
  const config: any = container.resolve(ContainerRegistrationKeys.CONFIG_MODULE)

  const dirs: [string, number][] = [
    [process.cwd(), 2],
    [join(dirname(require.resolve("@medusajs/medusa/package.json")), "dist"), 2],
  ]
  for (const resolution of MedusaModule.getAllModuleResolutions() as any[]) {
    const path = resolution?.resolutionPath
    if (typeof path === "string") {
      try {
        dirs.push([resolve(dirname(require.resolve(path, { paths: [process.cwd()] }))), 1])
      } catch {
        // Not a file module (an external or an inline module): no flag folder.
      }
    }
  }
  const definitions = new Map<string, any>()
  for (const [dir, depth] of dirs) {
    for (const def of await discoverFeatureFlagsFromDir(dir, depth)) {
      if (!definitions.has(def.key)) {
        definitions.set(def.key, def)
      }
    }
  }
  const flag_definitions = FeatureFlag.listFlags().map(({ key }: { key: string }) => {
    const def = definitions.get(key)
    if (!def) {
      throw new Error(`feature flag ${key} has no definition`)
    }
    return { key, default_val: def.default_val, env_key: def.env_key }
  })

  const plugins = (config.plugins ?? []).map((p: any) => (typeof p === "string" ? p : p.resolve))

  let search: { installed: boolean; indexes: string[] } = { installed: false, indexes: [] }
  if (container.hasRegistration(Modules.SEARCH)) {
    const module: any = container.resolve(Modules.SEARCH)
    search = { installed: true, indexes: [...(module.indexes_?.keys?.() ?? [])] }
  }

  const translatable_entities = DmlEntity.getTranslatableEntities().map((e: any) => ({
    entity_type: toSnakeCase(e.entity),
    fields: e.fields,
  }))

  const out = process.env.CONFIG_OUT
  if (!out) {
    throw new Error("set CONFIG_OUT to the file to write")
  }
  const body = {
    medusa: "2.23.1",
    flag_definitions,
    feature_flags: config.featureFlags ?? {},
    plugins,
    modules: MedusaModule.getModuleKeys(),
    search,
    translatable_entities,
    workflows: Object.keys(MedusaWorkflow.workflows).sort(),
  }
  writeFileSync(out, JSON.stringify(body, null, 1) + "\n")
  console.log(
    `config: ${flag_definitions.length} flags, ${plugins.length} plugins, ` +
      `${body.modules.length} modules, ${translatable_entities.length} translatable entities, ` +
      `${body.workflows.length} workflows -> ${out}`
  )
}
