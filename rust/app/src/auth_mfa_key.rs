//! MFA past its refusals, as Medusa 2.23.1's auth module runs it with an encryption key
//! (`AUTH_MFA_ENCRYPTION_KEY`, the default module's `mfa.encryption_key`): the `totp` provider
//! (`@medusajs/auth/dist/providers/mfa/totp.js`, `utils/totp.js` on `@otplib` 13), the
//! `recovery_code` provider (`providers/mfa/recovery-code.js`), the secret's encryption and the
//! codes' hashes (`utils/mfa.js`), the challenge of a login (`AuthModuleService`
//! `applyMfaRequirement_`, `verifyAuthMfaChallenge_`) and the routes of
//! `@medusajs/medusa/dist/api/auth/mfa`. Notes: `rust/research/auth-mfa.md`.
//! [`crate::auth_mfa`] runs `authenticate`, the body's schema and the refusals, then calls here.
//!
//! - Enrolment ([`enrol`]): a 20-byte random secret in base32, encrypted with AES-256-GCM under
//!   SHA-256 of the key (`v1:<iv>:<tag>:<ciphertext>`, base64url), a `pending` factor, and the
//!   `otpauth://` URI `@otplib/uri` writes.
//! - Factor verification ([`verify`]) and disabling ([`disable`], the default `session` policy:
//!   no code needed), with `auth.mfa_enabled` / `auth.mfa_disabled` on a change of status.
//! - Recovery codes ([`recovery_codes`]): the old ones deleted, `count` new ones (16 random bytes
//!   in hex, grouped by four), each stored as its `scrypt-kdf` hash, and
//!   `auth.mfa_recovery_codes_generated`.
//! - The factor list ([`factor_list`]) when the identity has one factor (several come in the
//!   table's order, without ORDER BY: Medusa's).
//! - A login of an identity with an enabled factor ([`login_challenge`]) answers the challenge
//!   and the actorless token, and the challenge is verified here ([`verify_challenge`]) with a
//!   TOTP code or a recovery code. Medusa keeps challenges in its cache module, the in-memory
//!   one by default, so in its own process: rustdusa keeps the challenges it made in its own
//!   memory the same way (same TTL, attempts and messages), answers every verification of those,
//!   and leaves any other challenge to Medusa.
//!
//! Assumed: Medusa's default MFA options besides the key (TOTP issuer `Medusa`, 6 digits, 30 s,
//! window 1; 10 recovery codes; challenges of 300 s and 5 attempts; disable policy `session`).

use crate::{
    Shared, auth,
    auth_mfa::{medusa_error, mfa_key},
    auth_routes, medusa_http,
};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
use axum::{http::StatusCode, response::Response};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const ISSUER: &str = "Medusa";
const RECOVERY_CODE_COUNT: i64 = 10;
const CHALLENGE_TTL_SECONDS: i64 = 300;
const CHALLENGE_MAX_ATTEMPTS: i64 = 5;

