//! What the lists and retrieves of `/admin/exchanges` and `/admin/returns` answer past the field
//! trees their readers take ([`super::exchanges`], [`super::returns`]): the validator's filters
//! (`AdminGetOrdersParams`: `id`, `order_id`, `status`, one plain value each) and the answers that
//! do not depend on `fields`: an empty list, a missing row's 404. See
//! `rust/research/exchanges-returns-receive.md`.
//!
//! Both routes have no `allowed` list in their query configs (`prepareListQuery` takes any
//! field), and Medusa answers `{ <key>: [], count: 0, offset, limit }` when nothing matches,
//! whatever the fields (recorded: `fields=*`, `fields=id,difference_due`), and the retrieve's
//! `404` before reading any field (`fields=id,order.id`).

use std::collections::HashMap;

/// `return_status_enum`: a `status` filter outside it is a Postgres error in Medusa (left to it).
const RETURN_STATUSES: [&str; 5] = ["open", "requested", "received", "partially_received", "canceled"];

/// The filters of a list query taken out of `q`: column and value, among `allowed`. `None` for
/// a value this port does not take (empty, a list, a comma that `normalizeQuery` would split,
/// characters other than letters, digits and `_`, a status outside the enum).
pub fn take_filters(
    q: &mut HashMap<String, String>,
    allowed: &[&'static str],
) -> Option<Vec<(&'static str, String)>> {
    let mut out = Vec::new();
    for column in allowed {
        let Some(value) = q.remove(*column) else {
            continue;
        };
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        if *column == "status" && !RETURN_STATUSES.contains(&value.as_str()) {
            return None;
        }
        out.push((*column, value));
    }
    Some(out)
}

/// The `where` clause of `filters` on live rows, its values bound from `$1`.
pub fn where_clause(filters: &[(&'static str, String)]) -> String {
    let mut sql = String::from("deleted_at is null");
    for (i, (column, _)) in filters.iter().enumerate() {
        let cast = if *column == "status" { "::text" } else { "" };
        sql.push_str(&format!(" and {column}{cast} = ${}", i + 1));
    }
    sql
}

/// Whether a raw `fields` value only names the entity's own fields or `*`, or paths under
/// `relations`: such a query is valid whatever the data, so an answer that reads no field (an
/// empty list, a 404) does not depend on it.
pub fn plain_fields(raw: Option<&str>, relations: &[&str]) -> bool {
    let Some(raw) = raw else {
        return true;
    };
    let name = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    !raw.is_empty()
        && raw.split(',').all(|f| {
            let f = f.strip_prefix(['+', '-']).unwrap_or(f);
            let f = f.strip_prefix('*').unwrap_or(f);
            if f.is_empty() {
                return true;
            }
            let mut parts = f.split('.');
            let first = parts.next().unwrap_or("");
            match parts.next() {
                None => name(first),
                Some(_) => {
                    relations.contains(&first)
                        && f.split('.').skip(1).all(|p| p == "*" || name(p))
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_fields_take_names_and_known_relations() {
        assert!(plain_fields(None, &[]));
        assert!(plain_fields(Some("*"), &[]));
        assert!(plain_fields(Some("id,difference_due"), &[]));
        assert!(plain_fields(Some("id,order.id"), &["order"]));
        assert!(!plain_fields(Some("id,foo.id"), &["order"]));
        assert!(!plain_fields(Some(""), &[]));
        assert!(!plain_fields(Some("id;x"), &[]));
    }

    #[test]
    fn filters_take_plain_values() {
        let mut q: HashMap<String, String> =
            [("status".to_owned(), "requested".to_owned())].into_iter().collect();
        assert_eq!(
            take_filters(&mut q, &["id", "status"]),
            Some(vec![("status", "requested".to_owned())])
        );
        let mut q: HashMap<String, String> =
            [("status".to_owned(), "bogus".to_owned())].into_iter().collect();
        assert_eq!(take_filters(&mut q, &["status"]), None);
        let mut q: HashMap<String, String> =
            [("order_id".to_owned(), "a,b".to_owned())].into_iter().collect();
        assert_eq!(take_filters(&mut q, &["order_id"]), None);
        assert_eq!(where_clause(&[("status", "x".into())]), "deleted_at is null and status::text = $1");
    }
}
