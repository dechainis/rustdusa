//! `POST /admin/stock-locations` (`api/admin/stock-locations/route.js`):
//! `createStockLocationsWorkflow`, which only calls the stock location module's
//! `createStockLocations` (and a hook with no handler in a plain Medusa).
//!
//! The body is `AdminCreateStockLocation`: `name` (trimmed as JavaScript's `trim` does), an
//! optional `address` and `metadata`. The module creates the address with the location, in one
//! flush: both rows share their timestamps, and the ORM publishes
//! `stock_location.stock-location-address.created` and `stock_location.stock-location.created`.
//! No workflow event. `country_code` is stored as given (no lower casing).
//!
//! The answer is the location read again (`refetchStockLocation`, as `GET
//! /admin/stock-locations/:id` reads it): answered for the location's own columns and its address
//! picked field by field, as the defaults do. Left to Medusa: `address_id` (an existing address),
//! any key the validator does not know (its 400), `address: null`, other `fields` (the address
//! with `*`, links: sales channels, fulfillment sets and providers).

use super::{Published, metadata, object_body, only_keys, prelude, text};
use crate::admin::stock_locations::STOCK_LOCATIONS;
use crate::store::{cart_items::now, new_id};
use crate::{Shared, auth_routes, fields::Node, model};
use axum::{
    body::Body,
    extract::{Request, State},
    http::request::Parts,
    response::Response,
};
use serde_json::{Map, Value};

/// The nullable text columns of an address, in table order (`address_1` and `country_code` are
/// required).
pub(super) const ADDRESS_TEXT: [&str; 6] = [
    "address_2",
    "company",
    "city",
    "phone",
    "province",
    "postal_code",
];

/// JavaScript's `String.prototype.trim`: its white space and line terminators, which are
/// Unicode's `White_Space` without U+0085 and with U+FEFF.
pub(super) fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

#[derive(Debug, PartialEq)]
pub(super) struct Address {
    pub(super) address_1: String,
    pub(super) country_code: String,
    pub(super) text: Vec<(&'static str, Option<String>)>,
    pub(super) metadata: Option<Map<String, Value>>,
}

#[derive(Debug, PartialEq)]
struct NewLocation {
    name: String,
    address: Option<Address>,
    metadata: Option<Map<String, Value>>,
}

fn location_body(body: &Map<String, Value>) -> Option<NewLocation> {
    if !only_keys(body, &["name", "address", "metadata"]) {
        return None;
    }
    let name = body.get("name")?.as_str()?;
    if name.contains('\0') {
        return None;
    }
    let address = match body.get("address") {
        None => None,
        Some(v) => Some(address_body(v.as_object()?)?),
    };
    let metadata = match body.get("metadata") {
        None => None,
        Some(v) => metadata(v)?,
    };
    Some(NewLocation {
        name: js_trim(name).to_owned(),
        address,
        metadata,
    })
}

pub(super) fn address_body(body: &Map<String, Value>) -> Option<Address> {
    let mut keys = vec!["address_1", "country_code", "metadata"];
    keys.extend(ADDRESS_TEXT);
    if !only_keys(body, &keys) {
        return None;
    }
    let required = |name: &str| text(body.get(name)?).flatten();
    let mut out = Address {
        address_1: required("address_1")?,
        country_code: required("country_code")?,
        text: Vec::new(),
        metadata: None,
    };
    for name in ADDRESS_TEXT {
        out.text
            .push((name, body.get(name).map_or(Some(None), text)?));
    }
    if let Some(v) = body.get("metadata") {
        out.metadata = metadata(v)?;
    }
    Some(out)
}

/// The trees answered: the location's own columns and its address field by field.
pub(super) fn checked(node: &Node) -> bool {
    let location = model::entity("stock_location", "StockLocation");
    let address = model::entity("stock_location", "StockLocationAddress");
    let own = |entity: &model::Entity, fields: &[String]| {
        fields
            .iter()
            .all(|f| entity.prop(f).is_some_and(|p| p.is_scalar()))
    };
    own(location, &node.fields)
        && node.children.iter().all(|(name, child)| {
            name == "address" && child.children.is_empty() && own(address, &child.fields)
        })
}

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    auth_routes::with_body(
        state,
        req,
        "create stock location",
        |state, parts, body| async move { create_location(&state, &parts, &body).await },
    )
    .await
}

