//! Admin API writes of sales channels, shipping profiles, shipping option types and the store,
//! as Medusa 2.23 answers them (`@medusajs/medusa/dist/api/admin/{sales-channels,
//! shipping-profiles,shipping-option-types,stores}`, their workflows in `@medusajs/core-flows`
//! and the modules' services). See `rust/research/admin-settings.md` for what each writes.
//!
//! - `POST /admin/sales-channels`, `POST/DELETE /admin/sales-channels/:id`: the channel row,
//!   `sales_channel.sales-channel.<action>` and `sales-channel.<action>`; a delete soft deletes
//!   the channel's links to products, publishable keys and stock locations (one
//!   `Link*.detached` per table). `POST /admin/sales-channels/:id/products` creates and soft
//!   deletes product links (`LinkProductSalesChannel.*`) and publishes `product.updated` for
//!   every product named, linked or not.
//! - `POST /admin/shipping-profiles`, `POST/DELETE /admin/shipping-profiles/:id`: the profile row
//!   with the fulfillment module's own event only (`fulfillment.shipping-profile.<action>`; a
//!   delete publishes nothing). An update of an unknown profile writes nothing and answers
//!   `200 {}`.
//! - `/admin/shipping-option-types`: the list and retrieve (generic reader), creation, update and
//!   deletion, each with the module's event and `shipping-option-type.<action>`. Deleting an
//!   unknown or deleted type publishes the workflow's event alone.
//! - `POST /admin/stores/:id` with `name` and `metadata` only: the store module writes it with
//!   `upsertWithReplace`, so `metadata` is **replaced**, not merged, and the row and
//!   `store.store.updated` are written even when nothing changes.
//!
//! What stays Medusa's: any body key or value these routes do not take as is (unknown keys,
//! `additional_data`, a store's currencies, locales and defaults), the errors of the workflows
//! (a taken profile name, a profile still used by products or shipping options, a type used by a
//! shipping option, the store's default channel), updates that change nothing (Medusa then
//! publishes only the workflow's event), links that exist already (Medusa upserts them),
//! products or channels that do not exist (Medusa links them anyway), and `{}` as an update's
//! metadata.

use super::writes::{
    self, Link, Published, deleted, distinct_strings, empty, error, js_trim, nullable_metadata,
    nullable_string, object_body, prelude, refetch, soft_delete_links, string, updated_metadata,
};
use super::{
    NotFound, Resource, sales_channels::SALES_CHANNELS, shipping_profiles::SHIPPING_PROFILES,
    stores::STORES,
};
use crate::{Shared, auth_routes::with_body, store::new_id};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, request::Parts},
    response::Response,
};
use serde_json::{Map, Value};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

const CHANNEL_CONFIG: &str = "admin/sales-channels#retrieveTransformQueryConfig";
const PROFILE_CONFIG: &str = "admin/shipping-profiles#retrieveTransformQueryConfig";
const TYPE_CONFIG: &str =
    "admin/shipping-option-types#retrieveShippingOptionTypeTransformQueryConfig";
const STORE_CONFIG: &str = "admin/stores#retrieveTransformQueryConfig";

/// `GET /admin/shipping-option-types` and `/admin/shipping-option-types/:id` (`query.graph` on
/// the fulfillment module's types). The validator's `limit` default is 10 (the query config's
/// `defaultLimit` of 20 is never used); an unknown id answers `200 {}`.
pub const SHIPPING_OPTION_TYPES: Resource = Resource {
    module: "fulfillment",
    entity: "ShippingOptionType",
    list_key: "shipping_option_types",
    one_key: "shipping_option_type",
    list_config: "admin/shipping-option-types#listShippingOptionTypesTransformQueryConfig",
    one_config: "admin/shipping-option-types#retrieveShippingOptionTypeTransformQueryConfig",
    default_limit: 10,
    not_found: NotFound::Empty,
    lower_case_key: false,
    orderable: true,
    finish: None,
    declines_when: None,
};

