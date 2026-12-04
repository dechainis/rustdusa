//! A generic reader for Medusa's entities: given a field tree ([`crate::fields`]) and Medusa's
//! model ([`crate::model`]), it loads an entity and the relations asked for, the way Medusa's ORM
//! does, and writes each object with Medusa's keys in Medusa's order. Routes built on it take any
//! `fields` their Medusa route allows, instead of a fixed list.
//!
//! What it copies from Medusa (`@medusajs/query`'s `filterFields` and the ORM's serializer), each
//! checked against a plain Medusa:
//! - a level with explicit fields is written with those fields in that order, then its relations
//!   in the order they first appear in the field list;
//! - a level with `*` is written with every column in the entity's definition order, then the
//!   relations asked for;
//! - one-to-many and many-to-many relations are read with a second query, `where fk in (...)`,
//!   with **no ORDER BY** unless Medusa has one (a pivot's `id`, a product's image `rank`): rows
//!   come in the order Postgres returns them, and the same statement is run here;
//! - in a `*` level, a to-one relation shows where it is defined, asked for or not: when not
//!   asked for, `null` without a foreign key, the whole row when the same request loaded that row
//!   elsewhere (the ORM's identity map), `{ "id": ... }` otherwise. A reference to the kind of
//!   entity the level hangs from is left out, even when asked for.
//!
//! Anything it has not been checked against makes it decline (`Ok(None)`), and the route forwards
//! the request to Medusa: a relation of another module, a column type it does not know, a
//! reference to a row that is gone.

use crate::fields::Node;
use crate::medusa_http;
use crate::model::{self, Entity, Prop};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

type Raw = Map<String, Value>;

/// Columns that are `json`, not `jsonb`, in Medusa's schema: read as text to keep their key
/// order, which `to_jsonb` would not.
const JSON_TEXT_COLUMNS: [(&str, &str); 1] = [("product_type", "metadata")];

/// ORDER BY clauses Medusa's modules add to a relation, by (entity, relation).
const RELATION_ORDER: [(&str, &str, &str); 1] = [("Product", "images", "rank asc")];

/// One entity's rows at a level of the tree, with the relations loaded under them.
struct Level {
    entity_name: &'static str,
    entity: &'static Entity,
    rows: Vec<Raw>,
    children: Vec<Child>,
}

struct Child {
    name: String,
    many: bool,
    /// For a to-one: the owner's foreign key column. For a to-many: the owner's primary key.
    owner_key: String,
    /// Rows of `level` per key value, in the order they were read.
    index: HashMap<String, Vec<usize>>,
    level: Level,
}

