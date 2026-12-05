import { ExecArgs } from "@medusajs/framework/types"
import { createPromotionsWorkflow } from "@medusajs/medusa/core-flows"

// Promotions with a code, for the cart promotion routes (POST/DELETE /store/carts/:id/promotions).
// None is automatic: several ported cart routes leave a store with an automatic promotion to
// Medusa, and an automatic one would change every cart write recorded before it. None has a
// campaign or rules. Called at the end of seed-extra.ts; it was also run alone on the fixture of
// 2026-12-04 so that no other row changed:
//
//   npx medusa exec ./src/scripts/seed-promotions.ts
export async function seedPromotions(container: ExecArgs["container"]) {
  await createPromotionsWorkflow(container).run({
    input: {
      promotionsData: [
        {
          code: "PCT10",
          type: "standard",
          status: "active",
          application_method: { type: "percentage", target_type: "items", allocation: "across", value: 10 },
        },
        {
          code: "FIX5EACH",
          type: "standard",
          status: "active",
          application_method: {
            type: "fixed",
            target_type: "items",
            allocation: "each",
            value: 5,
            max_quantity: 2,
            currency_code: "eur",
          },
        },
        {
          code: "ORDER15",
          type: "standard",
          status: "active",
          application_method: {
            type: "fixed",
            target_type: "order",
            allocation: "across",
            value: 15,
            currency_code: "eur",
          },
        },
        {
          code: "SHIPFREE",
          type: "standard",
          status: "active",
          application_method: {
            type: "percentage",
            target_type: "shipping_methods",
            allocation: "across",
            value: 100,
          },
        },
        {
          code: "DRAFT20",
          type: "standard",
          status: "draft",
          application_method: { type: "percentage", target_type: "items", allocation: "across", value: 20 },
        },
      ],
    },
  } as any)
}

export default async function run({ container }: ExecArgs) {
  await seedPromotions(container)
  console.log("promotions seeded")
}
