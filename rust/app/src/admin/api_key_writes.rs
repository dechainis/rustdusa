//! Admin API writes of API keys, as Medusa 2.23 answers them (`api/admin/api-keys`, the workflows
//! of `@medusajs/core-flows/api-key` and `ApiKeyModuleService`). See
//! `rust/research/admin-settings.md`.
//!
//! - `POST /admin/api-keys`: `createApiKeys`. A publishable key's token is `pk_` and 32 random
//!   bytes in hex, stored as is with an empty salt; a secret key's is `sk_...`, stored as
//!   `scrypt(token, salt, 64)` in hex with a random 16-byte hex salt (Node's `crypto.scrypt`
//!   defaults: N 16384, r 8, p 1). `redacted` is the token's first six and last three characters
//!   around `***`. The answer is the created row, **with the raw token** (the only time it is
//!   shown), not a refetch: the request's `fields` are validated and ignored. One event,
//!   `api_key.api-key.created`.
//! - `POST /admin/api-keys/:id`: the title (`api_key.api-key.updated`).
//! - `POST /admin/api-keys/:id/revoke`: `revoked_at` now (plus `revoke_in` seconds),
//!   `revoked_by` the user. A secret key revoked in the past is refused (`400 There are 1 secret
//!   keys that are already revoked.`); a publishable key is revoked again.
//! - `DELETE /admin/api-keys/:id`: refused while the key is live (`400 Cannot delete api keys
//!   that are not revoked - <id>`); else the row is **deleted** (not soft deleted) and its sales
//!   channel links soft deleted (`api_key.api-key.deleted`, `LinkPublishableApiKeySalesChannel.
//!   detached`). An unknown id answers `deleted: true` and writes nothing.
//! - `POST /admin/api-keys/:id/sales-channels`: links created and dismissed, no workflow event;
//!   a secret key is refused (`400 Sales channels can only be associated with publishable API
//!   keys`).
//!
//! An update or revocation of an unknown id writes nothing and answers `200 {}` (the refetch
//! finds nothing). Left to Medusa: unknown body keys, a `revoke_in` that is not a whole number of
//! seconds, a title that does not change, channels that are not there, links that exist already,
//! and the sales channels of an unknown key (Medusa answers 500).

use super::writes::{
    self, Published, deleted, empty, error, object_body, prelude, refetch, string,
};
use super::{
    api_keys::API_KEYS,
    settings_writes::{link_body, relink},
};
use crate::{Shared, auth_routes::with_body, medusa_http, store::new_id};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{Method, StatusCode, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::Row;

type Answer = Result<Option<Response>, sqlx::Error>;

const CONFIG: &str = "admin/api-keys#retrieveTransformQueryConfig";
const EVENTS: (&str, &str) = ("api_key", "api_key");

fn random_hex(bytes: usize) -> Option<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::getrandom(&mut buf).ok()?;
    Some(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// `redactKey`: `[key.slice(0, 6), key.slice(-3)].join("***")` (the tokens are ASCII).
fn redact(token: &str) -> String {
    format!("{}***{}", &token[..6], &token[token.len() - 3..])
}

/// `ApiKeyModuleService.calculateHash`: Node's `crypto.scrypt(token, salt, 64)` with its
/// defaults, in hex. The salt is used as the hex string's bytes.
pub(crate) fn secret_hash(token: &str, salt: &str) -> Option<String> {
    let params = scrypt::Params::new(14, 8, 1, 64).ok()?;
    let mut out = [0u8; 64];
    scrypt::scrypt(token.as_bytes(), salt.as_bytes(), &params, &mut out).ok()?;
    Some(out.iter().map(|b| format!("{b:02x}")).collect())
}

pub async fn create(State(state): State<Shared>, req: Request<Body>) -> Response {
    with_body(state, req, "create api key", |s, p, b| async move {
        create_key(&s, &p, &b).await
    })
    .await
}

async fn create_key(state: &Shared, parts: &Parts, body: &[u8]) -> Answer {
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let (Some(title), Some(kind), 2) = (
        body.get("title").and_then(string),
        body.get("type").and_then(Value::as_str),
        body.len(),
    ) else {
        return Ok(None);
    };
    let secret = match kind {
        "publishable" => false,
        "secret" => true,
        _ => return Ok(None),
    };
    let Some(p) = prelude(state, parts, CONFIG).await else {
        return Ok(None);
    };
    let Some(random) = random_hex(32) else {
        return Ok(None);
    };
    let token = format!("{}_{random}", if secret { "sk" } else { "pk" });
    let (stored, salt) = if secret {
        let Some(salt) = random_hex(16) else {
            return Ok(None);
        };
        let token = token.clone();
        let hashed = {
            let salt = salt.clone();
            tokio::task::spawn_blocking(move || secret_hash(&token, &salt))
                .await
                .ok()
                .flatten()
        };
        let Some(hashed) = hashed else {
            return Ok(None);
        };
        (hashed, salt)
    } else {
        (token.clone(), String::new())
    };
    let redacted = redact(&token);
    let id = new_id("apk");
    let at = writes::now();
    sqlx::query(
        "insert into api_key (id, token, salt, redacted, title, type, created_by, created_at, \
         updated_at) values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(&id)
    .bind(&stored)
    .bind(&salt)
    .bind(&redacted)
    .bind(&title)
    .bind(kind)
    .bind(&p.actor)
    .bind(at)
    .execute(&state.db)
    .await?;

    let mut events = Published::new();
    events.module(
        "api_key.api-key.created",
        (EVENTS.0, EVENTS.1, "created"),
        &id,
    );
    events
        .publish(p.events, &format!("api key {id} created"))
        .await;
    let at = medusa_http::iso(at);
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "api_key": {
            "id": id,
            "token": token,
            "redacted": redacted,
            "title": title,
            "type": kind,
            "last_used_at": null,
            "created_by": p.actor,
            "revoked_by": null,
            "revoked_at": null,
            "created_at": at,
            "updated_at": at,
            "deleted_at": null,
        }}),
    )))
}

