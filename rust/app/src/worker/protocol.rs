//! BullMQ's worker protocol on Medusa's `events-queue`, as BullMQ 6.7.6 runs it.
//!
//! A BullMQ worker never touches the queue's keys itself: it runs BullMQ's Lua scripts, which move
//! a job from `wait`/`prioritized` to `active` under a lock (`moveToActive`), from `active` to
//! `completed`/`failed` (`moveToFinished`, which also hands back the next job), renew the lock
//! (`extendLock`) and put back the jobs of a worker that died (`moveStalledJobsToWait`). The scripts
//! are dumped from the BullMQ version Medusa uses (`reference/src/scripts/dump-bullmq-worker.js` →
//! `rust/app/bullmq/*.lua`); this file builds their keys and arguments exactly as
//! `bullmq/dist/cjs/classes/redis-queue-backend.js` does, and reads their answers. See
//! `rust/research/workers.md`.

use serde_json::Value as Json;

/// `new Worker("events-queue", ..., { prefix: "RedisEventBusService" })` in
/// `@medusajs/event-bus-redis`: the same queue `events.rs` publishes to.
pub const QUEUE: &str = "RedisEventBusService:events-queue";

/// The worker options Medusa leaves at BullMQ's defaults (`eventBusRedisWorkerOptions` is `{}`).
pub const LOCK_DURATION_MS: u64 = 30_000;
pub const LOCK_RENEW_MS: u64 = LOCK_DURATION_MS / 2;
pub const STALLED_INTERVAL_MS: u64 = 30_000;
pub const MAX_STALLED_COUNT: u32 = 1;
/// `drainDelay` (seconds): how long an idle worker blocks on the marker before polling again.
pub const DRAIN_DELAY_S: f64 = 5.0;
/// `maximumBlockTimeout` of the Redis backend (seconds).
pub const MAX_BLOCK_S: f64 = 10.0;
/// `minimumBlockTimeout` of a Redis that can block for 1 ms (6.0 and later).
pub const MIN_BLOCK_S: f64 = 0.001;

pub const MOVE_TO_ACTIVE: &str = include_str!("../../bullmq/move-to-active.lua");
pub const MOVE_TO_FINISHED: &str = include_str!("../../bullmq/move-to-finished.lua");
pub const EXTEND_LOCK: &str = include_str!("../../bullmq/extend-lock.lua");
pub const MOVE_STALLED_JOBS_TO_WAIT: &str =
    include_str!("../../bullmq/move-stalled-jobs-to-wait.lua");

/// `queueKeys[name]`: `RedisEventBusService:events-queue:<name>`.
pub fn key(name: &str) -> String {
    format!("{QUEUE}:{name}")
}

/// `queueKeys['']`, the prefix of every job's own key.
pub fn prefix() -> String {
    key("")
}

/// KEYS of `moveToActive` (11).
pub fn move_to_active_keys() -> Vec<String> {
    [
        "wait",
        "active",
        "prioritized",
        "events",
        "stalled",
        "limiter",
        "delayed",
        "paused",
        "meta",
        "pc",
        "marker",
    ]
    .into_iter()
    .map(key)
    .collect()
}

/// KEYS of `moveToFinished` (14) for `target` (`completed` or `failed`).
pub fn move_to_finished_keys(target: &str, job_id: &str) -> Vec<String> {
    let mut keys: Vec<String> = [
        "wait",
        "active",
        "prioritized",
        "events",
        "stalled",
        "limiter",
        "delayed",
        "paused",
        "meta",
        "pc",
    ]
    .into_iter()
    .map(key)
    .collect();
    keys.push(key(target));
    keys.push(key(job_id));
    keys.push(key(&format!("metrics:{target}")));
    keys.push(key("marker"));
    keys
}

/// KEYS of `moveStalledJobsToWait` (9).
pub fn move_stalled_keys() -> Vec<String> {
    [
        "stalled",
        "wait",
        "active",
        "stalled-check",
        "meta",
        "paused",
        "marker",
        "events",
        "repeat",
    ]
    .into_iter()
    .map(key)
    .collect()
}

/// A value packed as BullMQ packs its script options: `new Packr({ useRecords: false,
/// encodeUndefinedAsNil: true })` from msgpackr. Maps are always map16, as msgpackr writes them.
#[derive(Debug, Clone, PartialEq)]
pub enum Pack {
    Nil,
    Bool(bool),
    Int(i64),
    Str(String),
    Array(Vec<Pack>),
    Map(Vec<(String, Pack)>),
}