/// A path with an id: the read is the generic retrieve, the update and deletion are here.
async fn dispatch<P, D, PF, DF>(
    state: Shared,
    id: String,
    req: Request<Body>,
    resource: &'static Resource,
    what: &'static str,
    post: P,
    delete: D,
) -> Response
where
    P: FnOnce(Shared, Parts, bytes::Bytes, String) -> PF,
    PF: std::future::Future<Output = Answer>,
    D: FnOnce(Shared, Parts, bytes::Bytes, String) -> DF,
    DF: std::future::Future<Output = Answer>,
{
    let method = req.method().clone();
    if method == Method::GET {
        return super::retrieve(state, id, req, resource).await;
    }
    if method == Method::POST {
        return with_body(state, req, what, |s, p, b| post(s, p, b, id)).await;
    }
    if method == Method::DELETE {
        return with_body(state, req, what, |s, p, b| delete(s, p, b, id)).await;
    }
    state.upstream.forward(req).await
}

// ---------------------------------------------------------------------------------------------
// Sales channels

/// The keys of `AdminCreateSalesChannel` / `AdminUpdateSalesChannel`.
#[derive(Default)]
struct ChannelInput {
    name: Option<String>,
    description: Option<Option<String>>,
    is_disabled: Option<bool>,
    metadata: Option<Option<Map<String, Value>>>,
}

/// The body as the validator takes it, `None` for any other key or value (zod would drop an
/// unknown key: not checked here).
fn channel_input(body: &Map<String, Value>) -> Option<ChannelInput> {
    let mut input = ChannelInput::default();
    for (key, value) in body {
        match key.as_str() {
            "name" => input.name = Some(string(value)?),
            "description" => input.description = Some(nullable_string(value)?),
            "is_disabled" => input.is_disabled = Some(value.as_bool()?),
            "metadata" => input.metadata = Some(nullable_metadata(value)?),
            _ => return None,
        }
    }
    Some(input)
}

const CHANNEL_EVENTS: (&str, &str) = ("sales_channel", "sales_channel");

pub async fn create_sales_channel(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "create sales channel", |s, p, b| async move {
        create_channel(&s, &p, &b).await
    })
    .await
}

async fn create_channel(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some(input) = object_body(parts, body).and_then(|b| channel_input(&b)) else {
        return Ok(None);
    };
    let Some(name) = input.name else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, CHANNEL_CONFIG).await else {
        return Ok(None);
    };
    let id = new_id("sc");
    let at = writes::now();
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "insert into sales_channel (id, name, description, is_disabled, metadata, created_at, \
         updated_at) values ($1, $2, $3, $4, $5, $6, $6)",
    )
    .bind(&id)
    .bind(&name)
    .bind(input.description.flatten())
    .bind(input.is_disabled.unwrap_or(false))
    .bind(input.metadata.flatten().map(Value::Object))
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    events.module(
        "sales_channel.sales-channel.created",
        (CHANNEL_EVENTS.0, CHANNEL_EVENTS.1, "created"),
        &id,
    );
    events.workflow("sales-channel.created", &id);
    events
        .publish(p.events, &format!("sales channel {id} created"))
        .await;
    Ok(Some(
        refetch(
            state,
            parts,
            &SALES_CHANNELS,
            "sales-channels",
            &id,
            &p.node,
        )
        .await,
    ))
}

/// `/admin/sales-channels/:id`: the read, the update and the deletion.
pub async fn sales_channel(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    dispatch(
        state,
        id,
        req,
        &SALES_CHANNELS,
        "sales channel",
        |s, p, b, id| async move { update_channel(&s, &p, &b, &id).await },
        |s, p, b, id| async move { delete_channel(&s, &p, &b, &id).await },
    )
    .await
}

