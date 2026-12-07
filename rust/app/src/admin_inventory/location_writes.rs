//! The writes on one stock location and its links, and the levels of an item
//! (`api/admin/stock-locations/[id]/...`, `api/admin/inventory-items/[id]/location-levels`):
//!
//! - `POST /admin/stock-locations/:id` (`updateStockLocationsWorkflow`): the location read
//!   (`useQueryGraphStep`, live rows), then `upsertStockLocationAddressesStep` (the location's
//!   address updated by id, or a new address created when it has none: the location is **not**
//!   linked to it, the answer still says `address: null`), then `updateStockLocationsStep` (the
//!   module's internal `update` with a selector: `name` trimmed by the validator, `metadata`
//!   merged, nothing written when nothing changes). The module events of the rows that changed
//!   (`stock_location.stock-location-address.updated` / `.created`,
//!   `stock_location.stock-location.updated`); no workflow event.
//! - `DELETE /admin/stock-locations/:id` (`deleteStockLocationsWorkflow`): the location soft
//!   deleted with its address (`.stock-location.deleted`, `.stock-location-address.deleted`),
//!   then `removeRemoteLinkStep` soft deletes its links to sales channels and fulfillment
//!   providers (`Link*.detached`). Any id answers `deleted: true`; one not live writes and
//!   publishes nothing.
//! - `POST /admin/stock-locations/:id/sales-channels` (`linkSalesChannelsToStockLocationWorkflow`)
//!   and `/fulfillment-providers` (`batchLinksWorkflow`): links created and dismissed, their
//!   `.attached` / `.detached` events, nothing checked by Medusa.
//! - `POST /admin/stock-locations/:id/fulfillment-sets` (`createLocationFulfillmentSetWorkflow`):
//!   a fulfillment set (`fulfillment.fulfillment-set.created`) and its link to the location
//!   (`LinkLocationFulfillmentSet.attached`).
//! - `GET /admin/inventory-items/:id/location-levels`: the item's live levels, ordered by `id`,
//!   `limit` 50, with the route's default fields (`available_quantity` is `stocked - reserved`).
//!
//! Answered too: an update of a location that is not live (the workflow finds no row, writes
//! nothing, and `refetchStockLocation` answers `200 {}`); a deletion with a query (the route has
//! no query validator: it is ignored); links removed that do not exist, with nothing added
//! (`dismiss` finds no row: nothing written or published, whatever the other ids); a fulfillment
//! set name that is taken (the unique index's 400, as `dbErrorMapper` writes it, rolled back).
//!
//! The writes answer the location read again (`refetchStockLocation`, the fields
//! [`super::locations::checked`] answers). Left to Medusa: `address_id`, an update without `name`
//! (the validator calls `trim` on it), `metadata: {}`, an address with `metadata` on update, a
//! location that is not live (Medusa answers `200 {}` and still writes links), a location deleted
//! while a fulfillment set is linked to it (the link cascades to the set), an address shared or
//! already deleted, links to channels, providers or locations that are not there, pairs that exist
//! already (Medusa upserts them), and the level list with
//! filters, `order` or fields other than plain columns.

use super::locations::{ADDRESS_TEXT, checked, js_trim};
use crate::admin::stock_locations::STOCK_LOCATIONS;
use crate::admin::writes::{
    Link, Published, deleted, nullable_metadata, object_body, prelude, refetch,
    soft_delete_links, updated_metadata,
};
use crate::store::{is_id, js_number, new_id, or_forward, plain_query, reply, take_page};
use crate::{Shared, auth_routes, medusa_http};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

pub(crate) const LOCATION_FULFILLMENT_PROVIDER: Link = Link {
    table: "location_fulfillment_provider",
    prefix: "locfp",
    source: "StockLocationStockLocationFulfillmentFulfillmentProviderLink",
    object: "LinkLocationFulfillmentProvider",
    attached: "LinkLocationFulfillmentProvider.attached",
    detached: "LinkLocationFulfillmentProvider.detached",
};

