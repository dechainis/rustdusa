#!/usr/bin/env node
// Writes rust/app/src/validation/schemas.rs: the zod schemas of the admin writes that
// `rust/app/src/validation.rs` runs, read from Medusa's own `validators.js` (zod v4 defs), so
// nothing is transcribed by hand. Run from the repo root with reference/node_modules linked:
//
//   node tools/zod_schemas.js
//
// What the walker cannot model exactly (transforms, preprocess, lazy, discriminated unions,
// formats other than email, unknown refinements) becomes `Kind::Opaque` / `Check::Opaque`, and
// the validator declines any body that reaches it (the request goes to Medusa).
const fs = require('fs')
const path = require('path')

const ROOT = path.resolve(__dirname, '..')
const API = path.join(ROOT, 'reference/node_modules/@medusajs/medusa/dist/api')
const admin = (dir) => require(path.join(API, 'admin', dir, 'validators.js'))
const store = (dir) => require(path.join(API, 'store', dir, 'validators.js'))
const utils = require(path.join(API, 'utils/validators.js'))
const auth = (name) => () => resolve(require(path.join(API, 'auth/validators.js'))[name])

const resolve = (s) => (typeof s === 'function' ? s(undefined) : s)
const pick = (dir, name) => () => resolve(admin(dir)[name])
const pickStore = (dir, name) => () => resolve(store(dir)[name])
const link = () => utils.createLinkBody()
const batch = (dir, c, u, d) => () => {
  const m = admin(dir)
  return utils.createBatchBody(resolve(m[c]), resolve(m[u]), d ? resolve(m[d]) : undefined)
}

