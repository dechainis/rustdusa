//! Publishing events on Medusa's bus, for the writes rustdusa serves.
//!
//! Medusa's Redis event bus (`@medusajs/event-bus-redis`) is a BullMQ queue: each event is a job
//! added with BullMQ's own Lua script, and a worker in every Medusa process runs the subscribers.
//! rustdusa adds the same job with the same script (`bullmq/add-prioritized-job.lua`, dumped from
//! the BullMQ version Medusa uses), so subscribers still in Node, a store's own included, see the
//! event exactly as if Medusa had published it. The arguments below were read from BullMQ's
//! source and from what Medusa sends to Redis (`MONITOR`): see `rust/research/events.md`.

use serde_json::{Map, Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

/// BullMQ's key prefix is the bus's class name; the queue name is Medusa's default.
const PREFIX: &str = "RedisEventBusService:events-queue:";
const SCRIPT: &str = include_str!("../bullmq/add-prioritized-job.lua");
/// `EventPriority.DEFAULT` and `EventPriority.LOWEST` (what a module's own events get).
const PRIORITY_DEFAULT: u32 = 100;
const PRIORITY_INTERNAL: u32 = 2_097_151;
/// `EventPriority.CRITICAL`, which a workflow can ask for (`order.placed`).
pub const PRIORITY_CRITICAL: u32 = 10;

pub struct Event {
    pub name: &'static str,
    pub data: Value,
    /// Medusa's metadata, without the dates (`created_at` and `published_at` are set here).
    pub metadata: Map<String, Value>,
    /// A module's own event (`cart.cart.created`), as opposed to a workflow's (`cart.created`).
    pub internal: bool,
}

pub struct Events {
    client: redis::Client,
    connection: Mutex<Option<redis::aio::MultiplexedConnection>>,
    script: redis::Script,
}

impl Events {
    pub fn new(redis_url: &str) -> Result<Events, redis::RedisError> {
        Ok(Events {
            client: redis::Client::open(redis_url)?,
            connection: Mutex::new(None),
            script: redis::Script::new(SCRIPT),
        })
    }

    pub(crate) async fn connection(
        &self,
    ) -> Result<redis::aio::MultiplexedConnection, redis::RedisError> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref() {
            return Ok(connection.clone());
        }
        let connection = self.client.get_multiplexed_async_connection().await?;
        *slot = Some(connection.clone());
        Ok(connection)
    }

    /// Adds one job per event, in order, as Medusa's bus does when a workflow releases its
    /// events.
    pub async fn emit(&self, events: Vec<Event>) -> Result<(), redis::RedisError> {
        self.emit_prioritized(events.into_iter().map(|e| (e, None)).collect())
            .await
    }

    /// As [`Events::emit`], with a priority of its own for the events that carry one (a
    /// workflow's `emitEventStep` with `options.priority`); the others get the bus's default.
    pub async fn emit_prioritized(
        &self,
        events: Vec<(Event, Option<u32>)>,
    ) -> Result<(), redis::RedisError> {
        let mut connection = match self.connection().await {
            Ok(c) => c,
            Err(e) => {
                *self.connection.lock().await = None;
                return Err(e);
            }
        };
        for (event, own_priority) in events {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let stamp =
                crate::medusa_http::iso(chrono::DateTime::<chrono::Utc>::from(SystemTime::now()));
            let mut metadata = event.metadata;
            metadata
                .entry("created_at")
                .or_insert_with(|| stamp.clone().into());
            metadata.insert("published_at".into(), stamp.into());
            let data = json!({ "data": event.data, "metadata": metadata }).to_string();
            let priority = match (own_priority, event.internal) {
                (Some(p), _) => p,
                (None, true) => PRIORITY_INTERNAL,
                (None, false) => PRIORITY_DEFAULT,
            };

            let mut invocation = self.script.prepare_invoke();
            for key in [
                "marker",
                "meta",
                "id",
                "prioritized",
                "delayed",
                "completed",
                "active",
                "events",
                "pc",
            ] {
                invocation.key(format!("{PREFIX}{key}"));
            }
            invocation
                .arg(job_arguments(event.name, now.as_millis() as f64))
                .arg(data)
                .arg(job_options(priority, event.internal));
            let result: Result<redis::Value, _> = invocation.invoke_async(&mut connection).await;
            if let Err(e) = result {
                *self.connection.lock().await = None;
                return Err(e);
            }
        }
        Ok(())
    }
}

/// ARGV[1]: `[key prefix, custom id, name, timestamp, parent key, parent dependencies key,
/// parent, repeat job key, deduplication key, defer parent release]`, packed as msgpackr packs
/// it (the timestamp as a float64, what is unset as nil).
fn job_arguments(name: &str, timestamp_ms: f64) -> Vec<u8> {
    let mut out = vec![0x9a];
    pack_str(&mut out, PREFIX);
    pack_str(&mut out, "");
    pack_str(&mut out, name);
    out.push(0xcb);
    out.extend_from_slice(&timestamp_ms.to_be_bytes());
    out.extend_from_slice(&[0xc0; 6]);
    out
}

/// ARGV[3]: the job's options, `{ removeOnComplete: true, attempts: 1, priority }`, with
/// `internal: true` for a module's own event.
fn job_options(priority: u32, internal: bool) -> Vec<u8> {
    let mut out = vec![0x80 | if internal { 4 } else { 3 }];
    pack_str(&mut out, "removeOnComplete");
    out.push(0xc3);
    pack_str(&mut out, "attempts");
    out.push(0x01);
    pack_str(&mut out, "priority");
    if priority < 128 {
        out.push(priority as u8);
    } else {
        out.push(0xce);
        out.extend_from_slice(&priority.to_be_bytes());
    }
    if internal {
        pack_str(&mut out, "internal");
        out.push(0xc3);
    }
    out
}

fn pack_str(out: &mut Vec<u8>, s: &str) {
    match s.len() {
        n @ 0..=31 => out.push(0xa0 | n as u8),
        n @ 32..=255 => out.extend_from_slice(&[0xd9, n as u8]),
        n => {
            out.push(0xda);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
    }
    out.extend_from_slice(s.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_packed_as_medusa_sends_them() {
        // From Redis MONITOR while Medusa published `cart.created`:
        // "\x9a\xd9\"RedisEventBusService:events-queue:\xa0\xaccart.created\xcbBz$0\xe9\xc8\xd0\x00\xc0\xc0\xc0\xc0\xc0\xc0"
        let packed = job_arguments("cart.created", 1796421360781.0);
        let mut expect = vec![0x9a, 0xd9, 0x22];
        expect.extend_from_slice(b"RedisEventBusService:events-queue:");
        expect.push(0xa0);
        expect.push(0xac);
        expect.extend_from_slice(b"cart.created");
        expect.extend_from_slice(&[0xcb, b'B', b'z', b'$', b'0', 0xe9, 0xc8, 0xd0, 0x00]);
        expect.extend_from_slice(&[0xc0; 6]);
        assert_eq!(packed, expect);
    }

    #[test]
    fn options_carry_the_priority() {
        let default = job_options(PRIORITY_DEFAULT, false);
        assert_eq!(default[0], 0x83);
        assert_eq!(*default.last().unwrap(), 100);
        let internal = job_options(PRIORITY_INTERNAL, true);
        assert_eq!(internal[0], 0x84);
        assert!(
            internal
                .windows(5)
                .any(|w| w == [0xce, 0x00, 0x1f, 0xff, 0xff])
        );
    }
}