// ---------------------------------------------------------------------------------------------
// Secrets, codes and hashes

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// `encodeBase32`: RFC 4648 without padding.
fn base32_encode(bytes: &[u8]) -> String {
    let (mut bits, mut value, mut out) = (0u32, 0u32, String::new());
    for &b in bytes {
        value = (value << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            out.push(BASE32[((value >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
            value &= (1 << bits) - 1;
        }
    }
    if bits > 0 {
        out.push(BASE32[((value << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// `decodeBase32`: trailing `=` and whitespace dropped, case ignored; `None` for another letter.
fn base32_decode(secret: &str) -> Option<Vec<u8>> {
    let (mut bits, mut value, mut out) = (0u32, 0u32, Vec::new());
    for c in secret
        .trim_end_matches('=')
        .chars()
        .filter(|c| !c.is_whitespace())
    {
        let index = BASE32
            .iter()
            .position(|&b| b as char == c.to_ascii_uppercase())?;
        value = (value << 5) | index as u32;
        bits += 5;
        if bits >= 8 {
            out.push(((value >> (bits - 8)) & 255) as u8);
            bits -= 8;
            value &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn random<const N: usize>() -> Option<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(bytes)
}

/// `deriveKey`: SHA-256 of the key's UTF-8.
fn derive_key(key: &str) -> Aes256Gcm {
    Aes256Gcm::new(&Sha256::digest(key.as_bytes()))
}

/// `encryptSecret`: AES-256-GCM, a random 12-byte IV, `v1:<iv>:<tag>:<ciphertext>` in base64url.
fn encrypt_secret(secret: &str, key: &str) -> Option<String> {
    let iv = random::<12>()?;
    let sealed = derive_key(key)
        .encrypt(Nonce::from_slice(&iv), secret.as_bytes())
        .ok()?;
    let (ciphertext, tag) = sealed.split_at(sealed.len() - 16);
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    Some(format!(
        "v1:{}:{}:{}",
        b64.encode(iv),
        b64.encode(tag),
        b64.encode(ciphertext)
    ))
}

/// `decryptSecret`; `None` where Medusa throws (another format, a wrong key or tag).
fn decrypt_secret(payload: &str, key: &str) -> Option<String> {
    let mut parts = payload.split(':');
    let (version, iv, tag, ciphertext) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if version != "v1" || iv.is_empty() || tag.is_empty() || ciphertext.is_empty() {
        return None;
    }
    // `Buffer.from(_, "base64url")` is lenient; only what Medusa itself writes is read here.
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let (iv, tag, mut sealed) = (
        b64.decode(iv).ok()?,
        b64.decode(tag).ok()?,
        b64.decode(ciphertext).ok()?,
    );
    if iv.len() != 12 || tag.len() != 16 {
        return None;
    }
    sealed.extend_from_slice(&tag);
    let plain = derive_key(key)
        .decrypt(Nonce::from_slice(&iv), sealed.as_slice())
        .ok()?;
    String::from_utf8(plain).ok()
}

/// RFC 4226 with HMAC-SHA1 and 6 digits.
fn hotp(key: &[u8], counter: u64) -> String {
    let mut mac = <Hmac<sha1::Sha1> as Mac>::new_from_slice(key).expect("any key length");
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[19] & 15) as usize;
    let n = u32::from_be_bytes([
        digest[offset],
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]) & 0x7FFF_FFFF;
    format!("{:06}", n % 1_000_000)
}

/// `verifyTotpCode` with the default settings: six ASCII digits, then `verifySync` with an
/// `epochTolerance` of one period, i.e. the counters of `now - 30 s` to `now + 30 s`.
fn verify_totp(secret: &str, code: &str, now: i64) -> Option<bool> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Some(false);
    }
    let key = base32_decode(secret)?;
    let min = ((now - 30).max(0) / 30) as u64;
    let max = ((now + 30) / 30) as u64;
    Some((min..=max).any(|counter| hotp(&key, counter) == code))
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `generateTotpUri` (`@otplib/uri` `generateTOTP`): the label `issuer:account` when there is an
/// issuer, each `:`-separated part encoded; `secret`, then `issuer` when not empty; the default
/// algorithm, digits and period are not written.
fn otpauth_url(issuer: &str, account: &str, secret: &str) -> String {
    let label = if issuer.is_empty() {
        account.to_owned()
    } else {
        format!("{issuer}:{account}")
    };
    let label: Vec<String> = label.split(':').map(encode_uri_component).collect();
    let mut url = format!(
        "otpauth://totp/{}?secret={}",
        label.join(":"),
        encode_uri_component(secret)
    );
    if !issuer.is_empty() {
        url.push_str(&format!("&issuer={}", encode_uri_component(issuer)));
    }
    url
}

/// `generateRecoveryCode`: 16 random bytes in hex, in groups of four joined by `-`.
fn recovery_code() -> Option<String> {
    let hex: String = random::<16>()?.iter().map(|b| format!("{b:02x}")).collect();
    Some(
        hex.as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("-"),
    )
}

/// `normalizeRecoveryCode`: trimmed, lower case.
fn normalize_code(code: &str) -> String {
    code.trim().to_lowercase()
}

// ---------------------------------------------------------------------------------------------
// Factors

/// A factor row as `baseRepository.serialize` writes a listed or updated one (without
/// `provider_metadata`, which the routes delete).
struct FactorRow {
    id: String,
    auth_identity_id: String,
    provider: String,
    status: String,
    provider_metadata: Option<Value>,
    metadata: Option<Value>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
}

type FactorTuple = (
    String,
    String,
    String,
    String,
    Option<Value>,
    Option<Value>,
    chrono::DateTime<chrono::Utc>,
    chrono::DateTime<chrono::Utc>,
);

impl From<FactorTuple> for FactorRow {
    fn from(t: FactorTuple) -> FactorRow {
        let (
            id,
            auth_identity_id,
            provider,
            status,
            provider_metadata,
            metadata,
            created_at,
            updated_at,
        ) = t;
        FactorRow {
            id,
            auth_identity_id,
            provider,
            status,
            provider_metadata,
            metadata,
            created_at,
            updated_at,
        }
    }
}

const FACTOR_COLUMNS: &str =
    "id, auth_identity_id, provider, status, provider_metadata, metadata, created_at, updated_at";

/// `metadata` as the pg driver and `JSON.stringify` hand it back, when this port can tell.
fn js_json(v: Option<Value>) -> Option<Value> {
    let mut v = v.unwrap_or(Value::Null);
    (auth_routes::js_key_order(&v) && crate::store::js_numbers(&mut v)).then_some(v)
}

fn serialize_factor(
    row: &FactorRow,
    status: &str,
    updated_at: chrono::DateTime<chrono::Utc>,
) -> Option<Value> {
    Some(json!({
        "id": row.id,
        "auth_identity_id": row.auth_identity_id,
        "auth_identity": { "id": row.auth_identity_id },
        "provider": row.provider,
        "status": status,
        "metadata": js_json(row.metadata.clone())?,
        "created_at": medusa_http::iso(row.created_at),
        "updated_at": medusa_http::iso(updated_at),
        "deleted_at": Value::Null,
    }))
}

/// A timestamp at Medusa's precision (milliseconds).
fn now_ms() -> chrono::DateTime<chrono::Utc> {
    let now = chrono::Utc::now();
    now - chrono::Duration::nanoseconds(i64::from(now.timestamp_subsec_nanos() % 1_000_000))
}

async fn factor(
    state: &Shared,
    id: &str,
    identity: &str,
) -> Result<Option<FactorRow>, sqlx::Error> {
    let row: Option<FactorTuple> = sqlx::query_as(&format!(
        "select {FACTOR_COLUMNS} from auth_mfa_factor \
         where id = $1 and auth_identity_id = $2 and deleted_at is null"
    ))
    .bind(id)
    .bind(identity)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.map(FactorRow::from))
}

fn mfa_event(name: &'static str, data: Value) -> crate::events::Event {
    crate::events::Event {
        name,
        data,
        metadata: Map::new(),
        internal: false,
    }
}

async fn publish(state: &Shared, event: crate::events::Event) {
    if let Some(events) = &state.events {
        let name = event.name;
        if let Err(err) = events.emit(vec![event]).await {
            eprintln!("rustdusa: mfa write done, but {name} was not published: {err}");
        }
    }
}

/// `POST /auth/mfa/factors` with `provider: "totp"` and a key, once the refusals passed (a live
/// identity without an active TOTP factor): `start` writes the pending factor and answers its
/// serialization as created (only the fields it set), the secret and the URI. No event.
pub(crate) async fn enrol(
    state: &Shared,
    identity: &str,
    body: &Map<String, Value>,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(key) = mfa_key() else {
        return Ok(None);
    };
    let issuer = match body.get("issuer") {
        None => ISSUER,
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Ok(None),
    };
    let label = match body.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return Ok(None),
    };
    // `{ ...(data.metadata ?? {}), label: data.label ?? undefined }`: an undefined label is left
    // out by `JSON.stringify`, a given one keeps the place of a `label` key already there.
    let mut metadata = match body.get("metadata") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Ok(None),
    };
    match label {
        Some(l) => {
            metadata.insert("label".into(), l.into());
        }
        None => {
            metadata.shift_remove("label");
        }
    }
    let Some(metadata) = js_json(Some(Value::Object(metadata))) else {
        return Ok(None);
    };
    let Some(secret) = random::<20>().map(|b| base32_encode(&b)) else {
        return Ok(None);
    };
    let Some(encrypted) = encrypt_secret(&secret, key) else {
        return Ok(None);
    };
    let id = crate::store::new_id("authmfa");
    let now = now_ms();
    sqlx::query(
        "insert into auth_mfa_factor \
           (id, auth_identity_id, provider, status, provider_metadata, metadata, created_at, updated_at) \
         values ($1, $2, 'totp', 'pending', $3, $4, $5, $5)",
    )
    .bind(&id)
    .bind(identity)
    .bind(json!({ "secret": encrypted, "issuer": issuer }))
    .bind(&metadata)
    .bind(now)
    .execute(&state.db)
    .await?;
    let url = otpauth_url(issuer, label.unwrap_or(identity), &secret);
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({
            "mfa_factor": {
                "id": id,
                "auth_identity_id": identity,
                "provider": "totp",
                "status": "pending",
                "metadata": metadata,
            },
            "secret": secret,
            "otpauth_url": url,
        }),
    )))
}

/// The TOTP check of a factor (`verifyCode_`): `Err(answer)` where Medusa throws a `MedusaError`
/// (no key), `Ok(None)` where it throws something else (left to it).
fn check_code(row: &FactorRow, code: &str) -> Result<Option<bool>, Response> {
    let Some(key) = mfa_key() else {
        return Err(medusa_error(
            StatusCode::BAD_REQUEST,
            "invalid_data",
            "MFA encryption key is required to use MFA methods",
        ));
    };
    let Some(payload) = row
        .provider_metadata
        .as_ref()
        .and_then(|m| m.get("secret"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let Some(secret) = decrypt_secret(payload, key) else {
        return Ok(None);
    };
    Ok(verify_totp(&secret, code, auth::now()))
}

/// `POST /auth/mfa/factors/:id/verify` for the identity's own factor: `verifySetup`, then
/// `auth.mfa_enabled` when a pending factor became enabled. The answer of the update carries the
/// factor's `updated_at` from before it (recorded).
pub(crate) async fn verify(
    state: &Shared,
    identity: &str,
    id: &str,
    code: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if state.events.is_none() {
        return Ok(None);
    }
    let Some(row) = factor(state, id, identity).await? else {
        return Ok(None);
    };
    if row.provider != "totp" {
        return Ok(None);
    }
    if row.status == "disabled" {
        return Ok(Some(medusa_error(
            StatusCode::BAD_REQUEST,
            "not_allowed",
            "Disabled MFA factors cannot be verified",
        )));
    }
    if row.status != "pending" && row.status != "enabled" {
        return Ok(None);
    }
    match check_code(&row, code) {
        Err(answer) => return Ok(Some(answer)),
        Ok(None) => return Ok(None),
        Ok(Some(false)) => {
            return Ok(Some(medusa_error(
                StatusCode::BAD_REQUEST,
                "not_allowed",
                "Invalid TOTP code",
            )));
        }
        Ok(Some(true)) => {}
    }
    let Some(serialized) = serialize_factor(&row, "enabled", row.updated_at) else {
        return Ok(None);
    };
    if row.status == "pending" {
        sqlx::query("update auth_mfa_factor set status = 'enabled', updated_at = $2 where id = $1")
            .bind(id)
            .bind(now_ms())
            .execute(&state.db)
            .await?;
        publish(
            state,
            mfa_event(
                "auth.mfa_enabled",
                json!({ "auth_identity_id": identity, "mfa_id": id, "provider": row.provider }),
            ),
        )
        .await;
    }
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "mfa_factor": serialized }),
    )))
}

/// `DELETE /auth/mfa/factors/:id` for the identity's own factor, with the default `session`
/// policy (no code is checked): the factor disabled, `auth.mfa_disabled` when it was not. An
/// already disabled factor is not written again.
pub(crate) async fn disable(
    state: &Shared,
    identity: &str,
    id: &str,
) -> Result<Option<Response>, sqlx::Error> {
    if state.events.is_none() {
        return Ok(None);
    }
    let Some(row) = factor(state, id, identity).await? else {
        return Ok(None);
    };
    let changed = row.status != "disabled";
    let updated_at = if changed { now_ms() } else { row.updated_at };
    let Some(serialized) = serialize_factor(&row, "disabled", updated_at) else {
        return Ok(None);
    };
    if changed {
        sqlx::query(
            "update auth_mfa_factor set status = 'disabled', updated_at = $2 where id = $1",
        )
        .bind(id)
        .bind(updated_at)
        .execute(&state.db)
        .await?;
        publish(
            state,
            mfa_event(
                "auth.mfa_disabled",
                json!({ "auth_identity_id": identity, "mfa_id": id, "provider": row.provider }),
            ),
        )
        .await;
    }
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "mfa_factor": serialized }),
    )))
}

