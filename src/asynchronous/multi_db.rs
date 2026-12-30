//! Single-process multi-database directory router with constant-time Bearer
//! token dispatch, lazy per-DB opening, bounded redb cache, and idle auto-close.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Extension, Path as AxumPath, Request as AxumRequest, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_core::Stream;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::asynchronous;
use crate::asynchronous::http::{
    BearerAuth, CANCEL_PATH, Config, HEALTH_PATH, HttpAuthErrorResponse, QUERY_PATH, STREAM_PATH,
    parse_bearer_header, validate_bearer_token,
};
use crate::cow::{self, CloneMode};
use crate::db::SchemaInfo;
use crate::protocol::{
    Request as ProtocolRequest, Response as ProtocolResponse, VERSION as PROTOCOL_VERSION,
};
use crate::server::{CancelResult, CancelStatus, ConcurrentEngine, MAX_FRAME_BYTES};
use crate::stream::{self, AcceptedStream};
use crate::{Engine, Error};

pub const LEGACY_HEALTH_PATH: &str = "/health";
pub const ADMIN_DBS_PATH: &str = "/v1/admin/dbs";
pub const ADMIN_FORK_PATH: &str = "/v1/admin/dbs/fork";
pub const ADMIN_DB_ITEM_PATH: &str = "/v1/admin/dbs/{name}";
pub const DEFAULT_IDLE_CLOSE_SECS: u64 = 300;
pub const DEFAULT_REDB_CACHE_MB: usize = 4;
const MAX_DB_NAME_BYTES: usize = 128;
const DEFAULT_QUIESCE_TIMEOUT: Duration = Duration::from_secs(5);

type HmacSha256 = Hmac<Sha256>;