// [Rust name, schema]. Bodies, then the routes' query schemas.
const SPECS = [
  ['CUSTOMER_CREATE', pick('customers', 'AdminCreateCustomer')],
  ['CUSTOMER_UPDATE', pick('customers', 'AdminUpdateCustomer')],
  ['CUSTOMER_ADDRESS', pick('customers', 'AdminCreateCustomerAddress')],
  ['LINK', link],
  ['USER_UPDATE', pick('users', 'AdminUpdateUser')],
  ['PRODUCT_CREATE', pick('products', 'AdminCreateProduct')],
  ['PRODUCT_UPDATE', pick('products', 'AdminUpdateProduct')],
  ['PRODUCTS_BATCH', batch('products', 'CreateProduct', 'AdminBatchUpdateProduct')],
  ['VARIANT_CREATE', pick('products', 'AdminCreateProductVariant')],
  ['VARIANT_UPDATE', pick('products', 'AdminUpdateProductVariant')],
  ['VARIANTS_BATCH', batch('products', 'CreateProductVariant', 'AdminBatchUpdateProductVariant')],
  ['PRODUCT_OPTIONS_LINK', pick('products', 'AdminLinkProductOptions')],
  ['VARIANT_ITEMS_BATCH', batch('products', 'AdminBatchCreateVariantInventoryItem', 'AdminBatchUpdateVariantInventoryItem', 'AdminBatchDeleteVariantInventoryItem')],
  ['VARIANT_ITEM_CREATE', pick('products', 'AdminCreateVariantInventoryItem')],
  ['VARIANT_ITEM_UPDATE', pick('products', 'AdminUpdateVariantInventoryItem')],
  ['IMAGE_VARIANTS_BATCH', pick('products', 'AdminBatchImageVariant')],
  ['VARIANT_IMAGES_BATCH', pick('products', 'AdminBatchVariantImages')],
  ['TAG_CREATE', pick('product-tags', 'AdminCreateProductTag')],
  ['TAG_UPDATE', pick('product-tags', 'AdminUpdateProductTag')],
  ['TYPE_CREATE', pick('product-types', 'AdminCreateProductType')],
  ['TYPE_UPDATE', pick('product-types', 'AdminUpdateProductType')],
  ['COLLECTION_CREATE', pick('collections', 'AdminCreateCollection')],
  ['COLLECTION_UPDATE', pick('collections', 'AdminUpdateCollection')],
  ['CATEGORY_CREATE', pick('product-categories', 'AdminCreateProductCategory')],
  ['CATEGORY_UPDATE', pick('product-categories', 'AdminUpdateProductCategory')],
  ['OPTION_CREATE', pick('product-options', 'AdminCreateProductOption')],
  ['OPTION_UPDATE', pick('product-options', 'AdminUpdateProductOption')],
  ['OPTION_VALUE_UPDATE', pick('product-options', 'AdminUpdateProductOptionValue')],
  ['ITEM_CREATE', pick('inventory-items', 'AdminCreateInventoryItem')],
  ['ITEM_UPDATE', pick('inventory-items', 'AdminUpdateInventoryItem')],
  ['LEVELS_BATCH', pick('inventory-items', 'AdminBatchInventoryItemLevels')],
  ['LEVEL_CREATE', pick('inventory-items', 'AdminCreateInventoryLocationLevel')],
  ['ITEM_LEVELS_BATCH', pick('inventory-items', 'AdminBatchInventoryItemLocationsLevel')],
  ['LEVEL_UPDATE', pick('inventory-items', 'AdminUpdateInventoryLocationLevel')],
  ['LOCATION_CREATE', pick('stock-locations', 'AdminCreateStockLocation')],
  ['LOCATION_UPDATE', pick('stock-locations', 'AdminUpdateStockLocation')],
  ['LOCATION_FULFILLMENT_SET', pick('stock-locations', 'AdminCreateStockLocationFulfillmentSet')],
  ['REGION_CREATE', pick('regions', 'AdminCreateRegion')],
  ['REGION_UPDATE', pick('regions', 'AdminUpdateRegion')],
  ['TAX_RATE_CREATE', pick('tax-rates', 'AdminCreateTaxRate')],
  ['TAX_RATE_UPDATE', pick('tax-rates', 'AdminUpdateTaxRate')],
  ['TAX_RATE_RULE', pick('tax-rates', 'AdminCreateTaxRateRule')],
  ['RETURN_REASON_CREATE', pick('return-reasons', 'AdminCreateReturnReason')],
  ['RETURN_REASON_UPDATE', pick('return-reasons', 'AdminUpdateReturnReason')],
  ['SHIPPING_OPTION_CREATE', pick('shipping-options', 'AdminCreateShippingOption')],
  ['SHIPPING_OPTION_UPDATE', pick('shipping-options', 'AdminUpdateShippingOption')],
  ['SHIPPING_OPTION_RULES_BATCH', batch('shipping-options', 'AdminCreateShippingOptionRule', 'AdminUpdateShippingOptionRule')],
  ['PROMOTION_CREATE', pick('promotions', 'AdminCreatePromotion')],
  ['PROMOTION_UPDATE', pick('promotions', 'AdminUpdatePromotion')],
  ['PROMOTION_RULES_BATCH', batch('promotions', 'AdminCreatePromotionRule', 'AdminUpdatePromotionRule')],
  ['SERVICE_ZONE_CREATE', pick('fulfillment-sets', 'AdminCreateFulfillmentSetServiceZonesSchema')],
  ['SERVICE_ZONE_UPDATE', pick('fulfillment-sets', 'AdminUpdateFulfillmentSetServiceZonesSchema')],
  ['PAYMENT_CAPTURE', pick('payments', 'AdminCreatePaymentCapture')],
  // Validated by their routes, not the layer (the draft order, order, MFA, upload, import and
  // export modules call `validation::check` after their own first steps).
  ['DRAFT_UPDATE', pick('draft-orders', 'AdminUpdateDraftOrder')],
  ['DRAFT_ITEMS_ADD', pick('draft-orders', 'AdminAddDraftOrderItems')],
  ['DRAFT_ITEM_UPDATE', pick('draft-orders', 'AdminUpdateDraftOrderItem')],
  ['DRAFT_ACTION_ITEM', pick('draft-orders', 'AdminUpdateDraftOrderActionItem')],
  ['DRAFT_PROMOTIONS_ADD', pick('draft-orders', 'AdminAddDraftOrderPromotions')],
  ['DRAFT_PROMOTIONS_REMOVE', pick('draft-orders', 'AdminRemoveDraftOrderPromotions')],
  ['DRAFT_SHIPPING_ADD', pick('draft-orders', 'AdminAddDraftOrderShippingMethod')],
  ['DRAFT_ACTION_SHIPPING', pick('draft-orders', 'AdminUpdateDraftOrderActionShippingMethod')],
  ['DRAFT_SHIPPING_UPDATE', pick('draft-orders', 'AdminUpdateDraftOrderShippingMethod')],
  ['ORDER_UPDATE', pick('orders', 'AdminUpdateOrder')],
  ['ORDER_COMPLETE', pick('orders', 'AdminCompleteOrder')],
  ['MFA_CHALLENGE_VERIFY', auth('AuthMfaVerifyChallengeRequest')],
  ['MFA_FACTOR_CREATE', auth('AuthMfaCreateFactorRequest')],
  ['MFA_FACTOR_VERIFY', auth('AuthMfaVerifyFactorRequest')],
  ['MFA_FACTOR_DISABLE', auth('AuthMfaDisableFactorRequest')],
  ['MFA_RECOVERY_CODES', auth('AuthMfaGenerateRecoveryCodesRequest')],
  ['VERIFICATION_REQUEST', auth('VerificationRequest')],
  ['VERIFICATION_CONFIRM', auth('VerificationConfirmRequest')],
  ['UPLOAD_PRESIGNED', pick('uploads', 'AdminUploadPreSignedUrl')],
  ['PRODUCT_IMPORT', pick('products', 'AdminImportProducts')],
  ['CUSTOMER_EXPORT', pick('customers', 'AdminExportCustomer')],
  // Store bodies (`crate::store::store_depth`).
  ['STORE_RETURN_CREATE', pickStore('returns', 'StorePostReturnsReqSchema')],
  ['STORE_CUSTOMER_CREATE', pickStore('customers', 'StoreCreateCustomer')],
  ['STORE_CUSTOMER_UPDATE', pickStore('customers', 'StoreUpdateCustomer')],
  // `StoreSearch` is a union of these two objects (`crate::store::search` joins them back).
  ['STORE_SEARCH_BATCH', () => resolve(store('search').StoreSearch)._zod.def.options[0]],
  ['STORE_SEARCH_QUERY', () => resolve(store('search').StoreSearch)._zod.def.options[1]],
  ['INVITE_CREATE', pick('invites', 'AdminCreateInvite')],
  ['LAYOUT_SET', pick('layouts/[zone]/configuration', 'AdminSetLayoutConfiguration')],
  ['TRANSLATIONS_BATCH', pick('translations', 'AdminBatchTranslations')],
  ['TRANSLATION_SETTINGS_BATCH', pick('translations', 'AdminBatchTranslationSettings')],
  ['SEARCH_REINDEX', pick('search-indexes', 'AdminReindexSearchIndex')],
  // Workflow engine routes (batch 8).
  ['WORKFLOW_RUN', pick('workflows-executions', 'AdminCreateWorkflowsRun')],
  ['WORKFLOW_STEP', pick('workflows-executions', 'AdminCreateWorkflowsAsyncResponse')],
  // Customers and inventory depth (batch 8).
  ['CUSTOMER_GROUP_CREATE', pick('customer-groups', 'AdminCreateCustomerGroup')],
  ['CUSTOMER_GROUP_UPDATE', pick('customer-groups', 'AdminUpdateCustomerGroup')],
  ['REFUND_REASON_CREATE', pick('refund-reasons', 'AdminCreatePaymentRefundReason')],
  ['REFUND_REASON_UPDATE', pick('refund-reasons', 'AdminUpdatePaymentRefundReason')],
  ['RESERVATION_CREATE', pick('reservations', 'AdminCreateReservation')],
  ['RESERVATION_UPDATE', pick('reservations', 'AdminUpdateReservation')],
  ['TAX_REGION_CREATE', pick('tax-regions', 'AdminCreateTaxRegion')],
  ['TAX_REGION_UPDATE', pick('tax-regions', 'AdminUpdateTaxRegion')],
  ['SHIPPING_PROFILE_CREATE', pick('shipping-profiles', 'AdminCreateShippingProfile')],
  ['SHIPPING_PROFILE_UPDATE', pick('shipping-profiles', 'AdminUpdateShippingProfile')],
  // Query schemas of the same routes.
  ['Q_CUSTOMER', pick('customers', 'AdminCustomerParams')],
  ['Q_USER', pick('users', 'AdminGetUserParams')],
  ['Q_INVITE', pick('invites', 'AdminGetInviteParams')],
  ['Q_PRODUCT', pick('products', 'AdminGetProductParams')],
  ['Q_VARIANT', pick('products', 'AdminGetProductVariantParams')],
  ['Q_TAG', pick('product-tags', 'AdminGetProductTagParams')],
  ['Q_TYPE', pick('product-types', 'AdminGetProductTypeParams')],
  ['Q_COLLECTION', pick('collections', 'AdminGetCollectionParams')],
  ['Q_CATEGORY', pick('product-categories', 'AdminProductCategoryParams')],
  ['Q_OPTION', pick('product-options', 'AdminGetProductOptionParams')],
  ['Q_OPTION_VALUE', pick('product-options', 'AdminGetProductOptionValueParams')],
  ['Q_ITEM', pick('inventory-items', 'AdminGetInventoryItemParams')],
  ['Q_LEVEL', pick('inventory-items', 'AdminGetInventoryLocationLevelParams')],
  ['Q_LOCATION', pick('stock-locations', 'AdminGetStockLocationParams')],
  ['Q_REGION', pick('regions', 'AdminGetRegionParams')],
  ['Q_TAX_RATE', pick('tax-rates', 'AdminGetTaxRateParams')],
  ['Q_RETURN_REASON', pick('return-reasons', 'AdminGetReturnReasonsReturnReasonParams')],
  ['Q_SHIPPING_OPTION', pick('shipping-options', 'AdminGetShippingOptionParams')],
  ['Q_SHIPPING_OPTION_RULE', pick('shipping-options', 'AdminGetShippingOptionRuleParams')],
  ['Q_PROMOTION', pick('promotions', 'AdminGetPromotionParams')],
  ['Q_PROMOTION_RULE', pick('promotions', 'AdminGetPromotionRuleParams')],
  ['Q_FULFILLMENT_SET', pick('fulfillment-sets', 'AdminFulfillmentSetParams')],
  ['Q_PAYMENT', pick('payments', 'AdminGetPaymentParams')],
  ['Q_CUSTOMER_GROUP', pick('customer-groups', 'AdminGetCustomerGroupParams')],
  ['Q_REFUND_REASONS', pick('refund-reasons', 'AdminGetRefundReasonsParams')],
  ['Q_REFUND_REASON', pick('refund-reasons', 'AdminGetRefundReasonParams')],
  ['Q_RESERVATION', pick('reservations', 'AdminGetReservationParams')],
  ['Q_TAX_REGIONS', pick('tax-regions', 'AdminGetTaxRegionsParams')],
  ['Q_SHIPPING_PROFILES', pick('shipping-profiles', 'AdminGetShippingProfilesParams')],
  ['Q_SHIPPING_PROFILE', pick('shipping-profiles', 'AdminGetShippingProfileParams')],
  // Order changes (batch 8, confirmations): claims, exchanges, returns, order edits.
  ['CLAIM_CREATE', pick('claims', 'AdminPostOrderClaimsReqSchema')],
  ['CLAIM_ITEMS', pick('claims', 'AdminPostClaimItemsReqSchema')],
  ['CLAIM_ITEM_ACTION', pick('claims', 'AdminPostClaimsRequestItemsActionReqSchema')],
  ['CLAIM_INBOUND_ITEMS', pick('claims', 'AdminPostClaimsRequestReturnItemsReqSchema')],
  ['CLAIM_SHIPPING', pick('claims', 'AdminPostClaimsShippingReqSchema')],
  ['CLAIM_SHIPPING_ACTION', pick('claims', 'AdminPostClaimsShippingActionReqSchema')],
  ['CLAIM_OUTBOUND_ITEMS', pick('claims', 'AdminPostClaimsAddItemsReqSchema')],
  ['CLAIM_CANCEL', pick('claims', 'AdminPostCancelClaimReqSchema')],
  ['EXCHANGE_CREATE', pick('exchanges', 'AdminPostOrderExchangesReqSchema')],
  ['EXCHANGE_INBOUND_ITEMS', pick('exchanges', 'AdminPostExchangesReturnRequestItemsReqSchema')],
  ['EXCHANGE_INBOUND_ITEM_ACTION', pick('exchanges', 'AdminPostExchangesRequestItemsReturnActionReqSchema')],
  ['EXCHANGE_SHIPPING', pick('exchanges', 'AdminPostExchangesShippingReqSchema')],
  ['EXCHANGE_SHIPPING_ACTION', pick('exchanges', 'AdminPostExchangesShippingActionReqSchema')],
  ['EXCHANGE_OUTBOUND_ITEMS', pick('exchanges', 'AdminPostExchangesAddItemsReqSchema')],
  ['EXCHANGE_OUTBOUND_ITEM_ACTION', pick('exchanges', 'AdminPostExchangesItemsActionReqSchema')],
  ['EXCHANGE_CANCEL', pick('exchanges', 'AdminPostCancelExchangeReqSchema')],
  ['RETURN_CREATE', pick('returns', 'AdminPostReturnsReqSchema')],
  ['RETURN_UPDATE', pick('returns', 'AdminPostReturnsReturnReqSchema')],
  ['RETURN_REQUEST_ITEMS', pick('returns', 'AdminPostReturnsRequestItemsReqSchema')],
  ['RETURN_ITEM_ACTION', pick('returns', 'AdminPostReturnsRequestItemsActionReqSchema')],
  ['RETURN_SHIPPING', pick('returns', 'AdminPostReturnsShippingReqSchema')],
  ['RETURN_SHIPPING_ACTION', pick('returns', 'AdminPostReturnsShippingActionReqSchema')],
  ['RETURN_CONFIRM', pick('returns', 'AdminPostReturnsConfirmRequestReqSchema')],
  ['RETURN_CANCEL', pick('returns', 'AdminPostCancelReturnReqSchema')],
  ['RETURN_RECEIVE', pick('returns', 'AdminPostReceiveReturnsReqSchema')],
  ['RETURN_RECEIVE_ITEMS', pick('returns', 'AdminPostReceiveReturnItemsReqSchema')],
  ['ORDER_EDIT_CREATE', pick('order-edits', 'AdminPostOrderEditsReqSchema')],
  ['ORDER_EDIT_ADD_ITEMS', pick('order-edits', 'AdminPostOrderEditsAddItemsReqSchema')],
  ['ORDER_EDIT_ITEM_ACTION', pick('order-edits', 'AdminPostOrderEditsItemsActionReqSchema')],
  ['ORDER_EDIT_ITEM_QUANTITY', pick('order-edits', 'AdminPostOrderEditsUpdateItemQuantityReqSchema')],
  ['ORDER_EDIT_SHIPPING', pick('order-edits', 'AdminPostOrderEditsShippingReqSchema')],
  ['ORDER_EDIT_SHIPPING_ACTION', pick('order-edits', 'AdminPostOrderEditsShippingActionReqSchema')],
  ['ORDER_EDIT_REQUEST', pick('order-edits', 'AdminPostOrderEditsRequestReqSchema')],
  ['Q_CLAIM', pick('claims', 'AdminGetOrdersOrderParams')],
  ['Q_EXCHANGE', pick('exchanges', 'AdminGetOrdersOrderParams')],
  ['Q_RETURN', pick('returns', 'AdminGetOrdersOrderParams')],
  // Campaigns, price lists, order transfers and fulfillments (pricing unit).
  ['CAMPAIGN_CREATE', pick('campaigns', 'AdminCreateCampaign')],
  ['CAMPAIGN_UPDATE', pick('campaigns', 'AdminUpdateCampaign')],
  ['PRICE_LIST_CREATE', pick('price-lists', 'AdminCreatePriceList')],
  ['PRICE_LIST_UPDATE', pick('price-lists', 'AdminUpdatePriceList')],
  ['PRICE_LIST_PRODUCTS', pick('price-lists', 'AdminRemoveProductsPriceList')],
  ['PRICE_LIST_PRICES_BATCH', batch('price-lists', 'AdminCreatePriceListPrice', 'AdminUpdatePriceListPrice')],
  ['ORDER_TRANSFER', pick('orders', 'AdminTransferOrder')],
  ['ORDER_TRANSFER_GUEST', pick('orders', 'AdminTransferOrderToGuest')],
  ['ORDER_FULFILLMENT', pick('orders', 'AdminOrderCreateFulfillment')],
  ['Q_CAMPAIGN', pick('campaigns', 'AdminGetCampaignParams')],
  ['Q_PRICE_LISTS', pick('price-lists', 'AdminGetPriceListsParams')],
  ['Q_PRICE_LIST', pick('price-lists', 'AdminGetPriceListParams')],
  ['Q_PRICE_LIST_PRICE', pick('price-lists', 'AdminGetPriceListPriceParams')],
  ['Q_ORDER', pick('orders', 'AdminGetOrdersOrderParams')],
  ['Q_PROMOTION_RULE_TYPE', pick('promotions', 'AdminGetPromotionRuleTypeParams')],
]