/// `GET /auth/mfa/factors` for an identity with exactly one live factor (Medusa lists them with
/// no ORDER BY: several are left to it).
pub(crate) async fn factor_list(
    state: &Shared,
    identity: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let rows: Vec<FactorTuple> = sqlx::query_as(&format!(
        "select {FACTOR_COLUMNS} from auth_mfa_factor \
         where auth_identity_id = $1 and deleted_at is null limit 2"
    ))
    .bind(identity)
    .fetch_all(&state.db)
    .await?;
    let rows: Vec<FactorRow> = rows.into_iter().map(FactorRow::from).collect();
    let [row] = rows.as_slice() else {
        return Ok(None);
    };
    let Some(serialized) = serialize_factor(row, &row.status, row.updated_at) else {
        return Ok(None);
    };
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "mfa_factors": [serialized] }),
    )))
}

/// `POST /auth/mfa/recovery-codes` for an identity with an enabled factor:
/// `generateAuthMfaRecoveryCodes` (the identity must be live), its old codes deleted (a hard
/// delete), `count` new ones hashed, then `auth.mfa_recovery_codes_generated`.
pub(crate) async fn recovery_codes(
    state: &Shared,
    identity: &str,
    count: Option<&Value>,
) -> Result<Option<Response>, sqlx::Error> {
    if state.events.is_none() {
        return Ok(None);
    }
    let count = match count {
        None => RECOVERY_CODE_COUNT,
        // The schema took an integer from 1 to 50.
        Some(v) => match v.as_i64() {
            Some(n) if (1..=50).contains(&n) => n,
            _ => return Ok(None),
        },
    };
    let live: bool = sqlx::query_scalar(
        "select exists (select 1 from auth_identity where id = $1 and deleted_at is null)",
    )
    .bind(identity)
    .fetch_one(&state.db)
    .await?;
    if !live {
        return Ok(None);
    }
    let Some(codes) = (0..count)
        .map(|_| recovery_code())
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let normalized: Vec<String> = codes.iter().map(|c| normalize_code(c)).collect();
    let hashes = tokio::task::spawn_blocking(move || {
        normalized
            .iter()
            .map(|c| auth_routes::hash_password(c))
            .collect::<Option<Vec<_>>>()
    })
    .await
    .ok()
    .flatten();
    let Some(hashes) = hashes else {
        return Ok(None);
    };
    let now = now_ms();
    let mut tx = state.db.begin().await?;
    sqlx::query(
        "delete from auth_mfa_recovery_code where auth_identity_id = $1 and deleted_at is null",
    )
    .bind(identity)
    .execute(&mut *tx)
    .await?;
    for hash in &hashes {
        sqlx::query(
            "insert into auth_mfa_recovery_code (id, auth_identity_id, code_hash, created_at, updated_at) \
             values ($1, $2, $3, $4, $4)",
        )
        .bind(crate::store::new_id("authmfarec"))
        .bind(identity)
        .bind(hash)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    publish(
        state,
        mfa_event(
            "auth.mfa_recovery_codes_generated",
            json!({ "auth_identity_id": identity, "count": codes.len() }),
        ),
    )
    .await;
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "recovery_codes": codes }),
    )))
}