/// Validate a multi-DB logical database name (`[a-zA-Z0-9_-]+`, 1..=128 bytes).
/// Rejects path separators, dots, whitespace, and control characters so
/// `<db_dir>/<name>.redb` can never traverse outside `db_dir`.
pub fn validate_db_name(name: &str) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::new("E_CONFIG", "database name must not be empty"));
    }
    if name.len() > MAX_DB_NAME_BYTES {
        return Err(Error::new(
            "E_CONFIG",
            format!("database name exceeds {MAX_DB_NAME_BYTES} byte limit"),
        ));
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(Error::new(
            "E_CONFIG",
            format!("invalid database name '{name}': must match [a-zA-Z0-9_-]+"),
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct TokenEntry {
    db_name: String,
    expected_tag: [u8; 32],
}

struct TokenRouterInner {
    entries: Vec<TokenEntry>,
    db_names: Vec<String>,
}

/// Constant-time multi-DB Bearer token router that never retains plaintext tokens.
/// Supports dynamic registration and revocation of forked databases at runtime.
#[derive(Clone)]
pub struct TokenRouter {
    key: [u8; 32],
    inner: Arc<RwLock<TokenRouterInner>>,
}

impl std::fmt::Debug for TokenRouter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        formatter
            .debug_struct("TokenRouter")
            .field("configured_tokens", &inner.entries.len())
            .field("configured_dbs", &inner.db_names.len())
            .field("tokens", &"[redacted]")
            .finish()
    }
}

impl TokenRouter {
    /// Build a constant-time token router from `(db_name, bearer_token)` pairs.
    pub fn from_pairs<I, D, T>(pairs: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = (D, T)>,
        D: Into<String>,
        T: AsRef<str>,
    {
        let mut key = [0_u8; 32];
        getrandom::fill(&mut key).map_err(|error| {
            Error::new(
                "E_INTERNAL",
                format!("generate HTTP token router secret: {error}"),
            )
        })?;
        let mut entries: Vec<TokenEntry> = Vec::new();
        let mut db_set = BTreeSet::new();

        for (db_name, token) in pairs {
            let db_name = db_name.into();
            validate_db_name(&db_name)?;
            let token = token.as_ref();
            validate_bearer_token(token)?;
            let tag = compute_tag(&key, token.as_bytes());
            if entries
                .iter()
                .any(|existing| ct_eq_32(&existing.expected_tag, &tag) == 1)
            {
                return Err(Error::new(
                    "E_CONFIG",
                    "duplicate bearer token in multi-DB token mapping",
                ));
            }
            db_set.insert(db_name.clone());
            entries.push(TokenEntry {
                db_name,
                expected_tag: tag,
            });
        }

        if entries.is_empty() {
            return Err(Error::new(
                "E_CONFIG",
                "multi-DB token mapping must contain at least one db=token entry",
            ));
        }

        Ok(Self {
            key,
            inner: Arc::new(RwLock::new(TokenRouterInner {
                entries,
                db_names: db_set.into_iter().collect(),
            })),
        })
    }

    /// Parse newline-delimited `db_name=token` entries (used by `--tokens-file`).
    /// Blank lines and lines starting with `#` are ignored.
    pub fn parse_lines(contents: &str) -> Result<Self, Error> {
        let mut pairs = Vec::new();
        for (line_idx, raw_line) in contents.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((db_name, token)) = line.split_once('=') else {
                return Err(Error::new(
                    "E_CONFIG",
                    format!(
                        "invalid token mapping at line {}: expected db_name=token",
                        line_idx + 1
                    ),
                ));
            };
            pairs.push((db_name.trim().to_owned(), token.trim().to_owned()));
        }
        Self::from_pairs(pairs)
    }

    /// Parse `db_name=token` entries separated by newlines or commas (used by `--tokens-env`).
    pub fn parse_env_value(value: &str) -> Result<Self, Error> {
        let mut pairs = Vec::new();
        for (idx, raw_segment) in value.split(['\n', ',']).enumerate() {
            let segment = raw_segment.trim();
            if segment.is_empty() || segment.starts_with('#') {
                continue;
            }
            let Some((db_name, token)) = segment.split_once('=') else {
                return Err(Error::new(
                    "E_CONFIG",
                    format!(
                        "invalid token mapping at entry {}: expected db_name=token",
                        idx + 1
                    ),
                ));
            };
            pairs.push((db_name.trim().to_owned(), token.trim().to_owned()));
        }
        Self::from_pairs(pairs)
    }

    /// Return the sorted, deduplicated list of currently registered database names.
    pub fn db_names(&self) -> Vec<String> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .db_names
            .clone()
    }

    /// Dynamically register a Bearer token for `db_name`, rejecting duplicate tokens.
    pub fn register_token(&self, db_name: &str, token: &str) -> Result<(), Error> {
        validate_db_name(db_name)?;
        validate_bearer_token(token)?;
        let tag = compute_tag(&self.key, token.as_bytes());
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner
            .entries
            .iter()
            .any(|existing| ct_eq_32(&existing.expected_tag, &tag) == 1)
        {
            return Err(Error::new(
                "E_ALREADY_EXISTS",
                "bearer token is already registered in multi-DB token router",
            ));
        }
        inner.entries.push(TokenEntry {
            db_name: db_name.to_owned(),
            expected_tag: tag,
        });
        if !inner.db_names.iter().any(|name| name == db_name) {
            inner.db_names.push(db_name.to_owned());
            inner.db_names.sort();
        }
        Ok(())
    }

    /// Revoke all Bearer tokens associated with `db_name`. Returns the count of revoked tokens.
    pub fn remove_db(&self, db_name: &str) -> usize {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = inner.entries.len();
        inner.entries.retain(|entry| entry.db_name != db_name);
        let removed = before.saturating_sub(inner.entries.len());
        inner.db_names.retain(|name| name != db_name);
        removed
    }

    /// Resolve a candidate bearer token to its database name in constant time
    /// across all configured entries.
    pub fn resolve_token(&self, candidate: &str) -> Option<String> {
        self.resolve_candidate_bytes(Some(candidate.as_bytes()))
    }

    /// Extract and verify `Authorization: Bearer <token>` from HTTP headers.
    pub fn resolve_headers(&self, headers: &HeaderMap) -> Option<String> {
        let mut values = headers.get_all(header::AUTHORIZATION).iter();
        let first = values.next();
        let has_extra = values.next().is_some();
        let candidate = match (first, has_extra) {
            (Some(value), false) => parse_bearer_header(value.as_bytes()),
            _ => None,
        };
        self.resolve_candidate_bytes(candidate)
    }

    fn resolve_candidate_bytes(&self, candidate: Option<&[u8]>) -> Option<String> {
        let (bytes, shape_valid) = match candidate {
            Some(bytes)
                if !bytes.is_empty()
                    && bytes.len() <= crate::asynchronous::http::MAX_BEARER_TOKEN_BYTES
                    && !bytes
                        .iter()
                        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace()) =>
            {
                (bytes, 1_u8)
            }
            _ => (&[][..], 0_u8),
        };
        let candidate_tag = compute_tag(&self.key, bytes);
        let inner = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut matched_index = 0_usize;
        let mut matched_any = 0_u8;
        for (index, entry) in inner.entries.iter().enumerate() {
            let is_match = ct_eq_32(&candidate_tag, &entry.expected_tag) & shape_valid;
            let mask = 0_usize.wrapping_sub(usize::from(is_match));
            matched_index = (matched_index & !mask) | (index & mask);
            matched_any |= is_match;
        }
        if std::hint::black_box(matched_any) == 1 {
            Some(inner.entries[matched_index].db_name.clone())
        } else {
            None
        }
    }
}

/// Generate a cryptographically random URL-safe Bearer token for a forked database.
pub fn generate_fork_token() -> Result<String, Error> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| {
        Error::new("E_INTERNAL", format!("generate fork bearer token: {error}"))
    })?;
    Ok(format!("uid_fork_{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn compute_tag(key: &[u8; 32], bytes: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts a 32-byte secret");
    mac.update(bytes);
    mac.finalize().into_bytes().into()
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> u8 {
    let mut diff = 0_u8;
    for index in 0..32 {
        diff |= a[index] ^ b[index];
    }
    u8::from(std::hint::black_box(diff) == 0)
}

/// Configuration for [`MultiDbPool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiDbConfig {
    pub db_dir: PathBuf,
    pub read_only: bool,
    pub idle_close: Option<Duration>,
    pub redb_cache_bytes: usize,
}

