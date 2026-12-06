//! Order changes: the order module's `OrderChange` and `OrderChangeAction`, and the preview of an
//! order with its active change applied (`previewOrderChange`, `calculateOrderChange`). Shared by
//! every order flow that works through a change: order edits ([`crate::admin::order_edits`]),
//! claims ([`crate::admin::claims`]), and the exchanges and returns still mostly in Medusa. The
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
//! - the preview of an order whose active change holds only `ITEM_UPDATE` actions that set a
//!   quantity (no price, no metadata), on an order the order reader of
//!   [`crate::store::orders`] reads: anything else is `None` and the caller forwards;
//! - the validation every change workflow of a return, claim or exchange runs before it writes
//!   ([`guard`]: the order canceled, the owner canceled, no active change), and the lookup of an
//!   action of the change ([`action_kind`]).

use crate::{
    decimal::Dec,
    events::Event,
    medusa_http,
    order_totals::format_order,
    store::{new_id, orders},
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
const ACTIVE_KEYS: [&str; 14] = [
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
const ACTION_KEYS: [&str; 19] = [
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
fn iso(v: &Value) -> Option<Value> {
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
fn pick(row: &Value, keys: &[&str]) -> Option<Obj> {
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
fn raw(value: &Dec) -> Option<Value> {
    Some(json!({ "value": value.to_raw()?, "precision": 20 }))
}

/// The number a `raw_` object holds.
fn raw_value(v: &Value) -> Option<Dec> {
    match v.get("value")? {
        Value::String(s) => Dec::parse(s),
        Value::Number(n) => Dec::parse(&n.to_string()),
        _ => None,
    }
}

/// A quantity an `ITEM_UPDATE` action sets: a whole number from 1 up, as the routes ported
/// write it.
fn whole(v: &Value) -> Option<i64> {
    v.as_i64().filter(|q| (1..=1_000_000_000).contains(q))
}

/// An `ITEM_UPDATE` action this preview applies: details exactly `reference_id`, `quantity` and
/// `quantity_diff` (no price, no metadata, no adjustments), not applied, no amount.
fn simple_update(action: &Value, version: i32) -> Option<(String, i64)> {
    if action.get("action")?.as_str()? != "ITEM_UPDATE"
        || action.get("applied")?.as_bool()?
        || !action.get("amount")?.is_null()
        || action.get("version")?.as_i64()? != i64::from(version)
    {
        return None;
    }
    let details = action.get("details")?.as_object()?;
    if details.len() != 3 || !details.get("quantity_diff")?.is_i64() {
        return None;
    }
    let reference = details.get("reference_id")?.as_str()?.to_owned();
    Some((reference, whole(details.get("quantity")?)?))
}

/// Whether the order's active change can be previewed here: one active change of its version
/// plus one, holding only [`simple_update`] actions, on an order without promotions. Checked
/// before a route writes an action, so that the preview it answers with is one this module
/// builds.
pub async fn previewable(db: &PgPool, order_id: &str) -> Result<Option<Change>, sqlx::Error> {
    Ok(preview_of(db, order_id).await?.map(|(change, _)| change))
}

/// `previewOrderChange(order_id)`: the order as `retrieveOrder` reads it (`id`, `version`,
/// `email`, `summary`, items, shipping methods, transactions, credit lines, totals) with its
/// active change set as `order_change` (the entity, embedding the order it loaded), the change's
/// actions applied by `calculateOrderChange` (each item gets the actions that touched it, with
/// their computed `amount`), the totals worked out again by `decorateCartTotals` and the summary
/// replaced by `getSummaryFromOrder`.
///
/// `None` for an order or change this module does not preview (see [`previewable`]), or one the
/// order reader declines.
pub async fn preview(db: &PgPool, order_id: &str) -> Result<Option<Obj>, sqlx::Error> {
    Ok(preview_of(db, order_id).await?.map(|(_, preview)| preview))
}

async fn preview_of(db: &PgPool, order_id: &str) -> Result<Option<(Change, Obj)>, sqlx::Error> {
    let Some(change) = active(db, order_id).await? else {
        return Ok(None);
    };
    // A claim's, exchange's or return's change carries actions this preview does not apply.
    if change.carry_over_promotions == Some(true) || change.change_type.as_deref() != Some("edit")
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
    let Some(actions) = actions(db, &change.id).await? else {
        return Ok(None);
    };
    Ok(build_preview(&change, raw_order, &actions, digits).map(|p| (change, p)))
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
    let mut order_change = pick(&change.row, &ACTIVE_KEYS)?;
    order_change.insert("order".into(), Value::Object(embedded));

    // `summary.original_order_total`: the order's total before the actions.
    let original = format_order(raw_order.clone(), true, digits)?;
    let original_total = raw_value(original.get("raw_total")?)?;

    // `calculateOrderChange` on the order item rows; the totals come from formatting again.
    let mut calc = raw_order;
    let items = calc.get_mut("items")?.as_array_mut()?;
    let mut touched: Vec<Vec<Value>> = vec![Vec::new(); items.len()];
    for action in actions {
        let (reference, quantity) = simple_update(action, change.version)?;
        let index = items
            .iter()
            .position(|i| i.get("item_id").and_then(Value::as_str) == Some(reference.as_str()))?;
        let item = items.get_mut(index)?.as_object_mut()?;
        // `validate`: no lower than what was fulfilled.
        let fulfilled = raw_value(item.get("raw_fulfilled_quantity")?)?;
        let quantity = Dec::from(quantity);
        if !fulfilled.le(&quantity) {
            return None;
        }
        let line = item.get("item")?.as_object()?;
        let unit_price = match item.get("raw_unit_price")? {
            Value::Null => raw_value(line.get("raw_unit_price")?)?,
            own => raw_value(own)?,
        };
        let current = raw_value(item.get("raw_quantity")?)?;
        let amount = unit_price.mul(&quantity.sub(&current));
        item.insert("quantity".into(), quantity.to_json()?);
        item.insert("raw_quantity".into(), raw(&quantity)?);
        let mut serialized = pick(action, &ACTION_KEYS)?;
        serialized.insert("raw_amount".into(), raw(&amount)?);
        serialized.insert("amount".into(), amount.to_json()?);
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
// The guard of the order change workflows

/// The order module entity a change belongs to: its key column on `order_change` and the name
/// `throwIfIsCancelled` gives it in its message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Owner {
    // For the return and exchange units, which still carry their own copies of the guard.
    #[allow(dead_code)]
    Return,
    Claim,
    #[allow(dead_code)]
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
