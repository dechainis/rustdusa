import { ExecArgs } from "@medusajs/framework/types"
import { ContainerRegistrationKeys } from "@medusajs/framework/utils"
import {
  createCartWorkflow,
  createTaxRatesWorkflow,
  createTaxRegionsWorkflow,
} from "@medusajs/medusa/core-flows"

// Tax rates, so the tax lines rustdusa ports are checked against something. All of them in Italy,
// a country of the starter's region that no other case or scenario ships to, so nothing recorded
// before them changes:
// - the country's region (the starter's, `tp_system`) gets a default rate of 22 and a rate of 10
//   for the products of type Clothing (a rule on the product type, which beats the default);
// - a province region, `it-mi` (no provider of its own: only a country region has one), with a
//   combinable default of 2.5: an item shipped there gets that rate and its parent region's best
//   one;
// and a cart of its own (metadata `{ "fixture": "taxes" }`) with one item, two T-shirts (Clothing),
// no email and no address. One item, so that a request writes at most one tax line per table:
// rows created in the same millisecond get ULIDs in no stable order, which a recorded case's
// effects cannot hold (scenarios/cart-taxes.json checks several items and provinces).
//
// Run after seed.ts, seed-extra.ts and tools/fixture_steps.py (see tools/make-fixture.sh):
//   npx medusa exec ./src/scripts/seed-taxes.ts
export default async function seedTaxes({ container }: ExecArgs) {
  const query = container.resolve(ContainerRegistrationKeys.QUERY)
  const { data: regions } = await query.graph({
    entity: "tax_region",
    fields: ["id", "country_code", "province_code"],
  })
  const italy = regions.find((r: any) => r.country_code === "it" && !r.province_code)
  const { data: types } = await query.graph({ entity: "product_type", fields: ["id", "value"] })
  const clothing = types.find((t: any) => t.value === "Clothing")
  const { data: products } = await query.graph({
    entity: "product",
    fields: ["handle", "variants.id", "variants.sku"],
  })
  const variant = (handle: string) =>
    products
      .find((p: any) => p.handle === handle)
      .variants.slice()
      .sort((a: any, b: any) => (a.id < b.id ? -1 : 1))[0].id
  const { data: storeRegions } = await query.graph({ entity: "region", fields: ["id"] })
  const { data: channels } = await query.graph({ entity: "sales_channel", fields: ["id"] })

  await createTaxRatesWorkflow(container).run({
    input: [
      { tax_region_id: italy.id, rate: 22, code: "IT-VAT", name: "IVA", is_default: true },
      {
        tax_region_id: italy.id,
        rate: 10,
        code: "IT-RED",
        name: "IVA ridotta",
        rules: [{ reference: "product_type", reference_id: clothing.id }],
      },
    ],
  })
  await createTaxRegionsWorkflow(container).run({
    input: [
      {
        country_code: "it",
        province_code: "it-mi",
        parent_id: italy.id,
        default_tax_rate: { rate: 2.5, code: "IT-MI", name: "Milano", is_combinable: true },
      },
    ],
  })

  await createCartWorkflow(container).run({
    input: {
      region_id: storeRegions[0].id,
      sales_channel_id: channels[0].id,
      metadata: { fixture: "taxes" },
      items: [
        { variant_id: variant("t-shirt"), quantity: 2 },
      ],
    },
  })
  console.log("tax seed done")
}