async fn update_channel(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(input) = object_body(parts, body).and_then(|b| channel_input(&b)) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, CHANNEL_CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let Some(row) = sqlx::query(
        "select name, description, is_disabled, metadata from sales_channel \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Some(error(
            404,
            "not_found",
            format!("Sales channel with id \"{id}\" not found"),
        )));
    };
    let mut name: String = row.get("name");
    let mut description: Option<String> = row.get("description");
    let mut is_disabled: bool = row.get("is_disabled");
    let stored: Option<Value> = row.get("metadata");
    let mut changed = false;
    if let Some(v) = input.name {
        changed |= v != name;
        name = v;
    }
    if let Some(v) = input.description {
        changed |= v != description;
        description = v;
    }
    if let Some(v) = input.is_disabled {
        changed |= v != is_disabled;
        is_disabled = v;
    }
    let mut metadata = stored.clone();
    if let Some(new) = &input.metadata {
        let Some(m) = updated_metadata(stored.clone(), new) else {
            return Ok(None);
        };
        changed |= m != stored;
        metadata = m;
    }
    if !changed {
        return Ok(None);
    }
    sqlx::query(
        "update sales_channel set name = $2, description = $3, is_disabled = $4, metadata = $5, \
         updated_at = $6 where id = $1",
    )
    .bind(id)
    .bind(&name)
    .bind(&description)
    .bind(is_disabled)
    .bind(&metadata)
    .bind(writes::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    events.module(
        "sales_channel.sales-channel.updated",
        (CHANNEL_EVENTS.0, CHANNEL_EVENTS.1, "updated"),
        id,
    );
    events.workflow("sales-channel.updated", id);
    events
        .publish(p.events, &format!("sales channel {id} updated"))
        .await;
    Ok(Some(
        refetch(state, parts, &SALES_CHANNELS, "sales-channels", id, &p.node).await,
    ))
}

/// The link tables `removeRemoteLink` clears for a sales channel.
const CHANNEL_LINKS: [&Link; 3] = [
    &writes::PRODUCT_SALES_CHANNEL,
    &writes::PUBLISHABLE_KEY_SALES_CHANNEL,
    &writes::SALES_CHANNEL_STOCK_LOCATION,
];

/// `deleteSalesChannelsWorkflow`: the default channel of a store is refused
/// (`canDeleteSalesChannelsOrThrowStep`), then the channel is soft deleted with its links. An id
/// with no channel publishes `sales-channel.deleted` alone; a deleted channel is left to Medusa.
async fn delete_channel(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(events) = writes::delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let defaults: i64 = sqlx::query_scalar(
        "select count(*) from store where default_sales_channel_id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    match defaults {
        0 => {}
        1 => {
            return Ok(Some(error(
                400,
                "invalid_data",
                format!("Cannot delete default sales channels: {id}"),
            )));
        }
        _ => return Ok(None),
    }
    let live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from sales_channel where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let at = writes::now();
    let mut published = Published::new();
    match live {
        Some(true) => {
            sqlx::query("update sales_channel set deleted_at = $2, updated_at = $2 where id = $1")
                .bind(id)
                .bind(at)
                .execute(&mut *tx)
                .await?;
            published.module(
                "sales_channel.sales-channel.deleted",
                (CHANNEL_EVENTS.0, CHANNEL_EVENTS.1, "deleted"),
                id,
            );
        }
        Some(false) => return Ok(None),
        None => {}
    }
    for link in CHANNEL_LINKS {
        let ids = soft_delete_links(&mut tx, link, "sales_channel_id", id, None, at).await?;
        published.link(link, "detached", link.detached, &ids);
    }
    tx.commit().await?;
    published.workflow("sales-channel.deleted", id);
    published
        .publish(events, &format!("sales channel {id} deleted"))
        .await;
    Ok(Some(deleted(id, "sales-channel")))
}

/// The `add` and `remove` lists of `createLinkBody()`: both optional, nothing else.
pub(crate) fn link_body(body: &Map<String, Value>) -> Option<(Vec<String>, Vec<String>)> {
    let (mut add, mut remove) = (Vec::new(), Vec::new());
    for (key, value) in body {
        match key.as_str() {
            "add" => add = distinct_strings(value)?,
            "remove" => remove = distinct_strings(value)?,
            _ => return None,
        }
    }
    (!add.iter().any(|a| remove.contains(a))).then_some((add, remove))
}