/// Aggregate open/idle counts for a [`MultiDbPool`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct MultiDbStats {
    pub open_dbs: usize,
    pub idle_dbs: usize,
    pub configured_dbs: usize,
}

/// Authenticated readiness payload returned by `/v1/health` and `/health` in multi-DB mode.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MultiDbHealthResponse {
    pub version: u32,
    pub ok: bool,
    pub db: String,
    pub read_only: bool,
    pub open_dbs: usize,
    pub idle_dbs: usize,
}

/// Metadata for a single database registered in [`MultiDbPool`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DbInfo {
    pub name: String,
    pub open: bool,
    pub dynamic: bool,
    pub exists: bool,
    pub bytes: u64,
}

/// Result of forking one database inside [`MultiDbPool`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForkDbReport {
    pub source: String,
    pub target: String,
    pub clone_mode: CloneMode,
    pub bytes: u64,
}

/// Result of deleting a dynamic database from [`MultiDbPool`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeleteDbReport {
    pub name: String,
    pub removed_file: bool,
}

struct SlotState {
    engine: Option<ConcurrentEngine>,
    active_leases: usize,
    last_used: Instant,
    draining: bool,
}

struct DbSlot {
    name: String,
    path: PathBuf,
    dynamic: bool,
    /// Serializes cold-open, idle-close, and quiesce-for-clone/delete transitions
    /// for this DB only. Never acquired on the hot path when the DB is open and
    /// not draining.
    open_gate: tokio::sync::Mutex<()>,
    state: Mutex<SlotState>,
}

struct DrainingGuard {
    slot: Arc<DbSlot>,
}

impl Drop for DrainingGuard {
    fn drop(&mut self) {
        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.draining = false;
    }
}

/// Active lease on an opened database engine.
/// While at least one `DbLease` exists for a DB, the idle reaper will not close it.
pub struct DbLease {
    slot: Arc<DbSlot>,
    engine: Option<ConcurrentEngine>,
}

impl DbLease {
    pub fn engine(&self) -> ConcurrentEngine {
        self.engine
            .as_ref()
            .expect("active DbLease always holds an engine")
            .clone()
    }
}

impl Drop for DbLease {
    fn drop(&mut self) {
        // Drop our clone of ConcurrentEngine BEFORE decrementing active_leases
        // so that when active_leases hits 0, SlotState::engine is the sole Arc
        // holding the underlying redb::Database.
        drop(self.engine.take());
        let mut state = self
            .slot
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active_leases = state.active_leases.saturating_sub(1);
        state.last_used = Instant::now();
    }
}

/// Pool of lazily-opened per-DB `ConcurrentEngine` handles with idle auto-close.
#[derive(Clone)]
pub struct MultiDbPool {
    inner: Arc<MultiDbPoolInner>,
}

struct MultiDbPoolInner {
    config: MultiDbConfig,
    slots: RwLock<BTreeMap<String, Arc<DbSlot>>>,
}

impl MultiDbPool {
    /// Construct a pool for the configured database names without opening any `.redb` files.
    pub fn new(config: MultiDbConfig, db_names: &[String]) -> Result<Self, Error> {
        let mut slots = BTreeMap::new();
        for name in db_names {
            validate_db_name(name)?;
            let path = config.db_dir.join(format!("{name}.redb"));
            slots.insert(
                name.clone(),
                Arc::new(DbSlot {
                    name: name.clone(),
                    path,
                    dynamic: false,
                    open_gate: tokio::sync::Mutex::new(()),
                    state: Mutex::new(SlotState {
                        engine: None,
                        active_leases: 0,
                        last_used: Instant::now(),
                        draining: false,
                    }),
                }),
            );
        }
        Ok(Self {
            inner: Arc::new(MultiDbPoolInner {
                config,
                slots: RwLock::new(slots),
            }),
        })
    }

    fn get_slot(&self, db_name: &str) -> Option<Arc<DbSlot>> {
        self.inner
            .slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(db_name)
            .cloned()
    }

