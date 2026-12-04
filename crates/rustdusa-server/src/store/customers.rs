//! `GET /store/customers/me`, as Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/store/customers/me`): the logged-in customer with their addresses.
//!
//! Answered here for a valid bearer token of a customer (see [`crate::auth`]) and no query
//! string. Addresses come from a second query with **no ORDER BY**, every column, as Medusa's.
//! A token whose customer no longer exists answers Medusa's 404.

use super::{answerable, json_col, opt_str, opt_ts, or_forward, reply, ts};
use crate::{Shared, auth, medusa_http};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

pub async fn me(State(state): State<Shared>, req: Request<Body>) -> Response {
    let customer = auth::bearer(req.headers(), state.jwt_secret.as_deref(), "customer");
    let answer = match customer {
        Some(who) if req.uri().query().is_none() && answerable(&state, req.headers()).await => {
            retrieve(&state.db, &who.actor_id).await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "customer", answer).await
}

async fn retrieve(db: &sqlx::PgPool, id: &str) -> Result<Option<Response>, sqlx::Error> {
    let customer = sqlx::query(
        "select id, email, company_name, first_name, last_name, phone, metadata, has_account, \
         deleted_at, created_at, updated_at from customer where deleted_at is null and id = $1",
    )
    .bind(id)
    .fetch_optional(db);
    let addresses = sqlx::query(
        "select id, address_name, is_default_shipping, is_default_billing, company, first_name, \
         last_name, address_1, address_2, city, country_code, province, postal_code, phone, \
         metadata, customer_id, created_at, updated_at, deleted_at \
         from customer_address where deleted_at is null and customer_id = $1",
    )
    .bind(id)
    .fetch_all(db);
    let (customer, addresses) = tokio::try_join!(customer, addresses)?;
    let Some(c) = customer else {
        return Ok(Some(medusa_http::not_found(format!(
            "Customer with id: {id} was not found"
        ))));
    };

    let mut m = Map::new();
    m.insert("id".into(), id.into());
    for col in ["email", "company_name", "first_name", "last_name", "phone"] {
        m.insert(col.into(), opt_str(&c, col));
    }
    m.insert("metadata".into(), json_col(&c, "metadata"));
    m.insert("has_account".into(), c.get::<bool, _>("has_account").into());
    m.insert("deleted_at".into(), opt_ts(&c, "deleted_at"));
    m.insert("created_at".into(), ts(&c, "created_at"));
    m.insert("updated_at".into(), ts(&c, "updated_at"));
    let addresses: Vec<Value> = addresses
        .iter()
        .map(|a| {
            let mut m = Map::new();
            m.insert("id".into(), a.get::<String, _>("id").into());
            m.insert("address_name".into(), opt_str(a, "address_name"));
            for col in ["is_default_shipping", "is_default_billing"] {
                m.insert(col.into(), a.get::<bool, _>(col).into());
            }
            for col in [
                "company",
                "first_name",
                "last_name",
                "address_1",
                "address_2",
                "city",
                "country_code",
                "province",
                "postal_code",
                "phone",
            ] {
                m.insert(col.into(), opt_str(a, col));
            }
            m.insert("metadata".into(), json_col(a, "metadata"));
            m.insert("customer_id".into(), opt_str(a, "customer_id"));
            m.insert("created_at".into(), ts(a, "created_at"));
            m.insert("updated_at".into(), ts(a, "updated_at"));
            m.insert("deleted_at".into(), opt_ts(a, "deleted_at"));
            Value::Object(m)
        })
        .collect();
    m.insert("addresses".into(), Value::Array(addresses));
    Ok(reply(StatusCode::OK, json!({ "customer": m })))
}