impl Pack {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Pack::Nil => out.push(0xc0),
            Pack::Bool(b) => out.push(if *b { 0xc3 } else { 0xc2 }),
            Pack::Int(n) => write_int(out, *n),
            Pack::Str(s) => write_str(out, s),
            Pack::Array(items) => {
                let n = items.len();
                if n < 16 {
                    out.push(0x90 | n as u8);
                } else if n < 0x10000 {
                    out.push(0xdc);
                    out.extend_from_slice(&(n as u16).to_be_bytes());
                } else {
                    out.push(0xdd);
                    out.extend_from_slice(&(n as u32).to_be_bytes());
                }
                for item in items {
                    item.write(out);
                }
            }
            Pack::Map(entries) => {
                let n = entries.len();
                if n < 0x10000 {
                    out.push(0xde);
                    out.extend_from_slice(&(n as u16).to_be_bytes());
                } else {
                    out.push(0xdf);
                    out.extend_from_slice(&(n as u32).to_be_bytes());
                }
                for (k, v) in entries {
                    write_str(out, k);
                    v.write(out);
                }
            }
        }
    }
}

/// msgpackr's integers: the smallest unsigned form up to 32 bits, the smallest signed one down to
/// -2^31, a float64 beyond (msgpackr writes non-32-bit numbers as doubles).
fn write_int(out: &mut Vec<u8>, n: i64) {
    if (0..0x80).contains(&n) {
        out.push(n as u8);
    } else if (0..0x100).contains(&n) {
        out.extend_from_slice(&[0xcc, n as u8]);
    } else if (0..0x10000).contains(&n) {
        out.push(0xcd);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if (0..0x1_0000_0000).contains(&n) {
        out.push(0xce);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else if (-0x20..0).contains(&n) {
        out.push(n as i8 as u8);
    } else if (-0x80..0).contains(&n) {
        out.extend_from_slice(&[0xd0, n as i8 as u8]);
    } else if (-0x8000..0).contains(&n) {
        out.push(0xd1);
        out.extend_from_slice(&(n as i16).to_be_bytes());
    } else if (-0x8000_0000..0).contains(&n) {
        out.push(0xd2);
        out.extend_from_slice(&(n as i32).to_be_bytes());
    } else {
        out.push(0xcb);
        out.extend_from_slice(&(n as f64).to_be_bytes());
    }
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    match s.len() {
        n @ 0..=31 => out.push(0xa0 | n as u8),
        n @ 32..=255 => out.extend_from_slice(&[0xd9, n as u8]),
        n @ 256..=0xffff => {
            out.push(0xda);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(0xdb);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
    }
    out.extend_from_slice(s.as_bytes());
}

fn map(entries: Vec<(&str, Pack)>) -> Pack {
    Pack::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

/// ARGV[3] of `moveToActive`: `pack({ token, lockDuration, limiter, name })`. Medusa sets neither
/// a limiter nor a worker name, so both go as nil.
pub fn move_to_active_opts(token: &str) -> Vec<u8> {
    map(vec![
        ("token", Pack::Str(token.into())),
        ("lockDuration", Pack::Int(LOCK_DURATION_MS as i64)),
        ("limiter", Pack::Nil),
        ("name", Pack::Nil),
    ])
    .to_bytes()
}

/// ARGV[8] of `moveToFinished`, as `moveToFinishedArgs` packs it.
pub fn move_to_finished_opts(token: &str, keep_jobs: Pack, attempts: Option<i64>) -> Vec<u8> {
    map(vec![
        ("token", Pack::Str(token.into())),
        ("name", Pack::Nil),
        ("keepJobs", keep_jobs),
        ("limiter", Pack::Nil),
        ("lockDuration", Pack::Int(LOCK_DURATION_MS as i64)),
        ("attempts", attempts.map_or(Pack::Nil, Pack::Int)),
        ("maxMetricsSize", Pack::Str(String::new())),
        ("fpof", Pack::Bool(false)),
        ("cpof", Pack::Bool(false)),
        ("idof", Pack::Bool(false)),
        ("rdof", Pack::Bool(false)),
    ])
    .to_bytes()
}

/// `getKeepJobs(job.opts.removeOnComplete | removeOnFail, workerKeepJobs)`. Medusa's worker sets
/// neither option, so a job without its own goes to `{ count: -1 }` (kept); Medusa's events carry
/// `removeOnComplete: true` (`{ count: 0 }`: removed when completed).
pub fn keep_jobs(remove: Option<&Json>) -> Pack {
    let count = |n: i64| map(vec![("count", Pack::Int(n))]);
    match remove {
        None | Some(Json::Null) | Some(Json::Bool(false)) => count(-1),
        Some(Json::Bool(true)) => count(0),
        Some(Json::Number(n)) => count(n.as_i64().unwrap_or(0)),
        Some(Json::Object(o)) => Pack::Map(
            o.iter()
                .filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), Pack::Int(n))))
                .collect(),
        ),
        Some(_) => count(0),
    }
}

