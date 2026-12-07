//! The subscribers of a plain Medusa 2.23, and what rustdusa's worker does with each event.
//!
//! Medusa's bus worker (`RedisEventBusService.worker_` in `@medusajs/event-bus-redis`) runs every
//! subscriber of the job's event name, then the wildcard (`*`) ones, and completes the job with
//! their results, in that order (a subscriber that throws is logged and its result is the error;
//! the job is still completed on its last attempt). A plain Medusa registers (see
//! `rust/research/workers.md` and `rust/research/locking.md`):
//!
//! - `order.created` → `configurable-notifications-handler` (`@medusajs/medusa/subscribers`):
//!   `notificationService.createNotifications({ template: "order-created-template", channel:
//!   "email", to: <data.order.email>, trigger_type: "order.created", resource_id:
//!   <data.order.id>, data: { order_id: <data.order.id> } })`, catching and logging any error.
//!   No core workflow of 2.23 emits that name. Ported for the data that makes it write nothing:
//!   without an `order.email` MikroORM refuses the `notification` row (`Value for
//!   Notification.to is required`), the module's transaction rolls back, the handler logs the
//!   error and returns. With an
//!   email Medusa inserts the notification and, with no enabled provider for the `email` channel
//!   (a plain Medusa has only the local one, on `feed`), marks it `failure`, throws `Could not
//!   find a notification provider for channel: email ...`, and the handler logs it and returns:
//!   ported (see [`notify_without_provider`]). With an `email` provider the notification is
//!   sent through it: not ported.
//! - `payment.webhook_received` → `payment-webhook-handler`: the provider's
//!   `getWebhookActionAndData`, then `processPaymentWorkflow` unless the action carries no
//!   session id or is one it ignores. Emitted by `POST /hooks/payment/:provider` (delay 5 s,
//!   3 attempts) for any enabled provider. Ported for the `system` provider
//!   (`pp_system_default`), whose `getWebhookActionAndData` answers `{ action: "not_supported" }`
//!   with no data: the subscriber returns without running the workflow, writing nothing.
//! - `search-ingestion`, for the events of the search indexes declared under `src/search/`: none in
//!   a plain Medusa.
//! - The reference app adds one wildcard subscriber, `reference/src/subscribers/record-events.ts`,
//!   which appends each event to `EVENT_LOG` when it is set (the scenario checker's event log),
//!   and with its full metadata to `EVENT_LOG.raw`.
//!
//! A job whose event has no subscriber is completed, as Medusa's worker completes it. A job whose
//! subscriber would do work that is not ported (another payment provider, a notification with an
//! address) is failed with a reason naming it: it stays in the queue's failed set (Medusa keeps
//! failed jobs), where a Node worker can retry it, instead of being completed without its work.

use serde_json::{Map, Value};
use std::io::Write;
use std::path::PathBuf;

/// Plain Medusa's subscribers, by event (`subscriberId`).
pub const SUBSCRIBERS: &[(&str, &str)] = &[
    ("order.created", "configurable-notifications-handler"),
    ("payment.webhook_received", "payment-webhook-handler"),
];

/// The id the payment module gives the system provider (`pp_` + `system` + `_default`).
const SYSTEM_PROVIDER: &str = "pp_system_default";

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Complete the job with this `returnvalue` (the JSON of the subscribers' results).
    Complete {
        returnvalue: String,
        subscribers: usize,
    },
    /// Fail the job with this reason.
    Fail { reason: String },
}

pub struct Subscribers {
    /// `EVENT_LOG`: where the reference's `record-events` subscriber appends each event.
    pub event_log: Option<PathBuf>,
    /// Medusa's database, for the subscribers that write; without it they are not ported.
    pub db: Option<sqlx::PgPool>,
}

impl Subscribers {
    pub fn from_env() -> Subscribers {
        Subscribers {
            event_log: std::env::var("EVENT_LOG")
                .ok()
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            db: None,
        }
    }

