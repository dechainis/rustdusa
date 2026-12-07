//! Medusa's configuration as rustdusa reads it itself, without asking a running Medusa
//! (ADR-014/ADR-023; the proposal is `rust/research/config.md`).
//!
//! Medusa builds its configuration when it starts, from `medusa-config` (run through
//! `defineConfig`, which adds default plugins and modules) and the environment. Most of it is
//! code, so rustdusa does not evaluate it: `reference/src/scripts/dump-config.ts` (a
//! `medusa exec` script, run with the store's environment) writes what rustdusa needs to a JSON
//! file, and `RUSTDUSA_MEDUSA_CONFIG` names that file. Without it (or with a file this port cannot
//! read) every answer built from the configuration goes to Medusa instead.
//!
//! What the file holds and how it is used:
//! - `flag_definitions` and `feature_flags`: the feature flags. Each value is resolved here when
//!   rustdusa starts, as `registerFeatureFlag` (`@medusajs/utils`) does: the flag's environment
//!   variable (`MEDUSA_FF_*`, read from rustdusa's own environment, which must be Medusa's) when
//!   it is set, else the `featureFlags` of medusa-config, else the flag's default, each through
//!   `isTruthy`. A value that would not be a plain boolean (an environment variable with commas,
//!   which Medusa turns into an object of nested flags, or an object in `featureFlags`) is left
//!   to Medusa: [`flag`] gives `None` for it and `GET /admin/feature-flags` forwards.
//! - `plugins`: the names `GET /admin/plugins` lists.
//! - `modules`: the module keys of one boot (see [`Config::modules`]).
//! - `search`: whether the search module is installed and the indexes its options define.
//! - `translatable_entities`: each translatable model's fields (`DmlEntity.getTranslatableEntities`).

use serde::Deserialize;
use serde_json::{Map, Value};
use std::sync::OnceLock;

#[derive(Deserialize)]
struct FlagDefinition {
    key: String,
    default_val: Value,
    env_key: String,
}

#[derive(Deserialize)]
struct Search {
    installed: bool,
    indexes: Vec<String>,
}

#[derive(Deserialize)]
struct TranslatableEntity {
    entity_type: String,
    fields: Vec<String>,
}

#[derive(Deserialize)]
struct File {
    flag_definitions: Vec<FlagDefinition>,
    #[serde(default)]
    feature_flags: Map<String, Value>,
    plugins: Vec<String>,
    modules: Vec<String>,
    search: Search,
    translatable_entities: Vec<TranslatableEntity>,
    /// Missing in a file written before the workflows were dumped.
    #[serde(default)]
    workflows: Option<Vec<String>>,
}

/// The configuration read from `RUSTDUSA_MEDUSA_CONFIG`.
pub struct Config {
    /// Each flag's resolved value in Medusa's registration order; `None` for a value that is not
    /// a plain boolean.
    flags: Vec<(String, Option<bool>)>,
    plugins: Vec<String>,
    modules: Vec<String>,
    search: Search,
    translatable: Vec<TranslatableEntity>,
    workflows: Option<Vec<String>>,
}

static CONFIG: OnceLock<Option<Config>> = OnceLock::new();

/// The configuration, read once. `None` without `RUSTDUSA_MEDUSA_CONFIG` or with a file this port
/// cannot read (said once on stderr).
pub fn get() -> Option<&'static Config> {
    CONFIG
        .get_or_init(|| {
            let path = std::env::var("RUSTDUSA_MEDUSA_CONFIG")
                .ok()
                .filter(|p| !p.is_empty())?;
            let read = std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| {
                    serde_json::from_slice::<File>(&bytes).map_err(|e| e.to_string())
                });
            match read {
                // A value that is not UTF-8 reads as a comma: a value left to Medusa.
                Ok(file) => Some(Config::new(file, |key| {
                    std::env::var_os(key).map(|v| v.into_string().unwrap_or_else(|_| ",".into()))
                })),
                Err(err) => {
                    eprintln!("rustdusa: RUSTDUSA_MEDUSA_CONFIG {path}: {err}");
                    None
                }
            }
        })
        .as_ref()
}

/// Whether a feature flag is on, as `featureFlagRouter.isFeatureEnabled(key)` answers. `None` when
/// the configuration is missing, the flag unknown or its value not a plain boolean.
pub fn flag(key: &str) -> Option<bool> {
    get()?.flags.iter().find(|(k, _)| k == key)?.1
}

/// JavaScript's `isTruthy` (`@medusajs/utils`) on a JSON value: a string is true only when it
/// reads `true` in any case; anything else by JavaScript truthiness.
fn truthy(v: &Value) -> bool {
    match v {
        Value::String(s) => s.to_lowercase() == "true",
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::Array(_) | Value::Object(_) => true,
    }
}

