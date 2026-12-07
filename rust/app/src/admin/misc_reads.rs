//! Small admin reads: `GET /admin/layouts/:zone/configuration`
//! (`api/admin/layouts/[zone]/configuration/route.js`, `getConfigurations`, on the settings
//! module). Notes: `rust/research/promotion-rules.md`, which also says why the other small
//! routes of this unit (feature flags, plugins, modules, the index, search, views, property
//! labels, uploads, the workflow engine's routes...) stay with Medusa.
//!
//! The settings service's three reads, for the zone as sent and the user of the token:
//! - `personal_configuration`: `listLayoutConfigurations({ zone, user_id }, { take: 1 })`, the
//!   first live row by id, or `null`;
//! - `default_configuration`: `getSystemDefaultLayoutConfiguration(zone)`, the first live row
//!   with `is_system_default`, or `null`;
//! - `active_scope`: the user preference `active_layout.<zone>` (`getActiveLayoutScope`, the
//!   first live row by id): its `value.scope` when it is `personal` and there is a personal
//!   configuration, or when it is `default`; otherwise `personal` when there is a personal
//!   configuration, else `default`.
//!
//! A configuration is the serialized row: every column in the model's order (`id`, `zone`,
//! `user_id`, `is_system_default`, `configuration`, then the dates), written by the generic
//! reader. Answered here for a plain admin bearer token, no query string and a zone of plain
//! characters (letters, digits, `_`, `-`, `.`); the rest goes to Medusa, as do the `POST` and
//! `DELETE` of the route (the layout workflows).

use super::admin_user;
use crate::{
    Shared,
    fields::Node,
    graph::Graph,
    store::{or_forward, reply},
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};

/// The columns of `LayoutConfiguration`, in the model's order (what `serialize` writes).
const LAYOUT_FIELDS: [&str; 8] = [
    "id",
    "zone",
    "user_id",
    "is_system_default",
    "configuration",
    "created_at",
    "updated_at",
    "deleted_at",
];

/// The zone of `/admin/layouts/<zone>/configuration`, read from the raw path: plain characters
/// only, so no two decoders have to agree.
pub(crate) fn zone_of(path: &str) -> Option<&str> {
    let zone = path
        .strip_prefix("/admin/layouts/")?
        .strip_suffix("/configuration")?;
    let plain = !zone.is_empty()
        && zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    plain.then_some(zone)
}

pub async fn layout_configuration(State(state): State<Shared>, req: Request<Body>) -> Response {
    // The GET route has no query validator and reads no query: any query string is ignored.
    let zone = zone_of(req.uri().path()).map(str::to_owned);
    let user = match zone {
        Some(_) => admin_user(&state, req.headers()).await,
        None => None,
    };
    let answer = match (zone, user) {
        (Some(zone), Some(user)) => configurations(&state, &zone, &user.actor_id).await,
        _ => Ok(None),
    };
    or_forward(&state, req, "layout configuration", answer).await
}

pub(crate) async fn configurations(
    state: &Shared,
    zone: &str,
    user_id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let (personal, default, preference) = tokio::try_join!(
        sqlx::query_scalar::<_, String>(
            "select id from layout_configuration where deleted_at is null and zone = $1 \
             and user_id = $2 order by id asc limit 1",
        )
        .bind(zone)
        .bind(user_id)
        .fetch_optional(&state.db),
        sqlx::query_scalar::<_, String>(
            "select id from layout_configuration where deleted_at is null and zone = $1 \
             and is_system_default = true order by id asc limit 1",
        )
        .bind(zone)
        .fetch_optional(&state.db),
        sqlx::query_scalar::<_, Option<Value>>(
            "select value from user_preference where deleted_at is null and user_id = $1 \
             and key = $2 order by id asc limit 1",
        )
        .bind(user_id)
        .bind(format!("active_layout.{zone}"))
        .fetch_optional(&state.db),
    )?;
    let node = Node {
        fields: LAYOUT_FIELDS.iter().map(|f| (*f).to_owned()).collect(),
        children: Vec::new(),
    };
    let read = |id: Option<String>| {
        let node = &node;
        async move {
            match id {
                None => Ok(Some(Value::Null)),
                Some(id) => Ok::<_, sqlx::Error>(
                    Graph::new(&state.db, "settings")
                        .fetch("LayoutConfiguration", &[id], node)
                        .await?
                        .and_then(|mut rows| rows.pop()),
                ),
            }
        }
    };
    let (Some(personal), Some(default)) = (read(personal).await?, read(default).await?) else {
        return Ok(None);
    };
    let stored = preference
        .flatten()
        .and_then(|v| v.get("scope").and_then(Value::as_str).map(str::to_owned));
    let has_personal = !personal.is_null();
    let active = match stored.as_deref() {
        Some("personal") if has_personal => "personal",
        Some("default") => "default",
        _ if has_personal => "personal",
        _ => "default",
    };
    Ok(reply(
        StatusCode::OK,
        json!({
            "personal_configuration": personal,
            "default_configuration": default,
            "active_scope": active,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::zone_of;

    #[test]
    fn zones() {
        assert_eq!(
            zone_of("/admin/layouts/product.details/configuration"),
            Some("product.details")
        );
        assert_eq!(zone_of("/admin/layouts/a%20b/configuration"), None);
        assert_eq!(zone_of("/admin/layouts//configuration"), None);
    }
}
