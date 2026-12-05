//! Medusa's cart lock, taken by rustdusa's cart writes when Medusa can share it.
//!
//! Medusa serializes the writes of a cart with its locking module: each cart workflow starts with
//! `acquireLockStep({ key: <cart id>, timeout: 2, ttl: 10 })` (`completeCartWorkflow`: 30 and 120)
//! and ends with `releaseLockStep` (`@medusajs/core-flows/dist/locking`). The step calls
//! `locking.acquire(key, { expire: ttl })` with no owner, retrying every 0.3 s until `timeout`
//! seconds have passed, and then throws `Failed to acquire lock for key "<cart id>"` (a 409).
//! What the lock is depends on the provider (see `rust/research/locking.md`):
//!
//! - In memory (the default): a map inside each Node process. Nothing another process can take:
//!   rustdusa relies on its own row lock (`select ... for update of c`), which Medusa does not
//!   take, so a write here and one in Medusa on the same cart are not serialized.
//! - `@medusajs/locking-redis`: the key `medusa_lock:<cart id>` (the prefix is the provider's
//!   `namespace` option), set by the provider's `acquireLock` Lua script to the owner (`*` for
//!   the cart workflows) with `NX EX <ttl>`, and deleted by its `releaseLock` script when it still
//!   holds that owner. rustdusa runs the same two scripts (dumped by
//!   `reference/src/scripts/dump-locking-redis.js` into `rust/app/locking/`) with the same key,
//!   TTL, retry interval and timeout, before it opens its transaction, and releases the key once
//!   the write is committed and its events published, before a declined request is forwarded.
//! - Any other provider (`locking-postgres`, a custom one): not shareable from here, so every cart
//!   write Medusa locks is forwarded.
//!
//! rustdusa cannot read `medusa-config`, and the Redis provider leaves nothing in Redis while no
//! lock is held, so the provider is configured: `RUSTDUSA_LOCKING=redis` (with
//! `RUSTDUSA_LOCKING_REDIS_URL`, the provider's `redisUrl`, default `REDIS_URL`, and
//! `RUSTDUSA_LOCKING_PREFIX`, its `namespace`, default `medusa_lock:`); unset or `memory` for the
//! default; any other value for a provider rustdusa cannot share. Unset, [`warn_if_shared`] logs a
//! warning when Medusa's `acquireLock` script is in the Redis script cache, the trace a Medusa
//! that locks in Redis leaves after its first lock.
//!
//! rustdusa's owner is its own (`rustdusa:<ulid>`) instead of the workflows' `*`: Medusa's scripts
//! refuse it the same way (any value but the caller's owner blocks `acquireLock`), and a Medusa
//! `releaseLockStep` (owner `*`) can never delete a lock rustdusa holds.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// `acquireLock` of `@medusajs/locking-redis` 2.23.1, byte for byte.
pub const ACQUIRE_LOCK: &str = include_str!("../locking/acquire-lock.lua");
/// `releaseLock` of `@medusajs/locking-redis` 2.23.1, byte for byte.
pub const RELEASE_LOCK: &str = include_str!("../locking/release-lock.lua");
/// The provider's key prefix when its `namespace` option is not set.
pub const DEFAULT_PREFIX: &str = "medusa_lock:";
/// `acquireLockStep`'s default `retryInterval` (0.3 s).
const RETRY_INTERVAL: Duration = Duration::from_millis(300);

/// How long a workflow waits for the lock, and how long it holds it at most.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Wait {
    pub timeout: Duration,
    /// Seconds (`EX`).
    pub ttl: u64,
}

/// Every cart workflow but the completion: `timeout: 2, ttl: 10`.
pub const CART: Wait = Wait {
    timeout: Duration::from_secs(2),
    ttl: 10,
};
/// `completeCartWorkflow`: `timeout: THIRTY_SECONDS, ttl: TWO_MINUTES`.
pub const COMPLETE_CART: Wait = Wait {
    timeout: Duration::from_secs(30),
    ttl: 120,
};

/// Medusa's locking provider, as configured.
pub enum Locking {
    /// The in-memory default: nothing to take outside Node.
    Memory,
    Redis(RedisLocks),
    /// A provider rustdusa cannot take (the value of `RUSTDUSA_LOCKING`).
    Unsupported(String),
}