    fn snapshot_slots(&self) -> Vec<Arc<DbSlot>> {
        self.inner
            .slots
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    pub fn is_read_only(&self) -> bool {
        self.inner.config.read_only
    }

    /// Return whether a specific database currently has an open redb handle.
    pub fn is_open(&self, db_name: &str) -> bool {
        let Some(slot) = self.get_slot(db_name) else {
            return false;
        };
        slot.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .engine
            .is_some()
    }

    /// Return current open and idle database counts without waking any closed DB.
    pub fn stats(&self) -> MultiDbStats {
        let slots = self.snapshot_slots();
        let configured_dbs = slots.len();
        let open_dbs = slots
            .iter()
            .filter(|slot| {
                slot.state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .engine
                    .is_some()
            })
            .count();
        MultiDbStats {
            open_dbs,
            idle_dbs: configured_dbs.saturating_sub(open_dbs),
            configured_dbs,
        }
    }

    /// List all registered databases without opening any idle DBs.
    pub fn list_dbs(&self) -> Vec<DbInfo> {
        self.snapshot_slots()
            .into_iter()
            .map(|slot| {
                let open = slot
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .engine
                    .is_some();
                let (exists, bytes) = match std::fs::metadata(&slot.path) {
                    Ok(meta) if meta.is_file() => (true, meta.len()),
                    _ => (false, 0),
                };
                DbInfo {
                    name: slot.name.clone(),
                    open,
                    dynamic: slot.dynamic,
                    exists,
                    bytes,
                }
            })
            .collect()
    }

    /// Acquire a lease only if the DB is already open; never triggers a cold open.
    pub fn try_acquire_if_open(&self, db_name: &str) -> Option<DbLease> {
        let slot = self.get_slot(db_name)?;
        let mut state = slot
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.draining {
            return None;
        }
        let engine = state.engine.as_ref()?.clone();
        state.active_leases += 1;
        state.last_used = Instant::now();
        Some(DbLease {
            slot: Arc::clone(&slot),
            engine: Some(engine),
        })
    }

    /// Acquire a lease on `db_name`, lazily opening `<db_dir>/<db_name>.redb` on first use.
    pub async fn acquire(&self, db_name: &str) -> Result<DbLease, Error> {
        let slot = self
            .get_slot(db_name)
            .ok_or_else(|| Error::new("E_UNAUTHORIZED", "unknown database"))?;

        // Hot path: already open and not draining, single uncontended mutex lock.
        {
            let mut state = slot
                .state
                .lock()
                .map_err(|_| Error::new("E_INTERNAL", "database slot lock poisoned"))?;
            if !state.draining
                && let Some(engine) = state.engine.clone()
            {
                state.active_leases += 1;
                state.last_used = Instant::now();
                return Ok(DbLease {
                    slot: Arc::clone(&slot),
                    engine: Some(engine),
                });
            }
        }

        // Cold path: serialize open/close/quiesce transitions per DB only.
        let _gate = slot.open_gate.lock().await;
        // Re-verify the slot is still registered after waiting on open_gate
        // (e.g. in case it was deleted while we waited).
        let still_registered = self
            .get_slot(db_name)
            .is_some_and(|current| Arc::ptr_eq(&current, &slot));
        if !still_registered {
            return Err(Error::new("E_UNAUTHORIZED", "unknown database"));
        }
        {
            let mut state = slot
                .state
                .lock()
                .map_err(|_| Error::new("E_INTERNAL", "database slot lock poisoned"))?;
            if let Some(engine) = state.engine.clone() {
                state.active_leases += 1;
                state.last_used = Instant::now();
                return Ok(DbLease {
                    slot: Arc::clone(&slot),
                    engine: Some(engine),
                });
            }
        }

        let path = slot.path.clone();
        let read_only = self.inner.config.read_only;
        let cache_bytes = self.inner.config.redb_cache_bytes;
        let opened = tokio::task::spawn_blocking(move || {
            if read_only {
                Engine::open_redb_read_only_with_cache_size(path, cache_bytes)
            } else {
                Engine::open_redb_with_cache_size(path, cache_bytes)
            }
        })
        .await
        .map_err(|join| {
            Error::new("E_RUNTIME", format!("database open worker failed: {join}"))
        })??;

        let concurrent = ConcurrentEngine::new(opened);
        let mut state = slot
            .state
            .lock()
            .map_err(|_| Error::new("E_INTERNAL", "database slot lock poisoned"))?;
        state.engine = Some(concurrent.clone());
        state.active_leases = 1;
        state.last_used = Instant::now();
        Ok(DbLease {
            slot: Arc::clone(&slot),
            engine: Some(concurrent),
        })
    }

    async fn quiesce_slot_locked(
        slot: &Arc<DbSlot>,
        timeout: Duration,
    ) -> Result<DrainingGuard, Error> {
        {
            let mut state = slot
                .state
                .lock()
                .map_err(|_| Error::new("E_INTERNAL", "database slot lock poisoned"))?;
            state.draining = true;
        }
        let guard = DrainingGuard {
            slot: Arc::clone(slot),
        };

        let deadline = Instant::now() + timeout;
        loop {
            let active = slot
                .state
                .lock()
                .map_err(|_| Error::new("E_INTERNAL", "database slot lock poisoned"))?
                .active_leases;
            if active == 0 {
                break;
            }
            if Instant::now() >= deadline {
                return Err(Error::new(
                    "E_BUSY",
                    format!(
                        "database '{}' still has {active} active request(s) after {}ms",
                        slot.name,
                        timeout.as_millis()
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let engine_to_drop = {
            let mut state = slot
                .state
                .lock()
                .map_err(|_| Error::new("E_INTERNAL", "database slot lock poisoned"))?;
            state.engine.take()
        };
        if let Some(engine) = engine_to_drop {
            tokio::task::spawn_blocking(move || drop(engine))
                .await
                .map_err(|join| {
                    Error::new("E_RUNTIME", format!("database close worker failed: {join}"))
                })?;
        }
        Ok(guard)
    }

    /// Fork `source` into a new dynamic database `target` using Copy-on-Write
    /// reflink when supported (with optional regular copy fallback).
    ///
    /// Safely quiesces and closes `source` while cloning so the cloned `.redb`
    /// file is crash-consistent without holding exclusive file locks. Neither
    /// `source` nor `target` is left open after forking (preserving scale-to-0).
    pub async fn fork_db(
        &self,
        source: &str,
        target: &str,
        allow_copy_fallback: bool,
    ) -> Result<ForkDbReport, Error> {
        if self.inner.config.read_only {
            return Err(Error::new(
                "E_READ_ONLY",
                "cannot fork database in read-only mode",
            ));
        }
        validate_db_name(source)?;
        validate_db_name(target)?;
        if source == target {
            return Err(Error::new(
                "E_CONFIG",
                "source and target database names must differ",
            ));
        }

        let source_slot = self.get_slot(source).ok_or_else(|| {
            Error::new("E_NOT_FOUND", format!("unknown source database '{source}'"))
        })?;
        if self.get_slot(target).is_some() {
            return Err(Error::new(
                "E_ALREADY_EXISTS",
                format!("target database '{target}' already exists"),
            ));
        }

        let target_path = self.inner.config.db_dir.join(format!("{target}.redb"));

        // Hold source's open_gate and draining guard across close + clone so no
        // concurrent request can reopen or mutate source.redb mid-clone.
        let _source_gate = source_slot.open_gate.lock().await;
        let _draining = Self::quiesce_slot_locked(&source_slot, DEFAULT_QUIESCE_TIMEOUT).await?;

        let src_path = source_slot.path.clone();
        let dst_path = target_path.clone();
        let report = tokio::task::spawn_blocking(move || {
            cow::clone_file(&src_path, &dst_path, allow_copy_fallback)
        })
        .await
        .map_err(|join| {
            Error::new("E_RUNTIME", format!("database fork worker failed: {join}"))
        })??;

        let new_slot = Arc::new(DbSlot {
            name: target.to_owned(),
            path: target_path.clone(),
            dynamic: true,
            open_gate: tokio::sync::Mutex::new(()),
            state: Mutex::new(SlotState {
                engine: None,
                active_leases: 0,
                last_used: Instant::now(),
                draining: false,
            }),
        });

        let inserted = {
            let mut slots = self
                .inner
                .slots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slots.contains_key(target) {
                false
            } else {
                slots.insert(target.to_owned(), new_slot);
                true
            }
        };
        if !inserted {
            let _ = std::fs::remove_file(&target_path);
            return Err(Error::new(
                "E_ALREADY_EXISTS",
                format!("target database '{target}' already exists"),
            ));
        }

        Ok(ForkDbReport {
            source: source.to_owned(),
            target: target.to_owned(),
            clone_mode: report.mode,
            bytes: report.bytes,
        })
    }

    /// Close, unregister, and unlink a dynamically created database.
    /// Statically configured databases are protected unless `allow_static` is `true`.
    pub async fn delete_db(&self, name: &str, allow_static: bool) -> Result<DeleteDbReport, Error> {
        if self.inner.config.read_only {
            return Err(Error::new(
                "E_READ_ONLY",
                "cannot delete database in read-only mode",
            ));
        }
        validate_db_name(name)?;

        let slot = self
            .get_slot(name)
            .ok_or_else(|| Error::new("E_NOT_FOUND", format!("unknown database '{name}'")))?;
        if !slot.dynamic && !allow_static {
            return Err(Error::new(
                "E_FORBIDDEN",
                format!("database '{name}' is statically configured and cannot be deleted"),
            ));
        }

        let _gate = slot.open_gate.lock().await;
        let _draining = Self::quiesce_slot_locked(&slot, DEFAULT_QUIESCE_TIMEOUT).await?;

        {
            let mut slots = self
                .inner
                .slots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slots.remove(name);
        }

        let path = slot.path.clone();
        let removed_file = tokio::task::spawn_blocking(move || match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Error::new(
                "E_IO",
                format!("remove database file '{}': {error}", path.display()),
            )),
        })
        .await
        .map_err(|join| {
            Error::new(
                "E_RUNTIME",
                format!("database delete worker failed: {join}"),
            )
        })??;

        Ok(DeleteDbReport {
            name: name.to_owned(),
            removed_file,
        })
    }

    /// Close every database that has no active leases and has been idle for at
    /// least `idle_close`. Returns the number of closed databases.
    pub async fn evict_idle(&self) -> usize {
        let Some(idle_close) = self.inner.config.idle_close else {
            return 0;
        };
        let mut evicted = 0_usize;
        for slot in self.snapshot_slots() {
            let should_try = {
                let state = slot
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                !state.draining
                    && state.engine.is_some()
                    && state.active_leases == 0
                    && state.last_used.elapsed() >= idle_close
            };
            if !should_try {
                continue;
            }
            let Ok(_gate) = slot.open_gate.try_lock() else {
                continue;
            };
            let engine_to_drop = {
                let mut state = slot
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !state.draining
                    && state.engine.is_some()
                    && state.active_leases == 0
                    && state.last_used.elapsed() >= idle_close
                {
                    state.engine.take()
                } else {
                    None
                }
            };
            if let Some(engine) = engine_to_drop {
                let db_name = slot.name.clone();
                // Keep `_gate` held until redb::Database finishes closing and
                // releases its OS file lock so a concurrent reopen cannot race.
                let _ = tokio::task::spawn_blocking(move || drop(engine)).await;
                let _ = db_name;
                evicted += 1;
            }
        }
        evicted
    }

    /// Spawn the background idle reaper task if `idle_close` is enabled.
    pub fn spawn_reaper(&self, shutdown: Arc<AtomicBool>) -> Option<tokio::task::JoinHandle<()>> {
        let idle_close = self.inner.config.idle_close?;
        let pool = self.clone();
        let tick = idle_close
            .div_f64(4.0)
            .clamp(Duration::from_millis(100), Duration::from_secs(10));
        Some(tokio::spawn(async move {
            while !shutdown.load(Ordering::Acquire) {
                tokio::time::sleep(tick).await;
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let _ = pool.evict_idle().await;
            }
        }))
    }
}

#[derive(Clone)]
struct AuthenticatedDb(String);

#[derive(Clone)]
struct MultiDbAdapterState {
    pool: MultiDbPool,
    config: Config,
    shutdown: Option<Arc<AtomicBool>>,
}

#[derive(Clone)]
struct MultiDbAdminState {
    pool: MultiDbPool,
    token_router: TokenRouter,
}

/// Request body for `POST /v1/admin/dbs/fork`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminForkDbRequest {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub require_reflink: bool,
}

/// Response body for `GET /v1/admin/dbs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminListDbsResponse {
    pub version: u32,
    pub ok: bool,
    pub dbs: Vec<DbInfo>,
    pub open_dbs: usize,
    pub idle_dbs: usize,
}

/// Response body for `POST /v1/admin/dbs/fork`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminForkDbResponse {
    pub version: u32,
    pub ok: bool,
    pub source: String,
    pub target: String,
    pub clone_mode: CloneMode,
    pub bytes: u64,
    pub token: String,
}

/// Response body for `DELETE /v1/admin/dbs/{name}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdminDeleteDbResponse {
    pub version: u32,
    pub ok: bool,
    pub name: String,
    pub removed_file: bool,
    pub revoked_tokens: usize,
}