/// The pairs of a link table among `others` for one id, as `(other id, live)`.
async fn existing_links(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    link: &Link,
    (column, value): (&str, &str),
    other: &str,
    others: &[String],
) -> Result<Vec<(String, bool)>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "select \"{other}\" as other, deleted_at is null as live from \"{}\" \
         where \"{column}\" = $1 and \"{other}\" = any($2)",
        link.table
    ))
    .bind(value)
    .bind(others)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .iter()
        .map(|r| (r.get("other"), r.get("live")))
        .collect())
}

/// Creates and soft deletes the links of one id to others (`remoteLink.create` and `dismiss`):
/// `None` when a pair to add exists already (live or deleted: Medusa upserts it) or a pair to
/// remove exists only deleted. Returns the ids attached (in the order given) and detached.
pub(crate) async fn relink(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    link: &Link,
    (column, value): (&str, &str),
    other: &str,
    add: &[String],
    remove: &[String],
) -> Result<Option<(Vec<String>, Vec<String>)>, sqlx::Error> {
    let mut all = add.to_vec();
    all.extend_from_slice(remove);
    let existing = existing_links(tx, link, (column, value), other, &all).await?;
    if existing.iter().any(|(o, live)| add.contains(o) || !live) {
        return Ok(None);
    }
    let mut attached = Vec::new();
    for o in add {
        let link_id = new_id(link.prefix);
        // The link module leaves its dates to the table's defaults.
        sqlx::query(&format!(
            "insert into \"{}\" (\"{column}\", \"{other}\", id) values ($1, $2, $3)",
            link.table
        ))
        .bind(value)
        .bind(o)
        .bind(&link_id)
        .execute(&mut **tx)
        .await?;
        attached.push(link_id);
    }
    let detached = if remove.is_empty() {
        Vec::new()
    } else {
        soft_delete_links(
            tx,
            link,
            column,
            value,
            Some((other, remove)),
            writes::now(),
        )
        .await?
    };
    Ok(Some((attached, detached)))
}

pub async fn sales_channel_products(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "sales channel products", |s, p, b| async move {
        channel_products(&s, &p, &b, &id).await
    })
    .await
}

/// `linkProductsToSalesChannelWorkflow`: links created, links dismissed, then `product.updated`
/// for every product named (each once, added first). Left to Medusa: a channel or a product that
/// is not there (Medusa links them anyway).
async fn channel_products(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some((add, remove)) = object_body(parts, body).and_then(|b| link_body(&b)) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, CHANNEL_CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from sales_channel where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    if live != Some(true) {
        return Ok(None);
    }
    let named: Vec<String> = add.iter().chain(remove.iter()).cloned().collect();
    let products: i64 = sqlx::query_scalar(
        "select count(*) from product where id = any($1) and deleted_at is null",
    )
    .bind(&named)
    .fetch_one(&mut *tx)
    .await?;
    if products != named.len() as i64 {
        return Ok(None);
    }
    let link = &writes::PRODUCT_SALES_CHANNEL;
    let Some((attached, detached)) = relink(
        &mut tx,
        link,
        ("sales_channel_id", id),
        "product_id",
        &add,
        &remove,
    )
    .await?
    else {
        return Ok(None);
    };
    tx.commit().await?;

    let mut events = Published::new();
    for product in &named {
        events.workflow("product.updated", product);
    }
    events.link(link, "attached", link.attached, &attached);
    events.link(link, "detached", link.detached, &detached);
    events
        .publish(p.events, &format!("products of sales channel {id} linked"))
        .await;
    Ok(Some(
        refetch(state, parts, &SALES_CHANNELS, "sales-channels", id, &p.node).await,
    ))
}

// ---------------------------------------------------------------------------------------------
// Shipping profiles

const PROFILE_EVENTS: (&str, &str) = ("fulfillment", "shipping_profile");

/// `name`, `type` and `metadata` of a profile's body, each when given.
type ProfileInput = (
    Option<String>,
    Option<String>,
    Option<Option<Map<String, Value>>>,
);

