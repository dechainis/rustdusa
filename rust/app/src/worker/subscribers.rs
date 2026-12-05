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
//!   email Medusa inserts the notification and, with no provider for the `email` channel (a plain
//!   Medusa has only the local one, on `feed`), marks it `failure`: not ported.
//! - `payment.webhook_received` → `payment-webhook-handler`: the provider's
//!   `getWebhookActionAndData`, then `processPaymentWorkflow` unless the action carries no
//!   session id or is one it ignores. Emitted by `POST /hooks/payment/:provider` (delay 5 s,
//!   3 attempts) for any enabled provider. Ported for the `system` provider
//!   (`pp_system_default`), whose `getWebhookActionAndData` answers `{ action: "not_supported" }`
//!   with no data: the subscriber returns without running the workflow, writing nothing.
//! - `search-ingestion`, for the events of the search indexes declared under `src/search/`: none in
//!   a plain Medusa.
//! - The reference app adds one wildcard subscriber, `reference/src/subscribers/record-events.ts`,
//!   which appends each event to `EVENT_LOG` when it is set (the scenario checker's event log).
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
}

impl Subscribers {
    pub fn from_env() -> Subscribers {
        Subscribers {
            event_log: std::env::var("EVENT_LOG")
                .ok()
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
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
    pub fn handle(&self, name: &str, job_data: &str) -> Outcome {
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
                "configurable-notifications-handler" => notification_writes_nothing(data),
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

/// The port of `record-events.ts`: appends the event's line; its result, `null`, or `{}` for the
/// error Medusa logs (`JSON.stringify` of an `Error`).
fn record_events(name: &str, job: &Value, path: &PathBuf) -> &'static str {
    let line = record_events_value(name, job);
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()));
    match written {
        Ok(()) => "null",
        Err(e) => {
            eprintln!("rustdusa worker: An error occurred while processing {name}: {e}");
            "{}"
        }
    }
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

/// `configurable-notifications-handler` on `order.created` writes nothing when the notification's
/// `to` (`order.email` of the data) is `undefined` or `null`: MikroORM refuses the
/// `notification` row (`to` is required) inside the module's transaction, which rolls back, and
/// the handler logs the error and returns. False for anything else (an address, or data where the
/// handler itself would throw).
fn notification_writes_nothing(data: Option<&Value>) -> bool {
    if !matches!(data, Some(Value::Object(_))) {
        return false;
    }
    matches!(pick("order.email", data), Ok(None) | Ok(Some(Value::Null)))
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
        let s = Subscribers { event_log: None };
        assert_eq!(s.handle("cart.created", "{}"), complete("[]", 0));
    }

    // The data `POST /hooks/payment/system_default` publishes (`{ provider, payload: { data,
    // rawData, headers } }`, rawData a serialized Buffer).
    const SYSTEM_WEBHOOK: &str = r#"{"data":{"provider":"system_default","payload":{"data":{"a":1},"rawData":{"type":"Buffer","data":[123,125]},"headers":{"content-type":"application/json"}}},"metadata":{}}"#;

    #[test]
    fn system_provider_webhooks_do_nothing() {
        let s = Subscribers { event_log: None };
        assert_eq!(
            s.handle("payment.webhook_received", SYSTEM_WEBHOOK),
            complete("[null]", 1)
        );
        assert_eq!(
            s.handle(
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
            let Outcome::Fail { reason } = s.handle("payment.webhook_received", other) else {
                panic!("completed {other}")
            };
            assert!(reason.contains("payment-webhook-handler"));
        }
    }

    #[test]
    fn order_notifications_without_an_address_write_nothing() {
        let s = Subscribers { event_log: None };
        for nothing in [
            r#"{"data":{"id":"order_1"}}"#,
            r#"{"data":{"order":{"id":"order_1"}}}"#,
            r#"{"data":{"order":{"id":"order_1","email":null}}}"#,
            r#"{"data":{"order":null}}"#,
        ] {
            assert_eq!(
                s.handle("order.created", nothing),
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
            let Outcome::Fail { reason } = s.handle("order.created", written) else {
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
    fn event_log_is_appended() {
        let path =
            std::env::temp_dir().join(format!("rustdusa-worker-test-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let s = Subscribers {
            event_log: Some(path.clone()),
        };
        for _ in 0..2 {
            assert_eq!(
                s.handle("cart.created", r#"{"data":{"id":"c"},"metadata":{}}"#),
                complete("[null]", 1)
            );
        }
        // The named subscriber's result, then the wildcard's.
        assert_eq!(
            s.handle("payment.webhook_received", SYSTEM_WEBHOOK),
            complete("[null,null]", 2)
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(text.lines().count(), 3);
    }
}