pub struct Graph<'a> {
    db: &'a PgPool,
    module: &'static str,
    /// Every row read by this request, by entity and primary key: the ORM's identity map.
    loaded: HashMap<&'static str, HashMap<String, Raw>>,
    /// `{ "id": ... }` references written for rows not loaded, to confirm they exist.
    references: Vec<(&'static str, String)>,
    computed: Vec<Computed>,
    relation_sql: Vec<(&'static str, &'static str, String, &'static str)>,
    root_pivot_joins: String,
}

/// Values a route works out itself for a level of the tree, because they come from another
/// module (a variant's calculated price) or from the route's own code (its stock).
struct Computed {
    entity: &'static str,
    name: &'static str,
    /// Per row key. A row without a value makes the reader decline.
    values: HashMap<String, Value>,
    /// Set after the query by Medusa's route (`variant.inventory_quantity = ...`): written last,
    /// and only for the rows that have a value.
    appended: bool,
}

impl<'a> Graph<'a> {
    pub fn new(db: &'a PgPool, module: &'static str) -> Self {
        Graph {
            db,
            module,
            loaded: HashMap::new(),
            references: Vec::new(),
            computed: Vec::new(),
            relation_sql: Vec::new(),
            root_pivot_joins: String::new(),
        }
    }

    /// A relation `name` of `entity` that lives in another module: the reader does not load it
    /// and writes `values` (by the row's key) where Medusa writes that relation.
    pub fn with_computed(
        mut self,
        entity: &'static str,
        name: &'static str,
        values: HashMap<String, Value>,
    ) -> Self {
        self.computed.push(Computed {
            entity,
            name,
            values,
            appended: false,
        });
        self
    }

    /// A property Medusa's route sets on each `entity` after its query: written last, for the
    /// rows that have a value.
    pub fn with_appended(
        mut self,
        entity: &'static str,
        name: &'static str,
        values: HashMap<String, Value>,
    ) -> Self {
        self.computed.push(Computed {
            entity,
            name,
            values,
            appended: true,
        });
        self
    }

    /// Reads the to-many relation `name` of `entity` with this statement instead of the model's:
    /// it must select `owner_key` and `{select}` from the target as `x`, for owners `in ({list})`.
    /// The rows are written as Medusa writes them under `written_under` (the entity Medusa
    /// really loaded them from), which decides the back-reference they leave out.
    pub fn with_relation_sql(
        mut self,
        entity: &'static str,
        name: &'static str,
        sql: &str,
        written_under: &'static str,
    ) -> Self {
        self.relation_sql
            .push((entity, name, sql.to_owned(), written_under));
        self
    }

    /// Joins Medusa's ORM adds to the pivot queries of the root entity (the root and the to-one
    /// relations it joined), so Postgres plans them, and orders their rows, the same way.
    pub fn with_root_pivot_joins(mut self, joins: &str) -> Self {
        self.root_pivot_joins = format!(" {joins}");
        self
    }

    fn computed(&self, entity: &str, name: &str) -> Option<&Computed> {
        self.computed
            .iter()
            .find(|c| c.entity == entity && c.name == name)
    }

    /// The entities with these primary keys, in this order, shaped by `node`. `Ok(None)` when
    /// the request needs something this reader has not been checked against.
    pub async fn fetch(
        mut self,
        entity_name: &'static str,
        ids: &[String],
        node: &Node,
    ) -> Result<Option<Vec<Value>>, sqlx::Error> {
        let entity = model::entity(self.module, entity_name);
        let Some(list) = in_list(ids.iter().map(String::as_str)) else {
            return Ok(None);
        };
        let rows = if ids.is_empty() {
            vec![]
        } else {
            let sql = format!(
                "select {} from \"{}\" as t where t.\"{}\" in ({list})",
                select_expr(entity, "t"),
                entity.table,
                entity.pk()
            );
            read(self.db, &sql, entity).await?
        };
        let Some(level) = self.load(entity_name, rows, node, true).await? else {
            return Ok(None);
        };

        let by_id: HashMap<String, usize> = level
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| Some((key_text(r.get(entity.pk())?)?, i)))
            .collect();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(&i) = by_id.get(id) {
                let Some(v) = self.serialize(&level, i, node, None) else {
                    return Ok(None);
                };
                out.push(v);
            }
        }
        if !self.references_exist().await? {
            return Ok(None);
        }
        Ok(Some(out))
    }

    /// Loads the relations `node` asks for under `rows`, recursively.
    fn load<'s>(
        &'s mut self,
        entity_name: &'static str,
        rows: Vec<Raw>,
        node: &'s Node,
        root: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Level>, sqlx::Error>> + Send + 's>> {
        Box::pin(async move {
            let entity = model::entity(self.module, entity_name);
            let registry = self.loaded.entry(entity_name).or_default();
            for r in &rows {
                if let Some(k) = r.get(entity.pk()).and_then(key_text) {
                    registry.insert(k, r.clone());
                }
            }
            let mut plans = Vec::new();
            for (name, child_node) in &node.children {
                if self.computed(entity_name, name).is_some() {
                    continue;
                }
                // A relation of this entity in its own module; anything else (a link to
                // another module the route did not compute) is not read here.
                let Some(prop) = entity
                    .prop(name)
                    .filter(|p| !p.is_scalar() && !p.is_foreign_key())
                else {
                    return Ok(None);
                };
                let Some(target_name) = prop.target.as_deref() else {
                    return Ok(None);
                };
                let Some((target_name, target)) = model::model().modules[self.module]
                    .entities
                    .get_key_value(target_name)
                    .map(|(k, v)| (k.as_str(), v))
                else {
                    return Ok(None);
                };
                let live = if target.soft_delete {
                    "and x.deleted_at is null"
                } else {
                    ""
                };

                let (many, owner_key, sql, key_column) = if prop.is_to_one() {
                    if prop.mapped_by.is_some() {
                        return Ok(None);
                    }
                    let Some(fk) = prop.join_columns.first() else {
                        return Ok(None);
                    };
                    let Some(list) = in_list(rows.iter().filter_map(|r| r.get(fk)?.as_str()))
                    else {
                        return Ok(None);
                    };
                    let sql = format!(
                        "select {} from \"{}\" as x where x.\"{}\" in ({list}) {live}",
                        select_expr(target, "x"),
                        target.table,
                        target.pk()
                    );
                    (false, fk.clone(), sql, target.pk().to_owned())
                } else {
                    let owners: Vec<String> = rows
                        .iter()
                        .filter_map(|r| key_text(r.get(entity.pk())?))
                        .collect();
                    let Some(list) = in_list(owners.iter().map(String::as_str)) else {
                        return Ok(None);
                    };
                    if let Some((_, _, custom, _)) = self
                        .relation_sql
                        .iter()
                        .find(|(e, r, _, _)| *e == entity_name && r == name)
                    {
                        let sql = custom
                            .replace("{select}", &select_expr(target, "x"))
                            .replace("{list}", &list);
                        (true, entity.pk().to_owned(), sql, "owner_key".to_owned())
                    } else if prop.kind == "1:m" {
                        let Some(fk) = prop
                            .mapped_by
                            .as_deref()
                            .and_then(|m| target.prop(m))
                            .and_then(|back| back.join_columns.first())
                        else {
                            return Ok(None);
                        };
                        let order = RELATION_ORDER
                            .iter()
                            .find(|(e, r, _)| *e == entity_name && r == name)
                            .map(|(_, _, o)| format!(" order by x.{o}"))
                            .unwrap_or_default();
                        let live = live
                            .strip_prefix("and ")
                            .map(|l| format!("{l} and "))
                            .unwrap_or_default();
                        let sql = format!(
                            "select {} from \"{}\" as x where {live}x.\"{fk}\" in ({list}){order}",
                            select_expr(target, "x"),
                            target.table,
                        );
                        (true, entity.pk().to_owned(), sql, fk.clone())
                    } else if prop.kind == "m:n" {
                        let (Some(pivot), Some(own), Some(inv)) = (
                            prop.pivot_table.as_deref(),
                            prop.join_columns.first(),
                            prop.inverse_join_columns.first(),
                        ) else {
                            return Ok(None);
                        };
                        let order = prop
                            .fixed_order_column
                            .as_deref()
                            .map(|c| format!(" order by p0.\"{c}\" asc"))
                            .unwrap_or_default();
                        let sql = format!(
                            "select p0.\"{own}\" as owner_key, {} from \"{pivot}\" as p0 \
                             inner join \"{}\" as x on p0.\"{inv}\" = x.\"{}\"{} \
                             where p0.\"{own}\" in ({list}) {live}{order}",
                            select_expr(target, "x"),
                            target.table,
                            target.pk(),
                            if root {
                                self.root_pivot_joins.as_str()
                            } else {
                                ""
                            }
                        );
                        (true, entity.pk().to_owned(), sql, "owner_key".to_owned())
                    } else {
                        return Ok(None);
                    }
                };

                plans.push((
                    name,
                    child_node,
                    target_name,
                    target,
                    many,
                    owner_key,
                    sql,
                    key_column,
                ));
            }

            // The relations of a level do not depend on each other: read them together.
            let db = self.db;
            let results = futures_util::future::try_join_all(plans.iter().map(
                |(_, _, _, target, _, _, sql, key_column)| async move {
                    // No keys to look up: Medusa's ORM does not run the query either.
                    if sql.contains(" in ()") {
                        return Ok(vec![]);
                    }
                    let owner = (key_column == "owner_key").then_some("owner_key");
                    read_keyed(db, sql, target, owner).await
                },
            ))
            .await?;

            let mut children = Vec::with_capacity(plans.len());
            for ((name, child_node, target_name, _, many, owner_key, _, key_column), found) in
                plans.into_iter().zip(results)
            {
                let mut index: HashMap<String, Vec<usize>> = HashMap::new();
                let mut child_rows = Vec::with_capacity(found.len());
                for (i, (owner, row)) in found.into_iter().enumerate() {
                    let key = match owner {
                        Some(k) => Some(k),
                        None => row.get(&key_column).and_then(key_text),
                    };
                    if let Some(k) = key {
                        index.entry(k).or_default().push(i);
                    }
                    child_rows.push(row);
                }
                let Some(level) = self
                    .load(target_name, child_rows, child_node, false)
                    .await?
                else {
                    return Ok(None);
                };
                children.push(Child {
                    name: name.clone(),
                    many,
                    owner_key,
                    index,
                    level,
                });
            }
            Ok(Some(Level {
                entity_name,
                entity,
                rows,
                children,
            }))
        })
    }

    /// Whether `node`, at `level`, asks for something another module provides, at any depth.
    fn reaches_other_module(&self, level: &Level, node: &Node) -> bool {
        node.children.iter().any(|(name, child_node)| {
            self.computed(level.entity_name, name).is_some()
                || level
                    .children
                    .iter()
                    .find(|c| &c.name == name)
                    .is_some_and(|c| self.reaches_other_module(&c.level, child_node))
        })
    }

    fn serialize(
        &mut self,
        level: &Level,
        i: usize,
        node: &Node,
        parent: Option<&str>,
    ) -> Option<Value> {
        let raw = &level.rows[i];
        let entity = level.entity;
        let key = raw.get(entity.pk()).and_then(key_text);

        // The relations asked for, each already shaped, in the order of the field tree.
        let mut relations: Vec<(&str, Value)> = Vec::with_capacity(node.children.len());
        for (name, child_node) in &node.children {
            if let Some(c) = self.computed(level.entity_name, name) {
                relations.push((name.as_str(), c.values.get(key.as_ref()?)?.clone()));
                continue;
            }
            let child = level.children.iter().find(|c| &c.name == name)?;
            let under = self
                .relation_sql
                .iter()
                .find(|(e, r, _, _)| *e == level.entity_name && r == name)
                .map(|(_, _, _, written_under)| *written_under)
                .unwrap_or(level.entity_name);
            let owner = raw.get(&child.owner_key).and_then(key_text);
            let found = owner.as_ref().and_then(|k| child.index.get(k));
            let value = if child.many {
                let mut items = Vec::new();
                for &j in found.map(Vec::as_slice).unwrap_or_default() {
                    items.push(self.serialize(&child.level, j, child_node, Some(under))?);
                }
                Value::Array(items)
            } else {
                match found.and_then(|f| f.first()) {
                    Some(&j) => self.serialize(&child.level, j, child_node, Some(under))?,
                    None => Value::Null,
                }
            };
            relations.push((name.as_str(), value));
        }

        let mut out = Map::new();
        if node.star() {
            // The ORM's serializer: columns and to-one references in definition order...
            for prop in &entity.properties {
                if prop.hidden {
                    continue;
                }
                if prop.is_scalar() {
                    if prop.persist {
                        out.insert(prop.name.clone(), scalar(raw, prop)?);
                    }
                } else if prop.is_foreign_key() {
                    out.insert(
                        prop.name.clone(),
                        raw.get(&prop.columns[0]).cloned().unwrap_or(Value::Null),
                    );
                } else if prop.is_to_one() {
                    let target = prop.target.as_deref()?;
                    // A reference to the kind of entity this row hangs from is left out, even
                    // when asked for (a category's parent's parent).
                    if Some(target) == parent {
                        continue;
                    }
                    // Asked for: written here, where the property is defined.
                    if let Some((_, v)) = relations.iter().find(|(n, _)| *n == prop.name) {
                        out.insert(prop.name.clone(), v.clone());
                        continue;
                    }
                    let fk = prop.join_columns.first().and_then(|c| raw.get(c));
                    let value = match fk.and_then(Value::as_str) {
                        None => Value::Null,
                        Some(id) => {
                            let (target_name, target_entity) = model::model().modules[self.module]
                                .entities
                                .get_key_value(target)?;
                            match self
                                .loaded
                                .get(target_name.as_str())
                                .and_then(|m| m.get(id))
                            {
                                Some(row) => columns_only(target_entity, row)?,
                                None => {
                                    self.references.push((target_name.as_str(), id.to_owned()));
                                    json!({ "id": id })
                                }
                            }
                        }
                    };
                    out.insert(prop.name.clone(), value);
                }
            }
            // ...then the collections asked for, also in definition order...
            for prop in &entity.properties {
                if (prop.kind == "1:m" || prop.kind == "m:n")
                    && let Some((_, v)) = relations.iter().find(|(n, _)| *n == prop.name)
                {
                    out.insert(prop.name.clone(), v.clone());
                }
            }
            // ...and what other modules add, in the order of the field tree.
            for (name, value) in relations {
                let own = entity.prop(name).is_some();
                if !own && !out.contains_key(name) {
                    out.insert(name.to_owned(), value);
                }
            }
        } else {
            // `filterFields`: the fields in their order, then the relations.
            if node.fields.is_empty() {
                return None;
            }
            for f in &node.fields {
                let prop = entity.prop(f)?;
                if prop.is_scalar() {
                    out.insert(f.clone(), scalar(raw, prop)?);
                } else if prop.is_foreign_key() {
                    out.insert(
                        f.clone(),
                        raw.get(&prop.columns[0]).cloned().unwrap_or(Value::Null),
                    );
                } else {
                    // A relation named as a plain field takes this place when it is also loaded.
                    let (_, v) = relations.iter().find(|(n, _)| *n == f.as_str())?;
                    out.insert(f.clone(), v.clone());
                }
            }
            // Relations that reach into another module come first: Medusa's query planner
            // registers their path before the others.
            let first: Vec<bool> = node
                .children
                .iter()
                .map(|(name, child_node)| {
                    level
                        .children
                        .iter()
                        .find(|c| &c.name == name)
                        .is_some_and(|c| self.reaches_other_module(&c.level, child_node))
                })
                .collect();
            for pass in [true, false] {
                for ((name, value), reaches) in relations.iter().zip(&first) {
                    if *reaches == pass && !out.contains_key(*name) {
                        out.insert((*name).to_owned(), value.clone());
                    }
                }
            }
        }
        // What Medusa's route sets on the object after the query.
        for c in self
            .computed
            .iter()
            .filter(|c| c.appended && c.entity == level.entity_name)
        {
            if let Some(v) = key.as_ref().and_then(|k| c.values.get(k)) {
                out.insert(c.name.to_owned(), v.clone());
            }
        }
        Some(Value::Object(out))
    }

    /// Whether every `{ "id": ... }` written points at a live row; a dangling one was never
    /// checked against Medusa.
    async fn references_exist(&self) -> Result<bool, sqlx::Error> {
        let mut by_entity: HashMap<&str, Vec<String>> = HashMap::new();
        for (entity, id) in &self.references {
            let ids = by_entity.entry(entity).or_default();
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        for (name, ids) in by_entity {
            let entity = model::entity(self.module, name);
            let live = if entity.soft_delete {
                " and deleted_at is null"
            } else {
                ""
            };
            let found: i64 = sqlx::query_scalar(&format!(
                "select count(*) from \"{}\" where \"{}\" = any($1){live}",
                entity.table,
                entity.pk()
            ))
            .bind(&ids)
            .fetch_one(self.db)
            .await?;
            if found != ids.len() as i64 {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// `to_jsonb(row)` plus, for `json` columns, their text.
fn select_expr(entity: &Entity, alias: &str) -> String {
    let mut s = format!("to_jsonb({alias}) as j");
    for (table, col) in JSON_TEXT_COLUMNS {
        if table == entity.table {
            s.push_str(&format!(", {alias}.\"{col}\"::text as \"text_{col}\""));
        }
    }
    s
}

async fn read(db: &PgPool, sql: &str, entity: &Entity) -> Result<Vec<Raw>, sqlx::Error> {
    Ok(read_keyed(db, sql, entity, None)
        .await?
        .into_iter()
        .map(|(_, r)| r)
        .collect())
}

async fn read_keyed(
    db: &PgPool,
    sql: &str,
    entity: &Entity,
    key: Option<&str>,
) -> Result<Vec<(Option<String>, Raw)>, sqlx::Error> {
    let mut out = Vec::new();
    for row in sqlx::query(sql).fetch_all(db).await? {
        let Value::Object(mut raw) = row.get::<Value, _>("j") else {
            continue;
        };
        for (table, col) in JSON_TEXT_COLUMNS {
            if table == entity.table {
                let text: Option<String> = row.get(format!("text_{col}").as_str());
                let value = text
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or(Value::Null);
                raw.insert(col.to_owned(), value);
            }
        }
        out.push((key.map(|k| row.get::<String, _>(k)), raw));
    }
    Ok(out)
}

/// A column's value as Medusa writes it, or `None` for a column type not checked.
fn scalar(raw: &Raw, prop: &Prop) -> Option<Value> {
    let v = raw
        .get(prop.columns.first()?)
        .cloned()
        .unwrap_or(Value::Null);
    match prop.column_types.first()?.as_str() {
        "timestamptz" => match v {
            Value::Null => Some(Value::Null),
            Value::String(s) => {
                let t = chrono::DateTime::parse_from_rfc3339(&s).ok()?;
                Some(medusa_http::iso(t.with_timezone(&chrono::Utc)).into())
            }
            _ => None,
        },
        "text" | "boolean" | "integer" | "int" | "serial" | "real" | "numeric" | "jsonb" => Some(v),
        _ => None,
    }
}

/// A row's own columns and foreign keys, with no relations: how a row found in the identity
/// map is written inside another.
fn columns_only(entity: &Entity, raw: &Raw) -> Option<Value> {
    let mut out = Map::new();
    for prop in &entity.properties {
        if prop.hidden {
            continue;
        }
        if prop.is_scalar() && prop.persist {
            out.insert(prop.name.clone(), scalar(raw, prop)?);
        } else if prop.is_foreign_key() {
            out.insert(
                prop.name.clone(),
                raw.get(&prop.columns[0]).cloned().unwrap_or(Value::Null),
            );
        }
    }
    Some(Value::Object(out))
}

fn key_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// `'a', 'b'` for `in (...)`, deduplicated in order, the way Medusa's ORM inlines keys; `None`
/// when a key is not plain enough to inline.
fn in_list<'k>(keys: impl Iterator<Item = &'k str>) -> Option<String> {
    let mut seen: Vec<&str> = Vec::new();
    for k in keys {
        let plain = !k.is_empty()
            && k.len() <= 64
            && k.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !plain {
            return None;
        }
        if !seen.contains(&k) {
            seen.push(k);
        }
    }
    Some(
        seen.iter()
            .map(|k| format!("'{k}'"))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_inlined_once_and_only_when_plain() {
        assert_eq!(
            in_list(["a_1", "b", "a_1"].into_iter()).as_deref(),
            Some("'a_1', 'b'")
        );
        assert_eq!(in_list(std::iter::empty()).as_deref(), Some(""));
        assert!(in_list(["x' or 1=1 --"].into_iter()).is_none());
    }

    #[test]
    fn timestamps_from_to_jsonb_become_medusas() {
        let variant = model::entity("product", "ProductVariant");
        let mut raw = Raw::new();
        raw.insert(
            "created_at".into(),
            "2026-11-14T00:48:55.036999+00:00".into(),
        );
        raw.insert("deleted_at".into(), Value::Null);
        assert_eq!(
            scalar(&raw, variant.prop("created_at").unwrap()).unwrap(),
            "2026-11-14T00:48:55.036Z"
        );
        assert_eq!(
            scalar(&raw, variant.prop("deleted_at").unwrap()).unwrap(),
            Value::Null
        );
    }
}
