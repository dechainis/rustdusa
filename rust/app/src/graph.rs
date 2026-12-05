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
//! - a relation that lives in another module is followed through Medusa's links (the model's
//!   `links`): a foreign key on the entity (`cart.customer`), or a link table
//!   (`cart.promotions`). The parent level then carries the foreign key and the child its key,
//!   as Medusa's planner injects them. A level's own relations are written first, then the
//!   foreign-key links, then the link-table ones; a missing one is left out, not `null`;
//! - big number columns read through a getter (`amount`) are written last in a `*` level.
//!
//! Anything it has not been checked against makes it decline (`Ok(None)`), and the route forwards
//! the request to Medusa: a relation of another module, a column type it does not know, a
//! reference to a row that is gone.

use crate::fields::Node;
use crate::medusa_http;
use crate::model::{self, Entity, Link, Prop};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;

type Raw = Map<String, Value>;

/// Declines (`return Ok(None)`), saying why when debugging.
macro_rules! decline {
    ($($arg:tt)*) => {{
        declined(|| format!($($arg)*));
        return Ok(None)
    }};
}

/// With `RUSTDUSA_DEBUG=1`, says on stderr why the reader declined a request.
fn declined(why: impl FnOnce() -> String) {
    static DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *DEBUG.get_or_init(|| std::env::var("RUSTDUSA_DEBUG").as_deref() == Ok("1")) {
        eprintln!("rustdusa: reader declined: {}", why());
    }
}

/// Columns that are `json`, not `jsonb`, in Medusa's schema: read as text to keep their key
/// order, which `to_jsonb` would not.
const JSON_TEXT_COLUMNS: [(&str, &str); 1] = [("product_type", "metadata")];

/// ORDER BY clauses Medusa's modules add to a relation, by (entity, relation).
const RELATION_ORDER: [(&str, &str, &str); 1] = [("Product", "images", "rank asc")];

/// Entities whose nested levels always carry their primary key, after the fields asked for.
/// Cause, found in `@medusajs/query`'s `compile.js` (`injectJoinKeys`): a relation named like
/// one of its module's joiner aliases (`shipping_methods`, `service_zone`, `fulfillment_set`,
/// `application_method`) is joined as `{ foreignKey: "<alias>_id", primaryKey: "id" }`, which
/// adds `id` to the child.
const ALWAYS_KEYED: [(&str, &str); 4] = [
    ("cart", "ShippingMethod"),
    ("fulfillment", "ServiceZone"),
    ("fulfillment", "FulfillmentSet"),
    ("promotion", "ApplicationMethod"),
];

/// One entity's rows at a level of the tree, with the relations loaded under them.
struct Level {
    /// The module call that read these rows (see `Graph::loaded`).
    call: usize,
    module: &'static str,
    entity_name: &'static str,
    entity: &'static Entity,
    rows: Vec<Raw>,
    children: Vec<Child>,
    /// For a `*` level: the one-to-one relations whose key is on the other side, as
    /// relation name → this row's key → the other row's key.
    inverse: HashMap<&'static str, HashMap<String, String>>,
    /// Read by a join from the row that owns it (an own to-one relation), not by a query of its
    /// own: Medusa's ORM loads to-one relations joined and to-many ones with a query each
    /// (`LoadStrategy.BALANCED`, `mikro-orm-repository.js`), and only a query's own rows get
    /// their inverse one-to-ones (MikroORM's `autoJoinOneToOneOwner`).
    joined: bool,
}

/// A collection loaded on a row, as the ORM keeps it on the entity: the relation, its target
/// and the keys of its rows in the order they were read.
struct Loaded {
    name: &'static str,
    target: &'static str,
    keys: Vec<String>,
    /// Loaded by a `*` level, so its rows are whole. False for a collection loaded field by
    /// field, or loaded twice with different rows: not written from the identity map.
    whole: bool,
}

/// Where a relation lives, which decides its place in the answer and what a missing one is.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// The entity's own module.
    Own,
    /// Another module, by a foreign key on the entity.
    ForeignKey,
    /// Another module, through a link table.
    Table,
}

struct Child {
    name: String,
    many: bool,
    kind: Kind,
    /// The owner's column whose value finds its rows: a foreign key, or the primary key.
    owner_key: String,
    /// Rows of `level` per key value, in the order they were read.
    index: HashMap<String, Vec<usize>>,
    level: Level,
}

/// A relation to read: where, how, and how its rows are matched to their owners.
struct Plan<'n> {
    name: &'n String,
    node: &'n Node,
    module: &'static str,
    entity_name: &'static str,
    entity: &'static Entity,
    many: bool,
    kind: Kind,
    owner_key: String,
    sql: String,
    /// The column of the result that names the owner: `owner_key`, or a column of the row.
    key_column: String,
    /// Read with the statement a route gave (`with_relation_sql`).
    custom: bool,
}

