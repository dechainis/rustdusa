//! The filters of Medusa's list routes, shared by the ported lists: the query string as Medusa
//! parses it, the route's filter keys as its validator declares them, and the SQL the ORM runs
//! for them. Notes: `rust/research/list-filters.md`.
//!
//! What it copies from Medusa 2.23:
//! - the query string is parsed by `qs.parse(query, { arrayLimit: Infinity })`
//!   (`@medusajs/medusa/dist/loaders/api.js`): a repeated key or `key[]` is an array, and
//!   `key[$op]` an operator map, and indexes (`key[0]`, `key[1]`...) an array in index order.
//!   Only those shapes are taken here; nested objects and anything else make the route forward;
//! - `createFindParams` (`api/utils/validators.js`): `limit` and `offset` are numbers (a `0`
//!   limit answers no rows and the count), `order` a string, `with_deleted` a boolean string;
//! - each filter key is validated by its route's zod shape ([`Shape`]): a string, a string or
//!   an array of strings, `createOperatorMap()` (`$eq`, `$ne`, `$in`, `$nin`, `$like`, `$ilike`,
//!   `$gt`, `$gte`, `$lt`, `$lte`, and `$re` on a text column, which MikroORM writes as Postgres'
//!   `~`; `$contains` is left to Medusa), or
//!   `booleanString()`. A value of another shape is a 400 Medusa writes: forwarded;
//! - MikroORM's SQL for each: a string is `=`, an array `in (...)`, the operators their SQL
//!   counterparts, every key joined with `and`;
//! - `q` is Medusa's free text filter (`mikro-orm-free-text-search-filter.js`): the value is
//!   split on white space and each token must match (`ilike '%token%'`) one of the entity's
//!   searchable columns (a non-text column is cast to text). Searchable relations are joined by
//!   Medusa; an entity that has them is not taken here ([`searchable`]).

use crate::model::{self, Entity};
use crate::store::{MAX_LIMIT, Page, digits};
use serde_json::{Map, Value};

/// A query string as `qs` parses it: keys in the order they first appear, each a string, an
/// array of strings, or an object of operators (`{"$in": [...]}`).
pub type Query = Vec<(String, Value)>;

/// Parses `raw` as `qs.parse` would, or `None` for a shape not taken here.
pub fn parse(raw: Option<&str>) -> Option<Query> {
    let mut out: Query = Vec::new();
    // Whether each key was given as `key[]` (always an array) or plain (an array once repeated).
    let mut bracketed: Vec<(String, bool)> = Vec::new();
    // Keys given as `key[<index>]`: their values by index, made an array once parsed.
    let mut indexed: Vec<(String, Vec<(u32, String)>)> = Vec::new();
    for (k, v) in form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
        if k.contains('\u{FFFD}') || v.contains('\u{FFFD}') || k.is_empty() {
            return None;
        }
        let (name, path) = match k.find('[') {
            Some(i) => (&k[..i], &k[i..]),
            None => (&k[..], ""),
        };
        if name.is_empty() || name.contains(']') {
            return None;
        }
        let v = v.into_owned();
        let existing = out.iter().position(|(n, _)| n == name);
        // `key[0]`: an index (plain digits, no leading zero but `0` itself). Mixed with another
        // shape of the same key, or one index twice, it is not taken.
        if let Some(index) = path
            .strip_prefix('[')
            .and_then(|p| p.strip_suffix(']'))
            .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
        {
            if index.len() > 1 && index.starts_with('0') {
                return None;
            }
            let index: u32 = index.parse().ok()?;
            match indexed.iter_mut().find(|(n, _)| n == name) {
                Some((_, values)) => {
                    if values.iter().any(|(i, _)| *i == index) {
                        return None;
                    }
                    values.push((index, v));
                }
                None if existing.is_none() => {
                    out.push((name.to_owned(), Value::Null));
                    bracketed.push((name.to_owned(), true));
                    indexed.push((name.to_owned(), vec![(index, v)]));
                }
                None => return None,
            }
            continue;
        }
        if indexed.iter().any(|(n, _)| n == name) {
            return None;
        }
        match path {
            "" | "[]" => {
                let array = path == "[]";
                match existing {
                    None => {
                        bracketed.push((name.to_owned(), array));
                        out.push((
                            name.to_owned(),
                            if array {
                                Value::Array(vec![Value::String(v)])
                            } else {
                                Value::String(v)
                            },
                        ));
                    }
                    Some(i) => {
                        let was_array = bracketed.iter().find(|(n, _)| n == name)?.1;
                        match &mut out[i].1 {
                            Value::String(first) if !array && !was_array => {
                                let first = std::mem::take(first);
                                out[i].1 = Value::Array(vec![first.into(), v.into()]);
                            }
                            Value::Array(list) if array == was_array => list.push(v.into()),
                            _ => return None,
                        }
                    }
                }
            }
            _ => {
                // `key[$op]` or `key[$op][]`.
                let inner = path.strip_prefix('[')?;
                let (op, rest) = inner.split_once(']')?;
                if !op.starts_with('$') || op.contains(['[', ']']) || !matches!(rest, "" | "[]") {
                    return None;
                }
                let i = match existing {
                    Some(i) => i,
                    None => {
                        bracketed.push((name.to_owned(), false));
                        out.push((name.to_owned(), Value::Object(Map::new())));
                        out.len() - 1
                    }
                };
                let Value::Object(ops) = &mut out[i].1 else {
                    return None;
                };
                match (ops.get_mut(op), rest) {
                    (None, "") => {
                        ops.insert(op.to_owned(), Value::String(v));
                    }
                    (None, _) => {
                        ops.insert(op.to_owned(), Value::Array(vec![Value::String(v)]));
                    }
                    (Some(Value::Array(list)), "[]") => list.push(Value::String(v)),
                    _ => return None,
                }
            }
        }
    }
    // `qs` compacts an indexed array (`arrayLimit: Infinity`): its values in index order.
    for (name, mut values) in indexed {
        values.sort_by_key(|(i, _)| *i);
        let slot = out.iter_mut().find(|(n, _)| *n == name)?;
        slot.1 = Value::Array(values.into_iter().map(|(_, v)| Value::String(v)).collect());
    }
    // `normalizeQuery` (`framework/dist/http/utils/validate-query.js`): an array of one string is
    // that string split on commas (`key[]=a,b` is `["a", "b"]`).
    for (_, value) in &mut out {
        if let Value::Array(list) = value
            && let [Value::String(one)] = list.as_slice()
            && one.contains(',')
        {
            let parts = one.split(',').map(|p| Value::String(p.to_owned())).collect();
            *list = parts;
        }
    }
    Some(out)
}

