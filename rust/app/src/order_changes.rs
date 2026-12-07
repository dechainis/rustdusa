//! Order changes: the order module's `OrderChange` and `OrderChangeAction`, and the preview of an
//! order with its active change applied (`previewOrderChange`, `calculateOrderChange`). Shared by
//! every order flow that works through a change: order edits ([`crate::admin::order_edits`]),
//! claims ([`crate::admin::claims`]), exchanges and returns. The
//! API is documented in `rust/research/order-changes.md`.
//!
//! Sources (under `node_modules/@medusajs/`): `order/dist/services/order-module-service.js`
//! (`createOrderChange_`, `previewOrderChange`, `getActiveOrderChange_`, `addOrderAction_`,
//! `includeTaxLinesAndAdjustmentsToPreview`), `order/dist/utils/calculate-order-change.js`
//! (`OrderChangeProcessing`, `getSummaryFromOrder`), `order/dist/utils/apply-order-changes.js`,
//! `order/dist/utils/actions/item-update.js`, `order/dist/models/order-change.js`,
//! `order-change-action.js`, `core-flows/dist/order/steps/*order-change*`.
//!
//! What is ported:
//! - reading the active change of an order (status `pending` or `requested`, not deleted) and
//!   its actions in `ordering`;
//! - writing a change, an action, a change's update and its soft deletion, with the module events
//!   Medusa publishes for them;
//! - the three ways Medusa serializes a change (the module's `createOrderChange` answer, the
//!   query's default fields, the preview's embedded active change);
//! - one preview for every change type (edit, return request and receive, claim, exchange) whose
//!   actions are `ITEM_UPDATE` (a quantity), `RETURN_ITEM`, `RECEIVE_RETURN_ITEM`,
//!   `RECEIVE_DAMAGED_RETURN_ITEM` or `WRITE_OFF_ITEM` ([`preview_with`]), on an order the order
//!   reader of [`crate::store::orders`] reads: anything else is `None` and the caller forwards;
//! - `retrieveOrder` with no config ([`retrieve_order`]) and the beginning of a claim, an
//!   exchange or a return ([`begin`], [`begin_answered`]); actions owned by them
//!   ([`add_owned_action`]);
//! - the new order version of actions that change no total ([`apply_new_version`], from the
//!   fulfillment unit);
//! - the validation every change workflow of a return, claim or exchange runs before it writes
//!   ([`guard`], [`return_guard`]: the order canceled, the owner canceled, no active change), and
//!   the lookup of an action of the change ([`action_kind`]).
//!
//! Batch 7 notes: `rust/research/order-changes-core.md`.

use crate::{
    Shared,
    admin::writes::Published,
    fields::Node,
    decimal::Dec,
    events::Event,
    medusa_http,
    order_totals::format_order,
    store::{
        new_id,
        orders::{self, Mode, Shape},
    },
};
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Row, Transaction};

type Obj = Map<String, Value>;

/// The order module's events carry `source: "order"` and the model in snake case.
pub const CHANGE_EVENT: (&str, &str) = ("order", "order_change");
pub const ACTION_EVENT: (&str, &str) = ("order", "order_change_action");

/// Every column of `OrderChange` in the model's definition order (how the module serializes a
/// change it created or loaded in full), the relations left out.
const CHANGE_KEYS: [&str; 26] = [
    "id",
    "return_id",
    "claim_id",
    "exchange_id",
    "version",
    "change_type",
    "description",
    "status",
    "internal_note",
    "created_by",
    "requested_by",
    "requested_at",
    "confirmed_by",
    "confirmed_at",
    "declined_by",
    "declined_reason",
    "metadata",
    "declined_at",
    "canceled_by",
    "canceled_at",
    "carry_over_promotions",
    "no_notification",
    "order_id",
    "created_at",
    "updated_at",
    "deleted_at",
];

/// `getActiveOrderChange_`'s select, in definition order: the change a preview embeds.
pub(crate) const ACTIVE_KEYS: [&str; 14] = [
    "id",
    "return_id",
    "claim_id",
    "exchange_id",
    "version",
    "change_type",
    "description",
    "status",
    "internal_note",
    "requested_by",
    "requested_at",
    "carry_over_promotions",
    "no_notification",
    "order_id",
];

/// `admin/order-changes#retrieveTransformQueryConfig`'s own fields, in the config's order
/// (`*actions` is written after them).
pub const GRAPH_KEYS: [&str; 24] = [
    "id",
    "order_id",
    "return_id",
    "claim_id",
    "exchange_id",
    "version",
    "change_type",
    "description",
    "status",
    "internal_note",
    "created_by",
    "requested_by",
    "requested_at",
    "confirmed_by",
    "confirmed_at",
    "declined_by",
    "declined_reason",
    "metadata",
    "declined_at",
    "canceled_by",
    "canceled_at",
    "created_at",
    "updated_at",
    "carry_over_promotions",
];

/// Every column of `OrderChangeAction` in definition order; `amount`, a big number's getter,
/// comes last after its raw twin's place.
pub(crate) const ACTION_KEYS: [&str; 19] = [
    "id",
    "order_id",
    "return_id",
    "claim_id",
    "exchange_id",
    "ordering",
    "version",
    "reference",
    "reference_id",
    "action",
    "details",
    "internal_note",
    "applied",
    "order_change_id",
    "raw_amount",
    "created_at",
    "updated_at",
    "deleted_at",
    "amount",
];

const DATES: [&str; 7] = [
    "requested_at",
    "confirmed_at",
    "declined_at",
    "canceled_at",
    "created_at",
    "updated_at",
    "deleted_at",
];

/// A change row as stored (`to_jsonb`), with the keys this module reads.
#[derive(Clone, Debug)]
pub struct Change {
    pub id: String,
    pub order_id: String,
    pub version: i32,
    pub change_type: Option<String>,
    pub carry_over_promotions: Option<bool>,
    pub row: Value,
}

impl Change {
    fn of(row: Value) -> Option<Change> {
        Some(Change {
            id: row.get("id")?.as_str()?.to_owned(),
            order_id: row.get("order_id")?.as_str()?.to_owned(),
            version: i32::try_from(row.get("version")?.as_i64()?).ok()?,
            change_type: row
                .get("change_type")
                .and_then(Value::as_str)
                .map(str::to_owned),
            carry_over_promotions: row.get("carry_over_promotions").and_then(Value::as_bool),
            row,
        })
    }
}

/// A date of a `to_jsonb` row as `Date.toISOString()` writes it; `None` for one that does not
/// parse.
pub(crate) fn iso(v: &Value) -> Option<Value> {
    match v {
        Value::Null => Some(Value::Null),
        Value::String(s) => Some(Value::String(medusa_http::iso(
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()?
                .with_timezone(&chrono::Utc),
        ))),
        _ => None,
    }
}

/// `row`'s `keys` in that order, dates written as Medusa writes them.
pub(crate) fn pick(row: &Value, keys: &[&str]) -> Option<Obj> {
    let row = row.as_object()?;
    let mut out = Map::new();
    for key in keys {
        let v = row.get(*key)?;
        let v = if DATES.contains(key) { iso(v)? } else { v.clone() };
        out.insert((*key).to_owned(), v);
    }
    Some(out)
}

/// The order's active changes (`pending` or `requested`, not deleted), in physical order (the
/// module lists them with no `ORDER BY`).
pub async fn active_changes(db: &PgPool, order_id: &str) -> Result<Vec<Change>, sqlx::Error> {
    let rows: Vec<Value> = sqlx::query_scalar(
        "select to_jsonb(c) from order_change c where order_id = $1 and deleted_at is null \
         and status in ('pending', 'requested')",
    )
    .bind(order_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().filter_map(Change::of).collect())
}

/// The order's active change, when there is exactly one (Medusa takes the first of an unordered
/// list: with several, the caller declines).
pub async fn active(db: &PgPool, order_id: &str) -> Result<Option<Change>, sqlx::Error> {
    let mut changes = active_changes(db, order_id).await?;
    Ok(if changes.len() == 1 { changes.pop() } else { None })
}

/// A change by id, not deleted, whatever its status.
pub async fn find(db: &PgPool, id: &str) -> Result<Option<Change>, sqlx::Error> {
    let row: Option<Value> = sqlx::query_scalar(
        "select to_jsonb(c) from order_change c where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.and_then(Change::of))
}

/// The change's live actions (`to_jsonb`), in `ordering`. `None` when their physical order is
/// not that order: the query reads them with no `ORDER BY`, so only then do both agree.
pub async fn actions(db: &PgPool, change_id: &str) -> Result<Option<Vec<Value>>, sqlx::Error> {
    let (same, rows): (bool, Vec<Value>) = sqlx::query_as(
        "select coalesce(array_agg(id order by ordering) = array_agg(id order by ctid), true), \
           coalesce(array_agg(to_jsonb(a) order by ordering), '{}') \
         from order_change_action a where order_change_id = $1 and deleted_at is null",
    )
    .bind(change_id)
    .fetch_one(db)
    .await?;
    Ok(same.then_some(rows))
}

/// An action as the module serializes it, `amount` as stored. `None` for an action with an
/// amount (its getter and raw twin are not ported) or a row that does not read.
pub fn serialize_action(row: &Value) -> Option<Obj> {
    if !row.get("amount")?.is_null() || !row.get("raw_amount")?.is_null() {
        return None;
    }
    pick(row, &ACTION_KEYS)
}

fn serialize_actions(rows: &[Value]) -> Option<Vec<Value>> {
    rows.iter()
        .map(|r| serialize_action(r).map(Value::Object))
        .collect()
}

/// A change as the module answers it after creating or loading it in full: every column in
/// definition order, then its actions.
pub fn serialize_full(change: &Change, actions: &[Value]) -> Option<Obj> {
    let mut out = pick(&change.row, &CHANGE_KEYS)?;
    out.insert("actions".into(), Value::Array(serialize_actions(actions)?));
    Some(out)
}

/// A change as `query.graph` answers it with the admin route's default fields: [`GRAPH_KEYS`],
/// then `actions` in full.
pub fn serialize_graph(change: &Change, actions: &[Value]) -> Option<Obj> {
    let mut out = pick(&change.row, &GRAPH_KEYS)?;
    out.insert("actions".into(), Value::Array(serialize_actions(actions)?));
    Some(out)
}

/// The actions as a workflow's `actions.*` query hands them to an event.
pub fn actions_for_event(actions: &[Value]) -> Option<Value> {
    serialize_actions(actions).map(Value::Array)
}

/// What a new change holds (`createOrderChange` input).
pub struct NewChange<'a> {
    pub order_id: &'a str,
    pub change_type: &'a str,
    pub description: Option<&'a str>,
    pub internal_note: Option<&'a str>,
    pub created_by: Option<&'a str>,
}

/// `createOrderChange_`: the change at the order's version plus one, `pending`. The caller has
/// checked that the order exists and has no active change. Returns the stored row.
pub async fn create(
    tx: &mut Transaction<'_, Postgres>,
    new: &NewChange<'_>,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Change>, sqlx::Error> {
    let id = new_id("ordch");
    let row: Option<Value> = sqlx::query_scalar(
        "insert into order_change (id, order_id, version, change_type, description, \
           internal_note, created_by, created_at, updated_at) \
         select $1, o.id, o.version + 1, $3, $4, $5, $6, $7, $7 from \"order\" o \
           where o.id = $2 and o.deleted_at is null \
         returning to_jsonb(order_change)",
    )
    .bind(&id)
    .bind(new.order_id)
    .bind(new.change_type)
    .bind(new.description)
    .bind(new.internal_note)
    .bind(new.created_by)
    .bind(at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.and_then(Change::of))
}

/// What a new action holds (`addOrderAction` input). `order_id` and `version` come from the
/// change, as `addOrderAction_` takes them.
pub struct NewAction<'a> {
    pub change: &'a Change,
    pub action: &'a str,
    pub details: Value,
    pub internal_note: Option<&'a str>,
}