pub struct Graph<'a> {
    db: &'a PgPool,
    module: &'static str,
    /// Every row read, by module call, entity and primary key: the ORM's identity map. Medusa
    /// asks a module once for an entity and its own relations, and again for each link that
    /// leads into it, each time with a fresh map.
    loaded: HashMap<(usize, &'static str), HashMap<String, Raw>>,
    calls: usize,
    /// `{ "id": ... }` references written for rows not loaded, to confirm they exist.
    references: Vec<(&'static str, &'static str, String)>,
    /// The collections loaded on each row, by module call, entity and primary key: the ORM's
    /// entities carry them wherever the row is written (see [`Self::write_loaded`]).
    collections: HashMap<(usize, &'static str, String), Vec<Loaded>>,
    /// The rows read by a query of their own (the root, a to-many relation, a link), by module
    /// call, entity and primary key: the ones whose inverse one-to-ones the ORM knows.
    query_rows: HashSet<(usize, &'static str, String)>,
    computed: Vec<Computed>,
    relation_sql: Vec<(&'static str, &'static str, String, &'static str)>,
    root_pivot_joins: String,
    /// The joiner aliases of the modules read (`with_joiner_aliases`), as (module, alias).
    joiner_aliases: &'static [(&'static str, &'static str)],
}

/// Values a route works out itself for a level of the tree, because they come from another
/// module (a variant's calculated price) or from the route's own code (a cart's totals).
struct Computed {
    entity: &'static str,
    name: &'static str,
    /// Per row key. As a relation, a row without a value makes the reader decline; as a field,
    /// it is left out.
    values: HashMap<String, Value>,
    /// Whether, as a relation, it counts as reaching another module (see `reaches_other_module`).
    reaches: bool,
    /// Set after the query by Medusa's route (`variant.inventory_quantity = ...`): written last,
    /// and only for the rows that have a value.
    appended: bool,
    /// Set by Medusa's module on the row itself (a line item's totals): in a `*` level it
    /// follows the row's own properties, before what other modules add.
    on_row: bool,
}

impl<'a> Graph<'a> {
    pub fn new(db: &'a PgPool, module: &'static str) -> Self {
        Graph {
            db,
            module,
            loaded: HashMap::new(),
            calls: 0,
            references: Vec::new(),
            collections: HashMap::new(),
            query_rows: HashSet::new(),
            computed: Vec::new(),
            relation_sql: Vec::new(),
            root_pivot_joins: String::new(),
            joiner_aliases: &[],
        }
    }

    /// A relation or a field `name` of `entity` the route provides itself: the reader does not
    /// load it and writes `values` (by the row's key) where Medusa writes it.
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
            on_row: false,
            reaches: true,
        });
        self
    }

    /// A relation the route rebuilds after its query from one it renamed (an admin variant's
    /// `prices`, made from `price_set.prices`): written where [`Self::with_computed`] writes it,
    /// but it does not move its parent ahead of the other relations, as Medusa's answer shows.
    pub fn with_rebuilt(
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
            on_row: false,
            reaches: false,
        });
        self
    }

    /// A value Medusa's module sets on each `entity` row itself (a line item's `total`): where
    /// the fields ask for it, and in a `*` level after the row's own properties, in the order
    /// these are given.
    pub fn with_on_row(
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
            on_row: true,
            reaches: true,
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
            on_row: false,
            reaches: true,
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

    /// The joiner aliases of the modules (`defineJoinerConfig`: each model's snake-case name and
    /// its plural). Medusa's planner (`@medusajs/query`, `compile.js`, `injectJoinKeys`) joins a
    /// relation named like one of them as `{ foreignKey: "<alias>_id", primaryKey: "id" }`: the
    /// parent level gets `<alias>_id` after its fields (written when the entity has it) and the
    /// relation's level gets `id`. Checked on the admin routes of `admin_customers`; routes that
    /// do not pass them keep [`ALWAYS_KEYED`].
    pub fn with_joiner_aliases(mut self, aliases: &'static [(&'static str, &'static str)]) -> Self {
        self.joiner_aliases = aliases;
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
        let module = self.module;
        let entity = model::entity(module, entity_name);
        let node = &self.with_join_keys(module, entity_name, node, true);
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
        let Some(level) = self
            .load(0, module, entity_name, rows, node, true, false)
            .await?
        else {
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
                let Some(v) = self.serialize(&level, i, node, &[]) else {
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

    /// The tree with the keys Medusa's planner adds to follow a link: the foreign key on the
    /// level that holds it, and the target's key on the level it leads to.
    fn with_join_keys(
        &self,
        module: &'static str,
        entity_name: &str,
        node: &Node,
        root: bool,
    ) -> Node {
        let entity = model::entity(module, entity_name);
        // A level with no field of its own still carries the keys its relations need.
        let explicit = |n: &Node| !n.star();
        let mut out = Node {
            fields: node.fields.clone(),
            children: Vec::with_capacity(node.children.len()),
        };
        let ensure = |n: &mut Node, key: &str| {
            if explicit(n) && !n.fields.iter().any(|f| f == key) {
                n.fields.push(key.to_owned());
            }
        };
        // Seen on Medusa: these come with their key even when the fields leave it out.
        if !root && ALWAYS_KEYED.contains(&(module, entity_name)) {
            ensure(&mut out, entity.pk());
        }
        for (name, child) in &node.children {
            let prepared = if self.computed(entity_name, name).is_some() {
                clone(child)
            } else if let Some(target) = entity
                .prop(name)
                .filter(|p| !p.is_scalar() && !p.is_foreign_key())
                .and_then(|p| p.target.as_deref())
            {
                let mut c = self.with_join_keys(module, target, child, false);
                if self.joiner_aliases.contains(&(module, name.as_str())) {
                    ensure(&mut out, &format!("{name}_id"));
                    ensure(&mut c, model::entity(module, target).pk());
                }
                c
            } else {
                match model::link(module, entity_name, name) {
                    Some(Link::ForeignKey {
                        module: m,
                        entity: e,
                        column,
                        target_key,
                    }) => {
                        ensure(&mut out, column);
                        let mut c = self.with_join_keys(m, e, child, false);
                        ensure(&mut c, target_key);
                        c
                    }
                    Some(Link::Table {
                        module: m,
                        entity: e,
                        target_key,
                        ..
                    }) => {
                        let mut c = self.with_join_keys(m, e, child, false);
                        ensure(&mut c, target_key);
                        c
                    }
                    None => clone(child),
                }
            };
            out.children.push((name.clone(), prepared));
        }
        out
    }

    /// Loads the relations `node` asks for under `rows`, recursively.
    #[allow(clippy::too_many_arguments)]
    fn load<'s>(
        &'s mut self,
        call: usize,
        module: &'static str,
        entity_name: &'static str,
        rows: Vec<Raw>,
        node: &'s Node,
        root: bool,
        joined: bool,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Level>, sqlx::Error>> + Send + 's>> {
        Box::pin(async move {
            let entity = model::entity(module, entity_name);
            let registry = self.loaded.entry((call, entity_name)).or_default();
            for r in &rows {
                if let Some(k) = r.get(entity.pk()).and_then(key_text) {
                    registry.insert(k.clone(), r.clone());
                    if !joined {
                        self.query_rows.insert((call, entity_name, k));
                    }
                }
            }
            let owners: Vec<String> = rows
                .iter()
                .filter_map(|r| key_text(r.get(entity.pk())?))
                .collect();
            let Some(owner_list) = in_list(owners.iter().map(String::as_str)) else {
                decline!("loading under {entity_name} (point 1)");
            };

            let mut plans: Vec<Plan> = Vec::new();
            for (name, child_node) in &node.children {
                if self.computed(entity_name, name).is_some() {
                    continue;
                }
                let own = entity
                    .prop(name)
                    .filter(|p| !p.is_scalar() && !p.is_foreign_key());
                let plan = match own {
                    Some(prop) => {
                        let Some((target_name, target)) = prop.target.as_deref().and_then(|t| {
                            model::model().modules[module]
                                .entities
                                .get_key_value(t)
                                .map(|(k, v)| (k.as_str(), v))
                        }) else {
                            decline!("loading under {entity_name} (point 2)");
                        };
                        let live = live_clause(target);
                        let (many, owner_key, sql, key_column) = if prop.is_to_one() {
                            if let Some(back) = prop.mapped_by.as_deref() {
                                // The inverse side of a one-to-one: the key is on the target.
                                let Some(fk) =
                                    target.prop(back).and_then(|b| b.join_columns.first())
                                else {
                                    decline!("no key for {entity_name}.{name}")
                                };
                                let sql = format!(
                                    "select {} from \"{}\" as x where x.\"{fk}\" in ({owner_list}){live}",
                                    select_expr(target, "x"),
                                    target.table,
                                );
                                plans.push(Plan {
                                    name,
                                    node: child_node,
                                    module,
                                    entity_name: target_name,
                                    entity: target,
                                    many: false,
                                    kind: Kind::Own,
                                    owner_key: entity.pk().to_owned(),
                                    sql,
                                    key_column: fk.clone(),
                                    custom: false,
                                });
                                continue;
                            }
                            let Some(fk) = prop.join_columns.first() else {
                                decline!("loading under {entity_name} (point 4)");
                            };
                            let Some(list) =
                                in_list(rows.iter().filter_map(|r| r.get(fk)?.as_str()))
                            else {
                                decline!("loading under {entity_name} (point 5)");
                            };
                            let sql = format!(
                                "select {} from \"{}\" as x where x.\"{}\" in ({list}){live}",
                                select_expr(target, "x"),
                                target.table,
                                target.pk()
                            );
                            (false, fk.clone(), sql, target.pk().to_owned())
                        } else if let Some((_, _, custom, _)) = self
                            .relation_sql
                            .iter()
                            .find(|(e, r, _, _)| *e == entity_name && r == name)
                        {
                            let sql = custom
                                .replace("{select}", &select_expr(target, "x"))
                                .replace("{list}", &owner_list);
                            (true, entity.pk().to_owned(), sql, "owner_key".to_owned())
                        } else if prop.kind == "1:m" {
                            let Some(fk) = prop
                                .mapped_by
                                .as_deref()
                                .and_then(|m| target.prop(m))
                                .and_then(|back| back.join_columns.first())
                            else {
                                decline!("loading under {entity_name} (point 6)");
                            };
                            let order = RELATION_ORDER
                                .iter()
                                .find(|(e, r, _)| *e == entity_name && r == name)
                                .map(|(_, _, o)| format!(" order by x.{o}"))
                                .unwrap_or_default();
                            let sql = format!(
                                "select {} from \"{}\" as x where x.\"{fk}\" in ({owner_list}){live}{order}",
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
                                decline!("loading under {entity_name} (point 7)");
                            };
                            let order = prop
                                .fixed_order_column
                                .as_deref()
                                .map(|c| format!(" order by p0.\"{c}\" asc"))
                                .unwrap_or_default();
                            let sql = format!(
                                "select p0.\"{own}\" as owner_key, {} from \"{pivot}\" as p0 \
                                 inner join \"{}\" as x on p0.\"{inv}\" = x.\"{}\"{} \
                                 where p0.\"{own}\" in ({owner_list}){live}{order}",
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
                            decline!("loading under {entity_name} (point 8)");
                        };
                        let custom = self
                            .relation_sql
                            .iter()
                            .any(|(e, r, _, _)| *e == entity_name && r == name);
                        Plan {
                            name,
                            node: child_node,
                            module,
                            entity_name: target_name,
                            entity: target,
                            many,
                            kind: Kind::Own,
                            owner_key,
                            sql,
                            key_column,
                            custom,
                        }
                    }
                    // Not this entity's own: a link to another module, or nothing known.
                    None => match model::link(module, entity_name, name) {
                        Some(Link::ForeignKey {
                            module: m,
                            entity: e,
                            column,
                            target_key,
                        }) => {
                            let target = model::entity(m, e);
                            let Some(list) =
                                in_list(rows.iter().filter_map(|r| r.get(column)?.as_str()))
                            else {
                                decline!("loading under {entity_name} (point 9)");
                            };
                            let sql = format!(
                                "select {} from \"{}\" as x where x.\"{target_key}\" in ({list}){}",
                                select_expr(target, "x"),
                                target.table,
                                live_clause(target)
                            );
                            Plan {
                                name,
                                node: child_node,
                                module: m,
                                entity_name: e,
                                entity: target,
                                many: false,
                                kind: Kind::ForeignKey,
                                owner_key: column.to_owned(),
                                sql,
                                key_column: target_key.to_owned(),
                                custom: false,
                            }
                        }
                        Some(Link::Table {
                            module: m,
                            entity: e,
                            table,
                            owner_column,
                            target_column,
                            target_key,
                            list,
                        }) => {
                            let target = model::entity(m, e);
                            let sql = format!(
                                "select l.\"{owner_column}\" as owner_key, {} from \"{table}\" as l \
                                 inner join \"{}\" as x on x.\"{target_key}\" = l.\"{target_column}\" \
                                 where l.\"{owner_column}\" in ({owner_list}) and l.deleted_at is null{} \
                                 order by l.\"id\" asc",
                                select_expr(target, "x"),
                                target.table,
                                live_clause(target)
                            );
                            Plan {
                                name,
                                node: child_node,
                                module: m,
                                entity_name: e,
                                entity: target,
                                many: list,
                                kind: Kind::Table,
                                owner_key: entity.pk().to_owned(),
                                sql,
                                key_column: "owner_key".to_owned(),
                                custom: false,
                            }
                        }
                        None => {
                            declined(|| {
                                format!("{entity_name}.{name} is not a relation or a known link")
                            });
                            decline!("loading under {entity_name} (point 10)");
                        }
                    },
                };
                plans.push(plan);
            }

            // The relations of a level do not depend on each other: read them together.
            let db = self.db;
            let results = futures_util::future::try_join_all(plans.iter().map(|plan| async move {
                // No keys to look up: Medusa's ORM does not run the query either.
                if plan.sql.contains(" in ()") {
                    return Ok(vec![]);
                }
                let owner = (plan.key_column == "owner_key").then_some("owner_key");
                read_keyed(db, &plan.sql, plan.entity, owner).await
            }))
            .await?;

            let mut children = Vec::with_capacity(plans.len());
            for (plan, found) in plans.into_iter().zip(results) {
                let mut index: HashMap<String, Vec<usize>> = HashMap::new();
                let mut child_rows = Vec::with_capacity(found.len());
                for (i, (owner, row)) in found.into_iter().enumerate() {
                    let key = match owner {
                        Some(k) => Some(k),
                        None => row.get(&plan.key_column).and_then(key_text),
                    };
                    if let Some(k) = key {
                        index.entry(k).or_default().push(i);
                    }
                    child_rows.push(row);
                }
                // Several rows through one link table: their order was never checked.
                if plan.kind == Kind::Table && index.values().any(|rows| rows.len() > 1) {
                    declined(|| {
                        format!(
                            "several rows through the link table of {entity_name}.{}",
                            plan.name
                        )
                    });
                    decline!("loading under {entity_name} (point 11)");
                }
                // A link into another module is a module call of its own.
                let child_call = if plan.kind == Kind::Own {
                    call
                } else {
                    self.calls += 1;
                    self.calls
                };
                let joined = plan.kind == Kind::Own && !plan.many;
                let Some(level) = self
                    .load(
                        child_call,
                        plan.module,
                        plan.entity_name,
                        child_rows,
                        plan.node,
                        false,
                        joined,
                    )
                    .await?
                else {
                    decline!("loading under {entity_name} (point 12)");
                };
                if plan.kind == Kind::Own && plan.many && !plan.custom {
                    self.register_collection(
                        call,
                        entity,
                        entity_name,
                        &rows,
                        &plan,
                        &index,
                        &level,
                    );
                }
                children.push(Child {
                    name: plan.name.clone(),
                    many: plan.many,
                    kind: plan.kind,
                    owner_key: plan.owner_key,
                    index,
                    level,
                });
            }
            // A `*` level shows its one-to-one relations even when nobody asked for them; when
            // the key is on the other side, it has to be looked up.
            let mut inverse: HashMap<&'static str, HashMap<String, String>> = HashMap::new();
            if node.star() && !owner_list.is_empty() {
                for prop in &entity.properties {
                    let (true, Some(back), Some(target_name)) = (
                        prop.is_to_one() && node.child(&prop.name).is_none(),
                        prop.mapped_by.as_deref(),
                        prop.target.as_deref(),
                    ) else {
                        continue;
                    };
                    let Some(target) = model::model().modules[module].entities.get(target_name)
                    else {
                        decline!("no entity {target_name} for {entity_name}.{}", prop.name)
                    };
                    let Some(fk) = target.prop(back).and_then(|b| b.join_columns.first()) else {
                        decline!("no key for {entity_name}.{}", prop.name)
                    };
                    let sql = format!(
                        "select x.\"{fk}\"::text, x.\"{}\"::text from \"{}\" as x \
                         where x.\"{fk}\" in ({owner_list}){}",
                        target.pk(),
                        target.table,
                        live_clause(target)
                    );
                    let found: Vec<(String, String)> =
                        sqlx::query_as(&sql).fetch_all(self.db).await?;
                    inverse.insert(prop.name.as_str(), found.into_iter().collect());
                }
            }
            Ok(Some(Level {
                call,
                module,
                entity_name,
                entity,
                rows,
                children,
                inverse,
                joined,
            }))
        })
    }

    /// Notes the collection `plan` loaded on each of `rows` (see [`Loaded`]).
    #[allow(clippy::too_many_arguments)]
    fn register_collection(
        &mut self,
        call: usize,
        entity: &'static Entity,
        entity_name: &'static str,
        rows: &[Raw],
        plan: &Plan,
        index: &HashMap<String, Vec<usize>>,
        level: &Level,
    ) {
        let Some(name) = entity.prop(plan.name).map(|p| p.name.as_str()) else {
            return;
        };
        let target_pk = level.entity.pk();
        let whole = plan.node.star();
        for r in rows {
            let (Some(owner), Some(key)) = (
                r.get(&plan.owner_key).and_then(key_text),
                r.get(entity.pk()).and_then(key_text),
            ) else {
                continue;
            };
            let keys: Vec<String> = index
                .get(&owner)
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(|&j| level.rows[j].get(target_pk).and_then(key_text))
                .collect();
            let list = self
                .collections
                .entry((call, entity_name, key))
                .or_default();
            match list.iter_mut().find(|l| l.name == name) {
                Some(seen) => seen.whole = seen.whole && whole && seen.keys == keys,
                None => list.push(Loaded {
                    name,
                    target: level.entity_name,
                    keys,
                    whole,
                }),
            }
        }
    }

    /// A row of the identity map written as the ORM's serializer writes an entity reached from
    /// another (`mikro-orm-serializer.js` with `populate: true`): its columns and foreign keys in
    /// definition order with its to-one relations in their place (the row when loaded, else
    /// `{ "id" }`, `null` without a key), then every collection loaded on it in this module call,
    /// then the big numbers. A relation to the kind of any entity it hangs from (`ancestors`) is
    /// left out (`preventCircularRef`). An inverse one-to-one is left out when no query of its own
    /// read the row (see [`Level::joined`]); otherwise, and for a collection loaded field by
    /// field, the reader declines.
    fn write_loaded(
        &mut self,
        call: usize,
        module: &'static str,
        entity_name: &'static str,
        key: &str,
        ancestors: &[&'static str],
    ) -> Option<Value> {
        let entity = model::entity(module, entity_name);
        let raw = self.loaded.get(&(call, entity_name))?.get(key)?.clone();
        let mut inner: Vec<&'static str> = ancestors.to_vec();
        inner.push(entity_name);
        let mut out = Map::new();
        for prop in &entity.properties {
            if prop.hidden || prop.getter {
                continue;
            }
            if prop.is_scalar() {
                if prop.persist {
                    out.insert(prop.name.clone(), scalar(&raw, prop)?);
                }
            } else if prop.is_foreign_key() {
                out.insert(
                    prop.name.clone(),
                    raw.get(&prop.columns[0]).cloned().unwrap_or(Value::Null),
                );
            } else if prop.is_to_one() {
                let (target_name, _) = model::model().modules[module]
                    .entities
                    .get_key_value(prop.target.as_deref()?)?;
                let target_name = target_name.as_str();
                if ancestors.contains(&target_name) {
                    continue;
                }
                if prop.mapped_by.is_some() {
                    if self
                        .query_rows
                        .contains(&(call, entity_name, key.to_owned()))
                    {
                        declined(|| format!("inverse {entity_name}.{} from the map", prop.name));
                        return None;
                    }
                    continue;
                }
                let fk = prop
                    .join_columns
                    .first()
                    .and_then(|c| raw.get(c))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let value = match fk {
                    None => Value::Null,
                    Some(id) => {
                        let found = self
                            .loaded
                            .get(&(call, target_name))
                            .is_some_and(|m| m.contains_key(&id));
                        if found {
                            self.write_loaded(call, module, target_name, &id, &inner)?
                        } else {
                            self.references.push((module, target_name, id.clone()));
                            json!({ "id": id })
                        }
                    }
                };
                out.insert(prop.name.clone(), value);
            }
        }
        let loaded: Vec<(&'static str, &'static str, Vec<String>, bool)> = self
            .collections
            .get(&(call, entity_name, key.to_owned()))
            .map(|list| {
                list.iter()
                    .map(|l| (l.name, l.target, l.keys.clone(), l.whole))
                    .collect()
            })
            .unwrap_or_default();
        for prop in &entity.properties {
            let Some((name, target, keys, whole)) = loaded.iter().find(|l| l.0 == prop.name) else {
                continue;
            };
            if ancestors.contains(target) {
                continue;
            }
            if !whole {
                declined(|| format!("{entity_name}.{name} loaded field by field"));
                return None;
            }
            let mut items = Vec::with_capacity(keys.len());
            for k in keys {
                items.push(self.write_loaded(call, module, target, k, &inner)?);
            }
            out.insert((*name).to_owned(), Value::Array(items));
        }
        for prop in entity.properties.iter().filter(|p| p.getter && !p.hidden) {
            out.insert(prop.name.clone(), scalar(&raw, prop)?);
        }
        Some(Value::Object(out))
    }

    /// Whether `node`, at `level`, asks for something another module provides, at any depth.
    fn reaches_other_module(&self, level: &Level, node: &Node) -> bool {
        node.children.iter().any(|(name, child_node)| {
            self.computed(level.entity_name, name)
                .is_some_and(|c| c.reaches)
                || level
                    .children
                    .iter()
                    .find(|c| &c.name == name)
                    .is_some_and(|c| {
                        c.kind != Kind::Own || self.reaches_other_module(&c.level, child_node)
                    })
        })
    }

    fn serialize(
        &mut self,
        level: &Level,
        i: usize,
        node: &Node,
        ancestors: &[&'static str],
    ) -> Option<Value> {
        let out = self.serialize_row(level, i, node, ancestors);
        if out.is_none() {
            declined(|| format!("writing a {} (fields {:?})", level.entity_name, node.fields));
        }
        out
    }

    fn serialize_row(
        &mut self,
        level: &Level,
        i: usize,
        node: &Node,
        ancestors: &[&'static str],
    ) -> Option<Value> {
        let raw = &level.rows[i];
        let entity = level.entity;
        let key = raw.get(entity.pk()).and_then(key_text);
        // The entity this row hangs from, and the kinds of every entity above it: the ORM's
        // serializer leaves out a relation to any of them (`preventCircularRef`).
        let parent = ancestors.last().copied();
        let mut inner: Vec<&'static str> = ancestors.to_vec();
        inner.push(level.entity_name);

        // The relations asked for, each already shaped, in the order of the field tree. A link
        // to another module that leads nowhere is left out; an own to-one is `null`.
        let mut relations: Vec<(&str, Kind, Value)> = Vec::with_capacity(node.children.len());
        for (name, child_node) in &node.children {
            if let Some(c) = self.computed(level.entity_name, name) {
                relations.push((
                    name.as_str(),
                    Kind::Table,
                    c.values.get(key.as_ref()?)?.clone(),
                ));
                continue;
            }
            let child = level.children.iter().find(|c| &c.name == name)?;
            let under = self
                .relation_sql
                .iter()
                .find(|(e, r, _, _)| *e == level.entity_name && r == name)
                .map(|(_, _, _, written_under)| *written_under)
                .unwrap_or(level.entity_name);
            // A link into another module is written by that module's own call, from its root.
            let below: Vec<&'static str> = match child.kind {
                Kind::Own => {
                    let mut b = ancestors.to_vec();
                    b.push(under);
                    b
                }
                _ => vec![under],
            };
            let owner = raw.get(&child.owner_key).and_then(key_text);
            let found = owner.as_ref().and_then(|k| child.index.get(k));
            let value = if child.many {
                let mut items = Vec::new();
                for &j in found.map(Vec::as_slice).unwrap_or_default() {
                    items.push(self.serialize(&child.level, j, child_node, &below)?);
                }
                Value::Array(items)
            } else {
                match (found.and_then(|f| f.first()), child.kind) {
                    (Some(&j), _) => self.serialize(&child.level, j, child_node, &below)?,
                    (None, Kind::Own) if omitted_when_null(entity, name, node, child_node) => {
                        continue;
                    }
                    (None, Kind::Own) => Value::Null,
                    // A foreign key that points at nothing was never seen on Medusa.
                    (None, Kind::ForeignKey) if owner.is_some() => return None,
                    (None, _) => continue,
                }
            };
            relations.push((name.as_str(), child.kind, value));
        }

        let mut out = Map::new();
        if node.star() {
            // The ORM's serializer: columns and to-one references in definition order...
            let mut parent_keys: Vec<(&str, Value)> = Vec::new();
            for prop in &entity.properties {
                if prop.hidden || prop.getter {
                    continue;
                }
                if prop.is_scalar() {
                    let value = scalar(raw, prop)?;
                    // A key kept beside a relation without being stored itself
                    // (`shipping_address_id`) is only there when it has a value. When that
                    // relation leads back to the row this one hangs from (a campaign budget's
                    // `campaign_id` under its campaign), it comes after the other columns:
                    // seen on Medusa 2.23.1 (admin campaigns and promotions).
                    if !prop.persist && parent.is_some() && keys_parent(entity, prop, parent) {
                        if !value.is_null() {
                            parent_keys.push((prop.name.as_str(), value));
                        }
                        continue;
                    }
                    if prop.persist || !value.is_null() {
                        out.insert(prop.name.clone(), value);
                    }
                } else if prop.is_foreign_key() {
                    out.insert(
                        prop.name.clone(),
                        raw.get(&prop.columns[0]).cloned().unwrap_or(Value::Null),
                    );
                } else if prop.is_to_one() {
                    let target = prop.target.as_deref()?;
                    // A reference to the kind of an entity this row hangs from is left out, even
                    // when asked for (a category's parent's parent).
                    if ancestors.contains(&target) {
                        continue;
                    }
                    // Asked for: written here, where the property is defined.
                    if let Some((_, _, v)) = relations.iter().find(|(n, _, _)| *n == prop.name) {
                        out.insert(prop.name.clone(), v.clone());
                        continue;
                    }
                    // An inverse one-to-one of a row read by a join (`fields=*campaign` on a
                    // promotion: the campaign's `budget`) is not on the entity unless a query of
                    // its own read the row too: left out.
                    if prop.mapped_by.is_some()
                        && level.joined
                        && !key.as_ref().is_some_and(|k| {
                            self.query_rows
                                .contains(&(level.call, level.entity_name, k.clone()))
                        })
                    {
                        continue;
                    }
                    // The key is this row's column, or the other row's when the relation is
                    // owned by the other side.
                    let fk: Option<String> = match prop.mapped_by {
                        None => prop
                            .join_columns
                            .first()
                            .and_then(|c| raw.get(c))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        Some(_) => level
                            .inverse
                            .get(prop.name.as_str())
                            .and_then(|m| m.get(key.as_ref()?))
                            .cloned(),
                    };
                    let value = match fk.as_deref() {
                        None => Value::Null,
                        Some(id) => {
                            let (target_name, _) = model::model().modules[level.module]
                                .entities
                                .get_key_value(target)?;
                            let found = self
                                .loaded
                                .get(&(level.call, target_name.as_str()))
                                .is_some_and(|m| m.contains_key(id));
                            match found {
                                true => self.write_loaded(
                                    level.call,
                                    level.module,
                                    target_name.as_str(),
                                    id,
                                    &inner,
                                )?,
                                false => {
                                    self.references.push((
                                        level.module,
                                        target_name.as_str(),
                                        id.to_owned(),
                                    ));
                                    json!({ "id": id })
                                }
                            }
                        }
                    };
                    out.insert(prop.name.clone(), value);
                }
            }
            for (name, value) in parent_keys {
                out.insert(name.to_owned(), value);
            }
            // ...then the collections asked for, and those the same request loaded on this row
            // elsewhere (the ORM's identity map: a province region's parent written with the
            // `tax_rates` the root loaded on it), also in definition order...
            let loaded: Vec<(&'static str, &'static str, Vec<String>, bool)> = key
                .as_ref()
                .and_then(|k| {
                    self.collections
                        .get(&(level.call, level.entity_name, k.clone()))
                })
                .map(|list| {
                    list.iter()
                        .map(|l| (l.name, l.target, l.keys.clone(), l.whole))
                        .collect()
                })
                .unwrap_or_default();
            for prop in &entity.properties {
                if prop.kind != "1:m" && prop.kind != "m:n" {
                    continue;
                }
                if let Some((_, _, v)) = relations.iter().find(|(n, _, _)| *n == prop.name) {
                    out.insert(prop.name.clone(), v.clone());
                    continue;
                }
                let Some((name, target, keys, whole)) = loaded.iter().find(|l| l.0 == prop.name)
                else {
                    continue;
                };
                if ancestors.contains(target) {
                    continue;
                }
                if !whole {
                    declined(|| format!("{}.{name} loaded field by field", level.entity_name));
                    return None;
                }
                let mut items = Vec::with_capacity(keys.len());
                for k in keys {
                    items.push(self.write_loaded(level.call, level.module, target, k, &inner)?);
                }
                out.insert((*name).to_owned(), Value::Array(items));
            }
            // ...then the big numbers read through a getter...
            for prop in entity.properties.iter().filter(|p| p.getter && !p.hidden) {
                out.insert(prop.name.clone(), scalar(raw, prop)?);
            }
            // ...then what the module itself set on the row.
            for c in self
                .computed
                .iter()
                .filter(|c| c.on_row && c.entity == level.entity_name)
            {
                if let Some(v) = key.as_ref().and_then(|k| c.values.get(k)) {
                    out.insert(c.name.to_owned(), v.clone());
                }
            }
        } else {
            // `filterFields`: the fields in their order, then the relations. A level named only
            // on the way to a relation has no field of its own, just the keys and the relations.
            for f in &node.fields {
                // A column the module computes and the route provides (an inventory item's
                // `stocked_quantity`, a formula): the route's value, in the field's place.
                if entity.prop(f).is_some_and(|p| p.is_scalar() && !p.persist)
                    && let Some(c) = self
                        .computed(level.entity_name, f)
                        .filter(|c| !c.appended && !c.on_row)
                {
                    if let Some(v) = key.as_ref().and_then(|k| c.values.get(k)) {
                        out.insert(f.clone(), v.clone());
                    }
                    continue;
                }
                match entity.prop(f) {
                    Some(prop) if prop.is_scalar() => {
                        let value = scalar(raw, prop)?;
                        if prop.persist || !value.is_null() {
                            out.insert(f.clone(), value);
                        }
                    }
                    Some(prop) if prop.is_foreign_key() => {
                        out.insert(
                            f.clone(),
                            raw.get(&prop.columns[0]).cloned().unwrap_or(Value::Null),
                        );
                    }
                    // A relation named as a plain field takes this place when it is loaded.
                    Some(_) => {
                        let (_, _, v) = relations.iter().find(|(n, _, _)| *n == f.as_str())?;
                        out.insert(f.clone(), v.clone());
                    }
                    // Not a property: a value the route computed (a cart's `total`), or
                    // nothing, which Medusa leaves out.
                    None => {
                        if let Some(v) = self
                            .computed(level.entity_name, f)
                            .filter(|c| !c.appended)
                            .and_then(|c| c.values.get(key.as_ref()?))
                        {
                            out.insert(f.clone(), v.clone());
                        }
                    }
                }
            }
        }
        // The level's own relations (those that reach into another module first: Medusa's
        // planner registers their path before the others), then the links by foreign key, then
        // the ones through a link table or provided by the route.
        let reaches: Vec<bool> = node
            .children
            .iter()
            .map(|(name, child_node)| {
                level
                    .children
                    .iter()
                    .find(|c| &c.name == name)
                    .is_some_and(|c| {
                        c.kind == Kind::Own && self.reaches_other_module(&c.level, child_node)
                    })
            })
            .collect();
        let reach_of = |name: &str| {
            node.children
                .iter()
                .position(|(n, _)| n == name)
                .is_some_and(|i| reaches[i])
        };
        let star = node.star();
        for (kind, first) in [
            (Kind::Own, true),
            (Kind::Own, false),
            (Kind::ForeignKey, false),
            (Kind::Table, false),
        ] {
            for (name, k, value) in &relations {
                // In a `*` level the own relations were placed above.
                let wanted = *k == kind
                    && (kind != Kind::Own || (!star && reach_of(name) == first))
                    && (kind == Kind::Own || !first);
                if wanted && !out.contains_key(*name) {
                    out.insert((*name).to_owned(), value.clone());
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
        let mut by_entity: HashMap<(&str, &str), Vec<String>> = HashMap::new();
        for (module, entity, id) in &self.references {
            let ids = by_entity.entry((module, entity)).or_default();
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        for ((module, name), ids) in by_entity {
            let entity = model::entity(module, name);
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

fn clone(node: &Node) -> Node {
    Node {
        fields: node.fields.clone(),
        children: node
            .children
            .iter()
            .map(|(n, c)| (n.clone(), clone(c)))
            .collect(),
    }
}

fn live_clause(entity: &Entity) -> &'static str {
    if entity.soft_delete {
        " and x.deleted_at is null"
    } else {
        ""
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

/// Whether `key` (a scalar not stored itself) is the key of a to-one relation of `entity` that
/// leads to `parent`, the kind of entity the row hangs from.
fn keys_parent(entity: &model::Entity, key: &Prop, parent: Option<&str>) -> bool {
    entity.properties.iter().any(|p| {
        p.is_to_one()
            && p.mapped_by.is_none()
            && p.join_columns == key.columns
            && p.target.as_deref() == parent
    })
}

/// An owned one-to-one whose foreign key is not a stored property (`billing_address` of a cart,
/// with `billing_address_id` `persist: false`) is left out of the answer when it points at
/// nothing, if the level asks for it only as `*relation` and does not select the key: the ORM
/// then never sets the reference. Asking for one of its fields (`billing_address.id`) or for the
/// key gives `null`, as a many-to-one always does. Seen on Medusa 2.23.1.
fn omitted_when_null(entity: &model::Entity, name: &str, node: &Node, child: &Node) -> bool {
    let Some(rel) = entity.properties.iter().find(|p| p.name == name) else {
        return false;
    };
    if rel.kind != "1:1" || rel.mapped_by.is_some() || rel.join_columns.is_empty() {
        return false;
    }
    let Some(key) = entity
        .properties
        .iter()
        .find(|p| p.is_scalar() && p.columns == rel.join_columns && !p.persist)
    else {
        return false;
    };
    let star_only = child.fields.iter().all(|f| f == "*") && child.children.is_empty();
    star_only && !node.star() && !node.fields.iter().any(|f| f == &key.name)
}
