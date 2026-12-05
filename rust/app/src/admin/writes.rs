//! What the Admin API writes of the settings resources share (see `settings_writes.rs`,
//! `api_key_writes.rs`, `region_writes.rs` and `rust/research/admin-settings.md`).
//!
//! Every write here is one database transaction, then its events on Medusa's bus
//! ([`crate::events`]), then the answer read again with the request's `fields` (Medusa's
//! `refetch<Entity>` helpers), by the generic reader. Once the transaction committed the request
//! can no longer go to Medusa (it would write twice): when the reader declines the answer then,
//! it is Medusa's own `GET /admin/<resource>/:id` with the same `fields` that answers, which reads
//! the same rows the same way and writes nothing.

use super::Resource;
use crate::{
    Shared, auth_routes,
    events::{Event, Events},
    fields::Node,
    store::{plain_query, take_fields},
};
use axum::{
    body::Body,
    extract::Request,
    http::{Method, header, request::Parts},
    response::Response,
};
use serde_json::{Map, Value, json};

/// What a write needs before it looks at its body: ported routes on, Medusa's bus, no cookie
/// (a session), a plain bearer token of an admin user, and a query with `fields` only.
pub(crate) struct Prelude<'a> {
    pub events: &'a Events,
    pub actor: String,
    pub node: Node,
}

pub(crate) async fn prelude<'a>(
    state: &'a Shared,
    parts: &Parts,
    config: &str,
) -> Option<Prelude<'a>> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) {
        return None;
    }
    let mut q = plain_query(parts.uri.query())?;
    let node = take_fields(&mut q, config);
    if !q.is_empty() {
        return None;
    }
    let user = super::admin_user(state, &parts.headers).await?;
    Some(Prelude {
        events,
        actor: user.actor_id,
        node,
    })
}

/// [`prelude`] for a DELETE route: no query (the routes read none) and no body.
pub(crate) async fn delete_prelude<'a>(
    state: &'a Shared,
    parts: &Parts,
    body: &[u8],
) -> Option<&'a Events> {
    let events = state.events.as_ref()?;
    if parts.headers.contains_key(header::COOKIE) || parts.uri.query().is_some() || !body.is_empty()
    {
        return None;
    }
    super::admin_user(state, &parts.headers).await?;
    Some(events)
}

/// A JSON object body, when the request says it is JSON.
pub(crate) fn object_body(parts: &Parts, body: &[u8]) -> Option<Map<String, Value>> {
    if !auth_routes::is_json(&parts.headers) {
        return None;
    }
    match serde_json::from_slice(body).ok()? {
        Value::Object(m) => Some(m),
        _ => None,
    }
}

/// A string as zod's `z.string()` takes it and Postgres stores it: no NUL.
pub(crate) fn string(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.contains('\0')).map(str::to_owned)
}

/// `z.string().nullish()` given: a string or `null`.
pub(crate) fn nullable_string(v: &Value) -> Option<Option<String>> {
    match v {
        Value::Null => Some(None),
        v => string(v).map(Some),
    }
}

/// JavaScript's `String.prototype.trim`, for the strings where Rust's `trim` agrees with it:
/// `None` for one holding U+0085 (whitespace to Rust only) or U+FEFF (to JavaScript only).
pub(crate) fn js_trim(s: &str) -> Option<String> {
    (!s.contains(['\u{85}', '\u{feff}'])).then(|| s.trim().to_owned())
}

/// `z.array(z.string())`: strings, none repeated (a repeated one makes Medusa's link and country
/// steps do things not checked here).
pub(crate) fn distinct_strings(v: &Value) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for s in v.as_array()? {
        let s = string(s)?;
        if out.contains(&s) {
            return None;
        }
        out.push(s);
    }
    Some(out)
}

/// `z.record(z.string(), z.unknown()).nullish()` given: `null`, or an object JavaScript and
/// Postgres keep as it is ([`crate::store::customer_writes::metadata`]).
pub(crate) fn nullable_metadata(v: &Value) -> Option<Option<Map<String, Value>>> {
    match v {
        Value::Null => Some(None),
        v => crate::store::customer_writes::metadata(v).map(Some),
    }
}