async fn create_location(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
) -> Result<Option<Response>, sqlx::Error> {
    let Some((events, node)) = prelude(state, parts, STOCK_LOCATIONS.one_config).await else {
        return Ok(None);
    };
    if !checked(&node) {
        return Ok(None);
    }
    let Some(new) = object_body(parts, body).and_then(|b| location_body(&b)) else {
        return Ok(None);
    };

    let id = new_id("sloc");
    let now = now();
    let mut published = Published::new();
    let mut tx = state.db.begin().await?;
    let address_id = match &new.address {
        None => None,
        Some(address) => {
            let address_id = new_id("laddr");
            let sql = format!(
                "insert into stock_location_address (id, created_at, updated_at, address_1, \
                   country_code, metadata, {}) values ($1, $2, $2, $3, $4, $5, $6, $7, $8, $9, \
                   $10, $11)",
                ADDRESS_TEXT.join(", ")
            );
            let mut q = sqlx::query(&sql)
                .bind(&address_id)
                .bind(now)
                .bind(&address.address_1)
                .bind(&address.country_code)
                .bind(address.metadata.clone().map(Value::Object));
            for (_, v) in &address.text {
                q = q.bind(v.clone());
            }
            q.execute(&mut *tx).await?;
            published.module(
                "stock_location.stock-location-address.created",
                "stock_location",
                "stock_location_address",
                "created",
                &address_id,
            );
            Some(address_id)
        }
    };
    sqlx::query(
        "insert into stock_location (id, created_at, updated_at, name, address_id, metadata) \
         values ($1, $2, $2, $3, $4, $5)",
    )
    .bind(&id)
    .bind(now)
    .bind(&new.name)
    .bind(&address_id)
    .bind(new.metadata.clone().map(Value::Object))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    published.module(
        "stock_location.stock-location.created",
        "stock_location",
        "stock_location",
        "created",
        &id,
    );
    published
        .emit(events, &format!("stock location {id} created"))
        .await;
    crate::admin::one(&state.db, &STOCK_LOCATIONS, id, &node).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fields;
    use serde_json::json;

    fn body(v: Value) -> Option<NewLocation> {
        location_body(v.as_object().unwrap())
    }

    fn tree(f: Option<&str>) -> Node {
        fields::tree(&fields::select(f, model::route(STOCK_LOCATIONS.one_config)))
    }

    #[test]
    fn bodies() {
        let b = body(
            json!({"name": " Lab\u{feff}", "address": {"address_1": "A", "country_code": "PE",
                             "city": null}, "metadata": {"a": 1}}),
        )
        .unwrap();
        assert_eq!(b.name, "Lab");
        let a = b.address.unwrap();
        assert_eq!(a.country_code, "PE");
        assert_eq!(a.text[2], ("city", None));
        assert_eq!(body(json!({"name": "x\u{85}"})).unwrap().name, "x\u{85}");
        assert!(body(json!({"name": "x", "foo": 1})).is_none());
        assert!(body(json!({"name": "x", "address_id": null})).is_none());
        assert!(body(json!({"name": "x", "address": null})).is_none());
        assert!(body(json!({"name": "x", "address": {"address_1": "A"}})).is_none());
        assert!(
            body(json!({"name": "x", "address": {"address_1": "A", "country_code": "pe", "x": 1}}))
                .is_none()
        );
        assert!(body(json!({"name": 1})).is_none());
        assert!(body(json!({})).is_none());
    }

    #[test]
    fn trees() {
        assert!(checked(&tree(None)));
        assert!(checked(&tree(Some("id,name,address.city"))));
        assert!(!checked(&tree(Some("id,*address"))));
        assert!(!checked(&tree(Some("*"))));
        assert!(!checked(&tree(Some("id,sales_channels.id"))));
        assert!(!checked(&tree(Some("id,address"))));
        assert!(!checked(&tree(Some("id,fulfillment_sets"))));
    }
}
