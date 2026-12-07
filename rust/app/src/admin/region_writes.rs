//! Admin API writes of regions, as Medusa 2.23 answers them (`api/admin/regions`, the region
//! workflows of `@medusajs/core-flows`, `RegionModuleService`). See
//! `rust/research/admin-settings.md`.
//!
//! - `POST /admin/regions` (`createRegionsWorkflow`): the region (`name` trimmed, `currency_code`
//!   in lower case, `automatic_taxes` true unless given), its countries assigned (`region_id`
//!   set, one `region.country.updated` each), a price preference `region_id = <id>` with
//!   `is_tax_inclusive` (false unless given; `pricing.price-preference.created`), a link per
//!   payment provider (`LinkRegionPaymentProvider.attached`), then `region.region.created` and
//!   `region.created`.
//! - `POST /admin/regions/:id` (`updateRegionsWorkflow`): the region's columns (metadata merged,
//!   `region.region.updated` only when a column changes); `countries` unassigns every country of
//!   the region and assigns the ones given (one `region.country.updated` per country touched,
//!   once); `is_tax_inclusive` updates the region's price preference when it changes;
//!   `payment_providers` dismisses the links not given and creates the missing ones;
//!   `region.updated` always.
//! - `DELETE /admin/regions/:id` (`deleteRegionsWorkflow`): the region soft deleted, its
//!   countries unassigned, its provider links soft deleted; its price preference stays.
//!   `region.deleted` is published for any id, even one with no region.
//!
//! A creation's errors are answered in the workflow's order (the region is inserted, then the
//! module's `validateCountries`, then `setRegionsPaymentProvidersStep`; each failure rolls back
//! or compensates everything): `400 Countries with codes: "<codes>" do not exist` (in the
//! body's order), `400 Countries with codes: "<code>" are already assigned to a region` (one
//! taken country: several come in the order of Medusa's unordered read, left to it), `404
//! Payment providers with ids <ids> not found or not enabled`.
//!
//! Left to Medusa: unknown keys, the update's errors, repeated countries, an empty currency code, strings
//! JavaScript and Rust would trim or lower-case differently, an update that writes nothing
//! (Medusa publishes `region.updated` alone), a region with no price preference or several, a
//! provider link that exists deleted (Medusa upserts it), and `{}` as an update's metadata.

use super::regions::REGIONS;
use super::writes::{
    self, Published, deleted, distinct_strings, error, js_trim, nullable_metadata, object_body,
    prelude, refetch, soft_delete_links, string, updated_metadata,
};
use crate::{Shared, auth_routes::with_body, store::new_id};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, request::Parts},
    response::Response,
};
use serde_json::{Map, Value};
use sqlx::{Postgres, Row, Transaction};

type Answer = Result<Option<Response>, sqlx::Error>;

const CONFIG: &str = "admin/regions#retrieveTransformQueryConfig";
const REGION: (&str, &str) = ("region", "region");
const COUNTRY: (&str, &str) = ("region", "country");
const PRICE_PREFERENCE: (&str, &str) = ("pricing", "price_preference");

/// The keys of the strict `AdminCreateRegion` / `AdminUpdateRegion`, normalized as
/// `RegionModuleService.normalizeInput` does.
#[derive(Default)]
struct RegionInput {
    name: Option<String>,
    currency_code: Option<String>,
    countries: Option<Vec<String>>,
    automatic_taxes: Option<bool>,
    is_tax_inclusive: Option<bool>,
    payment_providers: Option<Vec<String>>,
    metadata: Option<Option<Map<String, Value>>>,
}

/// ASCII in lower case: JavaScript's `toLowerCase` and Rust's agree on it.
fn ascii_lower(s: String) -> Option<String> {
    s.is_ascii().then(|| s.to_ascii_lowercase())
}

fn region_input(body: &Map<String, Value>) -> Option<RegionInput> {
    let mut input = RegionInput::default();
    for (key, value) in body {
        match key.as_str() {
            "name" => input.name = Some(js_trim(&string(value)?)?),
            "currency_code" => {
                input.currency_code = Some(ascii_lower(string(value)?).filter(|c| !c.is_empty())?)
            }
            "countries" => {
                let countries = distinct_strings(value)?
                    .into_iter()
                    .map(ascii_lower)
                    .collect::<Option<Vec<_>>>()?;
                let mut unique = countries.clone();
                unique.sort();
                unique.dedup();
                if unique.len() != countries.len() {
                    return None;
                }
                input.countries = Some(countries);
            }
            "automatic_taxes" => input.automatic_taxes = Some(value.as_bool()?),
            "is_tax_inclusive" => input.is_tax_inclusive = Some(value.as_bool()?),
            "payment_providers" => input.payment_providers = Some(distinct_strings(value)?),
            "metadata" => input.metadata = Some(nullable_metadata(value)?),
            _ => return None,
        }
    }
    Some(input)
}

