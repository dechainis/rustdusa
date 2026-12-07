//! The consumer of Medusa's event bus, in place of the worker of a Medusa in `worker`/`shared`
//! mode. Off unless `RUSTDUSA_WORKER=on`.
//!
//! Medusa's Redis event bus (`@medusajs/event-bus-redis`) consumes `events-queue` with a BullMQ
//! `Worker`, created only when Medusa runs in `shared` or `worker` mode (`MEDUSA_WORKER_MODE`). With
//! Medusa in `server` mode nothing consumes the queue; this worker does, with the same protocol as
//! BullMQ 6.7.6 (`protocol.rs`: BullMQ's own Lua scripts, the same keys, tokens, locks and stalled
//! checks), one job at a time as Medusa's worker (concurrency 1). Each job's event goes to the
//! subscribers in `subscribers.rs`: an event no plain-Medusa subscriber listens to is completed,
//! as is one whose subscriber does nothing for its data (a system-provider webhook, an
//! `order.created` without an address); an event whose subscriber would do work that is not
//! ported is failed with a reason.
//!
//! Run it as the queue's only consumer: Medusa in `server` mode. Next to a Medusa worker, the two
//! would compete for the same jobs, and a job meant for a Node subscriber could land here.
//!
//! What a Medusa worker process also runs and this does not (see `rust/research/workers.md`): the
//! workflow engine's queues (`bull:medusa-workflows`, `bull:medusa-workflows-jobs`,
//! `bull:workflows-cleaner`) and scheduled jobs. Until those are ported, a deployment keeps one
//! Medusa in `worker` mode for them, with its event bus pointed elsewhere, or does without them.
//!
//! Every job is logged on stdout (`rustdusa worker: ...`), with Medusa's own "Processing" line for
//! workflow events.

pub mod protocol;
pub mod subscribers;

use protocol::{Job, Next};
use redis::aio::MultiplexedConnection;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subscribers::{Outcome, Subscribers};

/// `RUSTDUSA_WORKER=on`.
pub fn enabled() -> bool {
    std::env::var("RUSTDUSA_WORKER").as_deref() == Ok("on")
}

/// Starts the worker on Medusa's Redis (`REDIS_URL`) in the background; `db` is Medusa's
/// database, which the subscribers that write use.
pub fn spawn(redis_url: &str, db: sqlx::PgPool) -> Result<(), redis::RedisError> {
    let mut subscribers = Subscribers::from_env();
    subscribers.db = Some(db);
    let worker = Worker::new(redis_url, subscribers)?;
    println!(
        "rustdusa worker: consuming {} as worker {}",
        protocol::QUEUE,
        worker.id
    );
    tokio::spawn(async move { worker.run().await });
    Ok(())
}

pub struct Worker {
    client: redis::Client,
    /// `worker.id`, a random UUID; a lock's token is `<id>:<n>`.
    pub id: String,
    subscribers: Subscribers,
    move_to_active: redis::Script,
    move_to_finished: redis::Script,
    extend_lock: redis::Script,
    move_stalled: redis::Script,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// A random UUID v4, as `randomUUID()`.
fn uuid() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("random bytes");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

impl Worker {
    pub fn new(redis_url: &str, subscribers: Subscribers) -> Result<Worker, redis::RedisError> {
        Ok(Worker {
            client: redis::Client::open(redis_url)?,
            id: uuid(),
            subscribers,
            move_to_active: redis::Script::new(protocol::MOVE_TO_ACTIVE),
            move_to_finished: redis::Script::new(protocol::MOVE_TO_FINISHED),
            extend_lock: redis::Script::new(protocol::EXTEND_LOCK),
            move_stalled: redis::Script::new(protocol::MOVE_STALLED_JOBS_TO_WAIT),
        })
    }

