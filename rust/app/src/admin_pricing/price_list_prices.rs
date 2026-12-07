//! `GET /admin/price-lists/:id/prices` (`api/admin/price-lists/[id]/prices/route.js`, since
//! 2.12.3): `query.graph` on `price` with `price_list_id = <id>`, the route's fields
//! (`adminPriceListPriceQueryFields`: the price's columns, `price_set.variant.id` and
//! `price_rules.value`, `price_rules.attribute`) and pagination; the answer is
//! `{ prices, count, offset, limit }`.
//!
//! - Rows not deleted, ordered by `id` (the internal service's default order), `limit` 50 by
//!   default.
//! - The list itself is not checked: an unknown or deleted price list has no live prices, so its
//!   page is empty (`200`, `count: 0`), as recorded.
//! - `price_set` is one of the pricing module's joiner aliases, so the price carries
//!   `price_set_id` after its own fields and the price set its `id`; the variant comes from the
//!   product module through the `product_variant_price_set` link. Both are written by the
//!   generic reader ([`crate::graph`]), which declines what it was not checked against.
//!
//! Answered here for a plain admin bearer token with `fields`, `limit` and `offset`, and with an
//! `order` on one of the price's own columns when the page is empty (no row, no tie to break).
//! Left to Medusa: other orders, `with_deleted`, filters and anything else in the query. The batch of prices
//! (`POST /:id/prices/batch`) and the removal of a product's prices (`POST /:id/products`) are
//! forwarded as they come.

use crate::admin_customers::PRICING_ALIASES;
use crate::store::{is_id, or_forward, plain_query, take_fields, take_page};
use crate::{Shared, graph::Graph};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    response::Response,
};

const CONFIG: &str = "admin/price-lists#listPriceListPriceQueryConfig";
const DEFAULT_LIMIT: i64 = 50;

pub async fn list(
    State(state): State<Shared>,
    Path(id): Path<String>,
    req: Request<Body>,
) -> Response {
    let parsed = plain_query(req.uri().query()).and_then(|mut q| {
        let page = take_page(&mut q, DEFAULT_LIMIT)?;
        let node = take_fields(&mut q, CONFIG);
        let ordered = match q.remove("order") {
            Some(o) => {
                let name = o.strip_prefix('-').unwrap_or(&o);
                let entity = crate::model::entity("pricing", "Price");
                entity
                    .prop(name)
                    .filter(|p| p.is_scalar() && p.persist && !p.getter)?;
                true
            }
            None => false,
        };
        q.is_empty().then_some((page, node, ordered))
    });
    let answer = match parsed {
        Some((page, node, ordered)) if super::admin(&state, req.headers()) && is_id(&id) => {
            async {
                let ids_sql = format!(
                    "select id from price where deleted_at is null and price_list_id = $1 \
                     order by id asc limit {} offset {}",
                    page.limit, page.offset
                );
                let (ids, count) = tokio::try_join!(
                    sqlx::query_scalar::<_, String>(&ids_sql)
                        .bind(&id)
                        .fetch_all(&state.db),
                    sqlx::query_scalar::<_, i64>(
                        "select count(*) from price where deleted_at is null and price_list_id = $1"
                    )
                    .bind(&id)
                    .fetch_one(&state.db)
                )?;
                if ordered && count != 0 {
                    return Ok(None);
                }
                let Some(prices) = Graph::new(&state.db, "pricing")
                    .with_joiner_aliases(PRICING_ALIASES)
                    .fetch("Price", &ids, &node)
                    .await?
                else {
                    return Ok(None);
                };
                Ok(crate::admin_catalog::page_reply(
                    "prices",
                    prices,
                    count,
                    page.offset,
                    page.limit,
                ))
            }
            .await
        }
        _ => Ok(None),
    };
    or_forward(&state, req, "admin price list prices", answer).await
}