/// The keys of the strict `AdminCreateShippingProfile` / `AdminUpdateShippingProfile`.
fn profile_input(body: &Map<String, Value>) -> Option<ProfileInput> {
    let (mut name, mut kind, mut metadata) = (None, None, None);
    for (key, value) in body {
        match key.as_str() {
            "name" => name = Some(string(value)?),
            "type" => kind = Some(string(value)?),
            "metadata" => metadata = Some(nullable_metadata(value)?),
            _ => return None,
        }
    }
    Some((name, kind, metadata))
}

/// Whether a live profile other than `except` has this name (the unique index Medusa's insert or
/// update would break: left to it).
async fn profile_name_taken(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    name: &str,
    except: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists (select 1 from shipping_profile where name = $1 and id <> $2 \
         and deleted_at is null)",
    )
    .bind(name)
    .bind(except)
    .fetch_one(&mut **tx)
    .await
}

pub async fn create_shipping_profile(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(
        state,
        req,
        "create shipping profile",
        |s, p, b| async move { create_profile(&s, &p, &b).await },
    )
    .await
}

async fn create_profile(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some((Some(name), Some(kind), metadata)) =
        object_body(parts, body).and_then(|b| profile_input(&b))
    else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, PROFILE_CONFIG).await else {
        return Ok(None);
    };
    let id = new_id("sp");
    let mut tx = state.db.begin().await?;
    // A taken name is the unique index's violation, as `dbErrorMapper` writes it (rolled back).
    let inserted = sqlx::query(
        "insert into shipping_profile (id, name, type, metadata, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&kind)
    .bind(metadata.flatten().map(Value::Object))
    .bind(writes::now())
    .execute(&mut *tx)
    .await;
    if let Err(err) = &inserted
        && let Some(answer) = crate::inventory_depth::db_error(err)
    {
        return Ok(Some(answer));
    }
    inserted?;
    tx.commit().await?;

    let mut events = Published::new();
    events.module(
        "fulfillment.shipping-profile.created",
        (PROFILE_EVENTS.0, PROFILE_EVENTS.1, "created"),
        &id,
    );
    events
        .publish(p.events, &format!("shipping profile {id} created"))
        .await;
    Ok(Some(
        refetch(
            state,
            parts,
            &SHIPPING_PROFILES,
            "shipping-profiles",
            &id,
            &p.node,
        )
        .await,
    ))
}

pub async fn shipping_profile(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    dispatch(
        state,
        id,
        req,
        &SHIPPING_PROFILES,
        "shipping profile",
        |s, p, b, id| async move { update_profile(&s, &p, &b, &id).await },
        |s, p, b, id| async move { delete_profile(&s, &p, &b, &id).await },
    )
    .await
}

