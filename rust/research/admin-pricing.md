# Admin writes: promotions, campaigns, price lists

How Medusa 2.23.1 creates, updates and deletes promotions, campaigns and price lists through the
Admin API, and the rule attribute options. Ported in `rust/app/src/admin_pricing/`; recorded in
`rust/inputs/zzzzzz-admin-pricing.jsonl` and `scenarios/admin-pricing.json`.

Sources (under `node_modules/@medusajs/`):
- `medusa/dist/api/admin/{promotions,campaigns,price-lists}/`: `route.js`, `[id]/route.js`,
  `middlewares.js`, `validators.js`, `query-config.js`, `helpers.js`, the batch routes,
  `promotions/rule-attribute-options/[rule_type]/route.js`, `promotions/utils/`
- `core-flows/dist/promotion/{workflows,steps}/`: `create-campaigns`, `update-campaigns`,
  `delete-campaigns`, `create-promotions`, `update-promotions`, `update-promotions-status`,
  `delete-promotions`, `add-or-remove-campaign-promotions`, `batch-promotion-rules`
- `core-flows/dist/price-list/{workflows,steps}/`: `create-price-lists`, `update-price-lists`,
  `delete-price-lists`, `validate-variant-price-links`, `validate-price-lists`
- `promotion/dist/services/promotion-module.js` (`createPromotions_`, `updatePromotions_`,
  `createCampaigns_`, `updateCampaigns_`), `promotion/dist/utils/validations/`, the models
- `pricing/dist/services/pricing-module.js` (`createPriceLists_`, `updatePriceLists_`,
  `normalizePriceListDate`), the price list models
- `utils/dist/modules-sdk/medusa-internal-service.js` (module events of the internal services),
  `utils/dist/dal/mikro-orm/mikro-orm-repository.js` (`upsertWithReplace`, `upsertMany_`)
- `utils/dist/core-flows/events.js` (`campaign.*`, `promotion.*`, `price-list.*`)

## Common

- Auth and RBAC as the admin reads (`admin-customers.md`): a plain bearer token of a `user`.
- Every answer after a write is the row read again with the request's `fields` and the
  route's retrieve config (`refetchCampaign`, `refetchPromotion`, `fetchPriceList`), so the
  readers of the GET routes write it.
- Workflow events carry `[{ id }]` (a list, even for one row). Module events come from the
  internal services' ORM subscriber: one per row created, changed or soft-deleted, with
  `source` the module (`promotion`, `pricing`) and `object` the model in snake case.
- The ORM writes a row only when one of its values changes (`updated_at` with it). The price
  list update is the exception: `upsertWithReplace` runs a native update, always.
- Deletes are soft deletes that cascade (`cascades({ delete })`: a campaign's budget, a
  promotion's application method, a price list's rules and prices) and do not check the id:
  an unknown id answers `200 { id, object, deleted: true }` with the workflow event.

## Campaigns

- `CreateCampaign` is strict: `name`, `campaign_identifier`, `description`, `budget`
  (`type`, `limit`, `currency_code`, `attribute`; spend needs a currency, usage must not have
  one, the by-attribute types need an attribute), `starts_at`, `ends_at` (`z.coerce.date`).
- The budget is created after the campaign, `used` 0 (`raw_used` the column default).
- `UpdateCampaign` is not strict (unknown keys are stripped). The route reads the campaign
  first: `404 Campaign with id "<id>" not found`. A budget `{ limit }` updates the existing
  budget, or creates one without a type when there is none (a database error).
- `campaign_identifier` is unique among live campaigns (an index, so Medusa's error).

## Promotions

- `CreatePromotion` is strict; `status` defaults to `draft`; automatic promotions cannot have a
  `limit`; buy-get needs buy rules and quantities.
- `validateApplicationMethodAttributes`: percentage in (0, 100], `max_quantity` forbidden with
  `across` and required with `each`/`once`, an allocation required for items and shipping
  methods, `once` not on the order, a target selection strategy other than the default only for
  buy-get.
- Update: `useRemoteQueryStep` throws for a missing id; the body without `status` goes to
  `updatePromotionsStep`, then a changed `status` to `updatePromotionsStatusWorkflow` (a second
  write of the row). `limit` under `used` is refused.
- An automatic promotion makes most cart routes of this port decline (they check for one), so
  no recorded case creates one; the scenario creates it last.

## Price lists

- `AdminCreatePriceList` is not strict: `title`, `description` (required), `starts_at`,
  `ends_at` (strings, checked by `isDate` and normalized by `GetIsoStringFromDate`), `status`
  (default `draft`), `type` (default `sale`), `rules` (`{ attribute: [values] }`: one
  `price_list_rule` per attribute, `rules_count` their number), `prices`, `metadata`.
- Update: `validatePriceListsStep` (`404` for a missing list), then `upsertWithReplace`: the
  given columns and `updated_at`; `metadata` merged with `mergeMetadata`; `rules` replace the
  rule rows.

## Rule attribute options

A fixed map (`getRuleAttributesMap`) built from the query; see the module doc of
`rule_options.rs`. `target_rules` passes `validateRuleType` and answers `attributes: []`.

## Port

See each module's doc for what is answered and what goes to Medusa. Left to Medusa in this
unit: the rule batches, the campaign promotions batch, price list prices and products, rule
value options, buy-get, rules on creation, campaigns on a promotion, prices on a price list,
and every error.

## Observed (recorded and scenario)

- `emitEventStep` with a list publishes one event per item: `campaign.created` carries
  `{ id }`, not `[{ id }]`. Every event of these workflows is grouped.
- Module events: `promotion.campaign.created`, `promotion.campaign-budget.created`,
  `promotion.promotion.created`, `promotion.application-method.created` (and `.updated`,
  `.deleted`), `promotion.promotion-rule.created`, `promotion.promotion-rule-value.created`,
  `pricing.price-list.created`, `pricing.price-list-rule.created`, `pricing.price.created`.
- The price list update publishes no `pricing.price-list.updated`: `upsertMany_` reads the
  updated rows from `nativeUpdateMany`'s `rows`, which is empty, so no module event follows.
- Soft-deleting a promotion leaves its application method live, and a campaign its budget (the
  `cascades` of a one-to-one owned by the other side do not reach it); a price list's rules are
  soft-deleted with it (`pricing.price-list-rule.deleted`).
- A status-only promotion update writes the row once (the first step changes nothing); a value
  update writes only the application method (`promotion.application-method.updated`).
- `application_method.description` is accepted by the validator and dropped by the ORM (no
  column).
- Errors: a duplicate code or identifier is a 400; `rule-attribute-options/nope` is
  `400 invalid_data`; deleting an unknown id answers 200 with the workflow event.