// Refinements this port runs, recognized by their source text: [needle, Rust function].
const REFINES = [
  ["isDefined)(data.type_id) !== (0, utils_2.isDefined)(data.type)", 'refines::exactly_one_type'],
  ['return hasType !== hasTypeId', 'refines::at_most_one_type'],
  ['promo.campaign && promo.campaign_id', 'refines::promotion'],
  ['Automatic promotions cannot have a limit', 'refines::automatic_limit'],
  ['items.every((item) => item.variant_id || item.title)', 'refines::variant_or_title'],
  ['data.parent_id || data.provider_id', 'refines::parent_or_provider'],
]

const opaque = new Map()
const note = (what) => opaque.set(what, (opaque.get(what) ?? 0) + 1)

const str = (s) => JSON.stringify(s)

function refine(fn, message) {
  const src = fn.toString()
  for (const [needle, name] of REFINES) {
    if (src.includes(needle)) {
      return `Check::Refine(${name}, ${str(message)})`
    }
  }
  note('refine ' + JSON.stringify(message))
  return 'Check::Opaque'
}

function check(c) {
  const d = c._zod.def
  switch (d.check) {
    case 'min_length':
      return `Check::MinLen(${d.minimum})`
    case 'max_length':
      return `Check::MaxLen(${d.maximum})`
    case 'greater_than':
      return `Check::Above(${num(d.value)}, ${d.inclusive}, ${str(String(d.value))})`
    case 'less_than':
      return `Check::Below(${num(d.value)}, ${d.inclusive}, ${str(String(d.value))})`
    case 'string_format':
      if (d.format === 'email') return 'Check::Email'
      note('format ' + d.format)
      return 'Check::Opaque'
    case 'number_format':
      if (d.format === 'safeint') return 'Check::SafeInt'
      note('number format ' + d.format)
      return 'Check::Opaque'
    case 'custom': {
      // A `superRefine` that refuses any value of a removed property.
      const m = d.fn.toString().match(/message: "([^"]+)"/)
      return `Check::Removed(${str(m[1])})`
    }
    default:
      note('check ' + d.check)
      return 'Check::Opaque'
  }
}