/// Whether every country exists and is free (no region, or `region`).
async fn countries_free(
    tx: &mut Transaction<'_, Postgres>,
    countries: &[String],
    region: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let free: i64 = sqlx::query_scalar(
        "select count(*) from region_country where iso_2 = any($1) and deleted_at is null \
         and (region_id is null or region_id = $2)",
    )
    .bind(countries)
    .bind(region)
    .fetch_one(&mut **tx)
    .await?;
    Ok(free == countries.len() as i64)
}

/// Whether every provider exists and is enabled (`validatePaymentProvidersExists`).
async fn providers_enabled(
    tx: &mut Transaction<'_, Postgres>,
    providers: &[String],
) -> Result<bool, sqlx::Error> {
    let found: i64 = sqlx::query_scalar(
        "select count(*) from payment_provider where id = any($1) and is_enabled \
         and deleted_at is null",
    )
    .bind(providers)
    .fetch_one(&mut **tx)
    .await?;
    Ok(found == providers.len() as i64)
}

/// The error a creation fails with when its countries or providers are not all usable: the
/// module's `validateCountries` (countries the database does not have, in the body's order;
/// then those with a region), then `validatePaymentProvidersExists`. `None` (forwarded) for
/// several taken countries, whose order is that of Medusa's unordered read.
async fn create_errors(
    tx: &mut Transaction<'_, Postgres>,
    countries: &[String],
    providers: &[String],
) -> Answer {
    if !countries.is_empty() {
        let found: Vec<(String, bool)> = sqlx::query_as(
            "select iso_2, region_id is not null from region_country \
             where iso_2 = any($1) and deleted_at is null",
        )
        .bind(countries)
        .fetch_all(&mut **tx)
        .await?;
        let missing: Vec<&str> = countries
            .iter()
            .filter(|c| !found.iter().any(|(f, _)| f.to_lowercase() == **c))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Ok(Some(crate::validation::invalid(&format!(
                "Countries with codes: \"{}\" do not exist",
                missing.join(", ")
            ))));
        }
        let taken: Vec<&str> = found
            .iter()
            .filter(|(_, assigned)| *assigned)
            .map(|(c, _)| c.as_str())
            .collect();
        match taken.as_slice() {
            [] => {}
            [one] => {
                return Ok(Some(crate::validation::invalid(&format!(
                    "Countries with codes: \"{one}\" are already assigned to a region"
                ))));
            }
            _ => return Ok(None),
        }
    }
    let enabled: Vec<String> = sqlx::query_scalar(
        "select id from payment_provider where id = any($1) and is_enabled \
         and deleted_at is null",
    )
    .bind(providers)
    .fetch_all(&mut **tx)
    .await?;
    let missing: Vec<&str> = providers
        .iter()
        .filter(|p| !enabled.contains(p))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        return Ok(None);
    }
    Ok(Some(crate::medusa_http::not_found(format!(
        "Payment providers with ids {} not found or not enabled",
        missing.join(", ")
    ))))
}

/// Sets the region of these countries (`countryService_.update`), with one event each.
async fn assign_countries(
    tx: &mut Transaction<'_, Postgres>,
    countries: &[String],
    region: Option<&str>,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), sqlx::Error> {
    if countries.is_empty() {
        return Ok(());
    }
    sqlx::query("update region_country set region_id = $2, updated_at = $3 where iso_2 = any($1)")
        .bind(countries)
        .bind(region)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The live countries of a region.
async fn region_countries(
    tx: &mut Transaction<'_, Postgres>,
    region: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select iso_2 from region_country where region_id = $1 and deleted_at is null",
    )
    .bind(region)
    .fetch_all(&mut **tx)
    .await
}

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "create region", |s, p, b| async move {
        create_region(&s, &p, &b).await
    })
    .await
}