/// Takes `key` out of the query when it is a plain string; `Err(())` when it has another shape.
pub fn take_text(q: &mut Query, key: &str) -> Result<Option<String>, ()> {
    match q.iter().position(|(k, _)| k == key) {
        None => Ok(None),
        Some(i) => match q.remove(i).1 {
            Value::String(s) => Ok(Some(s)),
            _ => Err(()),
        },
    }
}

/// What is left of the query as plain `key=value` strings, for a route's own parser; `None` when
/// a key left has another shape.
pub fn into_plain(q: Query) -> Option<std::collections::HashMap<String, String>> {
    q.into_iter()
        .map(|(k, v)| match v {
            Value::String(s) => Some((k, s)),
            _ => None,
        })
        .collect()
}

/// `limit` and `offset` as `createFindParams` takes them: plain digits, `limit` up to
/// [`MAX_LIMIT`] and possibly `0` (Medusa then answers no rows, with the count).
pub fn take_page(q: &mut Query, default_limit: i64) -> Option<Page> {
    let limit = match take_text(q, "limit").ok()? {
        Some(v) => digits(&v).filter(|n| *n <= MAX_LIMIT)?,
        None => default_limit,
    };
    let offset = match take_text(q, "offset").ok()? {
        Some(v) => digits(&v)?,
        None => 0,
    };
    Some(Page { limit, offset })
}

/// The field tree of the request's `fields` for the route `config`, `None` when `fields` is not
/// a plain string.
pub fn take_fields(q: &mut Query, config: &str) -> Option<crate::fields::Node> {
    let fields = take_text(q, "fields").ok()?;
    let mut node = crate::fields::tree(&crate::fields::select(
        fields.as_deref(),
        model::route(config),
    ));
    drop_bare_star(&mut node);
    Some(node)
}

/// A bare `*` becomes `.*`: an expand named "" that Medusa's query planner keeps on the root's
/// own service (`compile.js`, `parseProperties`) and that adds nothing to the answer (seen on
/// `fields=*` of the customer, user, product tag, locale and product option lists, and of the
/// customer, address and refund reason retrieves: the root keeps its own fields). Dropped.
pub fn drop_bare_star(node: &mut crate::fields::Node) {
    node.children.retain(|(name, child)| {
        !(name.is_empty() && child.fields == ["*"] && child.children.is_empty())
    });
}

/// How a route's validator takes a filter key.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Shape {
    /// `z.string()`.
    Text,
    /// `z.union([z.string(), z.array(z.string())])`.
    TextOrList,
    /// `createOperatorMap()` (a string, an array, or an object of operators).
    Operators,
    /// `z.array(z.string())`: a single value is a 400.
    List,
    /// `z.nativeEnum(...).array()`: an array of these values only.
    ListOf(&'static [&'static str]),
    /// `booleanString()`: `true` or `false`.
    Bool,
}