function num(v) {
  const s = String(v)
  return /[.e]/.test(s) ? s : s + '.0'
}

// The message zod gives a custom check (its `error` option resolved on a dummy issue).
function customMessage(c) {
  const d = c._zod.def
  if (typeof d.error === 'function') {
    const r = d.error({ code: 'custom', input: undefined })
    return typeof r === 'string' ? r : r?.message
  }
  return d.message
}

function checks(def) {
  return (def.checks || []).map((c) => {
    const d = c._zod.def
    if (d.check === 'custom' && !d.fn) {
      // A `superRefine`: recognized by what it does. One that refuses every defined value is
      // a removed property.
      const run = (value) => {
        const payload = { value, issues: [] }
        c._zod.check(payload)
        return payload.issues
      }
      const some = run('x')
      if (!run(undefined).length && some.length === 1 && run({}).length === 1 && run(null).length === 1) {
        return `Check::Removed(${str(some[0].message)})`
      }
      note('superRefine')
      return 'Check::Opaque'
    }
    if (d.check === 'custom') {
      return refine(d.fn, customMessage(c))
    }
    return check(c)
  })
}

const list = (xs) => `&[${xs.join(', ')}]`

function kind(s) {
  const d = s._zod.def
  const cs = checks(d)
  const wrap = (k) => (cs.length && !['object'].includes(d.type) ? `Kind::Checked(&${k}, ${list(cs)})` : k)
  switch (d.type) {
    case 'string':
      // `z.iso.datetime()`, `z.email()`...: the format is the schema's own def, not a check.
      if (d.format) {
        if (d.format === 'email') return `Kind::Str(${list(['Check::Email', ...cs])})`
        note('format ' + d.format)
        return `Kind::Str(${list(['Check::Opaque', ...cs])})`
      }
      return `Kind::Str(${list(cs)})`
    case 'number':
      // `z.number().int()`: the safeint format is a check on a number.
      return `Kind::Num(${list(cs)})`
    case 'boolean':
      return wrap('Kind::Bool')
    case 'unknown':
    case 'any':
      return wrap('Kind::Any')
    case 'enum': {
      const values = Object.values(d.entries)
      if (!values.every((v) => typeof v === 'string')) {
        note('enum of non-strings')
        return 'Kind::Opaque'
      }
      return wrap(`Kind::Enum(${list(values.map(str))})`)
    }
    case 'literal':
      if (d.values.length !== 1 || typeof d.values[0] !== 'string') {
        note('literal')
        return 'Kind::Opaque'
      }
      return wrap(`Kind::Literal(${str(d.values[0])})`)
    case 'array':
      return `Kind::Array(&${kind(d.element)}, ${list(cs)})`
    case 'record': {
      const k = d.keyType._zod.def
      if (k.type !== 'string' || (k.checks || []).length) {
        note('record key')
        return 'Kind::Opaque'
      }
      return wrap(`Kind::Record(&${kind(d.valueType)})`)
    }
    case 'optional':
      return wrap(`Kind::Optional(&${kind(d.innerType)})`)
    case 'nullable':
      return wrap(`Kind::Nullable(&${kind(d.innerType)})`)
    case 'default':
      return wrap(`Kind::Default(&${kind(d.innerType)})`)
    case 'union':
      if (d.discriminator !== undefined) {
        note('discriminated union')
        return 'Kind::Opaque'
      }
      return wrap(`Kind::Union(${list(d.options.map(kind))})`)
    case 'object':
      return `Kind::Object(&${object(s)})`
    case 'pipe': {
      // `z.preprocess((val) => val.trim(), schema)`: a string trimmed, anything else throws.
      const t = d.in._zod.def
      if (t.type === 'transform' && t.transform.toString() === '(val) => val.trim()' && !cs.length) {
        return `Kind::Trimmed(&${kind(d.out)})`
      }
      note('pipe')
      return 'Kind::Opaque'
    }
    default:
      note(d.type)
      return 'Kind::Opaque'
  }
}