async fn create_region(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some(input) = object_body(parts, body).and_then(|b| region_input(&b)) else {
        return Ok(None);
    };
    let (Some(name), Some(currency_code)) = (input.name.clone(), input.currency_code.clone())
    else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, CONFIG).await else {
        return Ok(None);
    };
    let countries = input.countries.clone().unwrap_or_default();
    let providers = input.payment_providers.clone().unwrap_or_default();
    let mut tx = state.db.begin().await?;
    if !countries_free(&mut tx, &countries, None).await?
        || !providers_enabled(&mut tx, &providers).await?
    {
        return create_errors(&mut tx, &countries, &providers).await;
    }
    let id = new_id("reg");
    let at = writes::now();
    sqlx::query(
        "insert into region (id, name, currency_code, metadata, created_at, updated_at, \
         automatic_taxes) values ($1, $2, $3, $4, $5, $5, $6)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&currency_code)
    .bind(input.metadata.clone().flatten().map(Value::Object))
    .bind(at)
    .bind(input.automatic_taxes.unwrap_or(true))
    .execute(&mut *tx)
    .await?;
    assign_countries(&mut tx, &countries, Some(&id), at).await?;
    let preference = new_id("prpref");
    sqlx::query(
        "insert into price_preference (id, attribute, value, is_tax_inclusive, created_at, \
         updated_at) values ($1, 'region_id', $2, $3, $4, $4)",
    )
    .bind(&preference)
    .bind(&id)
    .bind(input.is_tax_inclusive.unwrap_or(false))
    .bind(writes::now())
    .execute(&mut *tx)
    .await?;
    let link = &writes::REGION_PAYMENT_PROVIDER;
    let mut attached = Vec::new();
    for provider in &providers {
        let link_id = new_id(link.prefix);
        sqlx::query(
            "insert into region_payment_provider (region_id, payment_provider_id, id) \
             values ($1, $2, $3)",
        )
        .bind(&id)
        .bind(provider)
        .bind(&link_id)
        .execute(&mut *tx)
        .await?;
        attached.push(link_id);
    }
    tx.commit().await?;

    let mut events = Published::new();
    events.module(
        "region.region.created",
        (REGION.0, REGION.1, "created"),
        &id,
    );
    for country in &countries {
        events.module(
            "region.country.updated",
            (COUNTRY.0, COUNTRY.1, "updated"),
            country,
        );
    }
    events.module(
        "pricing.price-preference.created",
        (PRICE_PREFERENCE.0, PRICE_PREFERENCE.1, "created"),
        &preference,
    );
    events.link(link, "attached", link.attached, &attached);
    events.workflow("region.created", &id);
    events
        .publish(p.events, &format!("region {id} created"))
        .await;
    Ok(Some(
        refetch(state, parts, &REGIONS, "regions", &id, &p.node).await,
    ))
}

/// `/admin/regions/:id`: the read, the update and the deletion.
pub async fn region(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::retrieve(state, id, req, &REGIONS).await;
    }
    if method == Method::POST {
        return with_body(state, req, "update region", |s, p, b| async move {
            update_region(&s, &p, &b, &id).await
        })
        .await;
    }
    if method == Method::DELETE {
        return with_body(state, req, "delete region", |s, p, b| async move {
            delete_region(&s, &p, &b, &id).await
        })
        .await;
    }
    state.upstream.forward(req).await
}