// ---------------------------------------------------------------------------------------------
// Login challenges

#[derive(Clone)]
struct Challenge {
    id: String,
    auth_identity_id: String,
    auth_provider: String,
    methods: Vec<&'static str>,
    expires_at: chrono::DateTime<chrono::Utc>,
    attempts: i64,
    completed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the cache entry lapses (`set` with a TTL in whole seconds).
    lapses_at: chrono::DateTime<chrono::Utc>,
}

impl Challenge {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "auth_identity_id": self.auth_identity_id,
            "auth_provider": self.auth_provider,
            "methods": self.methods,
            "expires_at": medusa_http::iso(self.expires_at),
            "attempts": self.attempts,
            "max_attempts": CHALLENGE_MAX_ATTEMPTS,
            "completed_at": self.completed_at.map(medusa_http::iso),
            "metadata": Value::Null,
        })
    }
}

/// The challenges this process made: Medusa's in-memory cache, keyed `auth:mfa:challenge:<id>`.
fn challenges() -> &'static std::sync::Mutex<HashMap<String, Challenge>> {
    static STORE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Challenge>>> =
        std::sync::OnceLock::new();
    STORE.get_or_init(Default::default)
}

/// `locking.execute(auth:mfa:challenge:<id>)`: one verification at a time.
fn verifying() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(Default::default)
}

