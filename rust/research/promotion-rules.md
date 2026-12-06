# Promotion rules, price list prices and the small admin routes left

What Medusa 2.23.1 does on the promotion rule routes, the price list prices read and the small
admin routes of batch 5 (slot 10), read from its code and checked on a plain Medusa (the fixture,
a lab copy of it, Postgres's statement log on that copy). Ported in
`rust/app/src/admin_pricing/{promotion_rules,price_list_prices}.rs` and
`rust/app/src/admin/misc_reads.rs`; recorded in `rust/inputs/zzzzzzz-promo-misc.jsonl` and
`scenarios/promo-misc.json`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/promotions/`: `[id]/[rule_type]/route.js`,
  `rule-value-options/[rule_type]/[rule_attribute_id]/route.js`, `[id]/{rules,target-rules,
  buy-rules}/batch/route.js`, `helpers.js` (`refetchBatchRules`), `middlewares.js`,
  `query-config.js`, `validators.js`, `utils/` (`rule-attributes-map.js`,
  `rule-query-configuration.js`, `validate-rule-type.js`, `validate-rule-attribute.js`,
  `operators-map.js`)
- `core-flows/dist/promotion/workflows/{batch-promotion-rules,create-promotion-rules,
  update-promotion-rules,delete-promotion-rules}.js`, `steps/add-rules-to-promotions.js`,
  `steps/delete-promotion-rules-workflow.js`
- `promotion/dist/services/promotion-module.js` (`addPromotionRules`, `addPromotionTargetRules`,
  `addPromotionBuyRules`, `createPromotionRulesAndValues_`, `updatePromotionRules_`,
  `removePromotionRules_`), `promotion/dist/utils/validations/promotion-rule.js`
- `medusa/dist/api/admin/price-lists/[id]/{prices,prices/batch,products}/route.js`,
  `helpers.js`, `query-config.js`, `validators.js`
- `medusa/dist/api/admin/layouts/[zone]/configuration/route.js`,
  `settings/dist/services/settings-module-service.js`
- `utils/dist/modules-sdk/medusa-internal-service.js` (`applyDefaultOrdering`: every `list` and
  `listAndCount` without `order` is ordered by the primary key)

## `GET /admin/promotions/:id/:rule_type`

- `validateRuleType` (the type with `-` turned into `_` must be `rules`, `target_rules` or
  `buy_rules`): `400 invalid_data "Invalid param rule_type (<type>)"`.
- `remoteQuery` on `promotion` with `variables: { id }` and the route's fields (the promotion
  defaults). No not found: an unknown or deleted id reads nothing, and the attributes come from
  the query (`promotion_type`, `application_method_type`, `application_method_target_type`).
  With a promotion, its own values win over the query's.
- `getRuleAttributesMap(...)[ruleType]` is read with the type **as sent**: `target_rules`
  passes the check, gets `undefined`, and `ruleAttributes.filter` throws: `500 unknown_error`.
  Forwarded.
- Disguised attributes first (`currency_code` on `rules`; `apply_to_quantity` and
  `buy_rules_min_quantity` on buy-get target and buy rules), when required (`required ?? true`)
  or set on the application method: `{ ...attribute, id: undefined, attribute, attribute_label,
  operator: "eq", operator_label: "Equals", value: undefined, values }`. The two `undefined`
  keep their places and are not written. `values`: the number itself for a number field (`null`
  with a promotion, left out without one), else `[{ label: v, value: v }]` or `[]`.
- Then each stored rule of that type whose `attribute` equals an attribute's `value`, with
  `ruleQueryConfigurations[attribute.id]`: spread over its attribute (the rule's `id` replaces the
  attribute's in place), `attribute_label`, `operator_label` (`In`, `Equals`, `Not In`, else the
  operator). Rules of other attributes are dropped. A rule of a `hydrate` attribute (a stored
  `currency_code` rule) is not listed.
- Every listed entry's values are labelled: `remoteQuery` on the attribute's entity with
  `filters: { <value column>: [values] }` (rows not deleted); `label || value`.
- Rule order (statement log): the promotion's `rules` come from the pivot joined to the rule and
  the promotion's to-one relations, their values from `select ... from promotion_rule_value where
  deleted_at is null and promotion_rule_id in (...)`, which Postgres serves from the index
  `(promotion_rule_id, value)`: values sorted by value. The application method's target and buy
  rules (`*application_method.target_rules` with `...values.value`) come from **one joined
  statement** (pivot, rule, values left-joined without a `deleted_at` filter), in the order
  Postgres returns its rows: rules by first row, values by row (on a small table, insertion
  order). The generic reader reads those values with the separate statement (sorted), so the
  port runs Medusa's joined statement and puts the rules and values in its order
  (`joined_order`); it forwards when the two disagree on what is there (a soft-deleted value).
- **Found here, not fixed:** `GET /admin/promotions/:id` (ported earlier, `admin_customers`)
  writes a target rule with several values in sorted order, where Medusa writes them in the
  joined statement's order. Seen in the lab; no recorded case had a target rule with two values.

## `GET /admin/promotions/rule-value-options/:rule_type/:rule_attribute_id`

- `validateRuleType`, then `validateRuleAttribute` with only `application_method_target_type`
  (`400 "Invalid rule attribute - <id>"`): `rules` takes customer group, region, country, sales
  channel and currency code; target and buy rules the product attributes, or the shipping
  option type with `application_method_target_type=shipping_methods`.
- `query.graph` on the entity with `[label, value]`, `filters` = the query without the target
  type (`value` renamed to the value column), pagination `limit` 100: ordered by the primary
  key (`currency.code`, `region_country.iso_2`, `id` elsewhere), rows not deleted, `count`.
- `fields` and `order` are accepted and change nothing (allowed `[]`); forwarded anyway.
- `estimate_count` is added for `product` when the `index_engine` flag is on: forwarded.

## Rule batches

- `batchPromotionRulesWorkflow` runs create, update and delete in parallel, then emits
  `promotion.rules_updated` `{ id, rule_type, created: [ids by id], updated: [], deleted: [] }`.
  Both the create and the delete branch retrieve the promotion (404 when missing, from either).
- Create: `validatePromotionRuleAttributes`, one `promotionRuleService_.create` per rule (the
  pivot row with it), then all values at once. Buy rules on a standard promotion:
  `400 "Can't add buy rules to a standard promotion"`.
- Events recorded: `promotion.rules_updated`, then `promotion.promotion-rule.created` per rule,
  then `promotion.promotion-rule-value.created` per value, all grouped. No promotion row changes.
- Answer: `refetchBatchRules`, the created rules by `remoteQuery` (ordered by id; values by the
  same index as above), `updated: []`, `deleted: { ids, object: "promotion-rule", deleted: true }`.
- **Medusa bug, recorded:** when the workflow fails after the delete branch ran (an empty
  `attribute`, an unknown rule id in `update`), that branch's compensation
  (`removeRulesFromPromotionsStep`) adds back every rule of that type it read before removing,
  removed or not: each failed batch duplicates all of the promotion's rules (in one millisecond,
  so their ids sort in no stable order). For target rules the compensation even calls
  `addPromotionBuyRules`. The recorded refusals use a promotion without rules.
- `?fields=...` on a batch: `400 "Invalid request: Unrecognized fields: 'fields'"`.
- Ported: create only (target rules and rules). Forwarded: buy rules, update, delete, `fields`,
  errors.

## `GET /admin/price-lists/:id/prices`

`query.graph` on `price`, `price_list_id` = the id, the price list price fields, `limit` 50,
ordered by id. The list is not checked: an unknown id answers an empty page. `price_set` is a
joiner alias of the pricing module: the price gets `price_set_id`, the price set its `id`; the
variant comes through the `product_variant_price_set` link. The generic reader writes it.
Forwarded: `order`, filters. `POST /:id/prices/batch` (`batchPriceListPricesWorkflow`: price
sets, prices, price rules, `rules_count`) and `POST /:id/products` (it removes a product's prices
from the list) are not ported.

## `GET /admin/layouts/:zone/configuration`

`listLayoutConfigurations({ zone, user_id }, { take: 1 })`, `getSystemDefaultLayoutConfiguration`
(`is_system_default`), `getActiveLayoutScope` (the user preference `active_layout.<zone>`,
`value.scope`), each the first live row by id. The scope: the stored one when `personal` with a
personal configuration or `default`; otherwise `personal` when there is one, else `default`.
`POST` and `DELETE` (the layout workflows) are forwarded.

## The rest, left to Medusa

Measured on the plain reference:

| Route | Plain Medusa | Why it stays forwarded |
| --- | --- | --- |
| `GET /admin/feature-flags` | `200` the flags (`backend_hmr`, `caching`, `index_engine`, `view_configurations`, all false); no auth | Medusa's config and `MEDUSA_FF_*`, which rustdusa cannot see |
| `GET /admin/plugins` | `200` `@medusajs/draft-order`, `@medusajs/cloud` | `configModule.plugins` |
| `GET /admin/modules` | `200` the loaded module keys | the modules in the config |
| `GET /admin/index/details`, `POST /admin/index/sync` | `404` index module not configured | module and flag in the config |
| `GET /admin/search` | `200` results from the search module's default providers | providers and their indexes |
| `GET /admin/search-indexes`, `DELETE /:id`, `POST /:id/reindex` | `200 {search_indexes: [], enabled: true}`, `404` no index | registered providers (config) |
| `GET /admin/audit-logs`, `/:id` | Express's `Cannot GET` (404, HTML) with a token, `401` without | the audit module is not installed (a Cloud module) |
| `/admin/translations/{settings,statistics,entities,batch,settings/batch}` | settings from the module's translatable models; validation errors; empty batch answers | built at startup from the modules (ADR-013) |
| `/admin/property-labels/*`, `/admin/views/*` | `404 Route not found` | the `view_configurations` flag (config) |
| `GET /admin/uploads/:id`, `DELETE`, `POST /`, `/presigned-urls` | `404 File with key x not found`; `200` delete; `400` validation | the file provider (the local one reads and writes disk) |
| `POST /admin/workflows-executions/:id/run`, `/steps/success`, `/steps/failure`, `GET .../subscribe` | `404` workflow not found; `400` validation; an event stream | the workflow engine |