/// `updateShippingProfilesWorkflow` with the selector `{ id }`: a profile that is not there (or
/// is deleted) is updated nowhere and the refetch finds nothing, `200 {}`.
async fn update_profile(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some((name, kind, metadata)) = object_body(parts, body).and_then(|b| profile_input(&b))
    else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, PROFILE_CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let Some(row) = sqlx::query(
        "select name, type, metadata from shipping_profile where id = $1 and deleted_at is null \
         for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Some(empty()));
    };
    let mut new_name: String = row.get("name");
    let mut new_type: String = row.get("type");
    let stored: Option<Value> = row.get("metadata");
    let mut changed = false;
    if let Some(v) = name {
        if v != new_name && profile_name_taken(&mut tx, &v, id).await? {
            return Ok(None);
        }
        changed |= v != new_name;
        new_name = v;
    }
    if let Some(v) = kind {
        changed |= v != new_type;
        new_type = v;
    }
    let mut new_metadata = stored.clone();
    if let Some(new) = &metadata {
        let Some(m) = updated_metadata(stored.clone(), new) else {
            return Ok(None);
        };
        changed |= m != stored;
        new_metadata = m;
    }
    if !changed {
        return Ok(None);
    }
    sqlx::query(
        "update shipping_profile set name = $2, type = $3, metadata = $4, updated_at = $5 \
         where id = $1",
    )
    .bind(id)
    .bind(&new_name)
    .bind(&new_type)
    .bind(&new_metadata)
    .bind(writes::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    events.module(
        "fulfillment.shipping-profile.updated",
        (PROFILE_EVENTS.0, PROFILE_EVENTS.1, "updated"),
        id,
    );
    events
        .publish(p.events, &format!("shipping profile {id} updated"))
        .await;
    Ok(Some(
        refetch(
            state,
            parts,
            &SHIPPING_PROFILES,
            "shipping-profiles",
            id,
            &p.node,
        )
        .await,
    ))
}

/// The route retrieves the profile first (`404 ShippingProfile with id: <id> was not found`),
/// then `deleteShippingProfileWorkflow` soft deletes it, publishing nothing. A profile linked to
/// a product or used by a shipping option (even a deleted one) is left to Medusa.
async fn delete_profile(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    if writes::delete_prelude(state, parts, body).await.is_none() {
        return Ok(None);
    }
    let mut tx = state.db.begin().await?;
    let live: Option<bool> = sqlx::query_scalar(
        "select true from shipping_profile where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if live.is_none() {
        return Ok(Some(error(
            404,
            "not_found",
            format!("ShippingProfile with id: {id} was not found"),
        )));
    }
    let used: bool = sqlx::query_scalar(
        "select exists (select 1 from product_shipping_profile where shipping_profile_id = $1 \
           and deleted_at is null) \
         or exists (select 1 from shipping_option where shipping_profile_id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if used {
        return Ok(None);
    }
    sqlx::query("update shipping_profile set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(writes::now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(deleted(id, "shipping_profile")))
}

// ---------------------------------------------------------------------------------------------
// Shipping option types

const TYPE_EVENTS: (&str, &str) = ("fulfillment", "shipping_option_type");

/// The keys of the strict `AdminCreateShippingOptionType` / `AdminUpdateShippingOptionType`:
/// strings (`description` is optional, not nullable).
fn type_input(body: &Map<String, Value>) -> Option<[Option<String>; 3]> {
    let mut out: [Option<String>; 3] = Default::default();
    for (key, value) in body {
        let slot = match key.as_str() {
            "label" => 0,
            "code" => 1,
            "description" => 2,
            _ => return None,
        };
        out[slot] = Some(string(value)?);
    }
    Some(out)
}

pub async fn create_shipping_option_type(
    State(state): State<Shared>,
    req: Request<Body>,
) -> Response {
    with_body(
        state,
        req,
        "create shipping option type",
        |s, p, b| async move { create_type(&s, &p, &b).await },
    )
    .await
}

async fn create_type(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some([Some(label), Some(code), description]) =
        object_body(parts, body).and_then(|b| type_input(&b))
    else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, TYPE_CONFIG).await else {
        return Ok(None);
    };
    let id = new_id("sotype");
    sqlx::query(
        "insert into shipping_option_type (id, label, description, code, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&id)
    .bind(&label)
    .bind(&description)
    .bind(&code)
    .bind(writes::now())
    .execute(&state.db)
    .await?;

    let mut events = Published::new();
    events.module(
        "fulfillment.shipping-option-type.created",
        (TYPE_EVENTS.0, TYPE_EVENTS.1, "created"),
        &id,
    );
    events.workflow("shipping-option-type.created", &id);
    events
        .publish(p.events, &format!("shipping option type {id} created"))
        .await;
    Ok(Some(
        refetch(
            state,
            parts,
            &SHIPPING_OPTION_TYPES,
            "shipping-option-types",
            &id,
            &p.node,
        )
        .await,
    ))
}

pub async fn shipping_option_type(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    dispatch(
        state,
        id,
        req,
        &SHIPPING_OPTION_TYPES,
        "shipping option type",
        |s, p, b, id| async move { update_type(&s, &p, &b, &id).await },
        |s, p, b, id| async move { delete_type(&s, &p, &b, &id).await },
    )
    .await
}

async fn update_type(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(input) = object_body(parts, body).and_then(|b| type_input(&b)) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, TYPE_CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let Some(row) = sqlx::query(
        "select label, code, description from shipping_option_type \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Some(error(
            404,
            "not_found",
            format!("Shipping option type with id \"{id}\" not found"),
        )));
    };
    let mut values: [Option<String>; 3] =
        ["label", "code", "description"].map(|c| row.get::<Option<String>, _>(c));
    let mut changed = false;
    for (slot, new) in input.into_iter().enumerate() {
        if let Some(new) = new {
            changed |= values[slot].as_ref() != Some(&new);
            values[slot] = Some(new);
        }
    }
    if !changed {
        return Ok(None);
    }
    let [label, code, description] = values;
    sqlx::query(
        "update shipping_option_type set label = $2, code = $3, description = $4, updated_at = $5 \
         where id = $1",
    )
    .bind(id)
    .bind(&label)
    .bind(&code)
    .bind(&description)
    .bind(writes::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    events.module(
        "fulfillment.shipping-option-type.updated",
        (TYPE_EVENTS.0, TYPE_EVENTS.1, "updated"),
        id,
    );
    events.workflow("shipping-option-type.updated", id);
    events
        .publish(p.events, &format!("shipping option type {id} updated"))
        .await;
    Ok(Some(
        refetch(
            state,
            parts,
            &SHIPPING_OPTION_TYPES,
            "shipping-option-types",
            id,
            &p.node,
        )
        .await,
    ))
}