/// A job as `moveToActive` hands it over: its id and its hash (`HGETALL`).
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: String,
    pub name: String,
    /// The job's data as stored: Medusa's `{"data": ..., "metadata": ...}` as JSON text.
    pub data: String,
    /// The stored options (`opts`), parsed.
    pub opts: Json,
    /// `defa`: a failure deferred by the stalled checker ("job stalled more than allowable
    /// limit"); the worker must fail the job with it instead of running it.
    pub deferred_failure: Option<String>,
}

impl Job {
    pub fn priority(&self) -> Option<i64> {
        self.opts.get("priority").and_then(Json::as_i64)
    }

    pub fn attempts(&self) -> Option<i64> {
        self.opts.get("attempts").and_then(Json::as_i64)
    }

    pub fn internal(&self) -> bool {
        self.opts.get("internal").and_then(Json::as_bool) == Some(true)
    }
}

/// What `moveToActive` (or `moveToFinished` with fetch-next) answered.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    /// A job, now active and locked with the caller's token.
    Job(Job),
    /// No job. `delay_until` is the next delayed job's timestamp (0 if none); `rate_limit_ms`
    /// is set when the queue is rate limited (Medusa sets no limiter).
    Empty {
        rate_limit_ms: i64,
        delay_until: i64,
    },
}

/// `raw2NextJobData`: `{HGETALL job, jobId, rateLimitDelay, delayUntil}`, with `0` in place of
/// the hash when there is no job.
pub fn parse_next(value: &redis::Value) -> Result<Next, String> {
    let redis::Value::Array(parts) = value else {
        return Ok(Next::Empty {
            rate_limit_ms: 0,
            delay_until: 0,
        });
    };
    let int = |i: usize| parts.get(i).and_then(as_i64).unwrap_or(0);
    match parts.first() {
        Some(redis::Value::Array(fields)) => {
            let id = parts.get(1).and_then(as_string).ok_or("job without id")?;
            Ok(Next::Job(job_from_hash(id, fields)?))
        }
        _ => Ok(Next::Empty {
            rate_limit_ms: int(2),
            delay_until: int(3),
        }),
    }
}

fn job_from_hash(id: String, fields: &[redis::Value]) -> Result<Job, String> {
    let (mut name, mut data, mut opts, mut defa) = (None, None, None, None);
    for pair in fields.chunks(2) {
        let (Some(k), Some(v)) = (
            pair.first().and_then(as_string),
            pair.get(1).and_then(as_string),
        ) else {
            continue;
        };
        match k.as_str() {
            "name" => name = Some(v),
            "data" => data = Some(v),
            "opts" => opts = Some(v),
            "defa" => defa = Some(v),
            _ => {}
        }
    }
    let opts = match opts {
        Some(text) => serde_json::from_str(&text).map_err(|e| format!("job {id} opts: {e}"))?,
        None => Json::Object(Default::default()),
    };
    Ok(Job {
        name: name.ok_or_else(|| format!("job {id} without a name"))?,
        data: data.unwrap_or_else(|| "{}".into()),
        opts,
        deferred_failure: defa,
        id,
    })
}

fn as_string(v: &redis::Value) -> Option<String> {
    match v {
        redis::Value::BulkString(b) => String::from_utf8(b.clone()).ok(),
        redis::Value::SimpleString(s) => Some(s.clone()),
        redis::Value::Int(n) => Some(n.to_string()),
        _ => None,
    }
}

pub fn as_i64(v: &redis::Value) -> Option<i64> {
    match v {
        redis::Value::Int(n) => Some(*n),
        redis::Value::BulkString(b) => std::str::from_utf8(b).ok()?.parse().ok(),
        redis::Value::SimpleString(s) => s.parse().ok(),
        redis::Value::Double(d) => Some(*d as i64),
        _ => None,
    }
}

/// `getBlockTimeout(blockUntil)` (seconds): until the next delayed job, between the minimum and
/// the maximum, or `drainDelay` when nothing is delayed. Zero or less: do not block.
pub fn block_timeout(block_until: i64, now_ms: i64) -> f64 {
    if block_until > 0 {
        let delay = block_until - now_ms;
        if delay <= 0 {
            delay as f64
        } else if (delay as f64) < MIN_BLOCK_S * 1000.0 {
            MIN_BLOCK_S
        } else {
            (delay as f64 / 1000.0).min(MAX_BLOCK_S)
        }
    } else {
        DRAIN_DELAY_S.max(MIN_BLOCK_S)
    }
}