function object(s) {
  const d = s._zod.def
  const fields = Object.entries(d.shape).map(([k, v]) => `(${str(k)}, ${kind(v)})`)
  let extra = 'Extra::Strip'
  if (d.catchall) {
    const t = d.catchall._zod.def.type
    if (t === 'never') extra = 'Extra::Strict'
    else if (t === 'unknown' || t === 'any') extra = 'Extra::Keep'
    else {
      note('catchall ' + t)
      extra = 'Extra::Opaque'
    }
  }
  return `Object { fields: ${list(fields)}, extra: ${extra}, checks: ${list(checks(d))} }`
}

let out = `//! Generated by \`tools/zod_schemas.js\` from Medusa 2.23.1's \`validators.js\`: do not edit.
//! The zod schemas of the admin writes [\`super\`] validates (bodies, then the routes' query
//! schemas, \`Q_*\`).

use super::{Check, Extra, Kind, Object, refines};

`
for (const [name, get] of SPECS) {
  const s = get()
  if (!s || s._zod.def.type !== 'object') {
    throw new Error(`${name}: not an object schema`)
  }
  out += `pub(crate) static ${name}: Object = ${object(s)};\n\n`
}
const file = path.join(ROOT, 'rust/app/src/validation/schemas.rs')
fs.mkdirSync(path.dirname(file), { recursive: true })
fs.writeFileSync(file, out)
// rustfmt's layout, so a regeneration only shows what changed.
try {
  require('child_process').execFileSync('rustfmt', ['--edition', '2024', file])
} catch (e) {
  console.error('rustfmt not run: ' + e.message)
}
for (const [what, n] of opaque) console.error(`opaque: ${what} x${n}`)
console.error(`wrote ${path.relative(ROOT, file)} (${SPECS.length} schemas)`)