impl Locking {
    pub fn from_env() -> Locking {
        let setting = std::env::var("RUSTDUSA_LOCKING").unwrap_or_default();
        match setting.as_str() {
            "" | "memory" => Locking::Memory,
            "redis" => {
                let url = std::env::var("RUSTDUSA_LOCKING_REDIS_URL")
                    .ok()
                    .filter(|u| !u.is_empty())
                    .or_else(|| std::env::var("REDIS_URL").ok().filter(|u| !u.is_empty()));
                let prefix = std::env::var("RUSTDUSA_LOCKING_PREFIX")
                    .unwrap_or_else(|_| DEFAULT_PREFIX.to_owned());
                match url.map(|u| RedisLocks::new(&u, &prefix)) {
                    Some(Ok(locks)) => Locking::Redis(locks),
                    Some(Err(e)) => {
                        eprintln!("RUSTDUSA_LOCKING=redis: {e}; the cart writes are forwarded");
                        Locking::Unsupported(setting)
                    }
                    None => {
                        eprintln!(
                            "RUSTDUSA_LOCKING=redis needs RUSTDUSA_LOCKING_REDIS_URL or REDIS_URL; the cart writes are forwarded"
                        );
                        Locking::Unsupported(setting)
                    }
                }
            }
            _ => Locking::Unsupported(setting),
        }
    }
}

/// Runs `work` (a cart write) holding Medusa's lock on `key` as the workflow it ports would hold
/// it. `Ok(None)`, so the request goes to Medusa, when the lock cannot be shared, is not free
/// within `wait.timeout` (Medusa then answers, waiting on the lock itself), or Redis fails.
pub async fn hold<T, F>(
    locking: &Locking,
    key: &str,
    wait: Wait,
    work: F,
) -> Result<Option<T>, sqlx::Error>
where
    F: Future<Output = Result<Option<T>, sqlx::Error>>,
{
    let locks = match locking {
        Locking::Memory => return work.await,
        Locking::Unsupported(_) => return Ok(None),
        Locking::Redis(locks) => locks,
    };
    let lease = match locks.acquire(key, wait).await {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            eprintln!(
                "rustdusa: the lock of {key} was not free within {:?}; forwarded",
                wait.timeout
            );
            return Ok(None);
        }
        Err(e) => {
            eprintln!("rustdusa: the lock of {key} could not be taken: {e}; forwarded");
            return Ok(None);
        }
    };
    let out = work.await;
    lease.release().await;
    out
}

/// [`hold`] with the key a request body names (`{ "cart_id": ... }`), for the routes whose cart
/// is in the body. Without one the route declines by itself; `work` runs unlocked.
pub async fn hold_body_cart<T, F>(
    locking: &Locking,
    body: &[u8],
    wait: Wait,
    work: F,
) -> Result<Option<T>, sqlx::Error>
where
    F: Future<Output = Result<Option<T>, sqlx::Error>>,
{
    let cart = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("cart_id")?.as_str().map(str::to_owned));
    match cart {
        Some(cart) => hold(locking, &cart, wait, work).await,
        None if matches!(locking, Locking::Unsupported(_)) => Ok(None),
        None => work.await,
    }
}

#[derive(Clone)]
pub struct RedisLocks {
    inner: Arc<Inner>,
}

struct Inner {
    client: redis::Client,
    connection: Mutex<Option<redis::aio::MultiplexedConnection>>,
    prefix: String,
    acquire: redis::Script,
    release: redis::Script,
}

impl RedisLocks {
    pub fn new(redis_url: &str, prefix: &str) -> Result<RedisLocks, redis::RedisError> {
        Ok(RedisLocks {
            inner: Arc::new(Inner {
                client: redis::Client::open(redis_url)?,
                connection: Mutex::new(None),
                prefix: prefix.to_owned(),
                acquire: redis::Script::new(ACQUIRE_LOCK),
                release: redis::Script::new(RELEASE_LOCK),
            }),
        })
    }

    /// The Redis key of a lock (`getKeyName`).
    pub fn key_name(&self, key: &str) -> String {
        format!("{}{key}", self.inner.prefix)
    }

    async fn connection(&self) -> Result<redis::aio::MultiplexedConnection, redis::RedisError> {
        let mut slot = self.inner.connection.lock().await;
        if let Some(c) = slot.as_ref() {
            return Ok(c.clone());
        }
        let c = self.inner.client.get_multiplexed_async_connection().await?;
        *slot = Some(c.clone());
        Ok(c)
    }