pub(crate) const LOCATION_FULFILLMENT_SET: Link = Link {
    table: "location_fulfillment_set",
    prefix: "locfs",
    source: "StockLocationStockLocationFulfillmentFulfillmentSetLink",
    object: "LinkLocationFulfillmentSet",
    attached: "LinkLocationFulfillmentSet.attached",
    detached: "LinkLocationFulfillmentSet.detached",
};

const SOURCE: &str = "stock_location";

// ---------------------------------------------------------------------------------------------
// Routes

/// `/admin/stock-locations/:id`: the read as before, the update and the deletion here.
// ported: GET, POST, DELETE
pub async fn location(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return crate::admin::retrieve(state, id, req, &STOCK_LOCATIONS).await;
    }
    if !is_id(&id) || (method != Method::POST && method != Method::DELETE) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "stock location", |s, p, b| async move {
        if method == Method::POST {
            update(&s, &p, &b, &id).await
        } else {
            delete(&s, &p, &b, &id).await
        }
    })
    .await
}

pub async fn sales_channels(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    links_route(state, id, req, Linked::SalesChannels).await
}

pub async fn fulfillment_providers(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    links_route(state, id, req, Linked::Providers).await
}

pub async fn fulfillment_sets(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    if !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "location fulfillment set", |s, p, b| async move {
        create_set(&s, &p, &b, &id).await
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Update

/// A text column of the address given in an update: `Some(None)` for `null`.
type Given = Option<Option<String>>;

/// The address of an update: `address_1` and `country_code` are required by the validator, the
/// rest only written when given.
#[derive(Debug, PartialEq)]
struct AddressUpdate {
    address_1: String,
    country_code: String,
    text: Vec<(&'static str, Given)>,
}

#[derive(Debug, PartialEq)]
struct LocationUpdate {
    name: String,
    address: Option<AddressUpdate>,
    metadata: Option<Option<Map<String, Value>>>,
}

fn text(v: &Value) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        Value::String(s) if !s.contains('\0') => Some(Some(s.clone())),
        _ => None,
    }
}

fn update_body(body: &Map<String, Value>) -> Option<LocationUpdate> {
    if !body
        .keys()
        .all(|k| ["name", "address", "metadata"].contains(&k.as_str()))
    {
        return None;
    }
    let name = body.get("name")?.as_str()?;
    if name.contains('\0') {
        return None;
    }
    let address = match body.get("address") {
        None => None,
        Some(v) => Some(address_update(v.as_object()?)?),
    };
    let metadata = match body.get("metadata") {
        None => None,
        Some(v) => Some(nullable_metadata(v)?),
    };
    Some(LocationUpdate {
        name: js_trim(name).to_owned(),
        address,
        metadata,
    })
}

fn address_update(body: &Map<String, Value>) -> Option<AddressUpdate> {
    let mut keys = vec!["address_1", "country_code"];
    keys.extend(ADDRESS_TEXT);
    if !body.keys().all(|k| keys.contains(&k.as_str())) {
        return None;
    }
    let required = |name: &str| text(body.get(name)?).flatten();
    let mut text_given = Vec::new();
    for name in ADDRESS_TEXT {
        text_given.push((name, body.get(name).map(text).map_or(Some(None), |v| v.map(Some))?));
    }
    Some(AddressUpdate {
        address_1: required("address_1")?,
        country_code: required("country_code")?,
        text: text_given,
    })
}

async fn update(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(p) = prelude(state, parts, STOCK_LOCATIONS.one_config).await else {
        return Ok(None);
    };
    if !checked(&p.node) {
        return Ok(None);
    }
    let Some(new) = object_body(parts, body).and_then(|b| update_body(&b)) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row = sqlx::query(
        "select name, metadata, address_id from stock_location \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        // `useQueryGraphStep` finds no live location: the address and update steps write
        // nothing, and the route answers `{ stock_location: undefined }`.
        return Ok(crate::store::reply(axum::http::StatusCode::OK, json!({})));
    };
    let stored_name: String = row.get("name");
    let stored_metadata: Option<Value> = row.get("metadata");
    let address_id: Option<String> = row.get("address_id");
    let mut published = Published::new();

    if let Some(address) = &new.address {
        match &address_id {
            Some(address_id) => {
                if !update_address(&mut tx, address_id, address, &mut published).await? {
                    return Ok(None);
                }
            }
            None => {
                // The step creates the address and nothing links it to the location.
                let address_id = new_id("laddr");
                let sql = format!(
                    "insert into stock_location_address (id, created_at, updated_at, address_1, \
                       country_code, {}) values ($1, $2, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                    ADDRESS_TEXT.join(", ")
                );
                let mut q = sqlx::query(&sql)
                    .bind(&address_id)
                    .bind(crate::admin::writes::now())
                    .bind(&address.address_1)
                    .bind(&address.country_code);
                for (_, v) in &address.text {
                    q = q.bind(v.clone().flatten());
                }
                q.execute(&mut *tx).await?;
                published.module(
                    "stock_location.stock-location-address.created",
                    (SOURCE, "stock_location_address", "created"),
                    &address_id,
                );
            }
        }
    }

    let metadata = match &new.metadata {
        None => None,
        Some(None) => Some(None),
        Some(Some(m)) => match updated_metadata(stored_metadata.clone(), &Some(m.clone())) {
            Some(Some(v)) => Some(Some(v)),
            _ => return Ok(None),
        },
    };
    let name_changed = new.name != stored_name;
    let metadata_changed = metadata
        .as_ref()
        .is_some_and(|m| *m != stored_metadata.clone().filter(|v| !v.is_null()));
    if name_changed || metadata_changed {
        let metadata = metadata.unwrap_or(stored_metadata);
        sqlx::query(
            "update stock_location set name = $2, metadata = $3, updated_at = $4 where id = $1",
        )
        .bind(id)
        .bind(&new.name)
        .bind(metadata)
        .bind(crate::admin::writes::now())
        .execute(&mut *tx)
        .await?;
        published.module(
            "stock_location.stock-location.updated",
            (SOURCE, "stock_location", "updated"),
            id,
        );
    }
    tx.commit().await?;
    published
        .publish(p.events, &format!("stock location {id} updated"))
        .await;
    Ok(Some(
        refetch(state, parts, &STOCK_LOCATIONS, "stock-locations", id, &p.node).await,
    ))
}

/// The address of a location updated by id with the columns given (the internal service's
/// `update`: only the columns that change are written, and nothing when none does). False when
/// the address is not a live row this port understands.
async fn update_address(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    address_id: &str,
    address: &AddressUpdate,
    published: &mut Published,
) -> Result<bool, sqlx::Error> {
    let sql = format!(
        "select address_1, country_code, {} from stock_location_address \
         where id = $1 and deleted_at is null for update",
        ADDRESS_TEXT.join(", ")
    );
    let Some(row) = sqlx::query(&sql)
        .bind(address_id)
        .fetch_optional(&mut **tx)
        .await?
    else {
        return Ok(false);
    };
    let mut columns: Vec<(&str, Option<String>)> = vec![
        ("address_1", Some(address.address_1.clone())),
        ("country_code", Some(address.country_code.clone())),
    ];
    for (name, v) in &address.text {
        if let Some(v) = v {
            columns.push((name, v.clone()));
        }
    }
    let changed: Vec<(&str, Option<String>)> = columns
        .into_iter()
        .filter(|(name, v)| row.get::<Option<String>, _>(*name) != *v)
        .collect();
    if changed.is_empty() {
        return Ok(true);
    }
    let sets: Vec<String> = changed
        .iter()
        .enumerate()
        .map(|(i, (name, _))| format!("{name} = ${}", i + 3))
        .collect();
    let sql = format!(
        "update stock_location_address set updated_at = $2, {} where id = $1",
        sets.join(", ")
    );
    let mut q = sqlx::query(&sql)
        .bind(address_id)
        .bind(crate::admin::writes::now());
    for (_, v) in &changed {
        q = q.bind(v.clone());
    }
    q.execute(&mut **tx).await?;
    published.module(
        "stock_location.stock-location-address.updated",
        (SOURCE, "stock_location_address", "updated"),
        address_id,
    );
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Delete

/// The link tables `removeRemoteLinkStep` soft deletes for a location, but the fulfillment
/// sets' (that link cascades to the set: left to Medusa).
const LOCATION_LINKS: [(&Link, &str); 2] = [
    (
        &crate::admin::writes::SALES_CHANNEL_STOCK_LOCATION,
        "stock_location_id",
    ),
    (&LOCATION_FULFILLMENT_PROVIDER, "stock_location_id"),
];

async fn delete(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    // The route has no `validateAndTransformQuery`: the query is ignored.
    let Some(events) = super::bare_prelude_any_query(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let row = sqlx::query(
        "select deleted_at is null as live, address_id from stock_location where id = $1 \
         for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let sets: i64 = sqlx::query_scalar(
        "select count(*) from location_fulfillment_set \
         where stock_location_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if sets > 0 {
        return Ok(None);
    }
    let live = row.as_ref().is_some_and(|r| r.get::<bool, _>("live"));
    if !live {
        // Nothing is soft deleted; the links of a row that is not live are left to Medusa.
        for (link, column) in LOCATION_LINKS {
            let n: i64 = sqlx::query_scalar(&format!(
                "select count(*) from \"{}\" where \"{column}\" = $1 and deleted_at is null",
                link.table
            ))
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if n > 0 {
                return Ok(None);
            }
        }
        return Ok(Some(deleted(id, "stock_location")));
    }
    let address_id: Option<String> = row.and_then(|r| r.get("address_id"));
    let at = crate::admin::writes::now();
    let mut published = Published::new();
    sqlx::query("update stock_location set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    published.module(
        "stock_location.stock-location.deleted",
        (SOURCE, "stock_location", "deleted"),
        id,
    );
    if let Some(address_id) = &address_id {
        let (live, shared): (Option<bool>, i64) = sqlx::query_as(
            "select (select deleted_at is null from stock_location_address where id = $1), \
                    (select count(*) from stock_location where address_id = $1 and id <> $2)",
        )
        .bind(address_id)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if live != Some(true) || shared > 0 {
            return Ok(None);
        }
        sqlx::query(
            "update stock_location_address set deleted_at = $2, updated_at = $3 where id = $1",
        )
        .bind(address_id)
        .bind(at)
        .bind(crate::admin::writes::now())
        .execute(&mut *tx)
        .await?;
        published.module(
            "stock_location.stock-location-address.deleted",
            (SOURCE, "stock_location_address", "deleted"),
            address_id,
        );
    }
    let at = crate::admin::writes::now();
    for (link, column) in LOCATION_LINKS {
        let ids = soft_delete_links(&mut tx, link, column, id, None, at).await?;
        published.link(link, "detached", link.detached, &ids);
    }
    tx.commit().await?;
    published
        .publish(events, &format!("stock location {id} deleted"))
        .await;
    Ok(Some(deleted(id, "stock_location")))
}

// ---------------------------------------------------------------------------------------------
// Links

#[derive(Clone, Copy)]
enum Linked {
    SalesChannels,
    Providers,
}

async fn links_route(state: Shared, id: String, req: Request<Body>, linked: Linked) -> Response {
    if !is_id(&id) {
        return state.upstream.forward(req).await;
    }
    auth_routes::with_body(state, req, "stock location links", |s, p, b| async move {
        relink_location(&s, &p, &b, &id, linked).await
    })
    .await
}

async fn relink_location(
    state: &Shared,
    parts: &Parts,
    body: &[u8],
    id: &str,
    linked: Linked,
) -> Answer {
    let Some((add, remove)) =
        object_body(parts, body).and_then(|b| crate::admin::settings_writes::link_body(&b))
    else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, STOCK_LOCATIONS.one_config).await else {
        return Ok(None);
    };
    if !checked(&p.node) {
        return Ok(None);
    }
    let (link, other, others_sql) = match linked {
        Linked::SalesChannels => (
            &crate::admin::writes::SALES_CHANNEL_STOCK_LOCATION,
            "sales_channel_id",
            "select count(*) from sales_channel where id = any($1) and deleted_at is null",
        ),
        Linked::Providers => (
            &LOCATION_FULFILLMENT_PROVIDER,
            "fulfillment_provider_id",
            "select count(*) from fulfillment_provider where id = any($1) and deleted_at is null",
        ),
    };
    let mut tx = state.db.begin().await?;
    let live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from stock_location where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if live != Some(true) {
        return Ok(None);
    }
    let named: Vec<String> = add.iter().chain(remove.iter()).cloned().collect();
    let found: i64 = sqlx::query_scalar(others_sql)
        .bind(&named)
        .fetch_one(&mut *tx)
        .await?;
    if found != named.len() as i64 {
        // Only removals: `dismiss` deletes the live link rows of the pairs and checks nothing,
        // so links that do not exist change nothing.
        let linked: i64 = sqlx::query_scalar(&format!(
            "select count(*) from \"{}\" where stock_location_id = $1 and {other} = any($2) \
             and deleted_at is null",
            link.table
        ))
        .bind(id)
        .bind(&remove)
        .fetch_one(&mut *tx)
        .await?;
        if !add.is_empty() || linked > 0 {
            return Ok(None);
        }
        drop(tx);
        return Ok(Some(
            refetch(state, parts, &STOCK_LOCATIONS, "stock-locations", id, &p.node).await,
        ));
    }
    let Some((attached, detached)) = crate::admin::settings_writes::relink(
        &mut tx,
        link,
        ("stock_location_id", id),
        other,
        &add,
        &remove,
    )
    .await?
    else {
        return Ok(None);
    };
    tx.commit().await?;
    let mut published = Published::new();
    published.link(link, "attached", link.attached, &attached);
    published.link(link, "detached", link.detached, &detached);
    published
        .publish(p.events, &format!("links of stock location {id}"))
        .await;
    Ok(Some(
        refetch(state, parts, &STOCK_LOCATIONS, "stock-locations", id, &p.node).await,
    ))
}

// ---------------------------------------------------------------------------------------------
// Fulfillment sets

/// The strict `AdminCreateStockLocationFulfillmentSet`: a `name` and a `type`, both strings.
fn set_body(body: &Map<String, Value>) -> Option<(String, String)> {
    if body.len() != 2 {
        return None;
    }
    let s = |k: &str| {
        body.get(k)?
            .as_str()
            .filter(|s| !s.contains('\0'))
            .map(str::to_owned)
    };
    Some((s("name")?, s("type")?))
}

async fn create_set(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(p) = prelude(state, parts, STOCK_LOCATIONS.one_config).await else {
        return Ok(None);
    };
    if !checked(&p.node) {
        return Ok(None);
    }
    let Some((name, kind)) = object_body(parts, body).and_then(|b| set_body(&b)) else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from stock_location where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if live != Some(true) {
        return Ok(None);
    }
    let taken: i64 = sqlx::query_scalar(
        "select count(*) from fulfillment_set where name = $1 and deleted_at is null",
    )
    .bind(&name)
    .fetch_one(&mut *tx)
    .await?;
    let set_id = new_id("fuset");
    let inserted = sqlx::query(
        "insert into fulfillment_set (id, name, type, created_at, updated_at) \
         values ($1, $2, $3, $4, $4)",
    )
    .bind(&set_id)
    .bind(&name)
    .bind(&kind)
    .bind(crate::admin::writes::now())
    .execute(&mut *tx)
    .await;
    // A taken name is the unique index's violation (rolled back).
    if let Err(err) = &inserted
        && let Some(answer) = crate::inventory_depth::db_error(err)
    {
        return Ok(Some(answer));
    }
    inserted?;
    if taken > 0 {
        return Ok(None);
    }
    let link_id = new_id(LOCATION_FULFILLMENT_SET.prefix);
    sqlx::query(
        "insert into location_fulfillment_set (stock_location_id, fulfillment_set_id, id) \
         values ($1, $2, $3)",
    )
    .bind(id)
    .bind(&set_id)
    .bind(&link_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut published = Published::new();
    published.module(
        "fulfillment.fulfillment-set.created",
        ("fulfillment", "fulfillment_set", "created"),
        &set_id,
    );
    let link = &LOCATION_FULFILLMENT_SET;
    published.link(link, "attached", link.attached, &[link_id]);
    published
        .publish(p.events, &format!("fulfillment set {set_id} created"))
        .await;
    Ok(Some(
        refetch(state, parts, &STOCK_LOCATIONS, "stock-locations", id, &p.node).await,
    ))
}

// ---------------------------------------------------------------------------------------------
// The levels of an item

/// The default fields of `listLocationLevelsTransformQueryConfig`, in its order.
const LEVEL_FIELDS: [&str; 10] = [
    "id",
    "inventory_item_id",
    "location_id",
    "stocked_quantity",
    "reserved_quantity",
    "incoming_quantity",
    "available_quantity",
    "metadata",
    "created_at",
    "updated_at",
];

/// `GET /admin/inventory-items/:id/location-levels` with `limit` and `offset` only.
pub async fn levels(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let page = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, 50)?;
        q.is_empty().then_some(page)
    });
    let answer = match page {
        Some(page)
            if is_id(&id)
                && crate::admin::admin_user(&state, req.headers())
                    .await
                    .is_some() =>
        {
            list_levels(&state, &id, page.limit, page.offset).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "inventory levels", answer).await
}

async fn list_levels(state: &Shared, id: &str, limit: i64, offset: i64) -> Answer {
    let count: i64 = sqlx::query_scalar(
        "select count(*) from inventory_level where inventory_item_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    let rows = sqlx::query(
        "select id, inventory_item_id, location_id, stocked_quantity::text as stocked, \
           reserved_quantity::text as reserved, incoming_quantity::text as incoming, \
           (stocked_quantity - reserved_quantity)::text as available, metadata, created_at, \
           updated_at \
         from inventory_level where inventory_item_id = $1 and deleted_at is null \
         order by id limit $2 offset $3",
    )
    .bind(id)
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db)
    .await?;
    let mut levels = Vec::new();
    for r in rows {
        let mut level = Map::new();
        for f in LEVEL_FIELDS {
            let v = match f {
                "id" | "inventory_item_id" | "location_id" => json!(r.get::<String, _>(f)),
                "stocked_quantity" | "reserved_quantity" | "incoming_quantity"
                | "available_quantity" => {
                    let column = &f[..f.len() - "_quantity".len()];
                    let Some(n) = js_number(&r.get::<String, _>(column)) else {
                        return Ok(None);
                    };
                    n
                }
                "metadata" => r.get::<Option<Value>, _>(f).unwrap_or(Value::Null),
                _ => json!(medusa_http::iso(r.get(f))),
            };
            level.insert(f.to_owned(), v);
        }
        levels.push(Value::Object(level));
    }
    Ok(reply(
        StatusCode::OK,
        json!({ "inventory_levels": levels, "count": count, "offset": offset, "limit": limit }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(v: Value) -> Option<LocationUpdate> {
        update_body(v.as_object().unwrap())
    }

    #[test]
    fn update_bodies() {
        let b = body(json!({"name": " A ", "metadata": null,
                            "address": {"address_1": "x", "country_code": "pe", "city": null}}))
        .unwrap();
        assert_eq!(b.name, "A");
        assert_eq!(b.metadata, Some(None));
        let a = b.address.unwrap();
        assert_eq!(a.text[2], ("city", Some(None)));
        assert_eq!(a.text[0], ("address_2", None));
        assert!(body(json!({"metadata": {}})).is_none());
        assert!(body(json!({"name": "a", "address_id": "x"})).is_none());
        assert!(
            body(json!({"name": "a", "address": {"address_1": "x", "country_code": "pe",
                                                  "metadata": {}}}))
            .is_none()
        );
        assert!(body(json!({"name": "a", "address": {"address_1": "x"}})).is_none());
    }

    #[test]
    fn set_bodies() {
        let b = json!({"name": "a", "type": "shipping"});
        assert_eq!(
            set_body(b.as_object().unwrap()),
            Some(("a".into(), "shipping".into()))
        );
        let b = json!({"name": "a", "type": "shipping", "x": 1});
        assert!(set_body(b.as_object().unwrap()).is_none());
        let b = json!({"name": "a", "x": "shipping"});
        assert!(set_body(b.as_object().unwrap()).is_none());
    }
}