fn stored(id: &str) -> Option<Challenge> {
    let mut store = challenges().lock().ok()?;
    let now = chrono::Utc::now();
    store.retain(|_, c| c.lapses_at > now);
    store.get(id).cloned()
}

/// `setMfaChallenge_` without a TTL: the time left to `expires_at`, in whole seconds rounded up;
/// none left and nothing is written.
fn restore(mut challenge: Challenge) {
    let now = chrono::Utc::now();
    let left_ms = (challenge.expires_at - now).num_milliseconds();
    let ttl = (left_ms + 999).div_euclid(1000);
    if ttl < 1 {
        return;
    }
    challenge.lapses_at = now + chrono::Duration::seconds(ttl);
    if let Ok(mut store) = challenges().lock() {
        store.insert(challenge.id.clone(), challenge);
    }
}

/// `getAvailableMfaChallengeMethods_`: the providers of the enabled factors that can verify
/// (`totp`, the only one that enrols), then `recovery_code` when the identity has codes. `None`
/// for factors of another provider.
async fn challenge_methods(
    state: &Shared,
    identity: &str,
) -> Result<Option<Vec<&'static str>>, sqlx::Error> {
    let providers: Vec<String> = sqlx::query_scalar(
        "select distinct provider from auth_mfa_factor \
         where auth_identity_id = $1 and status = 'enabled' and deleted_at is null",
    )
    .bind(identity)
    .fetch_all(&state.db)
    .await?;
    if providers.iter().any(|p| p != "totp") {
        return Ok(None);
    }
    if providers.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let codes: bool = sqlx::query_scalar(
        "select exists (select 1 from auth_mfa_recovery_code where auth_identity_id = $1 and deleted_at is null)",
    )
    .bind(identity)
    .fetch_one(&state.db)
    .await?;
    let mut methods = vec!["totp"];
    if codes {
        methods.push("recovery_code");
    }
    Ok(Some(methods))
}

