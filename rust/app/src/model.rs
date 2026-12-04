//! Medusa's data model and route query configs, read from the JSON files the reference Medusa
//! dumps (`reference/src/scripts/dump-model.ts`, `dump-routes.js`): entities with their
//! properties in definition order (the order Medusa serializes them in), column types, relations
//! and pivot tables, and each route's default and allowed fields. Nothing here is written by
//! hand: when Medusa's model changes, the files are dumped again.

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Deserialize)]
pub struct Model {
    pub modules: HashMap<String, Module>,
    #[serde(default)]
    links: Vec<LinkDef>,
}

/// A link between modules as Medusa declares it (`MedusaModule.getAllJoinerConfigs()`).
#[derive(Deserialize)]
struct LinkDef {
    #[serde(default)]
    read_only: bool,
    table: Option<String>,
    #[serde(default)]
    relationships: Vec<Relationship>,
    #[serde(default)]
    extends: Vec<Extend>,
}

#[derive(Deserialize)]
struct Relationship {
    #[serde(rename = "serviceName")]
    service: String,
    entity: Option<String>,
    #[serde(rename = "primaryKey")]
    primary_key: String,
    #[serde(rename = "foreignKey")]
    foreign_key: String,
    alias: String,
    #[serde(rename = "isList", default)]
    is_list: bool,
}

#[derive(Deserialize)]
struct Extend {
    #[serde(rename = "serviceName")]
    service: String,
    entity: Option<String>,
    #[serde(rename = "fieldAlias")]
    field_alias: Option<serde_json::Value>,
    relationship: Option<Relationship>,
}

/// How an entity reaches an entity of another module.
pub enum Link {
    /// A foreign key on the entity itself (`cart.customer_id`): at most one target.
    ForeignKey {
        module: &'static str,
        entity: &'static str,
        /// The entity's own column holding the key.
        column: &'static str,
        target_key: &'static str,
    },
    /// A link table between the two (`cart_promotion`).
    Table {
        module: &'static str,
        entity: &'static str,
        table: &'static str,
        /// The link table's columns for the owner and for the target.
        owner_column: &'static str,
        target_column: &'static str,
        target_key: &'static str,
        list: bool,
    },
}

/// The link named `alias` on `entity` of `module` (`("cart", "Cart", "customer")`), when it leads
/// to an entity of the model.
pub fn link(module: &str, entity: &str, alias: &str) -> Option<Link> {
    let model = model();
    let known = |service: &'static str, name: Option<&'static str>| {
        let (module, m) = model.modules.get_key_value(service)?;
        let (entity, _) = m.entities.get_key_value(name?)?;
        Some((module.as_str(), entity.as_str()))
    };
    for def in &model.links {
        for ext in &def.extends {
            if ext.service != module || ext.entity.as_deref() != Some(entity) {
                continue;
            }
            let Some(rel) = &ext.relationship else {
                continue;
            };
            if def.read_only {
                if rel.alias == alias && !rel.is_list {
                    let (module, entity) = known(&rel.service, rel.entity.as_deref())?;
                    return Some(Link::ForeignKey {
                        module,
                        entity,
                        column: rel.foreign_key.rsplit('.').next()?,
                        target_key: &rel.primary_key,
                    });
                }
                continue;
            }
            // `{"promotions": {"path": "cart_link.promotions", "isList": true}}` or a bare path.
            let Some(spec) = ext.field_alias.as_ref().and_then(|f| f.get(alias)) else {
                continue;
            };
            let (path, list) = match spec {
                serde_json::Value::String(path) => (path.as_str(), false),
                other => (
                    other.get("path")?.as_str()?,
                    other
                        .get("isList")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                ),
            };
            let target_alias = path.rsplit('.').next()?;
            let target = def.relationships.iter().find(|r| r.alias == target_alias)?;
            let (module, entity) = known(&target.service, target.entity.as_deref())?;
            return Some(Link::Table {
                module,
                entity,
                table: def.table.as_deref()?,
                owner_column: &rel.primary_key,
                target_column: &target.foreign_key,
                target_key: &target.primary_key,
                list,
            });
        }
    }
    None
}

#[derive(Deserialize)]
pub struct Module {
    pub entities: HashMap<String, Entity>,
}