async fn update_region(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(input) = object_body(parts, body).and_then(|b| region_input(&b)) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let Some(row) = sqlx::query(
        "select name, currency_code, automatic_taxes, metadata from region \
         where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Some(error(
            404,
            "not_found",
            format!("Region with id \"{id}\" not found"),
        )));
    };
    let at = writes::now();
    let mut events = Published::new();

    // The region's own columns.
    let mut name: String = row.get("name");
    let mut currency_code: String = row.get("currency_code");
    let mut automatic_taxes: bool = row.get("automatic_taxes");
    let stored: Option<Value> = row.get("metadata");
    let mut changed = false;
    if let Some(v) = input.name {
        changed |= v != name;
        name = v;
    }
    if let Some(v) = input.currency_code {
        changed |= v != currency_code;
        currency_code = v;
    }
    if let Some(v) = input.automatic_taxes {
        changed |= v != automatic_taxes;
        automatic_taxes = v;
    }
    let mut metadata = stored.clone();
    if let Some(new) = &input.metadata {
        let Some(m) = updated_metadata(stored.clone(), new) else {
            return Ok(None);
        };
        changed |= m != stored;
        metadata = m;
    }
    let mut wrote = changed;

    // Countries: every one of the region unassigned, then the ones given assigned.
    if let Some(countries) = &input.countries {
        if !countries_free(&mut tx, countries, Some(id)).await? {
            return Ok(None);
        }
        // Two statements, as Medusa's two flushes: a country kept gets a row version from each,
        // and Postgres then returns the region's countries in the same physical order.
        let old = region_countries(&mut tx, id).await?;
        assign_countries(&mut tx, &old, None, at).await?;
        assign_countries(&mut tx, countries, Some(id), at).await?;
        let dropped = old.iter().filter(|c| !countries.contains(c));
        for country in dropped.chain(countries.iter()) {
            events.module(
                "region.country.updated",
                (COUNTRY.0, COUNTRY.1, "updated"),
                country,
            );
        }
        wrote |= !old.is_empty() || !countries.is_empty();
    }
    if changed {
        sqlx::query(
            "update region set name = $2, currency_code = $3, automatic_taxes = $4, \
             metadata = $5, updated_at = $6 where id = $1",
        )
        .bind(id)
        .bind(&name)
        .bind(&currency_code)
        .bind(automatic_taxes)
        .bind(&metadata)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        events.module("region.region.updated", (REGION.0, REGION.1, "updated"), id);
    }

    // The price preference of the region.
    if let Some(inclusive) = input.is_tax_inclusive {
        let rows = sqlx::query(
            "select id, is_tax_inclusive from price_preference \
             where attribute = 'region_id' and value = $1 and deleted_at is null for update",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let [row] = rows.as_slice() else {
            return Ok(None);
        };
        if row.get::<bool, _>("is_tax_inclusive") != inclusive {
            let preference: String = row.get("id");
            sqlx::query(
                "update price_preference set is_tax_inclusive = $2, updated_at = $3 where id = $1",
            )
            .bind(&preference)
            .bind(inclusive)
            .bind(writes::now())
            .execute(&mut *tx)
            .await?;
            events.module(
                "pricing.price-preference.updated",
                (PRICE_PREFERENCE.0, PRICE_PREFERENCE.1, "updated"),
                &preference,
            );
            wrote = true;
        }
    }

    // The payment provider links.
    if let Some(providers) = &input.payment_providers {
        if !providers_enabled(&mut tx, providers).await? {
            return Ok(None);
        }
        let current: Vec<String> = sqlx::query_scalar(
            "select payment_provider_id from region_payment_provider \
             where region_id = $1 and deleted_at is null",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
        let remove: Vec<String> = current
            .iter()
            .filter(|c| !providers.contains(c))
            .cloned()
            .collect();
        let add: Vec<String> = providers
            .iter()
            .filter(|p| !current.contains(p))
            .cloned()
            .collect();
        let link = &writes::REGION_PAYMENT_PROVIDER;
        let Some((attached, detached)) = super::settings_writes::relink(
            &mut tx,
            link,
            ("region_id", id),
            "payment_provider_id",
            &add,
            &remove,
        )
        .await?
        else {
            return Ok(None);
        };
        wrote |= !attached.is_empty() || !detached.is_empty();
        events.link(link, "detached", link.detached, &detached);
        events.link(link, "attached", link.attached, &attached);
    }

    if !wrote {
        return Ok(None);
    }
    tx.commit().await?;
    events.workflow("region.updated", id);
    events
        .publish(p.events, &format!("region {id} updated"))
        .await;
    Ok(Some(
        refetch(state, parts, &REGIONS, "regions", id, &p.node).await,
    ))
}

async fn delete_region(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(bus) = writes::delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let live: Option<bool> =
        sqlx::query_scalar("select deleted_at is null from region where id = $1 for update")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let at = writes::now();
    let mut events = Published::new();
    let countries = region_countries(&mut tx, id).await?;
    let link = &writes::REGION_PAYMENT_PROVIDER;
    if live == Some(true) {
        sqlx::query("update region set deleted_at = $2, updated_at = $2 where id = $1")
            .bind(id)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        events.module("region.region.deleted", (REGION.0, REGION.1, "deleted"), id);
        assign_countries(&mut tx, &countries, None, at).await?;
        for country in &countries {
            events.module(
                "region.country.updated",
                (COUNTRY.0, COUNTRY.1, "updated"),
                country,
            );
        }
        let ids = soft_delete_links(&mut tx, link, "region_id", id, None, at).await?;
        events.link(link, "detached", link.detached, &ids);
    } else {
        // No live region: Medusa writes nothing and publishes `region.deleted` alone, unless
        // countries or links still name the id (not checked here).
        let linked: bool = sqlx::query_scalar(
            "select exists (select 1 from region_payment_provider \
             where region_id = $1 and deleted_at is null)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if linked || !countries.is_empty() {
            return Ok(None);
        }
    }
    tx.commit().await?;
    events.workflow("region.deleted", id);
    events.publish(bus, &format!("region {id} deleted")).await;
    Ok(Some(deleted(id, "region")))
}