    async fn forget_connection(&self) {
        *self.inner.connection.lock().await = None;
    }

    /// One `acquireLock` call (`awaitQueue` false, as `locking.acquire` makes it): true when the
    /// key was free and is now this owner's.
    async fn try_acquire(
        &self,
        name: &str,
        owner: &str,
        ttl: u64,
    ) -> Result<bool, redis::RedisError> {
        let mut c = self.connection().await?;
        let result: Result<i64, _> = self
            .inner
            .acquire
            .key(name)
            .arg(owner)
            .arg(ttl)
            .arg("false")
            .invoke_async(&mut c)
            .await;
        if result.is_err() {
            self.forget_connection().await;
        }
        Ok(result? == 1)
    }

    /// `releaseLock`: deletes the key only while it still holds `owner`.
    async fn release_key(&self, name: &str, owner: &str) -> Result<bool, redis::RedisError> {
        let mut c = self.connection().await?;
        let result: Result<i64, _> = self
            .inner
            .release
            .key(name)
            .arg(owner)
            .invoke_async(&mut c)
            .await;
        if result.is_err() {
            self.forget_connection().await;
        }
        Ok(result? == 1)
    }

    /// `acquireLockStep`'s loop: try, and until `timeout` has passed, wait 0.3 s and try again.
    /// `None` when the key stayed taken.
    pub async fn acquire(&self, key: &str, wait: Wait) -> Result<Option<Lease>, redis::RedisError> {
        let name = self.key_name(key);
        let owner = format!("rustdusa:{}", ulid::Ulid::new());
        let try_until = Instant::now() + wait.timeout;
        loop {
            if self.try_acquire(&name, &owner, wait.ttl).await? {
                return Ok(Some(Lease {
                    locks: self.clone(),
                    name,
                    owner,
                    released: false,
                }));
            }
            if Instant::now() >= try_until {
                return Ok(None);
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    }
}

/// A lock held in Redis. Released by [`Lease::release`]; dropped unreleased (the request was
/// cancelled), it is released in the background. Either way the TTL frees it at last.
pub struct Lease {
    locks: RedisLocks,
    name: String,
    owner: String,
    released: bool,
}

impl Lease {
    pub async fn release(mut self) {
        self.released = true;
        if let Err(e) = self.locks.release_key(&self.name, &self.owner).await {
            eprintln!(
                "rustdusa: {} could not be released ({e}); it expires by itself",
                self.name
            );
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let (locks, name, owner) = (self.locks.clone(), self.name.clone(), self.owner.clone());
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = locks.release_key(&name, &owner).await;
            });
        }
    }
}