/// `/admin/api-keys/:id`: the read, the title's update and the deletion.
pub async fn api_key(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let method = req.method().clone();
    if method == Method::GET {
        return super::retrieve(state, id, req, &API_KEYS).await;
    }
    if method == Method::POST {
        return with_body(state, req, "update api key", |s, p, b| async move {
            update_key(&s, &p, &b, &id).await
        })
        .await;
    }
    if method == Method::DELETE {
        return with_body(state, req, "delete api key", |s, p, b| async move {
            delete_key(&s, &p, &b, &id).await
        })
        .await;
    }
    state.upstream.forward(req).await
}

async fn update_key(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(body) = object_body(parts, body) else {
        return Ok(None);
    };
    let (Some(title), 1) = (body.get("title").and_then(string), body.len()) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let stored: Option<String> = sqlx::query_scalar(
        "select title from api_key where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(stored) = stored else {
        return Ok(Some(empty()));
    };
    if stored == title {
        return Ok(None);
    }
    sqlx::query("update api_key set title = $2, updated_at = $3 where id = $1")
        .bind(id)
        .bind(&title)
        .bind(writes::now())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut events = Published::new();
    events.module(
        "api_key.api-key.updated",
        (EVENTS.0, EVENTS.1, "updated"),
        id,
    );
    events
        .publish(p.events, &format!("api key {id} updated"))
        .await;
    Ok(Some(
        refetch(state, parts, &API_KEYS, "api-keys", id, &p.node).await,
    ))
}

/// `revoke_in` as `revoke_` reads it: absent, or a whole number of seconds (only a positive one
/// moves the date).
fn revoke_in(body: &Map<String, Value>) -> Option<i64> {
    match (body.len(), body.get("revoke_in")) {
        (0, _) => Some(0),
        (1, Some(v)) => v.as_i64().filter(|n| (0..=1_000_000_000).contains(n)),
        _ => None,
    }
}

/// A body `AdminRevokeApiKey` accepts whose `revoke_in` this port does not compute with (a
/// fraction, a negative or huge number): fine for a key that is not there, where nothing is read.
fn revoke_in_any_number(body: &Map<String, Value>) -> bool {
    body.len() == 1 && body.get("revoke_in").is_some_and(Value::is_number)
}

pub async fn revoke(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "revoke api key", |s, p, b| async move {
        revoke_key(&s, &p, &b, &id).await
    })
    .await
}