/// `deleteShippingOptionTypesWorkflow`: refused while a shipping option uses the type (left to
/// Medusa, as any type referenced by a deleted option); a live type is soft deleted with its
/// module event; `shipping-option-type.deleted` is published whether or not one was there.
async fn delete_type(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(events) = writes::delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let used: bool = sqlx::query_scalar(
        "select exists (select 1 from shipping_option where shipping_option_type_id = $1)",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if used {
        return Ok(None);
    }
    let live = sqlx::query(
        "update shipping_option_type set deleted_at = $2, updated_at = $2 \
         where id = $1 and deleted_at is null",
    )
    .bind(id)
    .bind(writes::now())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    tx.commit().await?;
    let mut published = Published::new();
    if live {
        published.module(
            "fulfillment.shipping-option-type.deleted",
            (TYPE_EVENTS.0, TYPE_EVENTS.1, "deleted"),
            id,
        );
    }
    published.workflow("shipping-option-type.deleted", id);
    published
        .publish(events, &format!("shipping option type {id} deleted"))
        .await;
    Ok(Some(deleted(id, "shipping_option_type")))
}

// ---------------------------------------------------------------------------------------------
// The store

pub async fn update_store(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "update store", |s, p, b| async move {
        store_update(&s, &p, &b, &id).await
    })
    .await
}

/// `updateStoresWorkflow` with `name` (trimmed) and `metadata` (replaced) only.
async fn store_update(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let (mut name, mut metadata) = (None, None);
    for (key, value) in &body {
        match key.as_str() {
            "name" => name = string(value).as_deref().and_then(js_trim),
            "metadata" => metadata = nullable_metadata(value),
            _ => return Ok(None),
        }
        if (key == "name" && name.is_none()) || (key == "metadata" && metadata.is_none()) {
            return Ok(None);
        }
    }
    if body.is_empty() {
        return Ok(None);
    }
    let Some(p) = prelude(state, parts, STORE_CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let found: Option<bool> = sqlx::query_scalar(
        "select true from store where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    if found.is_none() {
        return Ok(Some(error(
            404,
            "not_found",
            format!("Store with id \"{id}\" not found"),
        )));
    }
    sqlx::query(
        "update store set name = coalesce($2, name), \
           metadata = case when $3 then $4 else metadata end, updated_at = $5 where id = $1",
    )
    .bind(id)
    .bind(&name)
    .bind(metadata.is_some())
    .bind(metadata.flatten().map(Value::Object))
    .bind(writes::now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut events = Published::new();
    events.module("store.store.updated", ("store", "store", "updated"), id);
    events
        .publish(p.events, &format!("store {id} updated"))
        .await;
    Ok(Some(
        refetch(state, parts, &STORES, "stores", id, &p.node).await,
    ))
}
