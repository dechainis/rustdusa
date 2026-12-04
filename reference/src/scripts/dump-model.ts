import { writeFileSync } from "node:fs"
import { ExecArgs } from "@medusajs/framework/types"
import { MedusaModule } from "@medusajs/framework/modules-sdk"
import { Modules } from "@medusajs/framework/utils"

// Writes Medusa's data model as JSON (to MODEL_OUT): for every module, its entities with their
// properties in definition order (the order Medusa serializes them in), column types, relations
// and pivot tables; and the links between modules. rustdusa reads this file instead of repeating
// Medusa's model by hand:
//
//   MODEL_OUT=../crates/rustdusa-server/medusa-model.json npx medusa exec ./src/scripts/dump-model.ts
export default async function dumpModel({ container }: ExecArgs) {
  const modules: Record<string, unknown> = {}
  for (const key of Object.values(Modules)) {
    let service: any
    try {
      service = container.resolve(key)
    } catch {
      continue
    }
    const em = service?.baseRepository_?.manager_
    if (!em?.getMetadata) {
      continue
    }
    const entities: Record<string, unknown> = {}
    for (const meta of Object.values<any>(em.getMetadata().getAll())) {
      entities[meta.className] = {
        table: meta.collection,
        primary_keys: meta.primaryKeys,
        pivot: !!meta.pivotTable,
        soft_delete: !!meta.properties?.deleted_at,
        properties: meta.props.map((p: any) => ({
          name: p.name,
          kind: p.kind,
          type: p.type,
          columns: p.fieldNames,
          column_types: p.columnTypes,
          nullable: !!p.nullable,
          persist: p.persist !== false,
          hidden: !!p.hidden,
          getter: !!p.getter,
          custom_type: p.customType?.constructor?.name,
          target: ["scalar", "embedded"].includes(p.kind) ? undefined : p.type,
          owner: p.owner,
          mapped_by: p.mappedBy,
          inversed_by: p.inversedBy,
          join_columns: p.joinColumns,
          inverse_join_columns: p.inverseJoinColumns,
          referenced_columns: p.referencedColumnNames,
          pivot_table: p.pivotTable,
          pivot_entity: p.pivotEntity,
          order_by: p.orderBy,
          fixed_order: p.fixedOrder,
          fixed_order_column: p.fixedOrderColumn,
          strategy: p.strategy,
          eager: !!p.eager,
        })),
      }
    }
    modules[key] = {
      entities,
      joiner: (({ serviceName, primaryKeys, linkableKeys, alias }: any) => ({
        serviceName,
        primaryKeys,
        linkableKeys,
        alias: (Array.isArray(alias) ? alias : [alias]).filter(Boolean).map((a: any) => ({ name: a.name, entity: a.entity ?? a.args?.entity })),
      }))(service.__joinerConfig ?? {}),
    }
  }

  const links = MedusaModule.getAllJoinerConfigs()
    .filter((c: any) => c.isLink || c.isReadOnlyLink)
    .map((c: any) => ({
      serviceName: c.serviceName,
      read_only: !!c.isReadOnlyLink,
      table: c.databaseConfig?.tableName,
      alias: (Array.isArray(c.alias) ? c.alias : [c.alias]).filter(Boolean).map((a: any) => a.name).flat(),
      primaryKeys: c.primaryKeys,
      relationships: (c.relationships ?? []).map((r: any) => ({
        serviceName: r.serviceName,
        entity: r.entity,
        primaryKey: r.primaryKey,
        foreignKey: r.foreignKey,
        alias: r.alias,
        isList: !!r.args?.isList || !!r.isList,
        deleteCascade: !!r.deleteCascade,
      })),
      extends: (c.extends ?? []).map((e: any) => ({
        serviceName: e.serviceName,
        entity: e.entity,
        fieldAlias: e.fieldAlias,
        relationship: e.relationship && {
          serviceName: e.relationship.serviceName,
          entity: e.relationship.entity,
          primaryKey: e.relationship.primaryKey,
          foreignKey: e.relationship.foreignKey,
          alias: e.relationship.alias,
          isList: !!e.relationship.isList,
        },
      })),
    }))

  const out = process.env.MODEL_OUT
  if (!out) {
    throw new Error("set MODEL_OUT to the file to write")
  }
  writeFileSync(out, JSON.stringify({ medusa: "2.23.1", modules, links }, null, 1) + "\n")
  console.log(`model: ${Object.keys(modules).length} modules, ${links.length} links -> ${out}`)
}
