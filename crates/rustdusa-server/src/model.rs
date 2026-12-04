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
        let regions = route("store/regions#listTransformQueryConfig");
        assert_eq!(regions.defaults.last().unwrap(), "*countries");
    }
}