/// `addOrderAction_`: one action row (`ordering` from its sequence). Returns its id.
pub async fn add_action(
    tx: &mut Transaction<'_, Postgres>,
    new: &NewAction<'_>,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<String, sqlx::Error> {
    let id = new_id("ordchact");
    sqlx::query(
        "insert into order_change_action (id, order_id, version, order_change_id, action, \
           details, internal_note, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(&id)
    .bind(&new.change.order_id)
    .bind(new.change.version)
    .bind(&new.change.id)
    .bind(new.action)
    .bind(&new.details)
    .bind(new.internal_note)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// An action a claim, exchange or return workflow writes (`createOrderChangeActionsWorkflow`):
/// the change's `order_id` and `version`, the owner's key, the return's for a return item of a
/// claim or exchange, and the `reference` the workflow names.
pub struct OwnedAction<'a> {
    pub change: &'a Change,
    pub owner: (Owner, &'a str),
    /// `return_id` of a claim's or exchange's `RETURN_ITEM`.
    pub return_id: Option<&'a str>,
    /// `reference`, `reference_id` (`order_claim` and the claim's id for a `WRITE_OFF_ITEM`).
    pub reference: (&'a str, &'a str),
    pub action: &'a str,
    pub details: Value,
    pub internal_note: Option<&'a str>,
}

impl OwnedAction<'_> {
    fn keys(&self) -> [Option<&str>; 3] {
        let (owner, id) = self.owner;
        let mut keys = [self.return_id, None, None];
        match owner {
            Owner::Return => keys[0] = Some(id),
            Owner::Claim => keys[1] = Some(id),
            Owner::Exchange => keys[2] = Some(id),
        }
        keys
    }

    /// The row as the preview reads it, before it is written (no id, `ordering` or dates: the
    /// preview checks the action's `validate` and the answer it would build).
    pub fn pending(&self) -> Value {
        let [return_id, claim_id, exchange_id] = self.keys();
        json!({
            "id": "", "order_id": self.change.order_id, "return_id": return_id,
            "claim_id": claim_id, "exchange_id": exchange_id, "ordering": 0,
            "version": self.change.version, "reference": self.reference.0,
            "reference_id": self.reference.1, "action": self.action, "details": self.details,
            "internal_note": self.internal_note, "applied": false,
            "order_change_id": self.change.id, "raw_amount": null, "created_at": null,
            "updated_at": null, "deleted_at": null, "amount": null,
        })
    }
}

/// `addOrderAction_` of an [`OwnedAction`] (`ordering` from its sequence). Returns its id.
pub async fn add_owned_action(
    tx: &mut Transaction<'_, Postgres>,
    new: &OwnedAction<'_>,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<String, sqlx::Error> {
    let id = new_id("ordchact");
    let [return_id, claim_id, exchange_id] = new.keys();
    sqlx::query(
        "insert into order_change_action (id, order_id, return_id, claim_id, exchange_id, \
           version, order_change_id, reference, reference_id, action, details, internal_note, \
           created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $13)",
    )
    .bind(&id)
    .bind(&new.change.order_id)
    .bind(return_id)
    .bind(claim_id)
    .bind(exchange_id)
    .bind(new.change.version)
    .bind(&new.change.id)
    .bind(new.reference.0)
    .bind(new.reference.1)
    .bind(new.action)
    .bind(&new.details)
    .bind(new.internal_note)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// `softDeleteOrderChanges` of a change with no live action (the cascade to actions is left to
/// Medusa).
pub async fn soft_delete(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query("update order_change set deleted_at = $2, updated_at = $2 where id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// What `POST /admin/claims`, `/admin/exchanges` and `/admin/returns` begin: the owner row
/// (`createOrderClaimsStep`, `createOrderExchangesStep`, `createReturnsStep`) and its change
/// (`createOrderChangeStep`), from the route's body and the user's id.
pub struct Begin<'a> {
    pub order_id: &'a str,
    pub owner: Owner,
    /// The claim's `type` (`refund`, `replace`).
    pub claim_type: Option<&'a str>,
    /// The return's `location_id`.
    pub location_id: Option<&'a str>,
    pub metadata: Option<&'a Value>,
    pub created_by: &'a str,
    pub description: Option<&'a str>,
    pub internal_note: Option<&'a str>,
}

impl Owner {
    /// The owner's id prefix, and the change's `change_type`.
    fn begun(self) -> (&'static str, &'static str) {
        match self {
            Owner::Return => ("return", "return_request"),
            Owner::Claim => ("claim", "claim"),
            Owner::Exchange => ("oexc", "exchange"),
        }
    }

    /// The module event of the owner's row (`order.order-claim.created`).
    pub fn created_event(self) -> (&'static str, (&'static str, &'static str)) {
        match self {
            Owner::Return => ("order.return.created", ("order", "return")),
            Owner::Claim => ("order.order-claim.created", ("order", "order_claim")),
            Owner::Exchange => ("order.order-exchange.created", ("order", "order_exchange")),
        }
    }
}

/// `createOrderRelatedEntity_` then `createOrderChange_`: the owner row at the order's version
/// (`display_id` from its sequence, `created_by` the user), then the change at the order's
/// version plus one, `pending`, with the owner's key and the change type of [`Owner::begun`].
/// The caller has checked that the order exists and has no active change (Medusa refuses that
/// only after the owner row was written). Returns the owner's id and the change.
pub async fn begin(
    tx: &mut Transaction<'_, Postgres>,
    new: &Begin<'_>,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<Option<(String, Change)>, sqlx::Error> {
    let (prefix, change_type) = new.owner.begun();
    let owner_id = new_id(prefix);
    let metadata = new.metadata.filter(|m| !m.is_null()).cloned();
    let inserted = match new.owner {
        Owner::Claim => sqlx::query(
            "insert into order_claim (id, order_id, order_version, type, metadata, created_by, \
               created_at, updated_at) \
             select $1, o.id, o.version, $3::order_claim_type_enum, $4, $5, $6, $6 \
             from \"order\" o where o.id = $2 and o.deleted_at is null",
        )
        .bind(&owner_id)
        .bind(new.order_id)
        .bind(new.claim_type)
        .bind(metadata)
        .bind(new.created_by)
        .bind(at),
        Owner::Exchange => sqlx::query(
            "insert into order_exchange (id, order_id, order_version, metadata, created_by, \
               created_at, updated_at) \
             select $1, o.id, o.version, $3, $4, $5, $5 \
             from \"order\" o where o.id = $2 and o.deleted_at is null",
        )
        .bind(&owner_id)
        .bind(new.order_id)
        .bind(metadata)
        .bind(new.created_by)
        .bind(at),
        Owner::Return => sqlx::query(
            "insert into \"return\" (id, order_id, order_version, location_id, metadata, \
               created_by, created_at, updated_at) \
             select $1, o.id, o.version, $3, $4, $5, $6, $6 \
             from \"order\" o where o.id = $2 and o.deleted_at is null",
        )
        .bind(&owner_id)
        .bind(new.order_id)
        .bind(new.location_id)
        .bind(metadata)
        .bind(new.created_by)
        .bind(at),
    }
    .execute(&mut **tx)
    .await?;
    if inserted.rows_affected() != 1 {
        return Ok(None);
    }
    let row: Option<Value> = sqlx::query_scalar(&format!(
        "insert into order_change (id, order_id, version, change_type, {}, description, \
           internal_note, created_by, created_at, updated_at) \
         select $1, o.id, o.version + 1, $3, $4, $5, $6, $7, $8, $8 from \"order\" o \
           where o.id = $2 and o.deleted_at is null \
         returning to_jsonb(order_change)",
        new.owner.column()
    ))
    .bind(new_id("ordch"))
    .bind(new.order_id)
    .bind(change_type)
    .bind(&owner_id)
    .bind(new.description)
    .bind(new.internal_note)
    .bind(new.created_by)
    .bind(at)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row.and_then(Change::of).map(|change| (owner_id, change)))
}

/// What [`begin_answered`] did.
pub enum Begun {
    /// Nothing written: the request goes to Medusa.
    Forward,
    /// Written and published: the owner's id, and the order as [`retrieve_order`] reads it now
    /// (`None` should it decline after all: the route answers Medusa's 500).
    Done(String, Option<Obj>),
    /// Medusa's refusal of an order with an active change, its side effect reproduced.
    Refused(axum::response::Response),
}

/// The success of `beginClaimOrderWorkflow`, `beginExchangeOrderWorkflow` and
/// `beginReturnOrderWorkflow` past their refusals (checked by the caller): the rows of [`begin`]
/// in one transaction, the events (the owner's `created`, then `order.order-change.created`, in
/// one group), then the order the route answers with. Forwarded before writing when
/// [`retrieve_order`] would decline.
///
/// An order with an active change: the owner row is created (`display_id` from its sequence),
/// then `createOrderChange_` throws `400 Order (<id>) already has an existing active order
/// change` and the compensation deletes the row (lab and recorded cases `zzzzzzzzz-order-core`:
/// no row, no event). What stays is the sequence value spent, reproduced with `nextval`.
pub async fn begin_answered(state: &Shared, new: &Begin<'_>) -> Result<Begun, sqlx::Error> {
    let Some(events) = state.events.as_ref() else {
        return Ok(Begun::Forward);
    };
    let db = &state.db;
    if let Some(answer) = begin_refused(db, new).await? {
        return Ok(Begun::Refused(answer));
    }
    if order_parts(db, new.order_id).await?.is_none() {
        return Ok(Begun::Forward);
    }
    let mut tx = db.begin().await?;
    let Some((owner_id, change)) = begin(&mut tx, new, crate::admin::writes::now()).await? else {
        tx.rollback().await?;
        return Ok(Begun::Forward);
    };
    tx.commit().await?;
    let mut group = Group::default();
    let (name, model) = new.owner.created_event();
    group.module(name, model, "created", &owner_id);
    group.module("order.order-change.created", CHANGE_EVENT, "created", &change.id);
    if let Err(e) = events.emit(group.events).await {
        eprintln!("rustdusa: {owner_id} begun, but its events were not published: {e}");
    }
    let order = retrieve_order(db, new.order_id).await?;
    Ok(Begun::Done(owner_id, order))
}

/// The refusal of [`begin_answered`] for an order with an active change, the owner's
/// `display_id` sequence value spent as Medusa spends it; `None` when the order has none. It
/// answers whatever the route's `fields` (a refusal does not read them).
pub async fn begin_refused(
    db: &PgPool,
    new: &Begin<'_>,
) -> Result<Option<axum::response::Response>, sqlx::Error> {
    if active_changes(db, new.order_id).await?.is_empty() {
        return Ok(None);
    }
    let sequence = match new.owner {
        Owner::Claim => "order_claim_display_id_seq",
        Owner::Exchange => "order_exchange_display_id_seq",
        Owner::Return => "return_display_id_seq",
    };
    sqlx::query(&format!("select nextval('{sequence}')"))
        .execute(db)
        .await?;
    Ok(Some(crate::admin::writes::error(
        400,
        "invalid_data",
        format!(
            "Order ({}) already has an existing active order change",
            new.order_id
        ),
    )))
}

/// Whether a write's query string leaves its refusals as they are: none, or `fields` alone with
/// plain field names, which the route's query schema accepts (`validateAndTransformQuery` runs
/// before the route) and `prepareRetrieveQuery` takes as they are (no `allowed` list on these
/// routes' configs). Such a query only shapes a success answer, which the routes answer only
/// without one.
pub fn refusal_query(query: Option<&str>, schema: &'static crate::validation::Object) -> bool {
    let Some(q) = query.filter(|q| !q.is_empty()) else {
        return true;
    };
    let Some(fields) = q.strip_prefix("fields=") else {
        return false;
    };
    let plain = !fields.is_empty()
        && fields.split(',').all(|f| {
            !f.is_empty() && f.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
    plain
        && matches!(
            crate::validation::check_query(Some(q), schema),
            crate::validation::Outcome::Valid
        )
}

/// Whether a write request carries a query string.
pub fn has_query(parts: &axum::http::request::Parts) -> bool {
    parts.uri.query().is_some_and(|q| !q.is_empty())
}

/// The answer of a begun claim, exchange or return: `{ order, <key> }`, or Medusa's 500 when a
/// reader declined after the rows were written.
pub fn begun_answer(
    order: Option<Obj>,
    owner: Option<Value>,
    key: &str,
    id: &str,
) -> axum::response::Response {
    let answer = order.zip(owner).and_then(|(order, owner)| {
        let mut out = Map::new();
        out.insert("order".into(), Value::Object(order));
        out.insert(key.to_owned(), owner);
        crate::store::reply(axum::http::StatusCode::OK, Value::Object(out))
    });
    answer.unwrap_or_else(|| {
        eprintln!("rustdusa: {key} {id} begun, but its answer was declined");
        crate::admin::writes::error(500, "unknown_error", "An unknown error occurred.".into())
    })
}

/// The events of one workflow run, sharing its group id.
pub struct Group {
    id: String,
    pub events: Vec<Event>,
}

impl Default for Group {
    fn default() -> Self {
        Group {
            id: ulid::Ulid::new().to_string(),
            events: Vec::new(),
        }
    }
}

impl Group {
    /// A module's own event (`order.order-change.created`).
    pub fn module(&mut self, name: &'static str, (source, object): (&str, &str), action: &str, id: &str) {
        self.events.push(crate::store::payment_collections::module_event(
            name,
            id,
            (source, object, action),
            &self.id,
        ));
    }

    /// A link module's `attached` event for one link row (`LinkOrderPaymentCollection.attached`).
    pub fn link(&mut self, link: &crate::admin::writes::Link, id: &str) {
        let mut event = crate::store::payment_collections::module_event(
            link.attached,
            "",
            (link.source, link.object, "attached"),
            &self.id,
        );
        event.data = json!({ "id": id });
        self.events.push(event);
    }

    /// A workflow's `emitEventStep` with its data (`order-edit.requested`).
    pub fn workflow(&mut self, name: &'static str, data: Value) {
        self.events.push(Event {
            name,
            data,
            metadata: [("eventGroupId".to_owned(), Value::String(self.id.clone()))]
                .into_iter()
                .collect(),
            internal: false,
        });
    }
}

/// A raw big number object as Medusa writes one.
pub(crate) fn raw(value: &Dec) -> Option<Value> {
    Some(json!({ "value": value.to_raw()?, "precision": 20 }))
}

/// The number a `raw_` object holds.
pub(crate) fn raw_value(v: &Value) -> Option<Dec> {
    match v.get("value")? {
        Value::String(s) => Dec::parse(s),
        Value::Number(n) => Dec::parse(&n.to_string()),
        _ => None,
    }
}

/// A quantity the ported routes write into an action: a whole number from 1 up.
pub(crate) fn whole(v: &Value) -> Option<i64> {
    v.as_i64().filter(|q| (1..=1_000_000_000).contains(q))
}

/// The change types whose previews this module builds: an order edit (and a draft order's), a
/// return's request and receive, a claim, an exchange.
const PREVIEWED: [&str; 5] = ["edit", "return_request", "return_receive", "claim", "exchange"];

/// The change's live actions in `ordering`: `previewOrderChange` sorts what
/// `retrieveOrderChange` loads (in no order) by `ordering`, so the physical order does not
/// matter to a preview (it does to [`actions`], whose callers serialize the list as loaded).
pub async fn live_actions(db: &PgPool, change_id: &str) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "select to_jsonb(a) from order_change_action a where order_change_id = $1 \
         and deleted_at is null order by ordering",
    )
    .bind(change_id)
    .fetch_all(db)
    .await
}

/// An `ITEM_UPDATE` action this preview applies: details exactly `reference_id`, `quantity` and
/// `quantity_diff` (no price, no metadata, no adjustments).
fn simple_update(details: &Obj) -> Option<(&str, i64)> {
    if details.len() != 3 || !details.get("quantity_diff")?.is_i64() {
        return None;
    }
    Some((
        details.get("reference_id")?.as_str()?,
        whole(details.get("quantity")?)?,
    ))
}

/// The quantity fields of an order item row an action moves.
fn item_quantity(item: &Obj, field: &str) -> Option<Dec> {
    raw_value(item.get(&format!("raw_{field}"))?)
}

fn set_quantity(item: &mut Obj, field: &str, value: &Dec) -> Option<()> {
    item.insert(field.to_owned(), value.to_json()?);
    item.insert(format!("raw_{field}"), raw(value)?);
    Some(())
}

/// What an action's `operation` returned: a big number (written with its raw twin), or nothing,
/// which `processAction_` turns into the plain number `0` (no raw twin: `raw_amount` keeps the
/// row's `null`).
enum Amount {
    Big(Dec),
    Zero,
}

/// One action applied to the order item row it names (`calculateOrderChange` works on the
/// formatted order, whose items carry the row as `detail`; changing the row and formatting
/// again gives the same item), after its `validate`. Returns the item's index and the action's
/// amount. `None` when `validate` would throw, or for an action type, a detail or an action row
/// not ported (applied, with an amount, of another version).
///
/// Ported: `ITEM_UPDATE` (a whole quantity, see [`simple_update`]), `RETURN_ITEM`,
/// `RECEIVE_RETURN_ITEM`, `RECEIVE_DAMAGED_RETURN_ITEM` and `WRITE_OFF_ITEM`
/// (`order/dist/utils/actions/*.js`).
fn apply(action: &Value, version: i32, items: &mut [Value]) -> Option<(usize, Amount)> {
    if action.get("applied")?.as_bool()?
        || !action.get("amount")?.is_null()
        || action.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let kind = action.get("action")?.as_str()?;
    let details = action.get("details")?.as_object()?;
    let (reference, q) = if kind == "ITEM_UPDATE" {
        simple_update(details)?
    } else {
        (
            details.get("reference_id")?.as_str()?,
            whole(details.get("quantity")?)?,
        )
    };
    let q = Dec::from(q);
    let index = items
        .iter()
        .position(|i| i.get("item_id").and_then(Value::as_str) == Some(reference))?;
    let item = items.get_mut(index)?.as_object_mut()?;
    // `existing.unit_price`: the formatted item's price (the order item's own, else the line
    // item's).
    let line = item.get("item")?.as_object()?;
    let unit_price = match item.get("raw_unit_price")? {
        Value::Null => raw_value(line.get("raw_unit_price")?)?,
        own => raw_value(own)?,
    };
    let requested = item_quantity(item, "return_requested_quantity")?;
    let amount = match kind {
        "ITEM_UPDATE" => {
            // `validate`: no lower than what was fulfilled.
            if !item_quantity(item, "fulfilled_quantity")?.le(&q) {
                return None;
            }
            let current = item_quantity(item, "quantity")?;
            set_quantity(item, "quantity", &q)?;
            Amount::Big(unit_price.mul(&q.sub(&current)))
        }
        "RETURN_ITEM" => {
            let available = item_quantity(item, "fulfilled_quantity")?.sub(
                &requested
                    .add(&item_quantity(item, "return_received_quantity")?)
                    .add(&item_quantity(item, "return_dismissed_quantity")?),
            );
            if !q.le(&available) {
                return None;
            }
            set_quantity(item, "return_requested_quantity", &requested.add(&q))?;
            Amount::Big(unit_price.mul(&q))
        }
        "RECEIVE_RETURN_ITEM" => {
            if !q.le(&requested) {
                return None;
            }
            let received = item_quantity(item, "return_received_quantity")?;
            set_quantity(item, "return_received_quantity", &received.add(&q))?;
            set_quantity(item, "return_requested_quantity", &requested.sub(&q))?;
            Amount::Big(unit_price.mul(&q))
        }
        "RECEIVE_DAMAGED_RETURN_ITEM" => {
            if !q.le(&requested) {
                return None;
            }
            let dismissed = item_quantity(item, "return_dismissed_quantity")?;
            let written_off = item_quantity(item, "written_off_quantity")?;
            set_quantity(item, "return_dismissed_quantity", &dismissed.add(&q))?;
            set_quantity(item, "return_requested_quantity", &requested.sub(&q))?;
            set_quantity(item, "written_off_quantity", &written_off.add(&q))?;
            Amount::Big(unit_price.mul(&q))
        }
        "WRITE_OFF_ITEM" => {
            // `validate`: no more than the item's quantity less what was written off.
            let written_off = item_quantity(item, "written_off_quantity")?;
            if !q.le(&item_quantity(item, "quantity")?.sub(&written_off)) {
                return None;
            }
            set_quantity(item, "written_off_quantity", &written_off.add(&q))?;
            Amount::Zero
        }
        _ => return None,
    };
    Some((index, amount))
}

/// Whether the order's active change can be previewed here, for the order edit routes: one
/// active `edit` change, holding only actions [`apply`] takes, on an order the preview builds.
/// Checked before a route writes an action, so that the preview it answers with is one this
/// module builds.
pub async fn previewable(db: &PgPool, order_id: &str) -> Result<Option<Change>, sqlx::Error> {
    let Some(change) = active(db, order_id).await? else {
        return Ok(None);
    };
    if change.change_type.as_deref() != Some("edit") {
        return Ok(None);
    }
    let actions = live_actions(db, &change.id).await?;
    let built = preview_with(db, order_id, &change, &actions).await?;
    Ok(built.map(|_| change))
}

/// `previewOrderChange(order_id)`: the order as `retrieveOrder` reads it (`id`, `version`,
/// `email`, `summary`, items, shipping methods, transactions, credit lines, totals) with its
/// active change set as `order_change` (the entity, embedding the order it loaded), the change's
/// actions applied by `calculateOrderChange` (each item gets the actions that touched it, with
/// their computed `amount`), the totals worked out again by `decorateCartTotals` and the summary
/// replaced by `getSummaryFromOrder`.
///
/// `None` for an order with no active change or several (with none it is the plain order,
/// [`crate::store::orders::preview`]), or a change or order [`preview_with`] does not build.
pub async fn preview(db: &PgPool, order_id: &str) -> Result<Option<Obj>, sqlx::Error> {
    let Some(change) = active(db, order_id).await? else {
        return Ok(None);
    };
    let actions = live_actions(db, &change.id).await?;
    preview_with(db, order_id, &change, &actions).await
}

/// [`preview`] with the active change `change` and its live actions given, in `ordering`
/// (rows not written yet appended, or an update or removal not written yet applied: a route
/// checks what it will answer before it writes). `None` for a change type not in
/// [`PREVIEWED`], promotions carried over or on the order, an action [`apply`] does not take or
/// whose `validate` would throw, shipping methods of a return, claim or exchange, or an order
/// the order reader of [`crate::store::orders`] declines (tax lines, adjustments, credit lines,
/// transactions; items and shipping methods not in id order).
pub async fn preview_with(
    db: &PgPool,
    order_id: &str,
    change: &Change,
    actions: &[Value],
) -> Result<Option<Obj>, sqlx::Error> {
    if change.carry_over_promotions == Some(true)
        || !change
            .change_type
            .as_deref()
            .is_some_and(|t| PREVIEWED.contains(&t))
    {
        return Ok(None);
    }
    let promotions: i64 = sqlx::query_scalar(
        "select count(*) from order_promotion where order_id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_one(db)
    .await?;
    if promotions > 0 {
        return Ok(None);
    }
    let Some(row) = orders::order_row(db, order_id).await? else {
        return Ok(None);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    let Some(raw_order) = orders::raw_order(db, &row).await? else {
        return Ok(None);
    };
    Ok(build_preview(change, raw_order, actions, digits))
}

fn build_preview(
    change: &Change,
    raw_order: Obj,
    actions: &[Value],
    digits: Option<u32>,
) -> Option<Obj> {
    // The embedded order: the entity as loaded, before `formatOrder`.
    let mut embedded = raw_order.clone();
    embedded.shift_remove("currency_code");
    for method in embedded.get("shipping_methods")?.as_array()? {
        for key in ["return_id", "exchange_id", "claim_id"] {
            if !method.get(key)?.is_null() {
                return None;
            }
        }
    }
    // `summary.original_order_total`: the order's total before the actions.
    let original = format_order(raw_order.clone(), true, digits)?;
    let original_total = raw_value(original.get("raw_total")?)?;
    // `formatOrder` sets the order's `summary` to the summary row's `totals` object itself, and
    // `decorateCartTotals` then rewrites its `pending_difference` (total minus the requested
    // returns minus the transactions): the embedded entity shares that object, so it shows the
    // value worked out again, not the stored one (seen on Medusa 2.23.1 once a return was
    // requested).
    let summary = original.get("summary")?;
    let pending = summary.get("pending_difference")?.clone();
    let raw_pending = summary.get("raw_pending_difference")?.clone();
    let totals = embedded
        .get_mut("summary")?
        .as_array_mut()?
        .first_mut()?
        .get_mut("totals")?
        .as_object_mut()?;
    totals.insert("pending_difference".into(), pending);
    if totals.contains_key("raw_pending_difference") {
        totals.insert("raw_pending_difference".into(), raw_pending);
    }
    let mut order_change = pick(&change.row, &ACTIVE_KEYS)?;
    order_change.insert("order".into(), Value::Object(embedded));

    // `calculateOrderChange` on the order item rows; the totals come from formatting again.
    let mut calc = raw_order;
    let items = calc.get_mut("items")?.as_array_mut()?;
    let mut touched: Vec<Vec<Value>> = vec![Vec::new(); items.len()];
    for action in actions {
        let (index, amount) = apply(action, change.version, items)?;
        let mut serialized = pick(action, &ACTION_KEYS)?;
        match amount {
            Amount::Big(amount) => {
                serialized.insert("raw_amount".into(), raw(&amount)?);
                serialized.insert("amount".into(), amount.to_json()?);
            }
            Amount::Zero => {
                serialized.insert("amount".into(), json!(0));
            }
        }
        touched[index].push(Value::Object(serialized));
    }

    let mut out = format_order(calc, true, digits)?;
    out.shift_remove("currency_code");
    let total = raw_value(out.get("raw_total")?)?;
    // `getSummaryFromOrder` with no transaction and no credit line.
    let zero = Dec::zero();
    let figures = [
        ("transaction_total", &zero),
        ("original_order_total", &original_total),
        ("current_order_total", &total),
        ("pending_difference", &total),
        ("paid_total", &zero),
        ("refunded_total", &zero),
        ("credit_line_total", &zero),
        ("accounting_total", &total),
    ];
    let mut summary = Map::new();
    for (name, value) in figures {
        summary.insert(name.to_owned(), value.to_json()?);
    }
    for (name, value) in figures {
        summary.insert(format!("raw_{name}"), raw(value)?);
    }
    if !out.contains_key("summary") {
        return None;
    }
    out.insert("summary".into(), Value::Object(summary));
    let at = out.keys().position(|k| k == "total")?;
    out.shift_insert(at, "order_change".into(), Value::Object(order_change));
    let items = out.get_mut("items")?.as_array_mut()?;
    for (item, list) in items.iter_mut().zip(touched) {
        if !list.is_empty() {
            item.as_object_mut()?
                .insert("actions".into(), Value::Array(list));
        }
    }
    Some(out)
}

/// The order's columns as the module's `retrieveOrder` with no config serializes them, in the
/// model's definition order (the addresses as their `{ id }` reference).
const ORDER_COLUMNS: [&str; 22] = [
    "id",
    "display_id",
    "custom_display_id",
    "region_id",
    "customer_id",
    "version",
    "sales_channel_id",
    "status",
    "is_draft_order",
    "email",
    "currency_code",
    "locale",
    "no_notification",
    "metadata",
    "canceled_at",
    "shipping_address",
    "billing_address",
    "created_at",
    "updated_at",
    "deleted_at",
    "shipping_address_id",
    "billing_address_id",
];

/// [`retrieve_order`] without its active change: the columns, items, shipping methods and credit
/// lines, and apart the totals. `None` for an order the order reader declines (see
/// [`preview_with`]) or without both addresses.
async fn order_parts(db: &PgPool, order_id: &str) -> Result<Option<(Obj, Obj)>, sqlx::Error> {
    let Some(row) = orders::order_row(db, order_id).await? else {
        return Ok(None);
    };
    let digits = row
        .get::<Option<i32>, _>("digits")
        .and_then(|d| u32::try_from(d).ok());
    let Some(raw_order) = orders::raw_order(db, &row).await? else {
        return Ok(None);
    };
    let Some(mut formatted) = format_order(raw_order, true, digits) else {
        return Ok(None);
    };
    let columns: Option<Value> = sqlx::query_scalar(
        "select to_jsonb(o) from \"order\" o where id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?;
    let Some(Value::Object(columns)) = columns else {
        return Ok(None);
    };
    let mut out = Map::new();
    for key in ORDER_COLUMNS {
        let value = match key {
            "shipping_address" | "billing_address" => match columns.get(&format!("{key}_id")) {
                Some(Value::String(id)) => json!({ "id": id }),
                _ => return Ok(None),
            },
            "canceled_at" | "created_at" | "updated_at" | "deleted_at" => {
                match columns.get(key).and_then(iso) {
                    Some(v) => v,
                    None => return Ok(None),
                }
            }
            _ => match columns.get(key) {
                Some(v) => v.clone(),
                None => return Ok(None),
            },
        };
        out.insert(key.to_owned(), value);
    }
    for key in ["items", "shipping_methods", "credit_lines"] {
        let Some(v) = formatted.shift_remove(key) else {
            return Ok(None);
        };
        out.insert(key.to_owned(), v);
    }
    // The totals `decorateCartTotals` wrote, in its order, after everything loaded.
    let Some(at) = formatted.keys().position(|k| k == "total") else {
        return Ok(None);
    };
    let totals: Obj = formatted.into_iter().skip(at).collect();
    Ok(Some((out, totals)))
}

/// `orderModuleService.retrieveOrder(id)` with no config, as the routes that begin a claim, an
/// exchange or a return answer it (`order`): every column of the order, the formatted items,
/// shipping methods and credit lines, the active change (`getActiveOrderChange_` without
/// actions, its `order` the `{ id }` reference), then the order's totals. No summary and no
/// transactions (not loaded).
///
/// `None` for an order [`order_parts`] declines, or without exactly one active change (none: the
/// key would be left out, not checked; several: Medusa takes whichever Postgres returns first).
pub async fn retrieve_order(db: &PgPool, order_id: &str) -> Result<Option<Obj>, sqlx::Error> {
    let Some(change) = active(db, order_id).await? else {
        return Ok(None);
    };
    let Some((mut out, totals)) = order_parts(db, order_id).await? else {
        return Ok(None);
    };
    let Some(mut order_change) = pick(&change.row, &ACTIVE_KEYS) else {
        return Ok(None);
    };
    order_change.insert("order".into(), json!({ "id": order_id }));
    out.insert("order_change".into(), Value::Object(order_change));
    out.extend(totals);
    Ok(Some(out))
}

/// The order columns the order edit workflows check (`fieldsToRefreshOrderEdit`): its status,
/// `canceled_at` and version. `None` when the order is missing or deleted.
pub struct OrderState {
    pub status: String,
    pub canceled: bool,
    pub version: i32,
}

pub async fn order_state(db: &PgPool, order_id: &str) -> Result<Option<OrderState>, sqlx::Error> {
    let row = sqlx::query(
        "select status::text as status, canceled_at is not null as canceled, version \
         from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|r| OrderState {
        status: r.get("status"),
        canceled: r.get("canceled"),
        version: r.get("version"),
    }))
}

// ---------------------------------------------------------------------------------------------
// Inbound items of a claim or an exchange without a return

/// One inbound item this port writes: a whole quantity and an optional note (no reason, no
/// description, no metadata).
pub struct InboundItem {
    pub id: String,
    pub quantity: i64,
    pub internal_note: Option<String>,
}

/// The items of an inbound items body (`{ items }` only, no `location_id`) this port writes.
pub fn inbound_items_of(body: &Obj) -> Option<Vec<InboundItem>> {
    if body.len() != 1 {
        return None;
    }
    let mut out = Vec::new();
    for item in body.get("items")?.as_array()? {
        let item = item.as_object()?;
        if item
            .keys()
            .any(|k| !matches!(k.as_str(), "id" | "quantity" | "internal_note"))
        {
            return None;
        }
        let id = item.get("id")?.as_str()?;
        let internal_note = match item.get("internal_note") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return None,
        };
        out.push(InboundItem {
            id: id.to_owned(),
            quantity: whole(item.get("quantity")?)?,
            internal_note,
        });
    }
    (!out.is_empty()).then_some(out)
}

/// `orderClaimRequestItemReturnWorkflow` / `orderExchangeRequestItemReturnWorkflow` for an owner
/// with no return yet, past the guard (the caller found the owner, checked the order, the owner
/// and its active change `change`, the order's only one): the return created
/// (`createReturnsStep`: the owner's key, `location_id` the first location level of the first
/// item's variant's inventory, `order_version` the order's, no `created_by`), the change's and
/// the owner's `return_id` set, one `RETURN_ITEM` per item (`reference` `return`, details
/// `reference_id`, `quantity`), and the events `order.return.created`,
/// `order.order-change.updated`, the owner's `updated`, `order.order-change-action.created` each.
/// With no shipping method on the change the refresh of the shipping changes nothing.
///
/// Returns the return's id once written; `None` (nothing written) when Medusa would refuse after
/// writing (items not in the order, an item not stocked at the location, actions that would not
/// validate), when the location is not certain (several location levels, read with no
/// `ORDER BY`), when the change holds a shipping method, or when the preview would decline.
pub async fn request_inbound(
    state: &Shared,
    owner: (Owner, &str),
    change: &Change,
    items: &[InboundItem],
) -> Result<Option<String>, sqlx::Error> {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    let db = &state.db;
    let order_id = change.order_id.as_str();
    let mut actions = live_actions(db, &change.id).await?;
    if actions
        .iter()
        .any(|a| a.get("action").and_then(Value::as_str) == Some("SHIPPING_ADD"))
    {
        return Ok(None);
    }
    // `throwIfItemsDoesNotExistsInOrder`: every item a line item of the order's version.
    let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    let known: i64 = sqlx::query_scalar(
        "select count(distinct i.item_id) from order_item i join \"order\" o on o.id = i.order_id \
           and o.version = i.version \
         where i.order_id = $1 and i.item_id = any($2) and i.deleted_at is null",
    )
    .bind(order_id)
    .bind(&ids)
    .fetch_one(db)
    .await?;
    let mut distinct = ids.clone();
    distinct.sort();
    distinct.dedup();
    if usize::try_from(known).ok() != Some(distinct.len()) {
        return Ok(None);
    }
    // The location: the first item's variant's inventory levels (one, or none at all).
    let levels: Vec<String> = sqlx::query_scalar(
        "select l.location_id from order_line_item li \
         join product_variant_inventory_item vi on vi.variant_id = li.variant_id \
           and vi.deleted_at is null \
         join inventory_level l on l.inventory_item_id = vi.inventory_item_id \
           and l.deleted_at is null \
         where li.id = $1",
    )
    .bind(&items[0].id)
    .fetch_all(db)
    .await?;
    let location = match levels.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        _ => return Ok(None),
    };
    // `throwIfManagedItemsNotStockedAtReturnLocation`.
    if let Some(location) = &location {
        let unstocked: i64 = sqlx::query_scalar(
            "select count(*) from order_line_item li \
             join product_variant v on v.id = li.variant_id and v.manage_inventory \
             where li.id = any($1) and not exists ( \
               select 1 from product_variant_inventory_item vi \
               join inventory_level l on l.inventory_item_id = vi.inventory_item_id \
                 and l.deleted_at is null and l.location_id = $2 \
               where vi.variant_id = v.id and vi.deleted_at is null)",
        )
        .bind(&ids)
        .bind(location)
        .fetch_one(db)
        .await?;
        if unstocked > 0 {
            return Ok(None);
        }
    }
    let return_id = new_id("return");
    let details = |item: &InboundItem| json!({ "reference_id": item.id, "quantity": item.quantity });
    let new: Vec<OwnedAction> = items
        .iter()
        .map(|item| OwnedAction {
            change,
            owner,
            return_id: Some(&return_id),
            reference: ("return", &return_id),
            action: "RETURN_ITEM",
            details: details(item),
            internal_note: item.internal_note.as_deref(),
        })
        .collect();
    actions.extend(new.iter().map(OwnedAction::pending));
    let mut with_return = change.clone();
    if let Some(row) = with_return.row.as_object_mut() {
        row.insert("return_id".into(), json!(return_id));
    }
    if preview_with(db, order_id, &with_return, &actions)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let (owner_kind, owner_id) = owner;
    let (owner_table, owner_event, owner_model) = match owner_kind {
        Owner::Claim => ("order_claim", "order.order-claim.updated", "order_claim"),
        Owner::Exchange => ("order_exchange", "order.order-exchange.updated", "order_exchange"),
        Owner::Return => return Ok(None),
    };
    let at = crate::admin::writes::now();
    let mut tx = db.begin().await?;
    let created = sqlx::query(&format!(
        "insert into \"return\" (id, order_id, {}, order_version, location_id, created_at, \
           updated_at) \
         select $1, o.id, $3, o.version, $4, $5, $5 from \"order\" o \
         where o.id = $2 and o.deleted_at is null",
        owner_kind.column()
    ))
    .bind(&return_id)
    .bind(order_id)
    .bind(owner_id)
    .bind(&location)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let change_set = sqlx::query(
        "update order_change set return_id = $2, updated_at = $3 \
         where id = $1 and return_id is null and deleted_at is null",
    )
    .bind(&change.id)
    .bind(&return_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    let owner_set = sqlx::query(&format!(
        "update {owner_table} set return_id = $2, updated_at = $3 \
         where id = $1 and return_id is null and deleted_at is null"
    ))
    .bind(owner_id)
    .bind(&return_id)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if created.rows_affected() != 1 || change_set.rows_affected() != 1 || owner_set.rows_affected() != 1
    {
        tx.rollback().await?;
        return Ok(None);
    }
    let mut action_ids = Vec::new();
    for action in &new {
        action_ids.push(add_owned_action(&mut tx, action, at).await?);
    }
    tx.commit().await?;
    let mut group = Group::default();
    group.module("order.return.created", ("order", "return"), "created", &return_id);
    group.module("order.order-change.updated", CHANGE_EVENT, "updated", &change.id);
    group.module(owner_event, ("order", owner_model), "updated", owner_id);
    for id in &action_ids {
        group.module("order.order-change-action.created", ACTION_EVENT, "created", id);
    }
    if let Err(e) = events.emit(group.events).await {
        eprintln!("rustdusa: return {return_id} requested, but its events were not published: {e}");
    }
    Ok(Some(return_id))
}

// ---------------------------------------------------------------------------------------------
// New order versions

// `createOrderChange_` + `confirmOrderChange_` → `applyChangesToOrder` for actions that change no
// total (fulfill, ship, deliver, a fulfillment canceled; a transfer's confirmation copies the
// version with `versioned_with`): first written for `POST /admin/orders/:id/fulfillments`
// (`admin::fulfillments`), shared with `admin::order_rest`.

/// A whole quantity as Postgres prints a `numeric` Medusa wrote from a JavaScript number.
pub(crate) fn quantity(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with("00"))
        .then(|| text.parse().ok())
        .flatten()
}

/// A price as Medusa writes it (no trailing zeros): kept as its text.
pub(crate) fn plain_price(text: &str) -> bool {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && (int == "0" || !int.starts_with('0'))
        && (frac.is_empty() && !text.contains('.')
            || !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && !frac.ends_with('0'))
}

fn raw_text(text: &str) -> Value {
    json!({ "value": text, "precision": 20 })
}

/// An order item of the current version, with what the version copy and the fulfillment need.
pub(crate) struct Item {
    pub line_item_id: String,
    pub quantity: i64,
    pub fulfilled: i64,
    pub shipped: i64,
    pub delivered: i64,
    pub return_requested: i64,
    pub return_received: i64,
    pub return_dismissed: i64,
    pub written_off: i64,
    pub unit_price: String,
    pub metadata: Option<Value>,
    pub(crate) variant_id: Option<String>,
    pub(crate) product_id: Option<String>,
    pub(crate) title: String,
    pub(crate) variant_title: Option<String>,
    pub(crate) variant_sku: Option<String>,
    pub(crate) variant_barcode: Option<String>,
    pub(crate) requires_shipping: bool,
}

/// What a new order version is made from: the order's current items and shipping rows, and its
/// total (`T`), when the order holds nothing the copy here was not checked against.
pub(crate) struct Versioned {
    pub version: i32,
    pub items: Vec<Item>,
    pub(crate) shipping: Vec<sqlx::postgres::PgRow>,
    pub(crate) total: String,
}

/// The order's current version, for `applyChangesToOrder` with actions that change no total
/// (fulfill, ship, deliver). `None` for anything not checked.
pub(crate) async fn versioned(
    state: &Shared,
    order_id: &str,
    version: i32,
) -> Result<Option<Versioned>, sqlx::Error> {
    versioned_with(state, order_id, version, None).await
}

/// [`versioned`] for the confirmation of the order's one active change, `confirming`.
pub(crate) async fn versioned_with(
    state: &Shared,
    order_id: &str,
    version: i32,
    confirming: Option<&str>,
) -> Result<Option<Versioned>, sqlx::Error> {
    let db = &state.db;
    let blockers: i64 = sqlx::query_scalar(
        "select (select count(*) from order_transaction where order_id = $1 and deleted_at is null) \
           + (select count(*) from order_credit_line where order_id = $1 and deleted_at is null) \
           + (select count(*) from order_change where order_id = $1 and deleted_at is null \
                and status in ('pending', 'requested') and id is distinct from $3) \
           + (select count(*) from order_line_item_adjustment a join order_item i \
                on i.item_id = a.item_id where i.order_id = $1 and a.deleted_at is null) \
           + (select count(*) from order_shipping_method_adjustment a join order_shipping s \
                on s.shipping_method_id = a.shipping_method_id \
                where s.order_id = $1 and a.deleted_at is null) \
           + (select count(*) - 1 from order_summary where order_id = $1 and version = $2 \
                and deleted_at is null)",
    )
    .bind(order_id)
    .bind(version)
    .bind(confirming)
    .fetch_one(db)
    .await?;
    if blockers != 0 {
        return Ok(None);
    }
    let rows = sqlx::query(
        "select oi.item_id, oi.quantity::text as q, oi.fulfilled_quantity::text as f, \
           oi.shipped_quantity::text as s, oi.delivered_quantity::text as d, \
           oi.return_requested_quantity::text as rr, oi.return_received_quantity::text as rc, \
           oi.return_dismissed_quantity::text as rd, oi.written_off_quantity::text as wo, \
           oi.metadata, coalesce(oi.unit_price, li.unit_price)::text as unit_price, \
           oi.compare_at_unit_price is null and li.compare_at_unit_price is null as no_compare, \
           li.variant_id, li.product_id, li.title, li.variant_title, li.variant_sku, \
           li.variant_barcode, li.requires_shipping \
         from order_item oi join order_line_item li on li.id = oi.item_id and li.deleted_at is null \
         where oi.order_id = $1 and oi.version = $2 and oi.deleted_at is null order by oi.id",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for r in &rows {
        let q = |c: &str| quantity(&r.get::<String, _>(c));
        let (
            Some(quantity),
            Some(fulfilled),
            Some(shipped),
            Some(delivered),
            Some(rr),
            Some(rc),
            Some(rd),
            Some(wo),
        ) = (q("q"), q("f"), q("s"), q("d"), q("rr"), q("rc"), q("rd"), q("wo"))
        else {
            return Ok(None);
        };
        let unit_price: Option<String> = r.get("unit_price");
        let Some(unit_price) = unit_price.filter(|p| plain_price(p)) else {
            return Ok(None);
        };
        if quantity == 0 || !r.get::<bool, _>("no_compare") {
            return Ok(None);
        }
        items.push(Item {
            line_item_id: r.get("item_id"),
            quantity,
            fulfilled,
            shipped,
            delivered,
            return_requested: rr,
            return_received: rc,
            return_dismissed: rd,
            written_off: wo,
            unit_price,
            metadata: r
                .get::<Option<sqlx::types::Json<Value>>, _>("metadata")
                .map(|j| j.0),
            variant_id: r.get("variant_id"),
            product_id: r.get("product_id"),
            title: r.get("title"),
            variant_title: r.get("variant_title"),
            variant_sku: r.get("variant_sku"),
            variant_barcode: r.get("variant_barcode"),
            requires_shipping: r.get("requires_shipping"),
        });
    }
    let shipping = sqlx::query(
        "select shipping_method_id, created_at, updated_at, return_id, claim_id, exchange_id \
         from order_shipping where order_id = $1 and version = $2 and deleted_at is null \
         order by id",
    )
    .bind(order_id)
    .bind(version)
    .fetch_all(db)
    .await?;
    if shipping.iter().any(|s| {
        s.get::<Option<String>, _>("return_id").is_some()
            || s.get::<Option<String>, _>("claim_id").is_some()
            || s.get::<Option<String>, _>("exchange_id").is_some()
    }) {
        return Ok(None);
    }
    // The order's total, as the module computes it for the new summary.
    let node = Node {
        fields: vec!["total".to_owned()],
        children: Vec::new(),
    };
    let Some(shape) = Shape::of(&node, &orders::defaults(crate::admin::orders::RETRIEVE_CONFIG)) else {
        return Ok(None);
    };
    let Some(order) = orders::read(db, order_id, shape, Mode::Graph, true).await? else {
        return Ok(None);
    };
    let Some(total) = order.get("total").and_then(js_number) else {
        return Ok(None);
    };
    Ok(Some(Versioned {
        version,
        items,
        shipping,
        total,
    }))
}

/// A number as JavaScript prints it, for the ones Rust prints the same way: whole numbers and
/// decimals between 1e-6 and 1e15, not negative.
pub(crate) fn js_number(v: &Value) -> Option<String> {
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    let f = v.as_f64()?;
    (f.is_finite() && f >= 0.0 && (f == 0.0 || (1e-6..1e15).contains(&f)))
        .then(|| f.to_string())
        .filter(|s| !s.contains('e'))
}

/// Which quantity of an order item an action adds to.
#[derive(Clone, Copy)]
pub(crate) enum Counter {
    Fulfilled,
    Shipped,
    Delivered,
    /// A fulfillment canceled: its quantity taken off the fulfilled one.
    Unfulfilled,
}

/// `createOrderChange_` + `confirmOrderChange_` for actions that change no total: the change
/// (confirmed), its actions (applied), the order's items and shipping rows copied to the new
/// version with the action's quantities added, the new summary, the order's version. Returns the
/// change id and the action ids, for their events.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_new_version(
    tx: &mut Transaction<'_, Postgres>,
    order_id: &str,
    current: &Versioned,
    created_by: Option<&str>,
    (reference, reference_id): (&str, &str),
    (action, counter): (&str, Counter),
    changes: &[(String, i64, Value)],
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(String, Vec<String>), sqlx::Error> {
    let version = current.version + 1;
    let change_id = new_id("ordch");
    sqlx::query(
        "insert into order_change (id, order_id, version, status, created_by, confirmed_at, \
           created_at, updated_at) values ($1, $2, $3, 'confirmed', $4, $5, $5, $5)",
    )
    .bind(&change_id)
    .bind(order_id)
    .bind(version)
    .bind(created_by)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    let mut action_ids = Vec::new();
    for (line_item_id, _, quantity) in changes {
        let id = new_id("ordchact");
        sqlx::query(
            "insert into order_change_action (id, order_id, version, order_change_id, reference, \
               reference_id, action, details, applied, created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, true, $9, $9)",
        )
        .bind(&id)
        .bind(order_id)
        .bind(version)
        .bind(&change_id)
        .bind(reference)
        .bind(reference_id)
        .bind(action)
        .bind(json!({ "reference_id": line_item_id, "quantity": quantity }))
        .bind(at)
        .execute(&mut **tx)
        .await?;
        action_ids.push(id);
    }
    for item in &current.items {
        let added: i64 = changes
            .iter()
            .filter(|(id, _, _)| *id == item.line_item_id)
            .map(|(_, n, _)| n)
            .sum();
        let (fulfilled, shipped, delivered) = match counter {
            Counter::Fulfilled => (item.fulfilled + added, item.shipped, item.delivered),
            Counter::Shipped => (item.fulfilled, item.shipped + added, item.delivered),
            Counter::Delivered => (item.fulfilled, item.shipped, item.delivered + added),
            Counter::Unfulfilled => (item.fulfilled - added, item.shipped, item.delivered),
        };
        let n = |v: i64| v.to_string();
        sqlx::query(
            "insert into order_item (id, order_id, version, item_id, quantity, raw_quantity, \
               fulfilled_quantity, raw_fulfilled_quantity, shipped_quantity, raw_shipped_quantity, \
               return_requested_quantity, raw_return_requested_quantity, \
               return_received_quantity, raw_return_received_quantity, \
               return_dismissed_quantity, raw_return_dismissed_quantity, \
               written_off_quantity, raw_written_off_quantity, metadata, created_at, updated_at, \
               delivered_quantity, raw_delivered_quantity, unit_price, raw_unit_price) \
             values ($1, $2, $3, $4, $5::numeric, $6, $7::numeric, $8, $9::numeric, $10, \
               $11::numeric, $12, $13::numeric, $14, $15::numeric, $16, $17::numeric, $18, $19, \
               $20, $20, $21::numeric, $22, $23::numeric, $24)",
        )
        .bind(new_id("orditem"))
        .bind(order_id)
        .bind(version)
        .bind(&item.line_item_id)
        .bind(n(item.quantity))
        .bind(raw_text(&n(item.quantity)))
        .bind(n(fulfilled))
        .bind(raw_text(&n(fulfilled)))
        .bind(n(shipped))
        .bind(raw_text(&n(shipped)))
        .bind(n(item.return_requested))
        .bind(raw_text(&n(item.return_requested)))
        .bind(n(item.return_received))
        .bind(raw_text(&n(item.return_received)))
        .bind(n(item.return_dismissed))
        .bind(raw_text(&n(item.return_dismissed)))
        .bind(n(item.written_off))
        .bind(raw_text(&n(item.written_off)))
        .bind(item.metadata.clone())
        .bind(at)
        .bind(n(delivered))
        .bind(raw_text(&n(delivered)))
        .bind(&item.unit_price)
        .bind(raw_text(&item.unit_price))
        .execute(&mut **tx)
        .await?;
    }
    for s in &current.shipping {
        // The copy keeps the row's own dates (`{ ...detail, version }` without its id).
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(new_id("ordspmv"))
        .bind(order_id)
        .bind(version)
        .bind(s.get::<String, _>("shipping_method_id"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("created_at"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("updated_at"))
        .execute(&mut **tx)
        .await?;
    }
    // `getSummaryFromOrder` with no transaction and no credit line.
    let t = &current.total;
    let totals = format!(
        "{{\"paid_total\": 0, \"raw_paid_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"refunded_total\": 0, \"raw_refunded_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"accounting_total\": {t}, \"raw_accounting_total\": {{\"value\": \"{t}\", \"precision\": 20}}, \
         \"credit_line_total\": 0, \"raw_credit_line_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"transaction_total\": 0, \"raw_transaction_total\": {{\"value\": \"0\", \"precision\": 20}}, \
         \"pending_difference\": {t}, \"raw_pending_difference\": {{\"value\": \"{t}\", \"precision\": 20}}, \
         \"current_order_total\": {t}, \"raw_current_order_total\": {{\"value\": \"{t}\", \"precision\": 20}}, \
         \"original_order_total\": {t}, \"raw_original_order_total\": {{\"value\": \"{t}\", \"precision\": 20}}}}"
    );
    sqlx::query(
        "insert into order_summary (id, order_id, version, totals, created_at, updated_at) \
         values ($1, $2, $3, $4::jsonb, $5, $5)",
    )
    .bind(new_id("ordsum"))
    .bind(order_id)
    .bind(version)
    .bind(totals)
    .bind(at)
    .execute(&mut **tx)
    .await?;
    sqlx::query("update \"order\" set version = $2, updated_at = $3 where id = $1")
        .bind(order_id)
        .bind(version)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok((change_id, action_ids))
}

/// The events of a confirmed order change made by the module.
pub(crate) fn change_events(events: &mut Published, change_id: &str, action_ids: &[String]) {
    events.module(
        "order.order-change.created",
        ("order", "order_change", "created"),
        change_id,
    );
    for id in action_ids {
        events.module(
            "order.order-change-action.created",
            ("order", "order_change_action", "created"),
            id,
        );
    }
    events.module(
        "order.order-change.updated",
        ("order", "order_change", "updated"),
        change_id,
    );
}

// ---------------------------------------------------------------------------------------------
// The guard of the order change workflows

/// The order module entity a change belongs to: its key column on `order_change` and the name
/// `throwIfIsCancelled` gives it in its message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Owner {
    Return,
    Claim,
    Exchange,
}

impl Owner {
    fn column(self) -> &'static str {
        match self {
            Owner::Return => "return_id",
            Owner::Claim => "claim_id",
            Owner::Exchange => "exchange_id",
        }
    }

    /// `throwIfIsCancelled(obj, type)`'s `type`.
    pub fn label(self) -> &'static str {
        match self {
            Owner::Return => "Return",
            Owner::Claim => "Claim",
            Owner::Exchange => "Exchange",
        }
    }
}

/// One of an owner's active changes as the workflows read it: its id, and whether it already
/// has a `confirmed_at`, `declined_at` or `canceled_at` (`throwIfOrderChangeIsNotActive`).
#[derive(Clone, Debug)]
pub struct OwnedChange {
    pub id: String,
    pub closed: bool,
}

/// The changes the workflows' `order_change` query finds for an owner: `order_id` and the
/// owner's key, `status` `pending` or `requested`, not deleted. The query takes the first row
/// Postgres returns (`list: false`, no `ORDER BY`): callers act only on zero or one.
pub async fn owned_active_changes(
    db: &PgPool,
    order_id: &str,
    owner: Owner,
    owner_id: &str,
) -> Result<Vec<OwnedChange>, sqlx::Error> {
    let rows: Vec<(String, bool)> = sqlx::query_as(&format!(
        "select id, (confirmed_at is not null or declined_at is not null or canceled_at is not null) \
         from order_change where order_id = $1 and {} = $2 and deleted_at is null \
         and status in ('pending', 'requested') order by id",
        owner.column()
    ))
    .bind(order_id)
    .bind(owner_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, closed)| OwnedChange { id, closed })
        .collect())
}

