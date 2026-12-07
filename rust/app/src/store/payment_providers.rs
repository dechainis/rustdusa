//! `GET /store/payment-providers?region_id=...`, as Medusa 2.23 answers it
//! (`@medusajs/medusa/dist/api/store/payment-providers`).
//!
//! Medusa reads the link table `region_payment_provider` (the region's live links, no ORDER BY,
//! with `limit` and `offset`), then each link's provider from the payment module, and answers
//! the providers in the links' order with the count of links. The region itself is not looked
//! up: an unknown region answers an empty page. A provider that is disabled is listed all the
//! same.
//!
//! Taken here: `region_id`, `limit`, `offset`, `order` on the link's `id` and `fields` naming only
//! `id` and `is_enabled` (written in the order of Medusa's final field list). A missing or empty
//! `region_id` is [`super::store_depth`]'s refusal. Left to Medusa: any other `order` or key, and
//! a page with a link whose provider is gone (Medusa would write `null` for it).

use super::{answerable, is_id, plain_query, reply, take_page};
use crate::{Shared, fields};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    response::Response,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

const CONFIG: &str = "store/payment-providers#listTransformPaymentProvidersQueryConfig";
const DEFAULT_LIMIT: i64 = 20;

struct Query {
    region_id: String,
    page: super::Page,
    fields: Vec<String>,
    /// `order=id` or `order=-id`: the link rows ordered by their own `id` (the pagination's
    /// `order` goes to the link module's list).
    order: Option<&'static str>,
}

fn parse(raw: Option<&str>) -> Option<Query> {
    let mut q = plain_query(raw)?;
    let page = take_page(&mut q, DEFAULT_LIMIT)?;
    let region_id = q.remove("region_id").filter(|r| is_id(r))?;
    let order = match q.remove("order").as_deref() {
        None => None,
        Some("id") => Some("asc"),
        Some("-id") => Some("desc"),
        Some(_) => return None,
    };
    let fields = fields::select(q.remove("fields").as_deref(), crate::model::route(CONFIG));
    let known = !fields.is_empty() && fields.iter().all(|f| f == "id" || f == "is_enabled");
    (q.is_empty() && known).then_some(Query {
        region_id,
        page,
        fields,
        order,
    })
}

pub async fn list(State(state): State<Shared>, req: Request<Body>) -> Response {
    let answer = match parse(req.uri().query()) {
        Some(q) if answerable(&state, req.headers()).await => page(&state.db, &q).await,
        _ => Ok(None),
    };
    super::store_depth::or_refuse(
        &state,
        super::store_depth::Read::PaymentProviders,
        req,
        "payment providers",
        answer,
    )
    .await
}

async fn page(db: &PgPool, q: &Query) -> Result<Option<Response>, sqlx::Error> {
    // The link rows as the link module reads them (no ORDER BY), each with its live provider.
    let rows_sql = format!(
        "select l.payment_provider_id, p.id is not null as found, coalesce(p.is_enabled, false) \
         from (select id, payment_provider_id from region_payment_provider \
               where region_id = $1 and deleted_at is null{order} limit {} offset {}) l \
         left join payment_provider p on p.id = l.payment_provider_id and p.deleted_at is null{outer}",
        q.page.limit,
        q.page.offset,
        order = q
            .order
            .map(|dir| format!(" order by id {dir}"))
            .unwrap_or_default(),
        outer = q
            .order
            .map(|dir| format!(" order by l.id {dir}"))
            .unwrap_or_default(),
    );
    let rows = sqlx::query_as::<_, (String, bool, bool)>(&rows_sql)
        .bind(&q.region_id)
        .fetch_all(db);
    let count = sqlx::query_scalar::<_, i64>(
        "select count(*) from region_payment_provider where region_id = $1 and deleted_at is null",
    )
    .bind(&q.region_id)
    .fetch_one(db);
    let (rows, count) = tokio::try_join!(rows, count)?;

    let mut providers = Vec::with_capacity(rows.len());
    for (id, found, enabled) in rows {
        if !found {
            return Ok(None);
        }
        let mut provider = Map::new();
        for f in &q.fields {
            let v = if f == "id" {
                Value::from(id.clone())
            } else {
                Value::from(enabled)
            };
            provider.insert(f.clone(), v);
        }
        providers.push(Value::Object(provider));
    }
    Ok(reply(
        StatusCode::OK,
        json!({
            "payment_providers": providers,
            "count": count,
            "offset": q.page.offset,
            "limit": q.page.limit,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_region_a_page_and_known_fields() {
        let q = parse(Some("region_id=reg_1&limit=5&offset=2")).unwrap();
        assert_eq!(
            (q.region_id.as_str(), q.page.limit, q.page.offset),
            ("reg_1", 5, 2)
        );
        assert_eq!(q.fields, ["id", "is_enabled"]);
        assert_eq!(
            parse(Some("region_id=reg_1&fields=is_enabled"))
                .unwrap()
                .fields,
            ["is_enabled", "id"]
        );
        assert_eq!(
            parse(Some("region_id=reg_1&fields=-is_enabled"))
                .unwrap()
                .fields,
            ["id"]
        );
    }

    #[test]
    fn leaves_the_rest_to_medusa() {
        assert!(parse(None).is_none());
        assert!(parse(Some("region_id=")).is_none());
        assert_eq!(
            parse(Some("region_id=reg_1&order=-id")).unwrap().order,
            Some("desc")
        );
        assert!(parse(Some("region_id=reg_1&order=created_at")).is_none());
        // A star field is not in the route's `allowed` list: dropped, as Medusa does.
        assert_eq!(
            parse(Some("region_id=reg_1&fields=*")).unwrap().fields,
            ["id", "is_enabled"]
        );
        assert!(parse(Some("region_id=reg_1&limit=0")).is_none());
    }
}