    /// The subscribers of `name` (the ones of its own name; the wildcard ones are counted apart,
    /// as Medusa's "which has N subscribers" log line counts only the former).
    pub fn named(&self, name: &str) -> Vec<&'static str> {
        SUBSCRIBERS
            .iter()
            .filter(|(event, _)| *event == name)
            .map(|(_, id)| *id)
            .collect()
    }

    /// Runs the event's subscribers on the job's data (`{"data", "metadata"}` as JSON text).
    pub async fn handle(&self, name: &str, job_data: &str) -> Outcome {
        let job: Value = match serde_json::from_str(job_data) {
            Ok(job) => job,
            Err(e) => {
                return Outcome::Fail {
                    reason: format!("rustdusa worker: job data: {e}"),
                };
            }
        };
        let data = job.get("data");
        // The named subscribers, in registration order; each returns `undefined` (`null` in
        // the JSON of the results) when it does nothing.
        let mut results = Vec::new();
        for id in self.named(name) {
            let ported = match id {
                "configurable-notifications-handler" => match notification(data) {
                    Notification::Nothing => true,
                    Notification::Written(n) => match &self.db {
                        Some(db) => match notify_without_provider(db, &n).await {
                            Ok(done) => done,
                            Err(e) => {
                                eprintln!("rustdusa worker: {id} on {name}: {e}");
                                false
                            }
                        },
                        None => false,
                    },
                    Notification::NotPorted => false,
                },
                "payment-webhook-handler" => webhook_is_system(data),
                _ => false,
            };
            if !ported {
                return Outcome::Fail {
                    reason: format!(
                        "rustdusa worker: the {id} subscriber of {name} is not ported for this data; retry this job with a Medusa worker"
                    ),
                };
            }
            results.push("null");
        }
        if let Some(path) = &self.event_log {
            results.push(record_events(name, &job, path));
        }
        Outcome::Complete {
            subscribers: results.len(),
            returnvalue: format!("[{}]", results.join(",")),
        }
    }
}

/// The port of `record-events.ts`: appends the event with its full metadata to
/// `EVENT_LOG.raw` ([`record_events_raw`]), then its line to `EVENT_LOG`; its result, `null`, or
/// `{}` for the error Medusa logs (`JSON.stringify` of an `Error`). As in the subscriber, a
/// failed `.raw` append throws before the line is written.
fn record_events(name: &str, job: &Value, path: &std::path::Path) -> &'static str {
    let line = record_events_value(name, job);
    let raw = record_events_raw(&line, job, std::process::id(), chrono::Utc::now());
    let mut raw_path = path.as_os_str().to_owned();
    raw_path.push(".raw");
    let append = |path: &std::path::Path, text: &str| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(format!("{text}\n").as_bytes()))
    };
    let written = append(std::path::Path::new(&raw_path), &raw).and_then(|()| append(path, &line));
    match written {
        Ok(()) => "null",
        Err(e) => {
            eprintln!("rustdusa worker: An error occurred while processing {name}: {e}");
            "{}"
        }
    }
}

/// The `.raw` line of `record-events.ts`: `JSON.stringify({ line, metadata: event.metadata ??
/// {}, pid: process.pid, at: new Date().toISOString() })`. Not compared as it is (dates, the
/// group id and the process differ by run): `tools/scenario_diff.py` reads it to tell an event
/// published twice from a job delivered twice, and `tools/worker_check.py` compares it
/// normalized.
fn record_events_raw(
    line: &str,
    job: &Value,
    pid: u32,
    at: chrono::DateTime<chrono::Utc>,
) -> String {
    let metadata = match job.get("metadata") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(m) => m.clone(),
    };
    let mut raw = Map::new();
    raw.insert("line".into(), Value::String(line.into()));
    raw.insert("metadata".into(), metadata);
    raw.insert("pid".into(), pid.into());
    raw.insert(
        "at".into(),
        Value::String(at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
    );
    Value::Object(raw).to_string()
}

/// `pickValueFromObject(path, payload)` of `@medusajs/utils`, for a path without arrays on the
/// way: `None` for `undefined`, `Some(Value::Null)` for `null`. `Err(())` where JavaScript would
/// throw (a property of `null` or `undefined` at the start) or the walk meets an array (the
/// function then maps over it).
fn pick<'a>(path: &str, payload: Option<&'a Value>) -> Result<Option<&'a Value>, ()> {
    let mut result = payload.ok_or(())?;
    let segments: Vec<&str> = path.split('.').collect();
    for (i, segment) in segments.iter().enumerate() {
        result = match result {
            Value::Object(m) => match m.get(*segment) {
                Some(v) => v,
                None => return Ok(None),
            },
            // `null[segment]` throws.
            Value::Null => return Err(()),
            Value::Array(_) => return Err(()),
            // A property of a string, number or boolean: `undefined` for these names.
            _ => return Ok(None),
        };
        if i == segments.len() - 1 {
            return Ok(Some(result));
        }
        match result {
            Value::Array(_) => return Err(()),
            // `isObject` is false: returned as it is.
            Value::Object(_) => {}
            other => return Ok(Some(other)),
        }
    }
    Ok(Some(result))
}