/// A filter key of a route and the column of the root entity it filters.
#[derive(Clone, Copy)]
pub struct Filter {
    pub key: &'static str,
    pub column: &'static str,
    pub shape: Shape,
}

/// The filters a list route takes, as its validator declares them.
pub struct Spec<'a> {
    pub filters: &'a [Filter],
    /// Whether the validator takes `q`.
    pub q: bool,
    /// The route passes only `req.queryConfig.pagination` to its query, not `withDeleted`:
    /// `with_deleted` is validated (`true` or `false`) and has no effect.
    pub ignores_with_deleted: bool,
}

/// A WHERE fragment on the root table (aliased or not) and its values, bound as text in order
/// from `$<first>`.
#[derive(Debug, Default, PartialEq)]
pub struct Where {
    pub sql: Vec<String>,
    pub values: Vec<String>,
}

impl Where {
    /// The fragments joined with `and`, or `None` when there is none.
    pub fn joined(&self) -> Option<String> {
        (!self.sql.is_empty()).then(|| self.sql.join(" and "))
    }
}

/// Columns searched by `q` (`.searchable()` in the entity's model), for the entities whose
/// relations are not searchable: Medusa searches those with a join, not ported.
pub fn searchable(module: &str, entity: &str) -> Option<&'static [&'static str]> {
    Some(match (module, entity) {
        // customer/dist/models/customer.js
        ("customer", "Customer") => &["company_name", "first_name", "last_name", "email", "phone"],
        // user/dist/models/user.js
        ("user", "User") => &["first_name", "last_name", "email"],
        // product/dist/models/product-tag.js, product-option.js
        ("product", "ProductTag") => &["value"],
        ("product", "ProductOption") => &["title"],
        // tax/dist/models/tax-rate.js
        ("tax", "TaxRate") => &["code", "name"],
        // translation/dist/models/locale.js
        ("translation", "Locale") => &["code", "name"],
        // region/dist/models/region.js
        ("region", "Region") => &["name", "currency_code"],
        // customer/dist/models/customer-group.js, address.js
        ("customer", "CustomerGroup") => &["name"],
        ("customer", "CustomerAddress") => &[
            "address_name",
            "company",
            "first_name",
            "last_name",
            "address_1",
            "address_2",
            "city",
            "province",
            "postal_code",
        ],
        // order/dist/models/return-reason.js, payment/dist/models/refund-reason.js
        ("order", "ReturnReason") => &["value", "label"],
        ("payment", "RefundReason") => &["label", "code", "description"],
        // tax/dist/models/tax-region.js
        ("tax", "TaxRegion") => &["country_code", "province_code"],
        // currency/dist/models/currency.js
        ("currency", "Currency") => &["code", "name"],
        // promotion/dist/models/promotion.js, campaign.js (their relations are not searchable)
        ("promotion", "Promotion") => &["code"],
        ("promotion", "Campaign") => &["name", "description"],
        _ => return None,
    })
}

const fn f(key: &'static str, shape: Shape) -> Filter {
    Filter {
        key,
        column: key,
        shape,
    }
}

/// `created_at` and `updated_at` as every validator takes them. `deleted_at` turns Medusa's
/// soft-delete filter off and is left to Medusa.
const DATES: [Filter; 2] = [
    f("created_at", Shape::Operators),
    f("updated_at", Shape::Operators),
];