impl Config {
    fn new(file: File, env: impl Fn(&str) -> Option<String>) -> Config {
        let flags = file
            .flag_definitions
            .iter()
            .map(|def| {
                let value = if let Some(raw) = env(&def.env_key) {
                    // More than one comma-separated part: Medusa sets an object of nested flags.
                    (!raw.contains(',')).then(|| raw.to_lowercase() == "true")
                } else if let Some(pc) = file.feature_flags.get(&def.key) {
                    // An object is kept as it is (nested flags); not followed here.
                    (!pc.is_object()).then(|| truthy(pc))
                } else {
                    Some(truthy(&def.default_val))
                };
                (def.key.clone(), value)
            })
            .collect();
        Config {
            flags,
            plugins: file.plugins,
            modules: file.modules,
            search: file.search,
            translatable: file.translatable_entities,
            workflows: file.workflows,
        }
    }

    /// `GET /admin/feature-flags`'s `feature_flags`: every flag by key, in registration order.
    /// `None` when a value is not a plain boolean, or a key is one JavaScript would list first
    /// (an array index: `Object.entries` puts integer keys before the others).
    pub fn flags_object(&self) -> Option<Map<String, Value>> {
        let mut out = Map::new();
        for (key, value) in &self.flags {
            if key.parse::<u32>().is_ok() {
                return None;
            }
            out.insert(key.clone(), Value::Bool((*value)?));
        }
        Some(out)
    }

    /// The plugins' names, as `GET /admin/plugins` lists them.
    pub fn plugins(&self) -> &[String] {
        &self.plugins
    }

    /// The module keys of the boot the file was written from. Medusa lists them in the order the
    /// modules finished loading, which changes from one start to the next, so no route answers
    /// with them yet (see `rust/research/config.md`); their set is still known.
    pub fn modules(&self) -> &[String] {
        &self.modules
    }

    /// Whether the search module is installed, and whether its options define no index.
    pub fn search_installed(&self) -> bool {
        self.search.installed
    }

    pub fn search_indexes(&self) -> &[String] {
        &self.search.indexes
    }

    /// Whether `MedusaWorkflow.getWorkflow(id)` finds a workflow in the deployment the file was
    /// written from; `None` when the file has no `workflows`.
    pub fn workflow_registered(&self, id: &str) -> Option<bool> {
        Some(self.workflows.as_ref()?.iter().any(|w| w == id))
    }

    /// The fields a model marks translatable, by its snake-case name (`product_variant`).
    pub fn translatable_fields(&self, entity_type: &str) -> Option<&[String]> {
        self.translatable
            .iter()
            .find(|e| e.entity_type == entity_type)
            .map(|e| e.fields.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, File};
    use serde_json::json;

    fn config(feature_flags: serde_json::Value, env: &[(&str, &str)]) -> Config {
        let file: File = serde_json::from_value(json!({
            "flag_definitions": [
                {"key": "b", "default_val": false, "env_key": "FF_B"},
                {"key": "a", "default_val": true, "env_key": "FF_A"},
                {"key": "c", "default_val": "TRUE", "env_key": "FF_C"},
            ],
            "feature_flags": feature_flags,
            "plugins": ["@medusajs/draft-order"],
            "modules": ["cache"],
            "search": {"installed": true, "indexes": []},
            "translatable_entities": [{"entity_type": "region", "fields": ["name"]}],
        }))
        .unwrap();
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Config::new(file, move |key| {
            env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        })
    }

    #[test]
    fn flags_resolve_like_medusa() {
        let c = config(json!({}), &[]);
        assert_eq!(
            serde_json::Value::Object(c.flags_object().unwrap()),
            json!({"b": false, "a": true, "c": true})
        );
        // The environment wins over the configuration; only "true" (any case) is true.
        let c = config(json!({"b": true, "a": "yes"}), &[("FF_B", "")]);
        assert_eq!(
            serde_json::Value::Object(c.flags_object().unwrap()),
            json!({"b": false, "a": false, "c": true})
        );
        let c = config(json!({"b": 1}), &[("FF_A", "True")]);
        assert_eq!(
            serde_json::Value::Object(c.flags_object().unwrap()),
            json!({"b": true, "a": true, "c": true})
        );
        // Nested flags are Medusa's.
        assert!(
            config(json!({}), &[("FF_B", "x,y")])
                .flags_object()
                .is_none()
        );
        assert!(
            config(json!({"a": {"x": true}}), &[])
                .flags_object()
                .is_none()
        );
        assert_eq!(
            c.translatable_fields("region"),
            Some(&["name".to_owned()][..])
        );
    }
}