/// What `configurable-notifications-handler` does with an `order.created` event's data.
#[derive(Debug, PartialEq)]
enum Notification {
    /// The notification's `to` (`order.email` of the data) is `undefined` or `null`: MikroORM
    /// refuses the `notification` row (`to` is required) inside the module's transaction, which
    /// rolls back, and the handler logs the error and returns.
    Nothing,
    /// A row Medusa writes: `to`, `resource_id` (`order.id`, `None` for `undefined` or `null`)
    /// and the row's `data` (`{ order_id }`, the key left out when `undefined`).
    Written(NewNotification),
    /// Data where the handler would throw or write a value not checked here.
    NotPorted,
}

#[derive(Debug, PartialEq)]
struct NewNotification {
    to: String,
    resource_id: Option<String>,
    data: Value,
}

fn notification(data: Option<&Value>) -> Notification {
    if !matches!(data, Some(Value::Object(_))) {
        return Notification::NotPorted;
    }
    let to = match pick("order.email", data) {
        Ok(None) | Ok(Some(Value::Null)) => return Notification::Nothing,
        // An empty string: MikroORM's required check was not read for it.
        Ok(Some(Value::String(s))) if !s.is_empty() => s.clone(),
        _ => return Notification::NotPorted,
    };
    // `resource_id` and `data.order_id` are the same path.
    // `JSON.stringify` leaves an `undefined` key out of the row's `data`.
    let mut row_data = Map::new();
    let resource_id = match pick("order.id", data) {
        Ok(None) => None,
        Ok(Some(Value::Null)) => {
            row_data.insert("order_id".into(), Value::Null);
            None
        }
        Ok(Some(Value::String(id))) => {
            row_data.insert("order_id".into(), Value::String(id.clone()));
            Some(id.clone())
        }
        _ => return Notification::NotPorted,
    };
    Notification::Written(NewNotification {
        to,
        resource_id,
        data: Value::Object(row_data),
    })
}

/// The channel of the handler's only notification.
const CHANNEL: &str = "email";

/// `notificationService.createNotifications(...)` (`@medusajs/notification`) when no enabled
/// provider has the `email` channel (`getProviderForChannels` reads the enabled providers
/// only): the `notification` row is inserted (`noti_<ULID>`, `status` `pending`, no provider),
/// then updated to `failure` outside the insert's transaction, and the module throws, which the
/// handler catches and logs. The module emits no event. `Ok(false)` (nothing written) when an
/// enabled provider has the channel: Medusa would send the notification through it.
async fn notify_without_provider(
    db: &sqlx::PgPool,
    n: &NewNotification,
) -> Result<bool, sqlx::Error> {
    let provider: bool = sqlx::query_scalar(
        "select exists (select 1 from notification_provider \
         where is_enabled and deleted_at is null and $1 = any(channels))",
    )
    .bind(CHANNEL)
    .fetch_one(db)
    .await?;
    if provider {
        return Ok(false);
    }
    let id = crate::store::new_id("noti");
    sqlx::query(
        "insert into notification (id, \"to\", channel, template, data, trigger_type, \
         resource_id, status) values ($1, $2, $3, 'order-created-template', $4, \
         'order.created', $5, 'pending')",
    )
    .bind(&id)
    .bind(&n.to)
    .bind(CHANNEL)
    .bind(&n.data)
    .bind(&n.resource_id)
    .execute(db)
    .await?;
    sqlx::query("update notification set status = 'failure', updated_at = now() where id = $1")
        .bind(&id)
        .execute(db)
        .await?;
    eprintln!(
        "rustdusa worker: Failed to send notification for order.created Could not find a notification provider for channel: {CHANNEL} for notification id {id}"
    );
    Ok(true)
}

/// `payment-webhook-handler` does nothing for the system provider: `getWebhookActionAndData`
/// resolves `pp_<provider>` (or the id as given when it starts with `pp_`) and the system
/// provider answers `{ action: "not_supported" }`, with no `data.session_id`.
fn webhook_is_system(data: Option<&Value>) -> bool {
    let Some(provider) = data.and_then(|d| d.get("provider")).and_then(Value::as_str) else {
        return false;
    };
    let id = if provider.starts_with("pp_") {
        provider.to_owned()
    } else {
        format!("pp_{provider}")
    };
    id == SYSTEM_PROVIDER
}

/// The line `record-events.ts` appends, from the job's JSON text.
#[cfg(test)]
fn record_events_line(name: &str, job_data: &str) -> Result<String, serde_json::Error> {
    let job: Value = serde_json::from_str(job_data)?;
    Ok(record_events_value(name, &job))
}