/// Build the multi-DB HTTP router guarded on every route by constant-time [`TokenRouter`].
/// Serves `/v1/health`, `/health`, `/v1/query`, `/v1/stream`, and `/v1/stream/cancel`.
pub fn router(
    pool: MultiDbPool,
    config: Config,
    token_router: TokenRouter,
    shutdown: Option<Arc<AtomicBool>>,
) -> Router {
    router_with_admin(pool, config, token_router, None, shutdown)
}

/// Build the multi-DB HTTP router with optional opt-in admin lifecycle routes
/// (`/v1/admin/dbs`, `/v1/admin/dbs/fork`, `/v1/admin/dbs/{name}`) guarded by
/// a separate constant-time [`BearerAuth`] admin token.
pub fn router_with_admin(
    pool: MultiDbPool,
    config: Config,
    token_router: TokenRouter,
    admin_auth: Option<BearerAuth>,
    shutdown: Option<Arc<AtomicBool>>,
) -> Router {
    let data_router = Router::new()
        .route(HEALTH_PATH, get(multi_db_health))
        .route(LEGACY_HEALTH_PATH, get(multi_db_health))
        .route(QUERY_PATH, post(multi_db_query))
        .route(STREAM_PATH, post(multi_db_stream_query))
        .route(CANCEL_PATH, post(multi_db_cancel_stream))
        .layer(DefaultBodyLimit::max(MAX_FRAME_BYTES))
        .with_state(MultiDbAdapterState {
            pool: pool.clone(),
            config,
            shutdown,
        })
        .layer(middleware::from_fn_with_state(
            token_router.clone(),
            require_routed_bearer_auth,
        ));

    if let Some(admin_auth) = admin_auth {
        let admin_router = Router::new()
            .route(ADMIN_DBS_PATH, get(admin_list_dbs))
            .route(ADMIN_FORK_PATH, post(admin_fork_db))
            .route(ADMIN_DB_ITEM_PATH, delete(admin_delete_db))
            .layer(DefaultBodyLimit::max(64 * 1024))
            .with_state(MultiDbAdminState { pool, token_router })
            .layer(middleware::from_fn_with_state(
                admin_auth,
                require_admin_bearer_auth,
            ));
        Router::new().merge(data_router).merge(admin_router)
    } else {
        data_router
    }
}