#[derive(Deserialize)]
pub struct Entity {
    pub table: String,
    pub primary_keys: Vec<String>,
    pub soft_delete: bool,
    pub properties: Vec<Prop>,
}

#[derive(Deserialize)]
pub struct Prop {
    pub name: String,
    /// `scalar`, `m:1`, `1:1`, `1:m` or `m:n`.
    pub kind: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub column_types: Vec<String>,
    #[serde(default)]
    pub persist: bool,
    #[serde(default)]
    pub hidden: bool,
    /// A big number column read through a getter: Medusa's serializer writes these last.
    #[serde(default)]
    pub getter: bool,
    pub target: Option<String>,
    pub mapped_by: Option<String>,
    #[serde(default)]
    pub join_columns: Vec<String>,
    #[serde(default)]
    pub inverse_join_columns: Vec<String>,
    pub pivot_table: Option<String>,
    pub fixed_order_column: Option<String>,
}

impl Prop {
    pub fn is_scalar(&self) -> bool {
        self.kind == "scalar"
    }

    /// A foreign key mapped as a plain value (`product_id`), which Medusa declares as an `m:1`
    /// named after its column.
    pub fn is_foreign_key(&self) -> bool {
        self.kind == "m:1" && self.columns.first() == Some(&self.name)
    }

    /// A relation to one entity (`type`, `parent_category`).
    pub fn is_to_one(&self) -> bool {
        (self.kind == "m:1" || self.kind == "1:1") && !self.is_foreign_key()
    }
}

impl Entity {
    pub fn prop(&self, name: &str) -> Option<&Prop> {
        self.properties.iter().find(|p| p.name == name)
    }

    pub fn pk(&self) -> &str {
        &self.primary_keys[0]
    }
}

#[derive(Deserialize)]
pub struct Routes {
    pub routes: HashMap<String, RouteConfig>,
}

#[derive(Deserialize)]
pub struct RouteConfig {
    pub defaults: Vec<String>,
    pub allowed: Vec<String>,
}

pub fn model() -> &'static Model {
    static MODEL: OnceLock<Model> = OnceLock::new();
    MODEL.get_or_init(|| {
        serde_json::from_str(include_str!("../medusa-model.json")).expect("medusa-model.json")
    })
}

/// The entity `name` of `module` (`("product", "ProductVariant")`).
pub fn entity(module: &str, name: &str) -> &'static Entity {
    &model().modules[module].entities[name]
}

/// The query config a Medusa route passes to `validateAndTransformQuery`, by
/// `<route dir>#<export name>` (`store/regions#listTransformQueryConfig`).
pub fn route(key: &str) -> &'static RouteConfig {
    static ROUTES: OnceLock<Routes> = OnceLock::new();
    &ROUTES
        .get_or_init(|| {
            serde_json::from_str(include_str!("../medusa-routes.json")).expect("medusa-routes.json")
        })
        .routes[key]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_and_routes_load() {
        let variant = entity("product", "ProductVariant");
        assert_eq!(variant.table, "product_variant");
        assert!(variant.prop("product_id").unwrap().is_foreign_key());
        assert!(variant.prop("product").unwrap().is_to_one());
        assert_eq!(variant.prop("options").unwrap().kind, "m:n");
        assert_eq!(entity("region", "Country").pk(), "iso_2");
        assert!(matches!(
            link("cart", "Cart", "customer"),
            Some(Link::ForeignKey {
                module: "customer",
                entity: "Customer",
                column: "customer_id",
                target_key: "id"
            })
        ));
        assert!(matches!(
            link("cart", "LineItem", "product"),
            Some(Link::ForeignKey {
                module: "product",
                column: "product_id",
                ..
            })
        ));
        assert!(matches!(
            link("cart", "Cart", "promotions"),
            Some(Link::Table {
                table: "cart_promotion",
                owner_column: "cart_id",
                target_column: "promotion_id",
                list: true,
                ..
            })
        ));
        assert!(matches!(
            link("cart", "Cart", "payment_collection"),
            Some(Link::Table {
                module: "payment",
                entity: "PaymentCollection",
                list: false,
                ..
            })
        ));
        assert!(link("cart", "Cart", "nope").is_none());
        let regions = route("store/regions#listTransformQueryConfig");
        assert_eq!(regions.defaults.last().unwrap(), "*countries");
    }
}
