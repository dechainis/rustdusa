//! Which fields an answer carries: Medusa's `fields` query parameter.
//!
//! A port of `FieldParser` and `AllowedFieldFilter` (`@medusajs/framework`, field-filtering) and
//! of `remoteQueryObjectFromString` (`@medusajs/utils`): the request's `fields` is merged into the
//! route's defaults, what the route does not allow is dropped, and the resulting list becomes a
//! tree. The order of that list is the key order of the answer, so it is kept exactly.

use crate::model::RouteConfig;

/// A set that keeps insertion order, as a JavaScript `Set` does.
#[derive(Default)]
struct OrderedSet(Vec<String>);

impl OrderedSet {
    fn add(&mut self, v: &str) {
        if !self.0.iter().any(|x| x == v) {
            self.0.push(v.to_owned());
        }
    }
}

const UNSAFE: [&str; 3] = ["__proto__", "constructor", "prototype"];

fn strip_modifier(field: &str) -> &str {
    field
        .trim_start_matches(['+', ' ', '\t', '-'])
        .trim_matches(|c: char| c.is_whitespace())
}

fn is_star(field: &str) -> bool {
    field.starts_with('*') || field.ends_with(".*")
}

/// The final field list of a request, in Medusa's order: plain fields first, then `relation.*`
/// for each starred relation. `fields` is the decoded query value (a `+` arrives as a space).
pub fn select(fields: Option<&str>, config: &RouteConfig) -> Vec<String> {
    let mut all = OrderedSet::default();
    for d in &config.defaults {
        all.add(d);
    }
    if let Some(fields) = fields {
        let custom: Vec<&str> = fields
            .split(',')
            .filter(|f| !f.is_empty())
            .filter(|f| !strip_modifier(f).split('.').any(|s| UNSAFE.contains(&s)))
            .collect();
        let replace = custom.is_empty()
            || custom
                .iter()
                .any(|f| !(f.starts_with(['-', '+', ' ', '*']) || f.ends_with(".*")));
        if replace {
            all = OrderedSet::default();
            for f in &custom {
                all.add(strip_modifier(f));
            }
        } else {
            for f in &custom {
                if f.starts_with(['+', ' ']) {
                    all.add(strip_modifier(f));
                } else if f.starts_with('-') {
                    let name = strip_modifier(f);
                    all.0.retain(|req| {
                        let req = req.strip_prefix('*').unwrap_or(req);
                        !(req == name
                            || req
                                .strip_prefix(name)
                                .is_some_and(|rest| rest.starts_with('.')))
                    });
                } else {
                    all.add(f);
                }
            }
        }
        all.add("id");
    }

    let mut stars = OrderedSet::default();
    let mut plain = OrderedSet::default();
    for f in &all.0 {
        if is_star(f) {
            // JavaScript's `replace(/(^\*|\.\*$)/, "")` replaces the first match only.
            let name = match f.strip_prefix('*') {
                Some(rest) => rest,
                None => f.strip_suffix(".*").unwrap_or(f),
            };
            stars.add(name);
        } else {
            plain.add(f);
        }
    }
    if !config.allowed.is_empty() {
        let allowed = |f: &String| config.allowed.contains(f);
        plain.0.retain(allowed);
        stars.0.retain(allowed);
    }
    plain
        .0
        .into_iter()
        .chain(stars.0.into_iter().map(|f| format!("{f}.*")))
        .collect()
}

/// A level of the field tree: its own fields, in order, and the relations under it, in the order
/// they first appear.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    pub fields: Vec<String>,
    pub children: Vec<(String, Node)>,
}

impl Node {
    pub fn star(&self) -> bool {
        self.fields.iter().any(|f| f == "*")
    }

    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, c)| c)
    }

    pub fn child_mut(&mut self, name: &str) -> &mut Node {
        if let Some(i) = self.children.iter().position(|(n, _)| n == name) {
            return &mut self.children[i].1;
        }
        self.children.push((name.to_owned(), Node::default()));
        &mut self.children.last_mut().expect("just pushed").1
    }
}

/// The tree of a field list (`remoteQueryObjectFromString`).
pub fn tree(fields: &[String]) -> Node {
    let mut root = Node::default();
    for field in fields {
        let mut segments: Vec<&str> = field.split('.').collect();
        if segments.iter().any(|s| UNSAFE.contains(s)) {
            continue;
        }
        // A bare `*` becomes `.*`: a relation named "" that Medusa's query leaves out of the
        // answer (seen on `fields=*` of the customer, user, product tag, locale and product
        // option lists: the root keeps its own fields and nothing is added).
        if field == ".*" {
            continue;
        }
        let property = segments.pop().expect("split yields one");
        let mut node = &mut root;
        for s in segments {
            node = node.child_mut(s);
        }
        node.fields.push(property.to_owned());
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::route;

    /// Every case of `fields-golden.json`: what Medusa's own `prepareListQuery` answers, dumped
    /// by `reference/src/scripts/dump-fields-golden.js`.
    #[test]
    fn selects_what_medusa_selects() {
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../fields-golden.json")).unwrap();
        assert!(cases.len() > 300);
        for case in cases {
            let key = case["route"].as_str().unwrap();
            let fields = case["fields"].as_str();
            let expect: Vec<String> = serde_json::from_value(case["expect"].clone()).unwrap();
            assert_eq!(
                select(fields, route(key)),
                expect,
                "{key} fields={fields:?}"
            );
        }
    }

    #[test]
    fn tree_keeps_first_appearance_order() {
        let fields = select(
            Some(
                "*variants.calculated_price, variants.inventory_quantity, metadata, tags,*categories",
            ),
            route("store/products#listProductQueryConfig"),
        );
        let t = tree(&fields);
        assert_eq!(t.fields.last().unwrap(), "tags");
        let names: Vec<&str> = t.children.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            [
                "variants",
                "type",
                "collection",
                "options",
                "tags",
                "images",
                "categories"
            ]
        );
        let variants = t.child("variants").unwrap();
        assert_eq!(variants.fields, ["inventory_quantity", "*"]);
        let under: Vec<&str> = variants.children.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(under, ["options", "calculated_price"]);
        assert!(t.child("options").unwrap().child("values").unwrap().star());
    }
}