async fn require_admin_bearer_auth(
    State(admin_auth): State<BearerAuth>,
    request: AxumRequest,
    next: Next,
) -> AxumResponse {
    if !admin_auth.verify_headers(request.headers()) {
        let body = HttpAuthErrorResponse {
            version: PROTOCOL_VERSION,
            ok: false,
            error: Error::new("E_UNAUTHORIZED", "missing or invalid admin bearer token"),
        };
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(body),
        )
            .into_response();
    }
    next.run(request).await
}

fn admin_error_response(error: Error) -> AxumResponse {
    let status = match error.code.as_str() {
        "E_CONFIG" => StatusCode::BAD_REQUEST,
        "E_UNAUTHORIZED" => StatusCode::UNAUTHORIZED,
        "E_FORBIDDEN" | "E_READ_ONLY" => StatusCode::FORBIDDEN,
        "E_NOT_FOUND" => StatusCode::NOT_FOUND,
        "E_ALREADY_EXISTS" | "E_BUSY" => StatusCode::CONFLICT,
        "E_COW_UNSUPPORTED" => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = HttpAuthErrorResponse {
        version: PROTOCOL_VERSION,
        ok: false,
        error,
    };
    (status, Json(body)).into_response()
}

async fn admin_list_dbs(State(state): State<MultiDbAdminState>) -> Json<AdminListDbsResponse> {
    let stats = state.pool.stats();
    let dbs = state.pool.list_dbs();
    Json(AdminListDbsResponse {
        version: PROTOCOL_VERSION,
        ok: true,
        dbs,
        open_dbs: stats.open_dbs,
        idle_dbs: stats.idle_dbs,
    })
}

async fn admin_fork_db(
    State(state): State<MultiDbAdminState>,
    Json(request): Json<AdminForkDbRequest>,
) -> AxumResponse {
    let token = match request.token {
        Some(explicit) => {
            if let Err(error) = validate_bearer_token(&explicit) {
                return admin_error_response(error);
            }
            explicit
        }
        None => match generate_fork_token() {
            Ok(generated) => generated,
            Err(error) => return admin_error_response(error),
        },
    };

    let report = match state
        .pool
        .fork_db(&request.source, &request.target, !request.require_reflink)
        .await
    {
        Ok(report) => report,
        Err(error) => return admin_error_response(error),
    };

    if let Err(error) = state.token_router.register_token(&report.target, &token) {
        let _ = state.pool.delete_db(&report.target, true).await;
        return admin_error_response(error);
    }

    let body = AdminForkDbResponse {
        version: PROTOCOL_VERSION,
        ok: true,
        source: report.source,
        target: report.target,
        clone_mode: report.clone_mode,
        bytes: report.bytes,
        token,
    };
    (StatusCode::CREATED, Json(body)).into_response()
}

async fn admin_delete_db(
    State(state): State<MultiDbAdminState>,
    AxumPath(name): AxumPath<String>,
) -> AxumResponse {
    let report = match state.pool.delete_db(&name, false).await {
        Ok(report) => report,
        Err(error) => return admin_error_response(error),
    };
    let revoked_tokens = state.token_router.remove_db(&report.name);
    Json(AdminDeleteDbResponse {
        version: PROTOCOL_VERSION,
        ok: true,
        name: report.name,
        removed_file: report.removed_file,
        revoked_tokens,
    })
    .into_response()
}

async fn require_routed_bearer_auth(
    State(token_router): State<TokenRouter>,
    mut request: AxumRequest,
    next: Next,
) -> AxumResponse {
    let Some(db_name) = token_router.resolve_headers(request.headers()) else {
        let body = HttpAuthErrorResponse {
            version: PROTOCOL_VERSION,
            ok: false,
            error: Error::new("E_UNAUTHORIZED", "missing or invalid bearer token"),
        };
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(body),
        )
            .into_response();
    };
    request.extensions_mut().insert(AuthenticatedDb(db_name));
    next.run(request).await
}