/// The filters of the list route whose query config is `config`, when ported.
pub fn spec(config: &str) -> Option<&'static Spec<'static>> {
    use Shape::*;
    // admin/customers/validators.js `AdminCustomersParamsFields` (`groups` left to Medusa: it
    // filters through the link).
    static CUSTOMERS: Spec<'static> = Spec {
        filters: &[
            f("id", Operators),
            f("email", TextOrList),
            f("company_name", TextOrList),
            f("first_name", TextOrList),
            f("last_name", TextOrList),
            f("has_account", Bool),
            f("created_by", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/users/validators.js `AdminGetUsersParams`.
    static USERS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("email", Text),
            f("first_name", Text),
            f("last_name", Text),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/locales/validators.js `AdminGetLocalesParamsFields`.
    static LOCALES: Spec<'static> = Spec {
        filters: &[f("code", TextOrList)],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/tax-rates/validators.js `AdminGetTaxRatesParamsFields` (`is_default` is the literal
    // `"true"` or `"false"`).
    static TAX_RATES: Spec<'static> = Spec {
        filters: &[
            f("tax_region_id", Operators),
            f("is_default", Bool),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/product-tags/validators.js `AdminGetProductTagsParamsFields`.
    static PRODUCT_TAGS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("value", TextOrList),
            f("external_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/product-types/validators.js `AdminGetProductTypesParamsFields` (`deleted_at` left to
    // Medusa).
    static PRODUCT_TYPES: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("value", TextOrList),
            f("external_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/collections/validators.js `AdminGetCollectionsParamsFields` (`deleted_at` left to
    // Medusa).
    static COLLECTIONS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("title", TextOrList),
            f("handle", TextOrList),
            f("external_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/product-options/validators.js `AdminGetProductOptionsParamsFields`.
    static PRODUCT_OPTIONS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("title", TextOrList),
            f("is_exclusive", Bool),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // store/orders/validators.js `StoreGetOrdersParamsFields`. The route passes only the
    // pagination to `getOrdersListWorkflow`.
    static STORE_ORDERS: Spec<'static> = Spec {
        filters: &[f("id", TextOrList), f("status", TextOrList)],
        q: false,
        ignores_with_deleted: true,
    };
    // admin/orders/validators.js `AdminGetOrdersParams` (`q` searches the order's addresses
    // with a join, `total` filters the summary's json: left to Medusa; `sales_channel_id` is the
    // order's own column, a list only, as on draft orders).
    static ADMIN_ORDERS: Spec<'static> = Spec {
        filters: &[
            f("id", Operators),
            f("status", Operators),
            f("sales_channel_id", List),
            f("region_id", TextOrList),
            f("customer_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: false,
        ignores_with_deleted: true,
    };
    // admin/draft-orders/validators.js `AdminGetDraftOrdersParamsFields` (`q` joins the
    // addresses: left to Medusa).
    static DRAFT_ORDERS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            DATES[0],
            DATES[1],
            f("region_id", TextOrList),
            f("sales_channel_id", List),
            f("customer_id", TextOrList),
        ],
        q: false,
        ignores_with_deleted: true,
    };
    // admin/payments/validators.js `AdminGetPaymentsParamsFields` (`q` left to Medusa).
    static PAYMENTS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("payment_session_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: false,
        ignores_with_deleted: true,
    };
    // admin/claims/validators.js `AdminGetOrdersParams` (`status`, which a claim does not have,
    // is left to Medusa).
    static CLAIMS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("order_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: false,
        ignores_with_deleted: true,
    };
    // store/product-variants/validators.js `StoreProductVariantFilterFields` (`q` joins the
    // product, a searchable relation; `options` filters through a relation: both left to
    // Medusa).
    static STORE_VARIANTS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("sku", TextOrList),
            f("product_id", TextOrList),
            f("allow_backorder", Bool),
            f("manage_inventory", Bool),
            DATES[0],
            DATES[1],
        ],
        q: false,
        ignores_with_deleted: true,
    };
    // admin/products/validators.js `AdminGetProductsParams` with `GetProductsParams`: the
    // product's own columns. `q` (variants are searchable), `tag_id`, `category_id`,
    // `option_id`, `option_value_id`, `sales_channel_id`, `price_list_id`, `variants` and
    // `with_deleted` (the route honors it) are left to Medusa.
    static ADMIN_PRODUCTS: Spec<'static> = Spec {
        filters: &[
            f(
                "status",
                ListOf(&["draft", "proposed", "published", "rejected"]),
            ),
            f("id", TextOrList),
            f("title", TextOrList),
            f("handle", TextOrList),
            f("is_giftcard", Bool),
            f("external_id", TextOrList),
            f("collection_id", TextOrList),
            f("type_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: false,
        ignores_with_deleted: false,
    };
    // admin/translations/validators.js `AdminGetTranslationParamsFields` (its `q` is the
    // module's own, `translations::text ILIKE`, left to Medusa).
    static TRANSLATIONS: Spec<'static> = Spec {
        filters: &[
            f("reference_id", TextOrList),
            f("reference", Text),
            f("locale_code", Text),
        ],
        q: false,
        ignores_with_deleted: true,
    };
    // Customers and inventory depth (batch 8): the routes pass `req.filterableFields` and only
    // the pagination to `remoteQuery`. `customers` (customer groups), the operator maps of
    // `deleted_at` and `$and`/`$or` are left to Medusa.
    // admin/customer-groups/validators.js `AdminGetCustomerGroupsParamsFields`.
    static CUSTOMER_GROUPS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("name", TextOrList),
            f("created_by", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/promotions/validators.js `AdminGetPromotionsParamsFields` (`application_method`
    // filters through the relation and `deleted_at` turns the soft-delete filter off: left to
    // Medusa). The route passes only the pagination.
    static PROMOTIONS: Spec<'static> = Spec {
        filters: &[
            f("code", Operators),
            f("id", Operators),
            f("campaign_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/customers/validators.js `AdminCustomerAddressesParams` (the route adds
    // `customer_id`).
    static CUSTOMER_ADDRESSES: Spec<'static> = Spec {
        filters: &[
            f("company", TextOrList),
            f("city", TextOrList),
            f("country_code", TextOrList),
            f("province", TextOrList),
            f("postal_code", TextOrList),
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/return-reasons/validators.js `AdminGetReturnReasonsParamsFields`.
    static RETURN_REASONS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("value", TextOrList),
            f("label", TextOrList),
            f("description", TextOrList),
            f("parent_return_reason_id", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/refund-reasons/validators.js `AdminGetRefundReasonsParams`.
    static REFUND_REASONS: Spec<'static> = Spec {
        filters: &[f("id", TextOrList), DATES[0], DATES[1]],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/regions/validators.js `AdminGetRegionsParamsFields`.
    static REGIONS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("currency_code", TextOrList),
            f("name", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/tax-regions/validators.js `AdminGetTaxRegionsParamsFields`.
    static TAX_REGIONS: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("country_code", Operators),
            f("province_code", Operators),
            f("parent_id", Operators),
            f("created_by", TextOrList),
            DATES[0],
            DATES[1],
        ],
        q: true,
        ignores_with_deleted: true,
    };
    // admin/shipping-profiles/validators.js `AdminGetShippingProfilesParamsFields` (`q` has no
    // searchable column: left to Medusa).
    static SHIPPING_PROFILES: Spec<'static> = Spec {
        filters: &[
            f("id", TextOrList),
            f("type", Text),
            f("name", Text),
            DATES[0],
            DATES[1],
        ],
        q: false,
        ignores_with_deleted: true,
    };
    // admin/campaigns/validators.js `AdminGetCampaignsParamsFields` (`budget` filters through
    // the relation: left to Medusa).
    static CAMPAIGNS: Spec<'static> = Spec {
        filters: &[f("campaign_identifier", Text)],
        q: true,
        ignores_with_deleted: true,
    };
    Some(match config {
        "admin/translations#listTransformQueryConfig" => &TRANSLATIONS,
        "admin/customer-groups#listTransformQueryConfig" => &CUSTOMER_GROUPS,
        "admin/customers#listAddressesTransformQueryConfig" => &CUSTOMER_ADDRESSES,
        "admin/return-reasons#listTransformQueryConfig" => &RETURN_REASONS,
        "admin/refund-reasons#listTransformQueryConfig" => &REFUND_REASONS,
        "admin/regions#listTransformQueryConfig" => &REGIONS,
        "admin/tax-regions#listTransformQueryConfig" => &TAX_REGIONS,
        "admin/shipping-profiles#listTransformQueryConfig" => &SHIPPING_PROFILES,
        "admin/promotions#listTransformQueryConfig" => &PROMOTIONS,
        "admin/campaigns#listTransformQueryConfig" => &CAMPAIGNS,
        "admin/products#listProductQueryConfig" => &ADMIN_PRODUCTS,
        "store/product-variants#listProductVariantConfig" => &STORE_VARIANTS,
        "admin/payments#listTransformQueryConfig" => &PAYMENTS,
        "admin/claims#listTransformQueryConfig" => &CLAIMS,
        "admin/draft-orders#listTransformQueryConfig" => &DRAFT_ORDERS,
        "store/orders#listTransformQueryConfig" => &STORE_ORDERS,
        "admin/orders#listTransformQueryConfig" => &ADMIN_ORDERS,
        "admin/customers#listTransformQueryConfig" => &CUSTOMERS,
        "admin/users#listTransformQueryConfig" => &USERS,
        "admin/locales#listTransformQueryConfig" => &LOCALES,
        "admin/tax-rates#listTransformQueryConfig" => &TAX_RATES,
        "admin/product-tags#listProductTagsTransformQueryConfig" => &PRODUCT_TAGS,
        "admin/product-types#listProductTypesTransformQueryConfig" => &PRODUCT_TYPES,
        "admin/collections#listTransformQueryConfig" => &COLLECTIONS,
        "admin/product-options#listProductOptionsTransformQueryConfig" => &PRODUCT_OPTIONS,
        _ => return None,
    })
}

/// `order` as `prepareListQuery` builds it (`buildOrder`): one plain column of the root entity,
/// ascending or descending with a leading `-`, and nothing else (Medusa adds no tie breaker
/// when `order` is given). Returns the ORDER BY and the column; `None` for a relation, a `json`
/// column, a big number or anything not checked.
pub fn order_by(entity: &Entity, order: &str, alias: Option<&str>) -> Option<(String, String)> {
    let (name, dir) = match order.strip_prefix('-') {
        Some(rest) => (rest, "desc"),
        None => (order, "asc"),
    };
    let prop = entity.prop(name)?;
    let plain = prop.is_scalar()
        && prop.persist
        && !prop.hidden
        && !prop.getter
        && prop.columns.len() == 1
        && prop.columns[0] == name
        && matches!(
            prop.column_types.first().map(String::as_str),
            Some("text" | "timestamptz" | "integer" | "serial" | "boolean")
        );
    let column = match alias {
        Some(a) => format!("{a}.\"{name}\""),
        None => format!("\"{name}\""),
    };
    plain.then(|| (format!("{column} {dir}"), column))
}

/// Whether two rows of `from` (a `from ... where ...` clause, bound to `values`) share a value
/// of `column`: their order is then the plan's of Medusa's own statement, which a route leaves
/// to Medusa.
pub async fn has_ties(
    db: &sqlx::PgPool,
    from: &str,
    column: &str,
    values: &[String],
) -> Result<bool, sqlx::Error> {
    let sql = format!("select exists (select 1 {from} group by {column} having count(*) > 1)");
    let mut q = sqlx::query_scalar::<_, bool>(&sql);
    for v in values {
        q = q.bind(v);
    }
    q.fetch_one(db).await
}

/// The keys of one page of `table` rows (aliased `t`) matching `scope` (SQL bound to
/// `scope_values` as `$1`...) and `filters` (built with placeholders after them), ordered by
/// `order` or by `t.id`, and the count. `None` when `order` has ties (see [`has_ties`]).
pub async fn page_ids(
    db: &sqlx::PgPool,
    table: &str,
    scope: &str,
    scope_values: &[String],
    filters: &Where,
    order: Option<&(String, String)>,
    page: &Page,
) -> Result<Option<(Vec<String>, i64)>, sqlx::Error> {
    let from = match filters.joined() {
        Some(sql) => format!("from \"{table}\" t where {scope} and {sql}"),
        None => format!("from \"{table}\" t where {scope}"),
    };
    let values: Vec<String> = scope_values
        .iter()
        .chain(filters.values.iter())
        .cloned()
        .collect();
    if let Some((_, column)) = order
        && has_ties(db, &from, column, &values).await?
    {
        return Ok(None);
    }
    let order_sql = order.map_or("t.id asc", |(sql, _)| sql.as_str());
    let ids_sql = format!(
        "select t.id::text {from} order by {order_sql} limit {} offset {}",
        page.limit, page.offset
    );
    let count_sql = format!("select count(*) {from}");
    let mut ids = sqlx::query_scalar::<_, String>(&ids_sql);
    let mut count = sqlx::query_scalar::<_, i64>(&count_sql);
    for v in &values {
        ids = ids.bind(v);
        count = count.bind(v);
    }
    let (ids, count) = tokio::try_join!(ids.fetch_all(db), count.fetch_one(db))?;
    Ok(Some((ids, count)))
}

/// The common part of a list query on `entity`: page, `order` (on the table aliased `t`),
/// fields for the route `config`, and the filters of `spec` with placeholders from `$<first>`.
/// The rest of the query is left in `q` for the route.
pub type ListQuery = (Page, Option<(String, String)>, crate::fields::Node, Where);

pub fn list_query(
    q: &mut Query,
    spec: &Spec,
    config: &str,
    (module, entity_name): (&str, &str),
    default_limit: i64,
    first: usize,
) -> Option<ListQuery> {
    let page = take_page(q, default_limit)?;
    let entity = model::entity(module, entity_name);
    let order = match take_text(q, "order").ok()? {
        Some(o) => Some(order_by(entity, &o, Some("t"))?),
        None => None,
    };
    let node = take_fields(q, config)?;
    let filters = filters(q, spec, module, entity_name, Some("t"), first)?;
    Some((page, order, node, filters))
}

/// The SQL type a value is cast to for a column of `entity`, or `None` for a column type not
/// taken here.
fn cast(entity: &Entity, column: &str) -> Option<&'static str> {
    let prop = entity.prop(column)?;
    if !prop.is_scalar() && !prop.is_foreign_key() {
        return None;
    }
    if prop.columns.len() != 1 || prop.columns[0] != column {
        return None;
    }
    // Enum columns: the model calls them `text`, the table has a Postgres enum, which a text
    // value does not compare with. Medusa's driver sends the value untyped; it is cast here.
    const ENUMS: [(&str, &str, &str); 4] = [
        ("order", "status", "::order_status_enum"),
        ("order_claim", "type", "::order_claim_type_enum"),
        ("order_claim_item", "reason", "::claim_reason_enum"),
        ("return", "status", "::return_status_enum"),
    ];
    if let Some((_, _, cast)) = ENUMS
        .iter()
        .find(|(t, c, _)| *t == entity.table && *c == column)
    {
        return Some(cast);
    }
    match prop.column_types.first().map(String::as_str)? {
        "text" | "character varying" | "varchar" => Some(""),
        "timestamptz" => Some("::timestamptz"),
        "integer" | "serial" => Some("::integer"),
        "boolean" => Some("::boolean"),
        _ => None,
    }
}

/// Builds the WHERE of the query's filters and `q` for `entity` (columns prefixed with
/// `alias.` when given), taking them out of `q`; placeholders start at `$<first>`. `None` when
/// a key or a value is one Medusa would refuse or this port does not take.
pub fn filters(
    query: &mut Query,
    spec: &Spec,
    module: &str,
    entity_name: &str,
    alias: Option<&str>,
    first: usize,
) -> Option<Where> {
    let entity = model::entity(module, entity_name);
    let col = |c: &str| match alias {
        Some(a) => format!("{a}.\"{c}\""),
        None => format!("\"{c}\""),
    };
    let mut out = Where::default();
    if spec.ignores_with_deleted {
        match take_text(query, "with_deleted") {
            Ok(None) => {}
            Ok(Some(v)) if v == "true" || v == "false" => {}
            _ => return None,
        }
    }
    let bind = |out: &mut Where, v: &str, cast: &str| {
        out.values.push(v.to_owned());
        format!("${}{cast}", first + out.values.len() - 1)
    };
    if spec.q
        && let Some(i) = query.iter().position(|(k, _)| k == "q")
    {
        let Value::String(text) = query.remove(i).1 else {
            return None;
        };
        let tokens: Vec<&str> = text.split_whitespace().collect();
        if !tokens.is_empty() {
            let columns = searchable(module, entity_name)?;
            for token in tokens {
                let pattern = format!("%{token}%");
                let mut ors = Vec::new();
                for c in columns {
                    let prop = entity.prop(c)?;
                    let text = prop.column_types.iter().any(|t| t == "text");
                    let p = bind(&mut out, &pattern, "");
                    if text {
                        ors.push(format!("{} ilike {p}", col(c)));
                    } else {
                        ors.push(format!("cast({} as text) ilike {p}", col(c)));
                    }
                }
                out.sql.push(format!("({})", ors.join(" or ")));
            }
        }
    }
    for f in spec.filters {
        let Some(i) = query.iter().position(|(k, _)| k == f.key) else {
            continue;
        };
        let value = query.remove(i).1;
        let c = col(f.column);
        let ty = cast(entity, f.column)?;
        let list = |out: &mut Where, items: &Vec<Value>, neg: bool| -> Option<String> {
            if items.is_empty() {
                return None;
            }
            let mut ps = Vec::new();
            for item in items {
                ps.push(bind(out, item.as_str()?, ty));
            }
            Some(format!(
                "{c} {}in ({})",
                if neg { "not " } else { "" },
                ps.join(", ")
            ))
        };
        match (f.shape, &value) {
            // `booleanString()` compares in lower case.
            (Shape::Bool, Value::String(s))
                if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") =>
            {
                let p = bind(&mut out, &s.to_ascii_lowercase(), ty);
                out.sql.push(format!("{c} = {p}"));
            }
            (Shape::Bool | Shape::List | Shape::ListOf(_), Value::String(_)) => return None,
            (Shape::ListOf(allowed), Value::Array(items)) => {
                if !items
                    .iter()
                    .all(|i| i.as_str().is_some_and(|s| allowed.contains(&s)))
                {
                    return None;
                }
                let sql = list(&mut out, items, false)?;
                out.sql.push(sql);
            }
            (_, Value::String(s)) => {
                let p = bind(&mut out, s, ty);
                out.sql.push(format!("{c} = {p}"));
            }
            (Shape::TextOrList | Shape::Operators | Shape::List, Value::Array(items)) => {
                let sql = list(&mut out, items, false)?;
                out.sql.push(sql);
            }
            (Shape::Operators, Value::Object(ops)) if !ops.is_empty() => {
                for (op, v) in ops {
                    let sql = match (op.as_str(), v) {
                        ("$eq", Value::String(s)) => format!("{c} = {}", bind(&mut out, s, ty)),
                        ("$eq" | "$in", Value::Array(items)) => list(&mut out, items, false)?,
                        ("$nin", Value::Array(items)) => list(&mut out, items, true)?,
                        ("$ne", Value::String(s)) => format!("{c} != {}", bind(&mut out, s, ty)),
                        ("$like", Value::String(s)) if ty.is_empty() => {
                            format!("{c} like {}", bind(&mut out, s, ty))
                        }
                        ("$ilike", Value::String(s)) if ty.is_empty() => {
                            format!("{c} ilike {}", bind(&mut out, s, ty))
                        }
                        // MikroORM's `getRegExpOperator` on Postgres (no `$flags`).
                        ("$re", Value::String(s)) if ty.is_empty() => {
                            format!("{c} ~ {}", bind(&mut out, s, ty))
                        }
                        ("$gt", Value::String(s)) => format!("{c} > {}", bind(&mut out, s, ty)),
                        ("$gte", Value::String(s)) => format!("{c} >= {}", bind(&mut out, s, ty)),
                        ("$lt", Value::String(s)) => format!("{c} < {}", bind(&mut out, s, ty)),
                        ("$lte", Value::String(s)) => format!("{c} <= {}", bind(&mut out, s, ty)),
                        _ => return None,
                    };
                    out.sql.push(sql);
                }
            }
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_like_qs() {
        let q = parse(Some(
            "a=1&b[]=x&b[]=y&c=1&c=2&d[$in][]=p&d[$ne]=z&q=hello+world",
        ))
        .unwrap();
        assert_eq!(
            Value::Object(q.into_iter().collect()),
            json!({"a": "1", "b": ["x", "y"], "c": ["1", "2"],
                   "d": {"$in": ["p"], "$ne": "z"}, "q": "hello world"})
        );
        assert_eq!(
            Value::Object(parse(Some("a[1]=y&a[0]=x")).unwrap().into_iter().collect()),
            json!({"a": ["x", "y"]})
        );
        assert!(parse(Some("a[0]=1&a[0]=2")).is_none());
        assert!(parse(Some("a[0]=1&a=2")).is_none());
        assert!(parse(Some("a=1&a[0]=2")).is_none());
        assert!(parse(Some("a[01]=1")).is_none());
        assert_eq!(
            Value::Object(parse(Some("a[]=x,y&b=x,y")).unwrap().into_iter().collect()),
            json!({"a": ["x", "y"], "b": "x,y"})
        );
        assert!(parse(Some("a[b][c]=1")).is_none());
        assert!(parse(Some("a=1&a[]=2")).is_none());
        assert!(parse(Some("a[$in]=1&a[$in][]=2")).is_none());
    }

    const USER: Spec = Spec {
        filters: &[
            Filter {
                key: "email",
                column: "email",
                shape: Shape::Text,
            },
            Filter {
                key: "id",
                column: "id",
                shape: Shape::TextOrList,
            },
            Filter {
                key: "created_at",
                column: "created_at",
                shape: Shape::Operators,
            },
        ],
        q: true,
        ignores_with_deleted: true,
    };

    #[test]
    fn builds_where() {
        let mut q = parse(Some("email=a@b.c&q=ad min&id[]=u1&id[]=u2&limit=3")).unwrap();
        let w = filters(&mut q, &USER, "user", "User", None, 1).unwrap();
        assert_eq!(
            w.sql,
            [
                "(\"first_name\" ilike $1 or \"last_name\" ilike $2 or \"email\" ilike $3)",
                "(\"first_name\" ilike $4 or \"last_name\" ilike $5 or \"email\" ilike $6)",
                "\"email\" = $7",
                "\"id\" in ($8, $9)"
            ]
        );
        assert_eq!(w.values[0], "%ad%");
        assert_eq!(w.values[3], "%min%");
        assert_eq!(q.len(), 1, "limit is left");
        let mut q = parse(Some("created_at[$gt]=2020-01-01")).unwrap();
        let w = filters(&mut q, &USER, "user", "User", Some("t"), 2).unwrap();
        assert_eq!(w.sql, ["t.\"created_at\" > $2::timestamptz"]);
        let mut q = parse(Some("email[]=a")).unwrap();
        assert!(filters(&mut q, &USER, "user", "User", None, 1).is_none());
        let mut q = parse(Some("created_at[$re]=a")).unwrap();
        assert!(filters(&mut q, &USER, "user", "User", None, 1).is_none());
        let mut q = parse(Some("q=")).unwrap();
        let w = filters(&mut q, &USER, "user", "User", None, 1).unwrap();
        assert!(w.joined().is_none());
    }

    #[test]
    fn page_takes_zero() {
        let mut q = parse(Some("limit=0&offset=4")).unwrap();
        let p = take_page(&mut q, 20).unwrap();
        assert_eq!((p.limit, p.offset), (0, 4));
        let mut q = parse(Some("limit=-1")).unwrap();
        assert!(take_page(&mut q, 20).is_none());
    }
}