/// The emailpass login of an identity with an enabled factor (`applyMfaRequirement_`, then
/// `generateJwtTokenWithChecks`): a challenge in memory, and `{ mfa_required, mfa_challenge,
/// token }` with the actorless token (`mfa_enabled: true`, the actor's id key left out of
/// `app_metadata`). `None` for what this port does not judge.
pub(crate) async fn login_challenge(
    state: &Shared,
    identity: &str,
    actor: &str,
    app_metadata: &Value,
    user_metadata: &Value,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(methods) = challenge_methods(state, identity).await? else {
        return Ok(None);
    };
    if methods.is_empty() {
        return Ok(None);
    }
    let Some(mut claims) =
        auth_routes::claims(identity, actor, app_metadata, user_metadata, auth::now())
    else {
        return Ok(None);
    };
    claims.insert("actor_id".into(), "".into());
    if let Some(Value::Object(app)) = claims.get_mut("app_metadata") {
        app.shift_remove(&format!("{actor}_id"));
    }
    claims.insert("mfa_enabled".into(), true.into());
    let Some(token) = state
        .jwt_secret
        .as_deref()
        .and_then(|s| auth_routes::sign(&claims, s.as_bytes()))
    else {
        return Ok(None);
    };
    let now = now_ms();
    let expires_at = now + chrono::Duration::seconds(CHALLENGE_TTL_SECONDS);
    let challenge = Challenge {
        id: crate::store::new_id("authmfachal"),
        auth_identity_id: identity.to_owned(),
        auth_provider: auth_routes::PROVIDER.to_owned(),
        methods,
        expires_at,
        attempts: 0,
        completed_at: None,
        lapses_at: expires_at,
    };
    let answer = json!({
        "mfa_required": true,
        "mfa_challenge": challenge.to_json(),
        "token": token,
    });
    let Ok(mut store) = challenges().lock() else {
        return Ok(None);
    };
    store.insert(challenge.id.clone(), challenge);
    Ok(Some(medusa_http::json(StatusCode::OK, &answer)))
}

/// What the token of a verified challenge needs, read before the challenge is touched: the
/// identity's `app_metadata` and its emailpass provider identity's `user_metadata` and
/// `password_updated_at`.
struct Signer {
    app_metadata: Value,
    user_metadata: Value,
    password_updated_at: Option<i64>,
}

async fn signer(state: &Shared, identity: &str) -> Result<Option<Signer>, sqlx::Error> {
    let row: Option<(Option<Value>,)> = sqlx::query_as(
        "select app_metadata from auth_identity where id = $1 and deleted_at is null",
    )
    .bind(identity)
    .fetch_optional(&state.db)
    .await?;
    let Some((app_metadata,)) = row else {
        return Ok(None);
    };
    let providers: Vec<(Option<Value>, Option<Value>)> = sqlx::query_as(
        "select user_metadata, provider_metadata from provider_identity \
         where auth_identity_id = $1 and provider = $2 and deleted_at is null",
    )
    .bind(identity)
    .bind(auth_routes::PROVIDER)
    .fetch_all(&state.db)
    .await?;
    let [(user_metadata, provider_metadata)] = providers.as_slice() else {
        return Ok(None);
    };
    // `getCredentialsUpdatedAt`: a string `password_updated_at` as a date.
    let password_updated_at = match provider_metadata
        .as_ref()
        .and_then(|m| m.get("password_updated_at"))
    {
        Some(Value::String(s)) => match chrono::DateTime::parse_from_rfc3339(s) {
            Ok(t) => Some(t.timestamp_millis().div_euclid(1000)),
            Err(_) => return Ok(None),
        },
        _ => None,
    };
    Ok(Some(Signer {
        app_metadata: app_metadata.unwrap_or(Value::Null),
        user_metadata: user_metadata.clone().unwrap_or(Value::Null),
        password_updated_at,
    }))
}