async fn revoke_key(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(object) = object_body(parts, body) else {
        return Ok(None);
    };
    let seconds = revoke_in(&object);
    if seconds.is_none() && !revoke_in_any_number(&object) {
        return Ok(None);
    }
    let Some(p) = prelude(state, parts, CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let Some(row) = sqlx::query(
        "select type, revoked_at from api_key where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(Some(empty()));
    };
    let Some(seconds) = seconds else {
        return Ok(None);
    };
    let at = writes::now();
    let kind: String = row.get("type");
    let revoked: Option<chrono::DateTime<chrono::Utc>> = row.get("revoked_at");
    if kind == "secret" && revoked.is_some_and(|r| r < at) {
        return Ok(Some(error(
            400,
            "invalid_data",
            "There are 1 secret keys that are already revoked.".into(),
        )));
    }
    let revoked_at = at + chrono::Duration::seconds(seconds);
    sqlx::query(
        "update api_key set revoked_at = $2, revoked_by = $3, updated_at = $4 where id = $1",
    )
    .bind(id)
    .bind(revoked_at)
    .bind(&p.actor)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut events = Published::new();
    events.module(
        "api_key.api-key.updated",
        (EVENTS.0, EVENTS.1, "updated"),
        id,
    );
    events
        .publish(p.events, &format!("api key {id} revoked"))
        .await;
    Ok(Some(
        refetch(state, parts, &API_KEYS, "api-keys", id, &p.node).await,
    ))
}

async fn delete_key(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some(events) = writes::delete_prelude(state, parts, body).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let revoked: Option<Option<chrono::DateTime<chrono::Utc>>> = sqlx::query_scalar(
        "select revoked_at from api_key where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let at = writes::now();
    let mut published = Published::new();
    match revoked {
        None => {
            // Nothing to delete; links of an id with no key are left to Medusa.
            let linked: bool = sqlx::query_scalar(
                "select exists (select 1 from publishable_api_key_sales_channel \
                 where publishable_key_id = $1 and deleted_at is null)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if linked {
                return Ok(None);
            }
            return Ok(Some(deleted(id, "api_key")));
        }
        Some(r) if r.is_none_or(|r| r > at) => {
            return Ok(Some(error(
                400,
                "not_allowed",
                format!("Cannot delete api keys that are not revoked - {id}"),
            )));
        }
        Some(_) => {}
    }
    sqlx::query("delete from api_key where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    published.module(
        "api_key.api-key.deleted",
        (EVENTS.0, EVENTS.1, "deleted"),
        id,
    );
    let link = &writes::PUBLISHABLE_KEY_SALES_CHANNEL;
    let ids = writes::soft_delete_links(&mut tx, link, "publishable_key_id", id, None, at).await?;
    published.link(link, "detached", link.detached, &ids);
    tx.commit().await?;
    published
        .publish(events, &format!("api key {id} deleted"))
        .await;
    Ok(Some(deleted(id, "api_key")))
}

pub async fn sales_channels(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    with_body(state, req, "api key sales channels", |s, p, b| async move {
        key_channels(&s, &p, &b, &id).await
    })
    .await
}

/// `linkSalesChannelsToApiKeyWorkflow`, after the route's check of the key's type.
async fn key_channels(state: &Shared, parts: &Parts, body: &[u8], id: &str) -> Answer {
    let Some((add, remove)) = object_body(parts, body).and_then(|b| link_body(&b)) else {
        return Ok(None);
    };
    let Some(p) = prelude(state, parts, CONFIG).await else {
        return Ok(None);
    };
    let mut tx = state.db.begin().await?;
    let kind: Option<String> = sqlx::query_scalar(
        "select type from api_key where id = $1 and deleted_at is null for update",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    match kind.as_deref() {
        Some("publishable") => {}
        Some(_) => {
            return Ok(Some(error(
                400,
                "invalid_data",
                "Sales channels can only be associated with publishable API keys".into(),
            )));
        }
        None => return Ok(None),
    }
    let found: i64 = sqlx::query_scalar(
        "select count(*) from sales_channel where id = any($1) and deleted_at is null",
    )
    .bind(&add)
    .fetch_one(&mut *tx)
    .await?;
    if found != add.len() as i64 {
        return Ok(None);
    }
    let link = &writes::PUBLISHABLE_KEY_SALES_CHANNEL;
    let Some((attached, detached)) = relink(
        &mut tx,
        link,
        ("publishable_key_id", id),
        "sales_channel_id",
        &add,
        &remove,
    )
    .await?
    else {
        return Ok(None);
    };
    tx.commit().await?;
    let mut events = Published::new();
    events.link(link, "attached", link.attached, &attached);
    events.link(link, "detached", link.detached, &detached);
    events
        .publish(p.events, &format!("sales channels of api key {id} linked"))
        .await;
    Ok(Some(
        refetch(state, parts, &API_KEYS, "api-keys", id, &p.node).await,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_as_medusa() {
        assert_eq!(
            redact("pk_92a8e132a22ec09372efdffaeddd676b4c73440c4f677f8b814a2323204b2525"),
            "pk_92a***525"
        );
    }

    #[test]
    fn hashes_the_fixture_secret_key() {
        // The fixture's local test key (tools/fixture_steps.py), its salt and the hash Medusa
        // stored in rust/fixtures/medusa_plain.sql.
        let token = "sk_ceb3f96e735f115391d0bba2aef32d87afadee6bf1aa44cd9cd6fe6a9a130188";
        assert_eq!(
            secret_hash(token, "93cf9e4c1c29e08dcca50da4facc47a7").unwrap(),
            "4201e5ec2be9262e0cc94bcd60f74fd2afbb4b6684bfc468f2b531dd09114d92\
             781658ac1f3adaf182bd9aee87f72feeff815146aaa572e72ee4688bfbd40345"
        );
    }

    #[test]
    fn revoke_in_whole_seconds() {
        let b = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(revoke_in(&b(json!({}))), Some(0));
        assert_eq!(revoke_in(&b(json!({"revoke_in": 60}))), Some(60));
        assert!(revoke_in(&b(json!({"revoke_in": 1.5}))).is_none());
        assert!(revoke_in(&b(json!({"revoke_in": -1}))).is_none());
        assert!(revoke_in(&b(json!({"x": 1}))).is_none());
    }
}