/// The line `record-events.ts` appends: `JSON.stringify({ name, data, metadata: { source,
/// object, action, grouped } })`, where `JSON.stringify` leaves out what is undefined.
fn record_events_value(name: &str, job: &Value) -> String {
    let empty = Map::new();
    let m = match job.get("metadata") {
        Some(Value::Object(m)) => m,
        _ => &empty,
    };
    let mut metadata = Map::new();
    for key in ["source", "object", "action"] {
        if let Some(v) = m.get(key) {
            metadata.insert(key.into(), v.clone());
        }
    }
    let grouped = !matches!(m.get("eventGroupId"), None | Some(Value::Null));
    metadata.insert("grouped".into(), Value::Bool(grouped));
    let mut line = Map::new();
    line.insert("name".into(), Value::String(name.into()));
    if let Some(data) = job.get("data") {
        line.insert("data".into(), data.clone());
    }
    line.insert("metadata".into(), Value::Object(metadata));
    Value::Object(line).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `handle` on a runtime of its own (none of these jobs reaches the database).
    fn handle_now(s: &Subscribers, name: &str, data: &str) -> Outcome {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(s.handle(name, data))
    }

    // Expected lines: what record-events.ts writes for the same job, from `node -e`.
    #[test]
    fn event_log_line_is_written_as_record_events_writes_it() {
        let job = r#"{"data":{"id":"cart_01","nested":{"b":1,"a":[1.5,"xé"]}},"metadata":{"source":"cart","object":"cart","action":"created","eventGroupId":"g1","created_at":"2026-01-01T00:00:00.000Z"}}"#;
        assert_eq!(
            record_events_line("cart.cart.created", job).unwrap(),
            r#"{"name":"cart.cart.created","data":{"id":"cart_01","nested":{"b":1,"a":[1.5,"xé"]}},"metadata":{"source":"cart","object":"cart","action":"created","grouped":true}}"#
        );
        assert_eq!(
            record_events_line(
                "cart.created",
                r#"{"data":{"id":"cart_01"},"metadata":{"eventGroupId":null}}"#
            )
            .unwrap(),
            r#"{"name":"cart.created","data":{"id":"cart_01"},"metadata":{"grouped":false}}"#
        );
        assert_eq!(
            record_events_line("x", "{}").unwrap(),
            r#"{"name":"x","metadata":{"grouped":false}}"#
        );
    }

    fn complete(returnvalue: &str, subscribers: usize) -> Outcome {
        Outcome::Complete {
            returnvalue: returnvalue.into(),
            subscribers,
        }
    }

    #[test]
    fn events_without_subscribers_are_completed() {
        let s = Subscribers {
            event_log: None,
            db: None,
        };
        assert_eq!(handle_now(&s, "cart.created", "{}"), complete("[]", 0));
    }

    // The data `POST /hooks/payment/system_default` publishes (`{ provider, payload: { data,
    // rawData, headers } }`, rawData a serialized Buffer).
    const SYSTEM_WEBHOOK: &str = r#"{"data":{"provider":"system_default","payload":{"data":{"a":1},"rawData":{"type":"Buffer","data":[123,125]},"headers":{"content-type":"application/json"}}},"metadata":{}}"#;

    #[test]
    fn system_provider_webhooks_do_nothing() {
        let s = Subscribers {
            event_log: None,
            db: None,
        };
        assert_eq!(
            handle_now(&s, "payment.webhook_received", SYSTEM_WEBHOOK),
            complete("[null]", 1)
        );
        assert_eq!(
            handle_now(
                &s,
                "payment.webhook_received",
                r#"{"data":{"provider":"pp_system_default"}}"#
            ),
            complete("[null]", 1)
        );
        for other in [
            r#"{"data":{"provider":"stripe"}}"#,
            r#"{"data":{"provider":"system"}}"#,
            r#"{"data":{"provider":1}}"#,
            r#"{"data":{}}"#,
            r#"{}"#,
        ] {
            let Outcome::Fail { reason } = handle_now(&s, "payment.webhook_received", other) else {
                panic!("completed {other}")
            };
            assert!(reason.contains("payment-webhook-handler"));
        }
    }

    #[test]
    fn order_notifications_without_an_address_write_nothing() {
        let s = Subscribers {
            event_log: None,
            db: None,
        };
        for nothing in [
            r#"{"data":{"id":"order_1"}}"#,
            r#"{"data":{"order":{"id":"order_1"}}}"#,
            r#"{"data":{"order":{"id":"order_1","email":null}}}"#,
            r#"{"data":{"order":null}}"#,
        ] {
            assert_eq!(
                handle_now(&s, "order.created", nothing),
                complete("[null]", 1),
                "{nothing}"
            );
        }
        for written in [
            r#"{"data":{"order":{"id":"order_1","email":"a@example.com"}}}"#,
            r#"{"data":{"order":[{"email":"a@example.com"}]}}"#,
            // `pickValueFromObject` returns a string met on the way: `to` is "order_1".
            r#"{"data":{"order":"order_1"}}"#,
            r#"{"data":null}"#,
            r#"{}"#,
        ] {
            let Outcome::Fail { reason } = handle_now(&s, "order.created", written) else {
                panic!("completed {written}")
            };
            assert!(reason.contains("configurable-notifications-handler"));
        }
        assert_eq!(
            s.named("order.created"),
            vec!["configurable-notifications-handler"]
        );
    }

    #[test]
    fn order_notifications_with_an_address_are_rows() {
        let of = |data: &str| notification(Some(&serde_json::from_str(data).unwrap()));
        let row = |to: &str, id: Option<&str>, data: &str| {
            Notification::Written(NewNotification {
                to: to.into(),
                resource_id: id.map(Into::into),
                data: serde_json::from_str(data).unwrap(),
            })
        };
        assert_eq!(
            of(r#"{"order":{"id":"order_1","email":"a@example.com"}}"#),
            row(
                "a@example.com",
                Some("order_1"),
                r#"{"order_id":"order_1"}"#
            )
        );
        assert_eq!(
            of(r#"{"order":{"email":"a@example.com"}}"#),
            row("a@example.com", None, "{}")
        );
        assert_eq!(
            of(r#"{"order":{"email":"a@example.com","id":null}}"#),
            row("a@example.com", None, r#"{"order_id":null}"#)
        );
        // `pickValueFromObject` returns a string met on the way, for both paths.
        assert_eq!(
            of(r#"{"order":"order_1"}"#),
            row("order_1", Some("order_1"), r#"{"order_id":"order_1"}"#)
        );
        assert_eq!(of(r#"{"order":{"id":"o"}}"#), Notification::Nothing);
        for odd in [
            r#"{"order":{"email":""}}"#,
            r#"{"order":{"email":1}}"#,
            r#"{"order":{"email":"a@example.com","id":2}}"#,
            r#"{"order":[{"email":"a@example.com"}]}"#,
        ] {
            assert_eq!(of(odd), Notification::NotPorted, "{odd}");
        }
    }

    #[test]
    fn event_log_is_appended() {
        let path =
            std::env::temp_dir().join(format!("rustdusa-worker-test-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let s = Subscribers {
            event_log: Some(path.clone()),
            db: None,
        };
        for _ in 0..2 {
            assert_eq!(
                handle_now(&s, "cart.created", r#"{"data":{"id":"c"},"metadata":{}}"#),
                complete("[null]", 1)
            );
        }
        // The named subscriber's result, then the wildcard's.
        assert_eq!(
            handle_now(&s, "payment.webhook_received", SYSTEM_WEBHOOK),
            complete("[null,null]", 2)
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let raw_path = format!("{}.raw", path.display());
        let raw = std::fs::read_to_string(&raw_path).unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&raw_path);
        assert_eq!(text.lines().count(), 3);
        // Each `.raw` line carries the line `EVENT_LOG` got, in the same order.
        let lines: Vec<String> = raw
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap();
                v["line"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(lines, text.lines().collect::<Vec<_>>());
    }

    #[test]
    fn raw_line_is_written_as_record_events_writes_it() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05.006789Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let job: Value = serde_json::from_str(
            r#"{"data":{"id":"c"},"metadata":{"source":"cart","eventGroupId":"g1","created_at":"2026-01-01T00:00:00.000Z"}}"#,
        )
        .unwrap();
        let line = record_events_value("cart.created", &job);
        assert_eq!(
            record_events_raw(&line, &job, 42, at),
            r#"{"line":"{\"name\":\"cart.created\",\"data\":{\"id\":\"c\"},\"metadata\":{\"source\":\"cart\",\"grouped\":true}}","metadata":{"source":"cart","eventGroupId":"g1","created_at":"2026-01-01T00:00:00.000Z"},"pid":42,"at":"2026-01-02T03:04:05.006Z"}"#
        );
        // `event.metadata ?? {}`.
        let bare: Value = serde_json::from_str(r#"{"data":1,"metadata":null}"#).unwrap();
        assert!(record_events_raw("x", &bare, 1, at).contains(r#""metadata":{}"#));
    }
}