/// `POST /auth/mfa/challenges/:id/verify` for a challenge this process made: `None` when it is
/// not one of them (Medusa's, or none). Otherwise every answer is given here, after the route's
/// `authenticate` and schema passed: the identity check, the challenge's state, the code (a TOTP
/// code of the enabled factor, or a recovery code, used up), the failed attempt counted, then
/// the token of the completed challenge.
pub(crate) async fn verify_challenge(
    state: &Shared,
    claims: &Map<String, Value>,
    id: &str,
    method: &str,
    code: &str,
) -> Result<Option<Response>, sqlx::Error> {
    let Some(identity) = claims.get("auth_identity_id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(actor_type) = claims.get("actor_type").and_then(Value::as_str) else {
        return Ok(None);
    };
    // `req.auth_context.auth_provider ?? challenge.auth_provider`: emailpass either way here.
    match claims.get("auth_provider") {
        None | Some(Value::Null) => {}
        Some(Value::String(p)) if p == auth_routes::PROVIDER => {}
        Some(_) => return Ok(None),
    }
    let iat = claims.get("iat").and_then(Value::as_i64);
    let _guard = verifying().lock().await;
    let Some(mut challenge) = stored(id) else {
        return Ok(None);
    };
    if challenge.auth_identity_id != identity {
        return Ok(Some(medusa_error(
            StatusCode::NOT_FOUND,
            "not_found",
            &format!("MFA challenge with id \"{id}\" was not found"),
        )));
    }
    let not_allowed = |m: &str| {
        Ok(Some(medusa_error(
            StatusCode::BAD_REQUEST,
            "not_allowed",
            m,
        )))
    };
    if challenge.completed_at.is_some() {
        return not_allowed("MFA challenge has already been completed");
    }
    if challenge.expires_at <= chrono::Utc::now() {
        return not_allowed("MFA challenge has expired");
    }
    if challenge.attempts >= CHALLENGE_MAX_ATTEMPTS {
        return not_allowed("MFA challenge has too many failed attempts");
    }
    if !challenge.methods.contains(&method) {
        return Ok(Some(medusa_error(
            StatusCode::BAD_REQUEST,
            "invalid_data",
            &format!("MFA challenge does not support method \"{method}\""),
        )));
    }
    // Read before anything changes: what the token needs. Without it this port cannot finish.
    let Some(signer) = signer(state, identity).await? else {
        return Ok(None);
    };
    let valid = match method {
        "totp" => {
            let rows: Vec<FactorTuple> = sqlx::query_as(&format!(
                "select {FACTOR_COLUMNS} from auth_mfa_factor where auth_identity_id = $1 \
                   and provider = 'totp' and status = 'enabled' and deleted_at is null"
            ))
            .bind(identity)
            .fetch_all(&state.db)
            .await?;
            let rows: Vec<FactorRow> = rows.into_iter().map(FactorRow::from).collect();
            match rows.as_slice() {
                [] => false,
                [row] => match check_code(row, code) {
                    Err(answer) => return Ok(Some(answer)),
                    // A secret Medusa could not decrypt: its unknown error.
                    Ok(None) => return Ok(Some(unknown_error())),
                    Ok(Some(v)) => v,
                },
                _ => return Ok(None),
            }
        }
        "recovery_code" => use_recovery_code(state, identity, code).await?,
        _ => return Ok(None),
    };
    if !valid {
        challenge.attempts += 1;
        let attempts = challenge.attempts;
        restore(challenge);
        return not_allowed(if attempts >= CHALLENGE_MAX_ATTEMPTS {
            "MFA challenge has too many failed attempts"
        } else {
            "Invalid MFA challenge code"
        });
    }
    let completed_at = now_ms();
    challenge.completed_at = Some(completed_at);
    restore(challenge);
    // `validateTokenIssuedAfterCredentialsUpdate`.
    if let Some(updated) = signer.password_updated_at
        && iat.is_none_or(|iat| iat < updated)
    {
        return Ok(Some(medusa_error(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "The token was issued before the credentials were updated",
        )));
    }
    let Some(mut claims) = auth_routes::claims(
        identity,
        actor_type,
        &signer.app_metadata,
        &signer.user_metadata,
        auth::now(),
    ) else {
        return Ok(Some(unknown_error()));
    };
    claims.insert("mfa_enabled".into(), true.into());
    claims.insert(
        "mfa_challenge_completed_at".into(),
        medusa_http::iso(completed_at).into(),
    );
    let Some(token) = state
        .jwt_secret
        .as_deref()
        .and_then(|s| auth_routes::sign(&claims, s.as_bytes()))
    else {
        return Ok(Some(unknown_error()));
    };
    Ok(Some(medusa_http::json(
        StatusCode::OK,
        &json!({ "token": token }),
    )))
}