    /// Runs until the process ends, reconnecting after an error as BullMQ does (`runRetryDelay`
    /// is 15 s; here 1 s, the queue being local).
    pub async fn run(self) {
        let worker = std::sync::Arc::new(self);
        let stalled = worker.clone();
        tokio::spawn(async move { stalled.stalled_checker().await });
        loop {
            if let Err(e) = worker.main_loop().await {
                eprintln!("rustdusa worker: {e}");
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// `startStalledCheckTimer`: every `stalledInterval`, `moveStalledJobsToWait` puts back into
    /// `wait` the active jobs whose lock expired (their worker died), and fails on its next run a
    /// job that stalled more than `maxStalledCount` times.
    async fn stalled_checker(&self) {
        loop {
            match self.check_stalled().await {
                Ok(ids) if !ids.is_empty() => {
                    println!(
                        "rustdusa worker: stalled jobs back to wait: {}",
                        ids.join(", ")
                    )
                }
                Ok(_) => {}
                Err(e) => eprintln!("rustdusa worker: stalled check: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(protocol::STALLED_INTERVAL_MS)).await;
        }
    }

    pub async fn check_stalled(&self) -> Result<Vec<String>, redis::RedisError> {
        let mut conn = self.client.get_multiplexed_async_connection().await?;
        let mut call = self.move_stalled.prepare_invoke();
        for k in protocol::move_stalled_keys() {
            call.key(k);
        }
        call.arg(protocol::MAX_STALLED_COUNT)
            .arg(protocol::prefix())
            .arg(now_ms())
            .arg(protocol::STALLED_INTERVAL_MS);
        call.invoke_async(&mut conn).await
    }

    /// `Worker.mainLoop` with concurrency 1: fetch a job (`moveToActive`), run it, finish it
    /// (`moveToFinished`, which hands back the next job); when the queue is drained, block on the
    /// marker (`BZPOPMIN`) until a job is added or the next delayed one is due.
    async fn main_loop(&self) -> Result<(), String> {
        let err = |e: redis::RedisError| e.to_string();
        let mut conn = self
            .client
            .get_multiplexed_async_connection()
            .await
            .map_err(err)?;
        let mut blocking = self
            .client
            .get_multiplexed_async_connection()
            .await
            .map_err(err)?;
        let (mut drained, mut block_until, mut n) = (false, 0i64, 0u64);
        loop {
            if drained {
                block_until = self
                    .wait_for_job(&mut blocking, block_until)
                    .await
                    .map_err(err)?;
                if block_until > 0 && block_until - now_ms() >= 1 {
                    continue;
                }
            }
            let token = format!("{}:{n}", self.id);
            n += 1;
            let mut next = self.fetch(&mut conn, &token).await?;
            loop {
                match next {
                    Next::Job(job) => next = self.process(&mut conn, job, &token).await?,
                    Next::Empty {
                        rate_limit_ms,
                        delay_until,
                    } => {
                        if rate_limit_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(rate_limit_ms as u64)).await;
                        }
                        drained = true;
                        block_until = delay_until.max(0);
                        break;
                    }
                }
            }
        }
    }

    /// `waitForJob`: `BZPOPMIN marker timeout`; the popped score is when to fetch (0: now, else
    /// the next delayed job's time). A timeout fetches too.
    async fn wait_for_job(
        &self,
        blocking: &mut MultiplexedConnection,
        block_until: i64,
    ) -> Result<i64, redis::RedisError> {
        let timeout = protocol::block_timeout(block_until, now_ms());
        if timeout <= 0.0 {
            return Ok(0);
        }
        let popped: redis::Value = redis::cmd("BZPOPMIN")
            .arg(protocol::key("marker"))
            .arg(timeout)
            .query_async(blocking)
            .await?;
        let score = match popped {
            redis::Value::Array(parts) => parts.get(2).and_then(protocol::as_i64),
            _ => None,
        };
        Ok(match score {
            // A later delayed job does not push back an earlier wake-up.
            Some(score) if block_until > 0 && score > block_until => block_until,
            Some(score) => score,
            None => 0,
        })
    }

    async fn fetch(&self, conn: &mut MultiplexedConnection, token: &str) -> Result<Next, String> {
        let mut call = self.move_to_active.prepare_invoke();
        for k in protocol::move_to_active_keys() {
            call.key(k);
        }
        call.arg(protocol::prefix())
            .arg(now_ms())
            .arg(protocol::move_to_active_opts(token));
        let answer: redis::Value = call.invoke_async(conn).await.map_err(|e| e.to_string())?;
        protocol::parse_next(&answer)
    }

    /// Runs one job's subscribers, renewing its lock while they run (`LockManager`, every
    /// `lockRenewTime`), then moves it to completed or failed.
    async fn process(
        &self,
        conn: &mut MultiplexedConnection,
        job: Job,
        token: &str,
    ) -> Result<Next, String> {
        if !job.internal() {
            println!(
                "rustdusa worker: Processing {}{} which has {} subscribers",
                job.name,
                job.priority()
                    .map(|p| format!(" (priority: {p})"))
                    .unwrap_or_default(),
                self.subscribers.named(&job.name).len()
            );
        }
        let outcome = match &job.deferred_failure {
            Some(reason) => Outcome::Fail {
                reason: reason.clone(),
            },
            None => {
                let work = self.subscribers.handle(&job.name, &job.data);
                let renew = self.renew_lock(&job.id, token);
                tokio::pin!(work, renew);
                tokio::select! {
                    outcome = &mut work => outcome,
                    _ = &mut renew => work.await,
                }
            }
        };
        let (target, field, value, fields) = match &outcome {
            Outcome::Complete { returnvalue, .. } => {
                ("completed", "returnvalue", returnvalue.clone(), None)
            }
            Outcome::Fail { reason } => (
                "failed",
                "failedReason",
                reason.clone(),
                Some(protocol::Pack::Array(vec![
                    protocol::Pack::Str("failedReason".into()),
                    protocol::Pack::Str(reason.clone()),
                    protocol::Pack::Str("stacktrace".into()),
                    protocol::Pack::Str("[]".into()),
                ])),
            ),
        };
        let remove = job.opts.get(if target == "completed" {
            "removeOnComplete"
        } else {
            "removeOnFail"
        });
        let mut call = self.move_to_finished.prepare_invoke();
        for k in protocol::move_to_finished_keys(target, &job.id) {
            call.key(k);
        }
        call.arg(&job.id)
            .arg(now_ms())
            .arg(field)
            .arg(&value)
            .arg(target)
            .arg("1")
            .arg(protocol::prefix())
            .arg(protocol::move_to_finished_opts(
                token,
                protocol::keep_jobs(remove),
                job.attempts(),
            ));
        if let Some(fields) = fields {
            call.arg(fields.to_bytes());
        }
        let answer: redis::Value = call.invoke_async(conn).await.map_err(|e| e.to_string())?;
        match &outcome {
            Outcome::Complete { subscribers, .. } => {
                println!(
                    "rustdusa worker: job {} {} completed ({subscribers} run)",
                    job.id, job.name
                )
            }
            Outcome::Fail { reason } => {
                eprintln!(
                    "rustdusa worker: job {} {} failed: {reason}",
                    job.id, job.name
                )
            }
        }
        match answer {
            redis::Value::Int(code) if code < 0 => {
                // BullMQ throws here and the worker goes on with the next fetch.
                eprintln!(
                    "rustdusa worker: job {} could not be moved to {target}: {}",
                    job.id,
                    protocol::finished_error(code)
                );
                self.fetch(conn, token).await
            }
            other => protocol::parse_next(&other),
        }
    }

    /// Extends the job's lock every `lockRenewTime` for as long as it is polled. Never returns
    /// unless the lock is lost.
    async fn renew_lock(&self, job_id: &str, token: &str) {
        let Ok(mut conn) = self.client.get_multiplexed_async_connection().await else {
            return std::future::pending().await;
        };
        loop {
            tokio::time::sleep(Duration::from_millis(protocol::LOCK_RENEW_MS)).await;
            let mut call = self.extend_lock.prepare_invoke();
            call.key(format!("{}:lock", protocol::key(job_id)))
                .key(protocol::key("stalled"))
                .arg(token)
                .arg(protocol::LOCK_DURATION_MS)
                .arg(job_id);
            let renewed: Result<i64, _> = call.invoke_async(&mut conn).await;
            if renewed.ok() != Some(1) {
                eprintln!("rustdusa worker: lost the lock of job {job_id}");
                return std::future::pending().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_ids_are_uuids() {
        let id = uuid();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
        assert_ne!(id, uuid());
    }

    /// Against a real Redis (`RUSTDUSA_TEST_REDIS=redis://127.0.0.1:PORT/N`, a database this test
    /// may flush): events published with BullMQ's add script, as `events.rs` publishes them, are
    /// processed once each and leave the queue empty.
    #[tokio::test]
    async fn processes_the_bus_queue_against_redis() {
        let Ok(url) = std::env::var("RUSTDUSA_TEST_REDIS") else {
            eprintln!("RUSTDUSA_TEST_REDIS not set: skipped");
            return;
        };
        let client = redis::Client::open(url.as_str()).unwrap();
        let mut conn = client.get_multiplexed_async_connection().await.unwrap();
        let _: () = redis::cmd("FLUSHDB").query_async(&mut conn).await.unwrap();

        let bus = crate::events::Events::new(&url).unwrap();
        let event = |name: &'static str, internal| crate::events::Event {
            name,
            data: serde_json::json!({ "id": "cart_1" }),
            metadata: serde_json::Map::new(),
            internal,
        };
        bus.emit(vec![
            event("cart.cart.created", true),
            event("cart.created", false),
            event("payment.webhook_received", false),
        ])
        .await
        .unwrap();

        let log =
            std::env::temp_dir().join(format!("rustdusa-worker-it-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&log);
        let worker = Worker::new(
            &url,
            Subscribers {
                event_log: Some(log.clone()),
                db: None,
            },
        )
        .unwrap();
        assert!(worker.check_stalled().await.unwrap().is_empty());
        let mut work = client.get_multiplexed_async_connection().await.unwrap();
        let token = format!("{}:0", worker.id);
        let mut next = worker.fetch(&mut work, &token).await.unwrap();
        let mut seen = vec![];
        while let Next::Job(job) = next {
            seen.push(job.name.clone());
            next = worker.process(&mut work, job, &token).await.unwrap();
        }
        // Workflow events (priority 100) before a module's own (2097151).
        assert_eq!(
            seen,
            [
                "cart.created",
                "payment.webhook_received",
                "cart.cart.created"
            ]
        );

        async fn count(conn: &mut MultiplexedConnection, cmd: &str, k: &str) -> i64 {
            redis::cmd(cmd)
                .arg(protocol::key(k))
                .query_async(conn)
                .await
                .unwrap()
        }
        assert_eq!(count(&mut conn, "LLEN", "wait").await, 0);
        assert_eq!(count(&mut conn, "LLEN", "active").await, 0);
        assert_eq!(count(&mut conn, "ZCARD", "prioritized").await, 0);
        // removeOnComplete: completed jobs leave no trace but the events stream; the failed one
        // is kept with its reason.
        assert_eq!(count(&mut conn, "ZCARD", "completed").await, 0);
        let failed: Vec<String> = redis::cmd("ZRANGE")
            .arg(protocol::key("failed"))
            .arg(0)
            .arg(-1)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(failed, ["3"]);
        let reason: String = redis::cmd("HGET")
            .arg(protocol::key("3"))
            .arg("failedReason")
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(reason.contains("payment-webhook-handler"));
        let locks: Vec<String> = redis::cmd("KEYS")
            .arg(format!("{}:*:lock", protocol::QUEUE))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(locks.is_empty());

        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_file(&log);
        assert_eq!(text.lines().count(), 2);
        let _: () = redis::cmd("FLUSHDB").query_async(&mut conn).await.unwrap();

        // A worker that dies holding a job: its lock expires, the stalled checker puts the job
        // back (on its second pass, as BullMQ's), another worker completes it once.
        bus.emit(vec![event("cart.created", false)]).await.unwrap();
        let dead = Worker::new(
            &url,
            Subscribers {
                event_log: Some(log.clone()),
                db: None,
            },
        )
        .unwrap();
        let dead_token = format!("{}:0", dead.id);
        let Next::Job(job) = dead.fetch(&mut work, &dead_token).await.unwrap() else {
            panic!("no job")
        };
        let _: () = redis::cmd("DEL")
            .arg(format!("{}:lock", protocol::key(&job.id)))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(worker.check_stalled().await.unwrap().is_empty());
        let _: () = redis::cmd("DEL")
            .arg(protocol::key("stalled-check"))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(
            worker.check_stalled().await.unwrap(),
            std::slice::from_ref(&job.id)
        );
        let token = format!("{}:1", worker.id);
        let Next::Job(again) = worker.fetch(&mut work, &token).await.unwrap() else {
            panic!("the stalled job is not back")
        };
        assert_eq!(again.id, job.id);
        assert_eq!(
            worker.process(&mut work, again, &token).await.unwrap(),
            Next::Empty {
                rate_limit_ms: 0,
                delay_until: 0
            }
        );
        let entries: Vec<(String, Vec<String>)> = redis::cmd("XRANGE")
            .arg(protocol::key("events"))
            .arg("-")
            .arg("+")
            .query_async(&mut conn)
            .await
            .unwrap();
        let events: Vec<String> = entries
            .iter()
            .filter(|(_, f)| f.windows(2).any(|w| w[0] == "jobId" && w[1] == job.id))
            .map(|(_, f)| f[1].clone())
            .collect();
        // `waiting` after `added` is the add script's; after the first `active`, the stalled check's.
        assert_eq!(
            events,
            [
                "added",
                "waiting",
                "active",
                "waiting",
                "stalled",
                "active",
                "completed"
            ]
        );
        let text = std::fs::read_to_string(&log).unwrap();
        let _ = std::fs::remove_file(&log);
        assert_eq!(text.lines().count(), 1);
        let _: () = redis::cmd("FLUSHDB").query_async(&mut conn).await.unwrap();
    }
}