// ---------------------------------------------------------------------------------------------
// Test vectors: bodies around a valid sample of each schema, with what Medusa's own
// `zodValidator` answers (`null`: valid). `rust/app/src/validation/tests.rs` checks that the
// port answers each one the same way or declines it.
const { zodValidator } = require(path.join(ROOT, 'reference/node_modules/@medusajs/framework/dist/zod/zod-helpers.js'))

// A value the schema accepts, when one is easy to build (`undefined`: leave the key out).
function sample(s) {
  const d = s._zod.def
  switch (d.type) {
    case 'string': {
      if ((d.checks || []).some((c) => c._zod.def.format === 'email')) return 'a@b.co'
      const min = Math.max(1, ...(d.checks || []).map((c) => c._zod.def.minimum ?? 0))
      return 'x'.repeat(min)
    }
    case 'number': {
      let v = 1
      for (const c of d.checks || []) {
        const cd = c._zod.def
        if (cd.check === 'greater_than') v = Math.max(v, cd.value + 1)
      }
      return v
    }
    case 'boolean':
      return true
    case 'enum':
      return Object.values(d.entries)[0]
    case 'literal':
      return d.values[0]
    case 'array': {
      const min = Math.max(0, ...(d.checks || []).map((c) => c._zod.def.minimum ?? 0))
      return Array.from({ length: min }, () => sample(d.element))
    }
    case 'record':
      return {}
    case 'optional':
    case 'default':
      return undefined
    case 'nullable':
      return sample(d.innerType)
    case 'union':
      return sample(d.options[0])
    case 'object': {
      const o = {}
      for (const [k, v] of Object.entries(d.shape)) {
        const x = sample(v)
        if (x !== undefined) o[k] = x
      }
      return o
    }
    case 'any':
    case 'unknown':
      return 'x'
    default:
      return undefined
  }
}