fn unknown_error() -> Response {
    medusa_http::json(
        StatusCode::INTERNAL_SERVER_ERROR,
        &json!({
            "code": "unknown_error",
            "type": "unknown_error",
            "message": "An unknown error occurred.",
        }),
    )
}

/// The `recovery_code` provider's `verify`: the identity's codes checked one by one against the
/// normalized code; the one that matches is deleted.
async fn use_recovery_code(
    state: &Shared,
    identity: &str,
    code: &str,
) -> Result<bool, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "select id, code_hash from auth_mfa_recovery_code where auth_identity_id = $1 and deleted_at is null",
    )
    .bind(identity)
    .fetch_all(&state.db)
    .await?;
    let code = normalize_code(code);
    let found = tokio::task::spawn_blocking(move || {
        rows.into_iter()
            .find(|(_, hash)| auth_routes::verify_password(hash, &code) == Some(true))
            .map(|(id, _)| id)
    })
    .await
    .ok()
    .flatten();
    let Some(found) = found else { return Ok(false) };
    sqlx::query("delete from auth_mfa_recovery_code where id = $1")
        .bind(found)
        .execute(&state.db)
        .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_round_trip() {
        assert_eq!(
            base32_encode(b"12345678901234567890"),
            "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"
        );
        assert_eq!(
            base32_decode("gezdgnbvgy3tqojq gezdgnbvgy3tqojq==").unwrap(),
            b"12345678901234567890"
        );
        assert!(base32_decode("1").is_none());
    }

    #[test]
    fn rfc6238_codes() {
        // RFC 6238 appendix B (SHA-1), last six digits.
        let key = b"12345678901234567890";
        assert_eq!(hotp(key, 59 / 30), "287082");
        assert_eq!(hotp(key, 1_111_111_109 / 30), "081804");
        let secret = base32_encode(key);
        assert_eq!(verify_totp(&secret, "287082", 59), Some(true));
        assert_eq!(verify_totp(&secret, "287082", 89), Some(true));
        assert_eq!(verify_totp(&secret, "287082", 120), Some(false));
        assert_eq!(verify_totp(&secret, "28708", 59), Some(false));
        assert_eq!(verify_totp(&secret, "28708a", 59), Some(false));
    }

    #[test]
    fn secrets_round_trip_and_read_medusa() {
        let sealed = encrypt_secret("DJV6XWE7QS5BI7VKTJOIA3PWKVZAA2RU", "k").unwrap();
        assert!(sealed.starts_with("v1:"));
        assert_eq!(
            decrypt_secret(&sealed, "k").unwrap(),
            "DJV6XWE7QS5BI7VKTJOIA3PWKVZAA2RU"
        );
        assert!(decrypt_secret(&sealed, "other").is_none());
        // Written by Medusa's `encryptSecret("JBSWY3DPEHPK3PXP", "slot four test key")`.
        assert_eq!(
            decrypt_secret(MEDUSA_SEALED, "slot four test key").as_deref(),
            Some("JBSWY3DPEHPK3PXP")
        );
    }

    const MEDUSA_SEALED: &str = "v1:Uzbck5q85d67hQug:giO6G3fPLPg28011lN5Alg:GWxnUAJ7df0SnoPGMZdGGA";

    #[test]
    fn otpauth_urls_as_otplib() {
        assert_eq!(
            otpauth_url("Medusa", "a b@c", "S"),
            "otpauth://totp/Medusa:a%20b%40c?secret=S&issuer=Medusa"
        );
        assert_eq!(
            otpauth_url("My Shop & co/ü", "a b:c@d?e#é", "S"),
            "otpauth://totp/My%20Shop%20%26%20co%2F%C3%BC:a%20b:c%40d%3Fe%23%C3%A9?secret=S&issuer=My%20Shop%20%26%20co%2F%C3%BC"
        );
        assert_eq!(otpauth_url("", "x", "S"), "otpauth://totp/x?secret=S");
    }

    #[test]
    fn recovery_codes_shape() {
        let code = recovery_code().unwrap();
        assert_eq!(code.len(), 39);
        assert_eq!(code.split('-').count(), 8);
        assert_eq!(normalize_code("  AB-CD \n"), "ab-cd");
    }
}