async fn multi_db_health(
    State(state): State<MultiDbAdapterState>,
    Extension(auth): Extension<AuthenticatedDb>,
) -> Json<MultiDbHealthResponse> {
    let stats = state.pool.stats();
    Json(MultiDbHealthResponse {
        version: PROTOCOL_VERSION,
        ok: true,
        db: auth.0,
        read_only: state.pool.is_read_only(),
        open_dbs: stats.open_dbs,
        idle_dbs: stats.idle_dbs,
    })
}

async fn multi_db_query(
    State(state): State<MultiDbAdapterState>,
    Extension(auth): Extension<AuthenticatedDb>,
    Json(request): Json<ProtocolRequest>,
) -> Json<ProtocolResponse> {
    let request_id = request.request_id.clone();
    let schema = request.schema.clone().unwrap_or(SchemaInfo {
        revision: 0,
        hash: String::new(),
    });
    let lease = match state.pool.acquire(&auth.0).await {
        Ok(lease) => lease,
        Err(error) => return Json(ProtocolResponse::failure(request_id, error, schema)),
    };
    let response = asynchronous::execute_protocol_request_with_shutdown(
        lease.engine(),
        request,
        state.config.request_timeout,
        state.shutdown,
    )
    .await;
    drop(lease);
    Json(response)
}