/// With `RUSTDUSA_LOCKING` unset: warns when Medusa's `acquireLock` script is cached in the Redis
/// of `REDIS_URL` (`SCRIPT EXISTS`), which means some Medusa on that server locks in Redis.
pub async fn warn_if_shared(redis_url: String) {
    let Ok(client) = redis::Client::open(redis_url) else {
        return;
    };
    let Ok(mut c) = client.get_multiplexed_async_connection().await else {
        return;
    };
    let hash = redis::Script::new(ACQUIRE_LOCK).get_hash().to_owned();
    let cached: Result<Vec<i64>, _> = redis::cmd("SCRIPT")
        .arg("EXISTS")
        .arg(&hash)
        .query_async(&mut c)
        .await;
    if cached.is_ok_and(|v| v.first() == Some(&1)) {
        eprintln!(
            "rustdusa: Medusa's Redis locking script is cached in this Redis: if Medusa uses @medusajs/locking-redis, set RUSTDUSA_LOCKING=redis so the cart writes served here take its locks"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_the_providers() {
        // The dumped files are the provider's scripts as ioredis loads them (no header), so
        // their SHA1 is the one Medusa's EVALSHA uses and `warn_if_shared` looks for.
        assert!(ACQUIRE_LOCK.contains("redis.call('SET', unpack(setArgs))"));
        assert!(RELEASE_LOCK.contains("redis.call('DEL', key)"));
        assert_eq!(CART.ttl, 10);
        assert_eq!(COMPLETE_CART.timeout, Duration::from_secs(30));
    }

    /// Against a real Redis (`RUSTDUSA_TEST_REDIS`, e.g. `redis://127.0.0.1:6400/9`; this test
    /// uses the next database, since the worker's tests flush that one): a key held by Medusa's
    /// owner `*` blocks rustdusa until it is gone, rustdusa's key blocks Medusa's script, and a
    /// Medusa release (owner `*`) leaves rustdusa's key alone.
    #[tokio::test]
    async fn shares_the_lock_with_medusa() {
        let Ok(url) = std::env::var("RUSTDUSA_TEST_REDIS") else {
            return;
        };
        let url = match url
            .rsplit_once('/')
            .map(|(base, n)| (base, n.parse::<u32>()))
        {
            Some((base, Ok(n))) => format!("{base}/{}", (n + 1) % 16),
            _ => format!("{}/1", url.trim_end_matches('/')),
        };
        let prefix = format!("rustdusa_test_lock_{}:", std::process::id());
        let locks = RedisLocks::new(&url, &prefix).unwrap();
        let client = redis::Client::open(url).unwrap();
        let mut c = client.get_multiplexed_async_connection().await.unwrap();
        let name = locks.key_name("cart_1");
        let medusa_acquire = |c: &mut redis::aio::MultiplexedConnection| {
            let mut c = c.clone();
            let name = name.clone();
            async move {
                let r: i64 = redis::Script::new(ACQUIRE_LOCK)
                    .key(name)
                    .arg("*")
                    .arg(10)
                    .arg("false")
                    .invoke_async(&mut c)
                    .await
                    .unwrap();
                r
            }
        };

        // Medusa holds it: rustdusa gives up after the timeout.
        assert_eq!(medusa_acquire(&mut c).await, 1);
        let short = Wait {
            timeout: Duration::from_millis(400),
            ttl: 10,
        };
        let start = Instant::now();
        assert!(locks.acquire("cart_1", short).await.unwrap().is_none());
        assert!(start.elapsed() >= Duration::from_millis(400));
        // Released by Medusa while rustdusa waits: rustdusa takes it.
        let waiting = tokio::spawn({
            let locks = locks.clone();
            async move { locks.acquire("cart_1", CART).await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let released: i64 = redis::Script::new(RELEASE_LOCK)
            .key(&name)
            .arg("*")
            .invoke_async(&mut c)
            .await
            .unwrap();
        assert_eq!(released, 1);
        let lease = waiting
            .await
            .unwrap()
            .expect("taken after Medusa released it");
        let ttl: i64 = redis::cmd("TTL")
            .arg(&name)
            .query_async(&mut c)
            .await
            .unwrap();
        assert!((1..=10).contains(&ttl));

        // rustdusa holds it: Medusa's script refuses, a Medusa release does nothing.
        assert_eq!(medusa_acquire(&mut c).await, 0);
        let released: i64 = redis::Script::new(RELEASE_LOCK)
            .key(&name)
            .arg("*")
            .invoke_async(&mut c)
            .await
            .unwrap();
        assert_eq!(released, 0);
        lease.release().await;
        let exists: i64 = redis::cmd("EXISTS")
            .arg(&name)
            .query_async(&mut c)
            .await
            .unwrap();
        assert_eq!(exists, 0);

        // A dropped lease is released in the background.
        let lease = locks.acquire("cart_1", CART).await.unwrap().unwrap();
        drop(lease);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(medusa_acquire(&mut c).await, 1);
        let _: i64 = redis::cmd("DEL")
            .arg(&name)
            .query_async(&mut c)
            .await
            .unwrap();

        // `hold` forwards (Ok(None)) when the lock stays taken, and runs the work otherwise.
        let locking = Locking::Redis(locks.clone());
        assert_eq!(medusa_acquire(&mut c).await, 1);
        let ran = hold(&locking, "cart_1", short, async { Ok(Some(1)) })
            .await
            .unwrap();
        assert_eq!(ran, None);
        let _: i64 = redis::cmd("DEL")
            .arg(&name)
            .query_async(&mut c)
            .await
            .unwrap();
        let ran = hold(&locking, "cart_1", short, async { Ok(Some(1)) })
            .await
            .unwrap();
        assert_eq!(ran, Some(1));
        let exists: i64 = redis::cmd("EXISTS")
            .arg(&name)
            .query_async(&mut c)
            .await
            .unwrap();
        assert_eq!(exists, 0);
    }
}