// The element schema of an array field, unwrapped, when it is an object.
function elementObject(s) {
  let d = s._zod.def
  while (['optional', 'nullable', 'default'].includes(d.type)) d = d.innerType._zod.def
  if (d.type !== 'array') return null
  const e = d.element._zod.def
  return e.type === 'object' ? d.element : null
}

const PROBES = [undefined, null, 1, 0, 0.5, -1, '', 'x', true, [1], [null, 'a'], {}, { a: 1 }]
const NESTED = [undefined, 1, 'x', null]

async function answer(schema, body) {
  try {
    await zodValidator(schema, body)
    return null
  } catch (e) {
    return e.message
  }
}

async function vectors() {
  const out = []
  for (const [name, get] of SPECS) {
    const s = get()
    const base = sample(s) ?? {}
    const bodies = [{}, { zz: 1 }, { zz: 1, yy: [] }, base, { ...base, zz: 'x' }]
    for (const [k, v] of Object.entries(s._zod.def.shape)) {
      for (const p of PROBES) {
        const b = { ...base }
        if (p === undefined) delete b[k]
        else b[k] = p
        bodies.push(b)
      }
      // Under an array element: one sample element with a field changed.
      const el = elementObject(v)
      if (el) {
        const e0 = sample(el)
        for (const [g] of Object.entries(el._zod.def.shape)) {
          for (const p of NESTED) {
            const e = { ...e0 }
            if (p === undefined) delete e[g]
            else e[g] = p
            bodies.push({ ...base, [k]: [e], ...(p === 'x' ? { zz: 2 } : {}) })
          }
        }
        bodies.push({ ...base, [k]: [{ ...e0, zz: 1 }] })
      }
    }
    const seen = new Set()
    for (const b of bodies) {
      const text = JSON.stringify(b)
      if (seen.has(text)) continue
      seen.add(text)
      out.push([name, text, await answer(s, JSON.parse(text))])
    }
  }
  const file = path.join(ROOT, 'rust/app/src/validation/vectors.json')
  fs.writeFileSync(file, '[\n' + out.map((v) => JSON.stringify(v)).join(',\n') + '\n]\n')
  console.error(`wrote ${path.relative(ROOT, file)} (${out.length} vectors)`)
}
vectors()