async fn multi_db_stream_query(
    State(state): State<MultiDbAdapterState>,
    Extension(auth): Extension<AuthenticatedDb>,
    Json(command): Json<stream::Request>,
) -> AxumResponse {
    let stream::Request::Query {
        stream_version,
        request,
    } = command
    else {
        return Json(stream::error_response(
            String::new(),
            Error::new("E_STREAM_SHAPE", "expected a stream query request"),
        ))
        .into_response();
    };
    let request_id = request.request_id.clone();
    if stream_version != stream::VERSION {
        return Json(stream::error_response(
            request_id,
            Error::new("E_STREAM_VERSION", "supported stream version is 1"),
        ))
        .into_response();
    }
    let deadline = match Instant::now().checked_add(state.config.request_timeout) {
        Some(deadline) => deadline,
        None => {
            return Json(stream::error_response(
                request_id,
                Error::new("E_TIMEOUT", "stream deadline exceeds the supported range"),
            ))
            .into_response();
        }
    };
    let lease = match state.pool.acquire(&auth.0).await {
        Ok(lease) => lease,
        Err(error) => return Json(stream::error_response(request_id, error)).into_response(),
    };
    let engine = lease.engine();
    let accepted = match stream::accept(&engine, request, deadline, state.shutdown) {
        Ok(accepted) => accepted,
        Err(error) => return Json(stream::error_response(request_id, error)).into_response(),
    };
    let operation_id = accepted.operation_id().to_owned();
    let accepted_bytes = Bytes::copy_from_slice(accepted.accepted_bytes());
    AxumResponse::builder()
        .header("content-type", "application/x-ndjson")
        .header("x-unionid-operation-id", operation_id)
        .body(Body::from_stream(LeasedHttpNdjson {
            lease: Some(lease),
            accepted: Some(accepted),
            accepted_bytes: Some(accepted_bytes),
            receiver: None,
        }))
        .expect("static HTTP stream response is valid")
}

async fn multi_db_cancel_stream(
    State(state): State<MultiDbAdapterState>,
    Extension(auth): Extension<AuthenticatedDb>,
    Json(command): Json<stream::Request>,
) -> AxumResponse {
    let stream::Request::Cancel {
        stream_version,
        request_id,
        operation_id,
    } = command
    else {
        return Json(stream::error_response(
            String::new(),
            Error::new("E_STREAM_SHAPE", "expected a stream cancel request"),
        ))
        .into_response();
    };
    if stream_version != stream::VERSION {
        return Json(stream::error_response(
            request_id,
            Error::new("E_STREAM_VERSION", "supported stream version is 1"),
        ))
        .into_response();
    }
    let Some(lease) = state.pool.try_acquire_if_open(&auth.0) else {
        return Json(stream::CancelResponse {
            stream_version: stream::VERSION,
            request_id,
            ok: true,
            operation_id,
            result: CancelResult {
                status: CancelStatus::Unknown,
                outcome: None,
            },
        })
        .into_response();
    };
    let engine = lease.engine();
    match stream::cancel(&engine, request_id.clone(), operation_id) {
        Ok(response) => Json(response).into_response(),
        Err(error) => Json(stream::error_response(request_id, error)).into_response(),
    }
}

struct LeasedHttpNdjson {
    lease: Option<DbLease>,
    accepted: Option<AcceptedStream>,
    accepted_bytes: Option<Bytes>,
    receiver: Option<tokio::sync::mpsc::Receiver<Result<Bytes, Infallible>>>,
}

impl Stream for LeasedHttpNdjson {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(bytes) = self.accepted_bytes.take() {
            return Poll::Ready(Some(Ok(bytes)));
        }
        if self.receiver.is_none() {
            let receiver = self
                .accepted
                .take()
                .expect("HTTP stream starts only after yielding accepted")
                .start();
            let lease = self.lease.take();
            let (sender, output) = tokio::sync::mpsc::channel(1);
            std::thread::spawn(move || {
                let _lease = lease;
                while let Ok(chunk) = receiver.recv() {
                    if sender
                        .blocking_send(Ok(Bytes::from(chunk.into_bytes())))
                        .is_err()
                    {
                        return;
                    }
                }
            });
            self.receiver = Some(output);
        }
        Pin::new(self.receiver.as_mut().expect("receiver was initialized")).poll_recv(context)
    }
}