/// `moveToFinished`'s error codes (`finished-errors.js`).
pub fn finished_error(code: i64) -> &'static str {
    match code {
        -1 => "missing key",
        -2 => "missing lock",
        -3 => "not in the active set",
        -4 => "pending children",
        -6 => "lock not owned by this worker",
        -9 => "failed children",
        _ => "unknown error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    // The expected bytes are what BullMQ's own packer (msgpackr with BullMQ's options) writes for
    // the same object, from `node -e` in reference/.
    #[test]
    fn move_to_active_opts_are_packed_as_bullmq_packs_them() {
        assert_eq!(
            hex(&move_to_active_opts("w:0")),
            "de0004a5746f6b656ea3773a30ac6c6f636b4475726174696f6ecd7530a76c696d69746572c0a46e616d65c0"
        );
    }

    #[test]
    fn move_to_finished_opts_are_packed_as_bullmq_packs_them() {
        let keep = keep_jobs(Some(&Json::Bool(true)));
        assert_eq!(
            hex(&move_to_finished_opts("w:0", keep, Some(1))),
            "de000ba5746f6b656ea3773a30a46e616d65c0a86b6565704a6f6273de0001a5636f756e7400a76c696d69746572c0ac6c6f636b4475726174696f6ecd7530a8617474656d70747301ae6d61784d65747269637353697a65a0a466706f66c2a463706f66c2a469646f66c2a472646f66c2"
        );
    }

    #[test]
    fn keep_jobs_follows_get_keep_jobs() {
        assert_eq!(hex(&keep_jobs(None).to_bytes()), "de0001a5636f756e74ff");
        assert_eq!(
            keep_jobs(Some(&Json::Bool(true))),
            map(vec![("count", Pack::Int(0))])
        );
        assert_eq!(
            keep_jobs(Some(&serde_json::json!(5))),
            map(vec![("count", Pack::Int(5))])
        );
        assert_eq!(
            keep_jobs(Some(&serde_json::json!({"age": 86400, "count": 1000}))),
            map(vec![("age", Pack::Int(86400)), ("count", Pack::Int(1000))])
        );
    }

    #[test]
    fn integers_take_msgpackr_forms() {
        let bytes = |n| Pack::Int(n).to_bytes();
        assert_eq!(bytes(127), vec![0x7f]);
        assert_eq!(bytes(200), vec![0xcc, 200]);
        assert_eq!(bytes(2_097_151), vec![0xce, 0x00, 0x1f, 0xff, 0xff]);
        assert_eq!(bytes(-1), vec![0xff]);
        assert_eq!(bytes(-100), vec![0xd0, 0x9c]);
    }

    #[test]
    fn keys_are_the_bus_queue_keys() {
        let keys = move_to_finished_keys("completed", "7");
        assert_eq!(keys.len(), 14);
        assert_eq!(keys[0], "RedisEventBusService:events-queue:wait");
        assert_eq!(keys[10], "RedisEventBusService:events-queue:completed");
        assert_eq!(keys[11], "RedisEventBusService:events-queue:7");
        assert_eq!(
            keys[12],
            "RedisEventBusService:events-queue:metrics:completed"
        );
        assert_eq!(keys[13], "RedisEventBusService:events-queue:marker");
        assert_eq!(move_to_active_keys().len(), 11);
        assert_eq!(
            move_stalled_keys()[3],
            "RedisEventBusService:events-queue:stalled-check"
        );
    }

    #[test]
    fn next_job_is_read_from_the_script_answer() {
        use redis::Value::{Array, BulkString, Int};
        let s = |t: &str| BulkString(t.as_bytes().to_vec());
        let answer = Array(vec![
            Array(vec![
                s("name"),
                s("cart.created"),
                s("data"),
                s(r#"{"data":{"id":"cart_1"},"metadata":{}}"#),
                s("opts"),
                s(r#"{"removeOnComplete":true,"attempts":1,"priority":100}"#),
                s("ats"),
                s("1"),
            ]),
            s("12"),
            Int(0),
            Int(0),
        ]);
        let Next::Job(job) = parse_next(&answer).unwrap() else {
            panic!("no job")
        };
        assert_eq!(job.id, "12");
        assert_eq!(job.name, "cart.created");
        assert_eq!(job.priority(), Some(100));
        assert_eq!(job.attempts(), Some(1));
        assert!(!job.internal());
        assert_eq!(job.deferred_failure, None);

        let empty = Array(vec![Int(0), Int(0), Int(0), Int(1_800_000_000_000)]);
        assert_eq!(
            parse_next(&empty).unwrap(),
            Next::Empty {
                rate_limit_ms: 0,
                delay_until: 1_800_000_000_000
            }
        );
    }

    #[test]
    fn block_timeout_follows_the_worker() {
        assert_eq!(block_timeout(0, 1000), DRAIN_DELAY_S);
        assert_eq!(block_timeout(1500, 1000), 0.5);
        assert_eq!(block_timeout(100_000, 1000), MAX_BLOCK_S);
        assert!(block_timeout(900, 1000) <= 0.0);
    }
}