/// The metadata an update writes, as the module's internal service builds it: `null` replaces
/// it, a non-empty object is merged (`mergeMetadata`, `""` removes a key). `{}` is assigned as
/// is by Medusa (`isPresent` is false), not checked here: `None`.
pub(crate) fn updated_metadata(
    stored: Option<Value>,
    new: &Option<Map<String, Value>>,
) -> Option<Option<Value>> {
    let Some(new) = new else {
        return Some(None);
    };
    if new.is_empty() {
        return None;
    }
    let stored = match stored {
        None | Some(Value::Null) => Map::new(),
        Some(v) => crate::store::customer_writes::metadata(&v)?,
    };
    Some(Some(Value::Object(crate::store::cart_update::merge(
        &stored, new,
    ))))
}

/// Now, as Medusa writes it: JavaScript dates hold milliseconds.
pub(crate) fn now() -> chrono::DateTime<chrono::Utc> {
    crate::store::cart_items::now()
}

/// The events of one workflow run, which share its group id.
pub(crate) struct Published {
    group: String,
    pub events: Vec<Event>,
}

impl Published {
    pub fn new() -> Published {
        Published {
            group: ulid::Ulid::new().to_string(),
            events: Vec::new(),
        }
    }

    /// A module's own event (`sales_channel.sales-channel.created`): `source`, `object`, `action`.
    pub fn module(
        &mut self,
        name: &'static str,
        (source, object, action): (&str, &str, &str),
        id: &str,
    ) {
        self.events
            .push(crate::store::payment_collections::module_event(
                name,
                id,
                (source, object, action),
                &self.group,
            ));
    }

    /// A workflow's event (`sales-channel.created`).
    pub fn workflow(&mut self, name: &'static str, id: &str) {
        self.events.push(Event {
            name,
            data: json!({ "id": id }),
            metadata: [("eventGroupId".to_owned(), self.group.as_str().into())]
                .into_iter()
                .collect(),
            internal: false,
        });
    }

    /// A link module's event (`LinkProductSalesChannel.attached`): one id as a string, several as
    /// a list, none no event.
    pub fn link(&mut self, link: &Link, action: &str, name: &'static str, ids: &[String]) {
        let data = match ids {
            [] => return,
            [id] => json!({ "id": id }),
            ids => json!({ "id": ids }),
        };
        let mut event = crate::store::payment_collections::module_event(
            name,
            "",
            (link.source, link.object, action),
            &self.group,
        );
        event.data = data;
        self.events.push(event);
    }

    pub async fn publish(self, events: &Events, what: &str) {
        if let Err(err) = events.emit(self.events).await {
            eprintln!("rustdusa: {what}, but its events were not published: {err}");
        }
    }
}

/// A link table Medusa's link modules keep (`defineLink`), with the names its events carry.
pub(crate) struct Link {
    pub table: &'static str,
    /// The link id's prefix (`prodsc`).
    pub prefix: &'static str,
    pub source: &'static str,
    pub object: &'static str,
    pub attached: &'static str,
    pub detached: &'static str,
}

pub(crate) const PRODUCT_SALES_CHANNEL: Link = Link {
    table: "product_sales_channel",
    prefix: "prodsc",
    source: "ProductProductSalesChannelSalesChannelLink",
    object: "LinkProductSalesChannel",
    attached: "LinkProductSalesChannel.attached",
    detached: "LinkProductSalesChannel.detached",
};

pub(crate) const PUBLISHABLE_KEY_SALES_CHANNEL: Link = Link {
    table: "publishable_api_key_sales_channel",
    prefix: "pksc",
    source: "ApiKeyApiKeySalesChannelSalesChannelLink",
    object: "LinkPublishableApiKeySalesChannel",
    attached: "LinkPublishableApiKeySalesChannel.attached",
    detached: "LinkPublishableApiKeySalesChannel.detached",
};

pub(crate) const SALES_CHANNEL_STOCK_LOCATION: Link = Link {
    table: "sales_channel_stock_location",
    prefix: "scloc",
    source: "SalesChannelSalesChannelStockLocationLocationLink",
    object: "LinkSalesChannelStockLocation",
    attached: "LinkSalesChannelStockLocation.attached",
    detached: "LinkSalesChannelStockLocation.detached",
};