/// `throwIfIsCancelled(obj, type)`'s message.
pub fn canceled_message(label: &str, id: &str) -> String {
    format!("{label} with id {id} has been canceled.")
}

/// `throwIfOrderChangeIsNotActive` without a change.
pub const NO_ACTIVE_CHANGE: &str = "An active Order Change is required to proceed";

/// What a workflow's validation step checks, in its order (`throwIfIsCancelled(order, "Order")`,
/// `throwIfIsCancelled(<owner>, <label>)`, `throwIfOrderChangeIsNotActive`).
#[derive(Clone, Copy)]
pub struct Checks {
    /// The order's `canceled_at` (some validation steps do not take the order).
    pub order: bool,
    /// The owner's active change.
    pub change: bool,
}

/// What [`guard`] found.
#[derive(Debug)]
pub enum Guard {
    /// The `400 invalid_data` message of the first check that fails.
    Refused(String),
    /// Data the guard was not checked against (the order gone: Medusa's 404 on it; several
    /// active changes, of which the workflow takes whichever Postgres returns first): forward.
    Unchecked,
    /// Every check passed, with the owner's one active change, if it has one.
    Passed(Option<OwnedChange>),
}

/// The validation steps of the order change workflows (claims, exchanges and returns share
/// them), on the rows their queries read. The caller has found the owner (`owner_id`, whether it
/// is canceled) and its order; the order and the owner's active change are read here.
pub async fn guard(
    db: &PgPool,
    order_id: &str,
    (owner, owner_id, owner_canceled): (Owner, &str, bool),
    checks: Checks,
) -> Result<Guard, sqlx::Error> {
    let order_canceled: Option<bool> = sqlx::query_scalar(
        "select canceled_at is not null from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(order_id)
    .fetch_optional(db)
    .await?;
    let Some(order_canceled) = order_canceled else {
        return Ok(Guard::Unchecked);
    };
    if checks.order && order_canceled {
        return Ok(Guard::Refused(canceled_message("Order", order_id)));
    }
    if owner_canceled {
        return Ok(Guard::Refused(canceled_message(owner.label(), owner_id)));
    }
    let mut changes = owned_active_changes(db, order_id, owner, owner_id).await?;
    if changes.len() > 1 {
        return Ok(Guard::Unchecked);
    }
    let change = changes.pop();
    if checks.change {
        match &change {
            None => return Ok(Guard::Refused(NO_ACTIVE_CHANGE.to_owned())),
            Some(c) if c.closed => {
                return Ok(Guard::Refused(format!(
                    "Order change {} is not active to be modified",
                    c.id
                )));
            }
            Some(_) => {}
        }
    }
    Ok(Guard::Passed(change))
}

/// What a return write route checks before it writes, past the return's 404, as far as ported
/// (`admin::returns`, `admin::return_writes`).
#[derive(Clone, Copy, PartialEq)]
pub enum ReturnGuard {
    /// Nothing more (the rest is left to Medusa).
    None,
    /// `cancelReturnWorkflow`: `throwIfIsCancelled(return)`.
    ReturnCanceled,
    /// `beginReceiveReturnWorkflow`: the order, then the return, canceled.
    Canceled,
    /// The order change workflows' guard: the order canceled, the return canceled, no active
    /// order change for the return.
    Change,
}

/// What [`return_guard`] found.
pub enum ReturnChecked {
    /// No live return with that id: the workflow's `404 Return id not found`.
    NotFound,
    /// The `400 invalid_data` message of the first check that fails.
    Refused(String),
    /// The workflow goes on, with the return's order id; empty for a return whose order is gone
    /// (Medusa's 404 on the order, not ported).
    Active(String),
}

/// The return's 404 and the checks of `guard`, in the order the return workflows run them:
/// `throwIfIsCancelled(order, "Order")`, `throwIfIsCancelled(return, "Return")`, then an active
/// change of the return (any of them: [`owned_active_changes`]; a closed one is not refused
/// here, the routes that write decline it).
pub async fn return_guard(
    db: &PgPool,
    id: &str,
    guard: ReturnGuard,
) -> Result<ReturnChecked, sqlx::Error> {
    let found: Option<(String, bool)> = sqlx::query_as(
        "select order_id, canceled_at is not null from \"return\" where id = $1 and deleted_at is null",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    let Some((order_id, return_canceled)) = found else {
        return Ok(ReturnChecked::NotFound);
    };
    let return_refusal = || ReturnChecked::Refused(canceled_message("Return", id));
    match guard {
        ReturnGuard::None => return Ok(ReturnChecked::Active(order_id)),
        ReturnGuard::ReturnCanceled if return_canceled => return Ok(return_refusal()),
        ReturnGuard::ReturnCanceled => return Ok(ReturnChecked::Active(order_id)),
        ReturnGuard::Canceled | ReturnGuard::Change => {}
    }
    let order_canceled: Option<bool> = sqlx::query_scalar(
        "select canceled_at is not null from \"order\" where id = $1 and deleted_at is null",
    )
    .bind(&order_id)
    .fetch_optional(db)
    .await?;
    let Some(order_canceled) = order_canceled else {
        return Ok(ReturnChecked::Active(String::new()));
    };
    if order_canceled {
        return Ok(ReturnChecked::Refused(canceled_message("Order", &order_id)));
    }
    if return_canceled {
        return Ok(return_refusal());
    }
    if guard == ReturnGuard::Change
        && owned_active_changes(db, &order_id, Owner::Return, id)
            .await?
            .is_empty()
    {
        return Ok(ReturnChecked::Refused(NO_ACTIVE_CHANGE.to_owned()));
    }
    Ok(ReturnChecked::Active(order_id))
}

/// The `action` of a change's live action (what the workflows find in `actions.*`); `None` when
/// the change has no live action with that id.
pub async fn action_kind(
    db: &PgPool,
    change_id: &str,
    action_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select action from order_change_action where id = $1 and order_change_id = $2 \
         and deleted_at is null",
    )
    .bind(action_id)
    .bind(change_id)
    .fetch_optional(db)
    .await
}

// ---------------------------------------------------------------------------------------------
// Confirmations (batch 8): see `rust/research/order-confirmations.md`.

/// What `createOrUpdateOrderPaymentCollectionWorkflow` does after a confirmation, decided
/// before anything is written.
enum CollectionPlan {
    /// Nothing: no collection to update and nothing pending, an authorized collection with
    /// nothing pending (it is neither updated nor recreated), or a `not_paid` one with a negative
    /// amount pending.
    Nothing,
    /// `updatePaymentCollectionStep`: the order's `not_paid` collection given the amount pending
    /// (zero or more), which differs from its amount.
    Update { id: String },
    /// `createOrderPaymentCollectionWorkflow` for the pending amount, after canceling the order's
    /// authorized collection when there is one (`cancelPaymentCollectionWorkflow`).
    Create { cancel: Option<String> },
}

/// The payment collection branch of `createOrUpdateOrderPaymentCollectionWorkflow` for an order
/// whose new summary leaves `pending` to pay. Its query reads the order's collections in the
/// statuses `not_paid`, `awaiting`, `authorized`, `partially_authorized` with `isList: false`
/// (the first row). Ported: none of them; one `authorized` with nothing captured (its
/// cancellation sets the status `canceled` and the payments not captured get `canceled_at`,
/// seen on Medusa 2.23.1 in `scenarios/admin-return-writes.json`); one `not_paid` (its amount
/// updated when zero or more is pending, `scenarios/claims-confirm.json`; an update to the
/// amount it already has, which the ORM may not write, is declined). `awaiting` (payment
/// sessions), a partial authorization, several collections and currencies whose rounding is
/// not checked are `None`.
async fn collection_plan(
    db: &PgPool,
    order_id: &str,
    pending: &Dec,
) -> Result<Option<CollectionPlan>, sqlx::Error> {
    let rows: Vec<(String, String, bool, String)> = sqlx::query_as(
        "select c.id, c.status::text, coalesce(c.captured_amount, 0) = 0, c.amount::text \
         from order_payment_collection l \
         join payment_collection c on c.id = l.payment_collection_id and c.deleted_at is null \
         where l.order_id = $1 and l.deleted_at is null \
           and c.status in ('not_paid', 'awaiting', 'authorized', 'partially_authorized')",
    )
    .bind(order_id)
    .fetch_all(db)
    .await?;
    let positive = !pending.le(&Dec::zero());
    let negative = !Dec::zero().le(pending);
    Ok(match rows.as_slice() {
        [] if positive => Some(CollectionPlan::Create { cancel: None }),
        [] => Some(CollectionPlan::Nothing),
        [(id, status, nothing_captured, _)] if status == "authorized" && *nothing_captured => {
            Some(if positive {
                CollectionPlan::Create {
                    cancel: Some(id.clone()),
                }
            } else {
                CollectionPlan::Nothing
            })
        }
        [(_, status, _, _)] if status == "not_paid" && negative => Some(CollectionPlan::Nothing),
        [(id, status, _, amount)] if status == "not_paid" => {
            let same = Dec::parse(amount).is_some_and(|a| a.le(pending) && pending.le(&a));
            (!same).then(|| CollectionPlan::Update { id: id.clone() })
        }
        _ => None,
    })
}

/// The payment collection step of a confirmation, worked out before anything is written.
struct Collection {
    plan: CollectionPlan,
    /// The amount pending, as written into a collection (whole amounts only).
    amount: String,
    currency: String,
}

/// `createOrUpdateOrderPaymentCollectionWorkflow`'s plan for the order once `preview` is its new
/// version. `getOrderPendingAmountStep` reads the order's `summary` through the query, which
/// `decorateCartTotals` rewrites: the new total less the items' requested return totals less
/// the transactions (none here: [`versioned_with`] declines them). A difference within the
/// currency's epsilon would be `0`: only whole amounts are taken.
async fn plan_collection(
    db: &PgPool,
    order_id: &str,
    preview: &Obj,
) -> Result<Option<Collection>, sqlx::Error> {
    let Some((pending, amount)) = pending_of(preview) else {
        return Ok(None);
    };
    let Some(plan) = collection_plan(db, order_id, &pending).await? else {
        return Ok(None);
    };
    let currency: String =
        sqlx::query_scalar("select currency_code from \"order\" where id = $1")
            .bind(order_id)
            .fetch_one(db)
            .await?;
    let currency = currency.to_lowercase();
    if !matches!(plan, CollectionPlan::Nothing)
        && !crate::admin::payment_writes::currency_ok(&currency)
    {
        return Ok(None);
    }
    Ok(Some(Collection {
        plan,
        amount,
        currency,
    }))
}

/// `decorateCartTotals`' pending difference of an order as a preview writes it: the total less
/// the items' requested return totals (no transaction here), with its text; `None` unless whole
/// (within the currency's epsilon it would be `0`: not checked).
pub(crate) fn pending_of(preview: &Obj) -> Option<(Dec, String)> {
    let mut pending = preview.get("raw_total").and_then(raw_value)?;
    for item in preview.get("items").and_then(Value::as_array).into_iter().flatten() {
        pending = pending.sub(&item.get("raw_return_requested_total").and_then(raw_value)?);
    }
    let text = pending.to_raw().filter(|t| !t.contains('.'))?;
    Some((pending, text))
}

/// What [`write_collection`] wrote, for its events.
#[derive(Default)]
struct CollectionWrites {
    canceled_payments: Vec<String>,
    /// The new collection and its order link.
    created: Option<(String, String)>,
}

/// The writes of a [`Collection`] plan.
async fn write_collection(
    tx: &mut Transaction<'_, Postgres>,
    order_id: &str,
    c: &Collection,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<CollectionWrites, sqlx::Error> {
    let mut out = CollectionWrites::default();
    match &c.plan {
        CollectionPlan::Nothing => {}
        CollectionPlan::Update { id } => {
            sqlx::query(
                "update payment_collection set amount = $2::numeric, raw_amount = $3, \
                   updated_at = $4 where id = $1",
            )
            .bind(id)
            .bind(&c.amount)
            .bind(raw_text(&c.amount))
            .bind(at)
            .execute(&mut **tx)
            .await?;
        }
        CollectionPlan::Create { cancel } => {
            if let Some(old) = cancel {
                sqlx::query(
                    "update payment_collection set status = 'canceled', updated_at = $2 \
                     where id = $1",
                )
                .bind(old)
                .bind(at)
                .execute(&mut **tx)
                .await?;
                // `cancelPaymentStep` on the collection's payments not captured (the system
                // provider's `cancelPayment` hands its data back unchanged).
                out.canceled_payments = sqlx::query_scalar(
                    "update payment set canceled_at = $2, updated_at = $2 \
                     where payment_collection_id = $1 and captured_at is null \
                       and canceled_at is null and deleted_at is null returning id",
                )
                .bind(old)
                .bind(at)
                .fetch_all(&mut **tx)
                .await?;
            }
            let id = new_id("pay_col");
            let link = new_id(crate::admin::payment_writes::ORDER_PAYMENT_COLLECTION.prefix);
            sqlx::query(
                "insert into payment_collection (id, currency_code, amount, raw_amount, status, \
                   created_at, updated_at) values ($1, $2, $3::numeric, $4, 'not_paid', $5, $5)",
            )
            .bind(&id)
            .bind(&c.currency)
            .bind(&c.amount)
            .bind(raw_text(&c.amount))
            .bind(at)
            .execute(&mut **tx)
            .await?;
            sqlx::query(
                "insert into order_payment_collection (id, order_id, payment_collection_id) \
                 values ($1, $2, $3)",
            )
            .bind(&link)
            .bind(order_id)
            .bind(&id)
            .execute(&mut **tx)
            .await?;
            out.created = Some((id, link));
        }
    }
    Ok(out)
}

/// The events of [`write_collection`].
fn collection_events(group: &mut Group, c: &Collection, w: &CollectionWrites) {
    const COLLECTION: (&str, &str) = ("payment", "payment_collection");
    match &c.plan {
        CollectionPlan::Nothing => {}
        CollectionPlan::Update { id } => {
            group.module("payment.payment-collection.updated", COLLECTION, "updated", id);
        }
        CollectionPlan::Create { cancel } => {
            if let Some(old) = cancel {
                group.module("payment.payment-collection.updated", COLLECTION, "updated", old);
            }
            for id in &w.canceled_payments {
                group.module("payment.payment.updated", ("payment", "payment"), "updated", id);
            }
            if let Some((id, link)) = &w.created {
                group.module("payment.payment-collection.created", COLLECTION, "created", id);
                group.link(&crate::admin::payment_writes::ORDER_PAYMENT_COLLECTION, link);
            }
        }
    }
}

/// An item of the order's new version: the current row's figures with the change's quantities.
struct NewItem<'a> {
    item: &'a Item,
    return_requested: i64,
    written_off: i64,
}

/// The rows `applyOrderChanges_` upserts for a new version `current.version + 1`: one
/// `order_item` per item (`unit_price` the formatted item's, `compare_at_unit_price` null: both
/// checked by [`versioned_with`]), the shipping rows copied with their own dates, the summary
/// `totals` (`getSummaryFromOrder`, here the preview's), and the order's `version`.
async fn write_version(
    tx: &mut Transaction<'_, Postgres>,
    order_id: &str,
    current: &Versioned,
    items: &[NewItem<'_>],
    totals: &Obj,
    at: chrono::DateTime<chrono::Utc>,
) -> Result<(Vec<String>, Vec<String>, String), sqlx::Error> {
    let version = current.version + 1;
    let n = |v: i64| v.to_string();
    let mut item_ids = Vec::new();
    let mut shipping_ids = Vec::new();
    for new in items {
        let item = new.item;
        let item_id = new_id("orditem");
        item_ids.push(item_id.clone());
        sqlx::query(
            "insert into order_item (id, order_id, version, item_id, quantity, raw_quantity, \
               fulfilled_quantity, raw_fulfilled_quantity, shipped_quantity, raw_shipped_quantity, \
               return_requested_quantity, raw_return_requested_quantity, \
               return_received_quantity, raw_return_received_quantity, \
               return_dismissed_quantity, raw_return_dismissed_quantity, \
               written_off_quantity, raw_written_off_quantity, metadata, created_at, updated_at, \
               delivered_quantity, raw_delivered_quantity, unit_price, raw_unit_price) \
             values ($1, $2, $3, $4, $5::numeric, $6, $7::numeric, $8, $9::numeric, $10, \
               $11::numeric, $12, $13::numeric, $14, $15::numeric, $16, $17::numeric, $18, $19, \
               $20, $20, $21::numeric, $22, $23::numeric, $24)",
        )
        .bind(&item_id)
        .bind(order_id)
        .bind(version)
        .bind(&item.line_item_id)
        .bind(n(item.quantity))
        .bind(raw_text(&n(item.quantity)))
        .bind(n(item.fulfilled))
        .bind(raw_text(&n(item.fulfilled)))
        .bind(n(item.shipped))
        .bind(raw_text(&n(item.shipped)))
        .bind(n(new.return_requested))
        .bind(raw_text(&n(new.return_requested)))
        .bind(n(item.return_received))
        .bind(raw_text(&n(item.return_received)))
        .bind(n(item.return_dismissed))
        .bind(raw_text(&n(item.return_dismissed)))
        .bind(n(new.written_off))
        .bind(raw_text(&n(new.written_off)))
        .bind(item.metadata.clone())
        .bind(at)
        .bind(n(item.delivered))
        .bind(raw_text(&n(item.delivered)))
        .bind(&item.unit_price)
        .bind(raw_text(&item.unit_price))
        .execute(&mut **tx)
        .await?;
    }
    for s in &current.shipping {
        let shipping_id = new_id("ordspmv");
        sqlx::query(
            "insert into order_shipping (id, order_id, version, shipping_method_id, created_at, \
               updated_at) values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&shipping_id)
        .bind(order_id)
        .bind(version)
        .bind(s.get::<String, _>("shipping_method_id"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("created_at"))
        .bind(s.get::<chrono::DateTime<chrono::Utc>, _>("updated_at"))
        .execute(&mut **tx)
        .await?;
        shipping_ids.push(shipping_id);
    }
    // The summary's numbers as JavaScript writes them (`40`, not `40.0`).
    let totals: Obj = totals
        .iter()
        .map(|(k, v)| {
            let v = match v.as_f64() {
                Some(f) if !v.is_i64() && f.fract() == 0.0 && f.abs() < 1e15 => json!(f as i64),
                _ => v.clone(),
            };
            (k.clone(), v)
        })
        .collect();
    let summary_id = new_id("ordsum");
    sqlx::query(
        "insert into order_summary (id, order_id, version, totals, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $5)",
    )
    .bind(&summary_id)
    .bind(order_id)
    .bind(version)
    .bind(Value::Object(totals))
    .bind(at)
    .execute(&mut **tx)
    .await?;
    sqlx::query("update \"order\" set version = $2, updated_at = $3 where id = $1")
        .bind(order_id)
        .bind(version)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok((item_ids, shipping_ids, summary_id))
}

/// A `RETURN_ITEM` action of the return's request as the confirmation reads it: the order item
/// (line item id), the quantity, the reason, the metadata and the action's note.
pub(crate) struct ReturnAction {
    item_id: String,
    quantity: i64,
    reason_id: Option<String>,
    metadata: Value,
    note: Option<String>,
}

pub(crate) fn return_action(row: &Value, return_id: &str, version: i32) -> Option<ReturnAction> {
    if row.get("action")?.as_str()? != "RETURN_ITEM"
        || row.get("return_id")?.as_str()? != return_id
        || row.get("applied")?.as_bool()?
        || !row.get("amount")?.is_null()
        || row.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let details = row.get("details")?.as_object()?;
    if details
        .keys()
        .any(|k| !matches!(k.as_str(), "reference_id" | "quantity" | "reason_id" | "metadata"))
    {
        return None;
    }
    let reason_id = match details.get("reason_id") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    let metadata = match details.get("metadata") {
        None | Some(Value::Null) => json!({}),
        Some(m @ Value::Object(_)) => m.clone(),
        Some(_) => return None,
    };
    let note = match row.get("internal_note")? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => return None,
    };
    Some(ReturnAction {
        item_id: details.get("reference_id")?.as_str()?.to_owned(),
        quantity: whole(details.get("quantity")?)?,
        reason_id,
        metadata,
        note,
    })
}

/// A `WRITE_OFF_ITEM` action of a claim as `createOrderClaimItemsFromActionsStep` reads it: the
/// order item (line item id), the quantity, the claim reason, the metadata and the action's note.
pub(crate) struct WriteOff {
    item_id: String,
    quantity: i64,
    reason: Option<String>,
    metadata: Value,
    note: Option<String>,
}

/// The values of the claim item's `reason` enum (`ClaimReason`).
const CLAIM_REASONS: [&str; 4] = ["missing_item", "wrong_item", "production_failure", "other"];

pub(crate) fn write_off_action(row: &Value, claim_id: &str, version: i32) -> Option<WriteOff> {
    if row.get("action")?.as_str()? != "WRITE_OFF_ITEM"
        || row.get("claim_id")?.as_str()? != claim_id
        || row.get("applied")?.as_bool()?
        || !row.get("amount")?.is_null()
        || row.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let details = row.get("details")?.as_object()?;
    if details
        .keys()
        .any(|k| !matches!(k.as_str(), "reference_id" | "quantity" | "reason" | "metadata"))
    {
        return None;
    }
    let reason = match details.get("reason") {
        None => None,
        Some(Value::String(s)) if CLAIM_REASONS.contains(&s.as_str()) => Some(s.clone()),
        Some(_) => return None,
    };
    let metadata = match details.get("metadata") {
        None | Some(Value::Null) => json!({}),
        Some(m @ Value::Object(_)) => m.clone(),
        Some(_) => return None,
    };
    let note = match row.get("internal_note")? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => return None,
    };
    Some(WriteOff {
        item_id: details.get("reference_id")?.as_str()?.to_owned(),
        quantity: whole(details.get("quantity")?)?,
        reason,
        metadata,
        note,
    })
}

/// What a confirmation creates from its change's actions, besides the new order version.
pub(crate) struct Owned<'a> {
    /// The claim of the claim items (`claimItems[0].claim_id`).
    pub(crate) claim_id: &'a str,
    /// The return of the return items, updated to `requested` when it has some.
    pub(crate) return_id: Option<&'a str>,
    pub(crate) write_offs: Vec<WriteOff>,
    pub(crate) returns: Vec<ReturnAction>,
    /// The workflow's own event (`order.return_requested`, `order.claim_created`).
    pub(crate) event: (&'static str, Value),
}

/// The common part of `confirmReturnRequestWorkflow` and `confirmClaimRequestWorkflow` past
/// their refusals, with no shipping method and no added item: the preview (the answer's
/// `order_preview`, worked out before anything is written), the claim items and the return
/// items made from the actions (each with the action's item, quantity, note and `metadata` or
/// `{}`), the return `requested` (`updateReturnsStep`) when it got items, the change confirmed
/// and its actions applied (`confirmOrderChange`: the new order version of
/// `applyOrderChanges_`, the claimed quantities added to `written_off_quantity` and the
/// returned ones to `return_requested_quantity`), the workflow's event, then
/// `createOrUpdateOrderPaymentCollectionWorkflow` ([`plan_collection`]).
///
/// `rows` are the change's live actions, every one of them in `owned`. Returns the preview once
/// written; `None` (nothing written) for anything not ported: a preview or a version the core
/// does not build ([`preview_with`], [`versioned_with`]), a payment collection branch not
/// checked.
pub(crate) async fn confirm_owned(
    state: &Shared,
    order_id: &str,
    change: &Change,
    rows: &[Value],
    owned: Owned<'_>,
    confirmed_by: &str,
) -> Result<Option<Obj>, sqlx::Error> {
    let Some(events) = state.events.as_ref() else {
        return Ok(None);
    };
    let db = &state.db;
    let Some(order) = order_state(db, order_id).await? else {
        return Ok(None);
    };
    if change.version != order.version + 1 || rows.len() != owned.write_offs.len() + owned.returns.len()
    {
        return Ok(None);
    }
    let Some(preview) = preview_with(db, order_id, change, rows).await? else {
        return Ok(None);
    };
    let Some(current) = versioned_with(state, order_id, order.version, Some(&change.id)).await?
    else {
        return Ok(None);
    };
    let Some(totals) = preview.get("summary").and_then(Value::as_object).cloned() else {
        return Ok(None);
    };
    let Some(collection) = plan_collection(db, order_id, &preview).await? else {
        return Ok(None);
    };
    // `applyOrderChanges_` lists the order with its `summary`: the order module's formatter
    // hands back the summary row's `totals` object itself, which `decorateCartTotals` rewrites
    // with the order's pending difference before this change (the total less the requested
    // return totals); the ORM writes that back to the current version's summary
    // (`order.order-summary.updated`) when it changed. Seen on Medusa 2.23.1,
    // `scenarios/claims-confirm.json` (a claim confirmed on an order with a return requested).
    let Some(before) = preview_with(db, order_id, change, &[]).await? else {
        return Ok(None);
    };
    let Some((old_pending, old_text)) = pending_of(&before) else {
        return Ok(None);
    };
    let (summary_id, mut old_totals): (String, Value) = sqlx::query_as(
        "select id, totals from order_summary where order_id = $1 and version = $2 \
         and deleted_at is null",
    )
    .bind(order_id)
    .bind(order.version)
    .fetch_one(db)
    .await?;
    let Some(stored) = old_totals
        .get("pending_difference")
        .filter(|v| v.is_number())
        .and_then(|v| Dec::parse(&v.to_string()))
    else {
        return Ok(None);
    };
    let rewritten = if stored.le(&old_pending) && old_pending.le(&stored) {
        None
    } else {
        let (Some(totals), Ok(number)) = (
            old_totals.as_object_mut(),
            serde_json::from_str::<Value>(&old_text),
        ) else {
            return Ok(None);
        };
        totals.insert("pending_difference".into(), number);
        totals.insert("raw_pending_difference".into(), raw_text(&old_text));
        Some((summary_id, old_totals))
    };
    // The new version's items: every action's quantity added to its item's counter (the
    // preview validated them in this order).
    let known = |id: &str| current.items.iter().any(|i| i.line_item_id == id);
    if owned.returns.iter().any(|a| !known(&a.item_id))
        || owned.write_offs.iter().any(|a| !known(&a.item_id))
    {
        return Ok(None);
    }
    let items: Vec<NewItem> = current
        .items
        .iter()
        .map(|item| {
            let returned: i64 = owned
                .returns
                .iter()
                .filter(|a| a.item_id == item.line_item_id)
                .map(|a| a.quantity)
                .sum();
            let written_off: i64 = owned
                .write_offs
                .iter()
                .filter(|a| a.item_id == item.line_item_id)
                .map(|a| a.quantity)
                .sum();
            NewItem {
                item,
                return_requested: item.return_requested + returned,
                written_off: item.written_off + written_off,
            }
        })
        .collect();
    let return_id = match (owned.return_id, owned.returns.is_empty()) {
        (_, true) => None,
        (Some(id), false) => Some(id),
        (None, false) => return Ok(None),
    };

    let at = crate::admin::writes::now();
    let mut tx = db.begin().await?;
    let mut claim_items = Vec::new();
    for a in &owned.write_offs {
        let id = new_id("claitem");
        let q = a.quantity.to_string();
        sqlx::query(
            "insert into order_claim_item (id, claim_id, item_id, is_additional_item, reason, \
               quantity, raw_quantity, note, metadata, created_at, updated_at) \
             values ($1, $2, $3, false, $4::claim_reason_enum, $5::numeric, $6, $7, $8, $9, $9)",
        )
        .bind(&id)
        .bind(owned.claim_id)
        .bind(&a.item_id)
        .bind(&a.reason)
        .bind(&q)
        .bind(raw_text(&q))
        .bind(&a.note)
        .bind(&a.metadata)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        claim_items.push(id);
    }
    let mut return_items = Vec::new();
    if let Some(return_id) = return_id {
        for a in &owned.returns {
            let id = new_id("retitem");
            let q = a.quantity.to_string();
            sqlx::query(
                "insert into return_item (id, return_id, reason_id, item_id, quantity, \
                   raw_quantity, note, metadata, created_at, updated_at) \
                 values ($1, $2, $3, $4, $5::numeric, $6, $7, $8, $9, $9)",
            )
            .bind(&id)
            .bind(return_id)
            .bind(&a.reason_id)
            .bind(&a.item_id)
            .bind(&q)
            .bind(raw_text(&q))
            .bind(&a.note)
            .bind(&a.metadata)
            .bind(at)
            .execute(&mut *tx)
            .await?;
            return_items.push(id);
        }
        sqlx::query(
            "update \"return\" set status = 'requested', requested_at = $2, updated_at = $2 \
             where id = $1",
        )
        .bind(return_id)
        .bind(at)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "update order_change set status = 'confirmed', confirmed_at = $2, confirmed_by = $3, \
           updated_at = $2 where id = $1",
    )
    .bind(&change.id)
    .bind(at)
    .bind(confirmed_by)
    .execute(&mut *tx)
    .await?;
    let action_ids: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    sqlx::query(
        "update order_change_action set applied = true, updated_at = $2 where id = any($1)",
    )
    .bind(&action_ids)
    .bind(at)
    .execute(&mut *tx)
    .await?;
    if let Some((id, totals)) = &rewritten {
        sqlx::query("update order_summary set totals = $2, updated_at = $3 where id = $1")
            .bind(id)
            .bind(totals)
            .bind(at)
            .execute(&mut *tx)
            .await?;
    }
    let (item_ids, shipping_ids, summary_id) =
        write_version(&mut tx, order_id, &current, &items, &totals, at).await?;
    let written = write_collection(&mut tx, order_id, &collection, at).await?;
    tx.commit().await?;

    let mut group = Group::default();
    for id in &claim_items {
        group.module("order.order-claim-item.created", ("order", "order_claim_item"), "created", id);
    }
    for id in &return_items {
        group.module("order.return-item.created", ("order", "return_item"), "created", id);
    }
    if let Some(return_id) = return_id {
        group.module("order.return.updated", ("order", "return"), "updated", return_id);
    }
    group.module("order.order-change.updated", CHANGE_EVENT, "updated", &change.id);
    for id in &action_ids {
        group.module("order.order-change-action.updated", ACTION_EVENT, "updated", id);
    }
    for id in &item_ids {
        group.module("order.order-item.created", ("order", "order_item"), "created", id);
    }
    for id in &shipping_ids {
        group.module("order.order-shipping.created", ("order", "order_shipping"), "created", id);
    }
    group.module("order.order-summary.created", ("order", "order_summary"), "created", &summary_id);
    if let Some((id, _)) = &rewritten {
        group.module("order.order-summary.updated", ("order", "order_summary"), "updated", id);
    }
    group.module("order.order.updated", ("order", "order"), "updated", order_id);
    let (name, data) = owned.event;
    group.workflow(name, data);
    collection_events(&mut group, &collection, &written);
    if let Err(e) = events.emit(group.events).await {
        eprintln!(
            "rustdusa: order change {} confirmed, but its events were not published: {e}",
            change.id
        );
    }
    Ok(Some(preview))
}

/// `confirmReturnRequestWorkflow` past its refusals, for the return's one active change, a
/// `return_request` holding only `RETURN_ITEM` actions (at least one) and no shipping method:
/// [`confirm_owned`] with the return items and `order.return_requested`.
///
/// Returns the preview once written; `None` (nothing written) for anything not ported: another
/// action, an action already applied, and what [`confirm_owned`] declines.
pub async fn confirm_return_request(
    state: &Shared,
    return_id: &str,
    order_id: &str,
    change_id: &str,
    confirmed_by: &str,
) -> Result<Option<Obj>, sqlx::Error> {
    let db = &state.db;
    let Some(change) = find(db, change_id).await? else {
        return Ok(None);
    };
    if change.order_id != order_id
        || change.change_type.as_deref() != Some("return_request")
        || change.row.get("return_id").and_then(Value::as_str) != Some(return_id)
        || !matches!(
            change.row.get("status").and_then(Value::as_str),
            Some("pending" | "requested")
        )
    {
        return Ok(None);
    }
    let rows = live_actions(db, change_id).await?;
    let Some(returns) = rows
        .iter()
        .map(|r| return_action(r, return_id, change.version))
        .collect::<Option<Vec<_>>>()
        .filter(|a| !a.is_empty())
    else {
        return Ok(None);
    };
    let owned = Owned {
        claim_id: "",
        return_id: Some(return_id),
        write_offs: Vec::new(),
        returns,
        event: (
            "order.return_requested",
            json!({ "order_id": order_id, "return_id": return_id }),
        ),
    };
    confirm_owned(state, order_id, &change, &rows, owned, confirmed_by).await
}

/// What [`confirm_claim_request`] did.
pub enum ClaimConfirmed {
    /// Confirmed: the preview worked out before the writes (the answer's `order_preview`).
    Done(Obj),
    /// `confirmIfClaimItemsArePresent`'s `400 invalid_data` message: a change with no claim item
    /// and no return item (after the preview, before anything is written).
    Refused(String),
}

/// `confirmClaimRequestWorkflow` past its refusals, for the claim's one active change (the
/// order's only one), of type `claim`, whose actions are `WRITE_OFF_ITEM`s of the claim (claim
/// items) and `RETURN_ITEM`s of the claim's return (inbound items), none applied: [`confirm_owned`]
/// with the claim items (`reason` the details', not an additional item), the return items, and
/// `order.claim_created`. With no shipping method there is no reservation and no return
/// fulfillment; with no `ITEM_ADD` no additional item.
///
/// `None` (nothing written) for anything not ported: an added item or a shipping method, an
/// action of another owner, more than one claim item (the claim reader reads them with no
/// `ORDER BY`), and what [`confirm_owned`] declines.
pub async fn confirm_claim_request(
    state: &Shared,
    claim_id: &str,
    return_id: Option<&str>,
    change: &Change,
    confirmed_by: &str,
) -> Result<Option<ClaimConfirmed>, sqlx::Error> {
    let db = &state.db;
    let order_id = change.order_id.as_str();
    if change.change_type.as_deref() != Some("claim")
        || change.row.get("claim_id").and_then(Value::as_str) != Some(claim_id)
        || !matches!(
            change.row.get("status").and_then(Value::as_str),
            Some("pending" | "requested")
        )
    {
        return Ok(None);
    }
    let rows = live_actions(db, &change.id).await?;
    let mut write_offs = Vec::new();
    let mut returns = Vec::new();
    for row in &rows {
        match row.get("action").and_then(Value::as_str) {
            Some("WRITE_OFF_ITEM") => match write_off_action(row, claim_id, change.version) {
                Some(a) => write_offs.push(a),
                None => return Ok(None),
            },
            Some("RETURN_ITEM") => {
                let Some(a) = return_id.and_then(|r| return_action(row, r, change.version)) else {
                    return Ok(None);
                };
                if row.get("claim_id").and_then(Value::as_str) != Some(claim_id) {
                    return Ok(None);
                }
                returns.push(a);
            }
            _ => return Ok(None),
        }
    }
    if write_offs.len() > 1 {
        return Ok(None);
    }
    if rows.is_empty() {
        // The preview runs first; then both item steps create nothing and the check throws.
        if state.events.is_none() || preview_with(db, order_id, change, &rows).await?.is_none() {
            return Ok(None);
        }
        return Ok(Some(ClaimConfirmed::Refused(
            "Order claim request should have at least 1 item".to_owned(),
        )));
    }
    let owned = Owned {
        claim_id,
        return_id,
        write_offs,
        returns,
        event: (
            "order.claim_created",
            json!({ "order_id": order_id, "claim_id": claim_id }),
        ),
    };
    Ok(confirm_owned(state, order_id, change, &rows, owned, confirmed_by)
        .await?
        .map(ClaimConfirmed::Done))
}
