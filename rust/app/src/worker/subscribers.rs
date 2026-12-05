//! The subscribers of a plain Medusa 2.23, and what rustdusa's worker does with each event.
//!
//! Medusa's bus worker (`RedisEventBusService.worker_` in `@medusajs/event-bus-redis`) runs every
//! subscriber of the job's event name, then the wildcard (`*`) ones, and completes the job with
//! their results (a subscriber that throws is logged and still completes the job when the job has
//! one attempt, as all of Medusa's have). A plain Medusa registers (see `rust/research/workers.md`):
//!
//! - `order.created` → `configurable-notifications-handler` (`@medusajs/medusa/subscribers`): a
//!   notification through the notification module. No core workflow of 2.23 emits that name.
//! - `payment.webhook_received` → `payment-webhook-handler`: runs `processPaymentWorkflow`.
//!   Emitted by `POST /hooks/payment/:provider`, which a store with only the `system` provider
//!   never receives.
//! - `search-ingestion`, for the events of the search indexes declared under `src/search/`: none in
//!   a plain Medusa.
//! - The reference app adds one wildcard subscriber, `reference/src/subscribers/record-events.ts`,
//!   which appends each event to `EVENT_LOG` when it is set (the scenario checker's event log).
//!
//! rustdusa ports the event log and nothing else yet. A job whose event has no subscriber is
//! completed, as Medusa's worker completes it. A job whose event has a subscriber that is not
//! ported is failed with a reason naming it: it stays in the queue's failed set (Medusa's jobs keep
//! failed jobs), where a Node worker can retry it, instead of being completed without its work.

use serde_json::{Map, Value};
use std::io::Write;
use std::path::PathBuf;

/// Plain Medusa's subscribers, by event, that rustdusa does not port yet.
pub const NOT_PORTED: &[(&str, &str)] = &[
    ("order.created", "configurable-notifications-handler"),
    ("payment.webhook_received", "payment-webhook-handler"),
];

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
        NOT_PORTED
            .iter()
            .filter(|(event, _)| *event == name)
            .map(|(_, id)| *id)
            .collect()
    }

    /// Runs the event's subscribers on the job's data (`{"data", "metadata"}` as JSON text).
    pub fn handle(&self, name: &str, job_data: &str) -> Outcome {
        let missing = self.named(name);
        if !missing.is_empty() {
            return Outcome::Fail {
                reason: format!(
                    "rustdusa worker: the subscribers of {name} are not ported ({}); retry this job with a Medusa worker",
                    missing.join(", ")
                ),
            };
        }
        let Some(path) = &self.event_log else {
            return Outcome::Complete {
                returnvalue: "[]".into(),
                subscribers: 0,
            };
        };
        let line = match record_events_line(name, job_data) {
            Ok(line) => line,
            Err(e) => {
                return Outcome::Fail {
                    reason: format!("rustdusa worker: job data: {e}"),
                };
            }
        };
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(format!("{line}\n").as_bytes()));
        // Medusa logs a subscriber's error and still completes the job (one attempt); its result
        // is the error, which `JSON.stringify` writes as `{}`.
        match written {
            Ok(()) => Outcome::Complete {
                returnvalue: "[null]".into(),
                subscribers: 1,
            },
            Err(e) => {
                eprintln!("rustdusa worker: An error occurred while processing {name}: {e}");
                Outcome::Complete {
                    returnvalue: "[{}]".into(),
                    subscribers: 1,
                }
            }
        }
    }
}

/// The line `record-events.ts` appends: `JSON.stringify({ name, data, metadata: { source,
/// object, action, grouped } })`, where `JSON.stringify` leaves out what is undefined.
pub fn record_events_line(name: &str, job_data: &str) -> Result<String, serde_json::Error> {
    let job: Value = serde_json::from_str(job_data)?;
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
    serde_json::to_string(&Value::Object(line))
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

    #[test]
    fn events_without_subscribers_are_completed() {
        let s = Subscribers { event_log: None };
        assert_eq!(
            s.handle("cart.created", "{}"),
            Outcome::Complete {
                returnvalue: "[]".into(),
                subscribers: 0
            }
        );
    }

    #[test]
    fn events_with_subscribers_not_ported_are_failed() {
        let s = Subscribers { event_log: None };
        let Outcome::Fail { reason } = s.handle("payment.webhook_received", "{}") else {
            panic!("completed")
        };
        assert!(reason.contains("payment-webhook-handler"));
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
                Outcome::Complete {
                    returnvalue: "[null]".into(),
                    subscribers: 1
                }
            );
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(text.lines().count(), 2);
    }
}