pub(crate) const REGION_PAYMENT_PROVIDER: Link = Link {
    table: "region_payment_provider",
    prefix: "regpp",
    source: "RegionRegionPaymentPaymentProviderLink",
    object: "LinkRegionPaymentProvider",
    attached: "LinkRegionPaymentProvider.attached",
    detached: "LinkRegionPaymentProvider.detached",
};

/// `remoteLink.delete` / `dismiss` on the live rows of `link` where `column` is `value` (and,
/// with `others`, the other column is one of them): soft deleted, their ids in the order
/// Postgres returns them, which is the order Medusa's link service lists and publishes them.
pub(crate) async fn soft_delete_links(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    link: &Link,
    column: &str,
    value: &str,
    others: Option<(&str, &[String])>,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<String>, sqlx::Error> {
    let filter = match others {
        Some((other, _)) => format!(" and \"{other}\" = any($2)"),
        None => String::new(),
    };
    let sql = format!(
        "select id from \"{}\" where \"{column}\" = $1 and deleted_at is null{filter}",
        link.table
    );
    let mut query = sqlx::query_scalar(&sql).bind(value);
    if let Some((_, list)) = others {
        query = query.bind(list);
    }
    let ids: Vec<String> = query.fetch_all(&mut **tx).await?;
    if !ids.is_empty() {
        sqlx::query(&format!(
            "update \"{}\" set deleted_at = $2, updated_at = $2 where id = any($1)",
            link.table
        ))
        .bind(&ids)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(ids)
}

/// The answer of a write: the row read again with the request's `fields`, as `{ <one_key>: ... }`.
/// When the generic reader declines it (or the read fails), Medusa's own retrieve route answers
/// it: the write is done and must not run again.
pub(crate) async fn refetch(
    state: &Shared,
    parts: &Parts,
    resource: &Resource,
    path: &str,
    id: &str,
    node: &Node,
) -> Response {
    match super::one(&state.db, resource, id.to_owned(), node).await {
        Ok(Some(res)) => res,
        answer => {
            if let Err(err) = answer {
                eprintln!("rustdusa: read after a write of {id}: {err}");
            }
            let query = parts
                .uri
                .query()
                .map(|q| format!("?{q}"))
                .unwrap_or_default();
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(format!("/admin/{path}/{id}{query}"))
                .body(Body::empty())
                .expect("request");
            for (name, value) in &parts.headers {
                if name != header::CONTENT_TYPE && name != header::CONTENT_LENGTH {
                    req.headers_mut().append(name, value.clone());
                }
            }
            state.upstream.forward(req).await
        }
    }
}

/// `{ id, object, deleted: true }`, the answer of Medusa's DELETE routes.
pub(crate) fn deleted(id: &str, object: &str) -> Response {
    crate::medusa_http::json(
        axum::http::StatusCode::OK,
        &json!({ "id": id, "object": object, "deleted": true }),
    )
}

/// A Medusa error answer: `{ type, message }` with its status.
pub(crate) fn error(status: u16, kind: &str, message: String) -> Response {
    crate::medusa_http::json(
        axum::http::StatusCode::from_u16(status).expect("status"),
        &json!({ "type": kind, "message": message }),
    )
}

/// `200 {}`: a route that writes `res.json({ <key>: undefined })`.
pub(crate) fn empty() -> Response {
    crate::medusa_http::json(axum::http::StatusCode::OK, &json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_of_an_update() {
        let new = json!({"b": 2, "a": ""});
        let merged = updated_metadata(
            Some(json!({"a": 1, "c": true})),
            &Some(new.as_object().unwrap().clone()),
        );
        assert_eq!(merged, Some(Some(json!({"c": true, "b": 2}))));
        assert_eq!(updated_metadata(Some(json!({"a": 1})), &None), Some(None));
        assert_eq!(updated_metadata(None, &Some(Map::new())), None);
    }

    #[test]
    fn strings_as_zod_takes_them() {
        assert_eq!(
            distinct_strings(&json!(["a", "b"])),
            Some(vec!["a".into(), "b".into()])
        );
        assert!(distinct_strings(&json!(["a", "a"])).is_none());
        assert!(distinct_strings(&json!(["a", 1])).is_none());
        assert_eq!(nullable_string(&json!(null)), Some(None));
        assert!(string(&json!("a\u{0}")).is_none());
    }
}
