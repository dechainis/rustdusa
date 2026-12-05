import { ExecArgs } from "@medusajs/framework/types"
import { ContainerRegistrationKeys, ProductStatus } from "@medusajs/framework/utils"
import {
  createCollectionsWorkflow,
  createProductCategoriesWorkflow,
  createProductTagsWorkflow,
  createProductTypesWorkflow,
  createProductsWorkflow,
  updateProductsWorkflow,
} from "@medusajs/medusa/core-flows"
import { seedPromotions } from "./seed-promotions"

// More data on top of the starter's seed, so every branch rustdusa ports is checked against
// something: tags, types and collections on products, categories three levels deep (one of them
// inactive, one internal), a draft product, a product without variants options or images, and
// metadata with numbers JavaScript and Postgres write differently, and promotions with a code
// (seed-promotions.ts).
//
//   npx medusa exec ./src/scripts/seed-extra.ts
export default async function seedExtra({ container }: ExecArgs) {
  const query = container.resolve(ContainerRegistrationKeys.QUERY)
  const { data: products } = await query.graph({ entity: "product", fields: ["id", "handle"] })
  const { data: channels } = await query.graph({ entity: "sales_channel", fields: ["id"] })
  const { data: profiles } = await query.graph({ entity: "shipping_profile", fields: ["id"] })
  const byHandle = Object.fromEntries(products.map((p: any) => [p.handle, p.id]))

  const { result: tags } = await createProductTagsWorkflow(container).run({
    input: { product_tags: [{ value: "summer" }, { value: "cotton", metadata: { weight: 1.0 } }, { value: "unused" }] },
  })
  const { result: types } = await createProductTypesWorkflow(container).run({
    input: { product_types: [{ value: "Clothing", metadata: { z: 1, a: { b: 2.50 } } }, { value: "Accessory" }] },
  })
  const { result: collections } = await createCollectionsWorkflow(container).run({
    input: {
      collections: [
        { title: "Summer", handle: "summer", metadata: { season: 2 } },
        { title: "Basics", handle: "basics" },
        { title: "Empty", handle: "empty" },
      ],
    },
  })

  const { result: top } = await createProductCategoriesWorkflow(container).run({
    input: {
      product_categories: [
        { name: "Apparel", is_active: true, metadata: { menu: true } },
        { name: "Hidden", is_active: false },
        { name: "Internal", is_active: true, is_internal: true },
      ],
    },
  })
  const { result: mid } = await createProductCategoriesWorkflow(container).run({
    input: {
      product_categories: [
        { name: "Tops", is_active: true, parent_category_id: top[0].id },
        { name: "Bottoms", is_active: true, parent_category_id: top[0].id },
      ],
    },
  })
  const { result: leaf } = await createProductCategoriesWorkflow(container).run({
    input: {
      product_categories: [{ name: "Long sleeves", is_active: true, parent_category_id: mid[0].id }],
    },
  })

  await updateProductsWorkflow(container).run({
    input: {
      products: [
        {
          id: byHandle["t-shirt"],
          type_id: types[0].id,
          collection_id: collections[0].id,
          tag_ids: [tags[0].id, tags[1].id],
          category_ids: [top[0].id, mid[0].id],
          metadata: { rating: 4.50, sold: 1200000000000, nested: { ok: true, list: [1.0, 2] } },
          weight: 0.3,
        },
        {
          id: byHandle["sweatshirt"],
          type_id: types[0].id,
          collection_id: collections[0].id,
          tag_ids: [tags[1].id],
          // Its category's parent (Tops) is not one of its own categories.
          category_ids: [leaf[0].id],
        },
        { id: byHandle["shorts"], collection_id: collections[1].id, category_ids: [mid[1].id, top[1].id, top[2].id] },
      ],
    },
  })

  await createProductsWorkflow(container).run({
    input: {
      products: [
        {
          title: "Draft Cap",
          handle: "draft-cap",
          status: ProductStatus.DRAFT,
          shipping_profile_id: profiles[0].id,
          sales_channels: [{ id: channels[0].id }],
          options: [{ title: "Size", values: ["One"] }],
          variants: [{ title: "One", sku: "CAP-ONE", options: { Size: "One" }, prices: [{ amount: 9, currency_code: "eur" }] }],
        },
        {
          title: "Gift Wrap",
          handle: "gift-wrap",
          description: "No images, no managed stock.\nSecond line with \"quotes\" and ünïcödé.",
          status: ProductStatus.PUBLISHED,
          shipping_profile_id: profiles[0].id,
          sales_channels: [{ id: channels[0].id }],
          type_id: types[1].id,
          tag_ids: [tags[0].id],
          options: [{ title: "Paper", values: ["Kraft", "White"] }],
          variants: [
            {
              title: "Kraft",
              sku: "WRAP-KRAFT",
              manage_inventory: false,
              options: { Paper: "Kraft" },
              prices: [{ amount: 2.5, currency_code: "eur" }, { amount: 3, currency_code: "usd" }],
            },
            {
              title: "White",
              sku: "WRAP-WHITE",
              manage_inventory: false,
              options: { Paper: "White" },
              prices: [{ amount: 2.75, currency_code: "eur" }],
            },
          ],
        },
      ],
    },
  })
  await seedPromotions(container)
  console.log("extra seed done")
}
