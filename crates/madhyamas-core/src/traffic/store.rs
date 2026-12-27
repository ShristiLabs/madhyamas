//! Traffic storage using SQLite (sqlx).
//!
//! [`TrafficStore`] wraps a [`sqlx::SqlitePool`] and persists captured
//! HTTP traffic (requests, responses, sessions, focus hosts) in SQLite,
//! mirroring the schema and JSON serialization used by the former
//! `rusqlite` implementation. All queries use runtime SQL strings with
//! `?` placeholders. The 21 DB-backed methods are `async fn` (matching
//! [`TrafficStoreBackend`]); the 16 in-memory config / broadcast methods
//! remain sync `fn` (they touch only `RwLock` / `AtomicXxx` / broadcast).

use super::{
    device_session_id, device_session_name, CaptureStats, FocusHost, ImportResult, RequestData,
    ResponseData, Session, TrafficEntry, TrafficEntrySnapshot, TrafficEvent, TrafficFilter,
};
use crate::mirror::MirrorWriter;
use crate::storage::TrafficStoreBackend;
use crate::Error;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::{FromRow, Row};
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;

/// Traffic store backed by SQLite (sqlx pool).
pub struct TrafficStore {
    pool: SqlitePool,
    current_session_id: Mutex<String>,
    /// When false the proxy forwards traffic but does not record it (passthrough mode)
    capture_enabled: AtomicBool,
    /// Broadcast sender for traffic events (WebSocket real-time updates)
    event_sender: broadcast::Sender<TrafficEvent>,
    /// Maximum body size to store in bytes. Bodies larger than this are
    /// truncated before being written to the database. Default: 20 MB.
    max_body_size: std::sync::atomic::AtomicUsize,
    /// Maximum number of traffic entries to keep. When the count exceeds
    /// this limit, the oldest entries are pruned (FIFO). Default: 10,000.
    max_entries: AtomicUsize,
    /// Maximum total recording size in bytes (sum of all stored bodies).
    /// When `0`, no total-size limit is enforced. Default: 0 (unlimited).
    max_total_size_bytes: AtomicUsize,
    /// Whether to capture request bodies. When `false`, request bodies are
    /// not stored (headers and metadata are still recorded). Default: `true`.
    capture_request_bodies: AtomicBool,
    /// Whether to capture response bodies. When `false`, response bodies are
    /// not stored (headers and metadata are still recorded). Default: `true`.
    capture_response_bodies: AtomicBool,
    /// Domains whose traffic should not be recorded. Supports suffix and
    /// wildcard matching (e.g. `*.example.com` matches `api.example.com`).
    ignored_domains: RwLock<Vec<String>>,
    /// Monotonic insert counter used to throttle the (expensive) total-size
    /// check. The size check runs every `SIZE_CHECK_INTERVAL` inserts.
    insert_counter: AtomicUsize,
    /// Optional mirror writer for saving response bodies to disk. When set
    /// and enabled, captured responses are written to disk asynchronously
    /// after being stored in the database.
    mirror_writer: RwLock<Option<Arc<MirrorWriter>>>,
    /// Per-device capture sessions already ensured in this process
    /// (issue #105): device id → display name last written. Avoids an
    /// upsert roundtrip on every entry; a changed name (device renamed)
    /// triggers exactly one re-upsert so the session row stays labeled.
    device_sessions: Mutex<HashMap<String, String>>,
}

/// How often (in inserts) to run the total-size pruning check.
const SIZE_CHECK_INTERVAL: usize = 100;

/// DDL for the core traffic tables (sessions, requests, responses, indexes).
const SCHEMA_CORE: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    name TEXT,
    created_at INTEGER,
    updated_at INTEGER
);

CREATE TABLE IF NOT EXISTS requests (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    method TEXT NOT NULL,
    url TEXT NOT NULL,
    host TEXT NOT NULL,
    path TEXT NOT NULL,
    headers TEXT,
    body BLOB,
    content_type TEXT,
    timestamp INTEGER,
    modified INTEGER DEFAULT 0,
    notes TEXT,
    is_passthrough INTEGER DEFAULT 0,
    http_version TEXT,
    script_intercepted INTEGER DEFAULT 0,
    client_addr TEXT,
    device_id TEXT,
    FOREIGN KEY (session_id) REFERENCES sessions(id)
);

CREATE TABLE IF NOT EXISTS responses (
    request_id TEXT PRIMARY KEY,
    status_code INTEGER NOT NULL,
    status_message TEXT,
    headers TEXT,
    body BLOB,
    content_type TEXT,
    duration_ms INTEGER,
    http_version TEXT,
    timing_json TEXT,
    FOREIGN KEY (request_id) REFERENCES requests(id)
);

CREATE INDEX IF NOT EXISTS idx_requests_session ON requests(session_id);
CREATE INDEX IF NOT EXISTS idx_requests_url ON requests(url);
CREATE INDEX IF NOT EXISTS idx_requests_method ON requests(method);
CREATE INDEX IF NOT EXISTS idx_requests_timestamp ON requests(timestamp);
-- NOTE: idx_requests_device is NOT created here. The device_id column is
-- added to pre-#105 databases by the PRAGMA-checked ALTER below, which
-- runs AFTER this schema block — creating the index here would fail on
-- legacy databases ("no such column: device_id"). The index is created
-- unconditionally after the migrations instead.

CREATE TABLE IF NOT EXISTS ws_connections (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    url TEXT NOT NULL,
    host TEXT NOT NULL,
    path TEXT NOT NULL,
    state TEXT NOT NULL,
    request_headers TEXT,
    response_headers TEXT,
    subprotocol TEXT,
    created_at INTEGER NOT NULL,
    closed_at INTEGER,
    messages_sent INTEGER NOT NULL DEFAULT 0,
    messages_received INTEGER NOT NULL DEFAULT 0,
    bytes_sent INTEGER NOT NULL DEFAULT 0,
    bytes_received INTEGER NOT NULL DEFAULT 0,
    FOREIGN KEY (session_id) REFERENCES sessions(id)
);

CREATE TABLE IF NOT EXISTS ws_messages (
    id TEXT PRIMARY KEY,
    connection_id TEXT NOT NULL,
    direction TEXT NOT NULL,
    message_type TEXT NOT NULL,
    payload_raw BLOB,
    payload_text TEXT,
    opcode INTEGER NOT NULL,
    is_final INTEGER NOT NULL DEFAULT 1,
    mask INTEGER,
    timestamp INTEGER NOT NULL,
    FOREIGN KEY (connection_id) REFERENCES ws_connections(id)
);

CREATE INDEX IF NOT EXISTS idx_ws_conn_session ON ws_connections(session_id);
CREATE INDEX IF NOT EXISTS idx_ws_conn_state ON ws_connections(state);
CREATE INDEX IF NOT EXISTS idx_ws_msg_conn ON ws_messages(connection_id);
CREATE INDEX IF NOT EXISTS idx_ws_msg_timestamp ON ws_messages(timestamp);

CREATE TABLE IF NOT EXISTS focus_hosts (
    id TEXT PRIMARY KEY,
    pattern TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS session_counters (
    session_id TEXT PRIMARY KEY,
    entry_count INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS instance_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
"#;

impl TrafficStore {
    /// Create a new traffic store backed by a SQLite file at `path`.
    pub async fn new<P: AsRef<Path>>(path: P) -> crate::Result<Arc<Self>> {
        let path_str = path
            .as_ref()
            .to_str()
            .ok_or_else(|| Error::Config("invalid db path: not valid UTF-8".to_string()))?;
        let db_url = format!("sqlite://{}", path_str);
        let options = SqliteConnectOptions::from_str(&db_url)
            .map_err(|e| Error::Config(format!("failed to parse db url: {e}")))?
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
            .busy_timeout(std::time::Duration::from_secs(5))
            .pragma("cache_size", "-64000");
        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .map_err(Error::Sqlx)?;

        let (event_sender, _) = broadcast::channel(super::TRAFFIC_EVENT_CHANNEL_CAPACITY);
        let store = Arc::new(Self {
            pool,
            current_session_id: Mutex::new(String::new()),
            capture_enabled: AtomicBool::new(true),
            event_sender,
            max_body_size: std::sync::atomic::AtomicUsize::new(20 * 1024 * 1024),
            max_entries: AtomicUsize::new(10_000),
            max_total_size_bytes: AtomicUsize::new(0),
            capture_request_bodies: AtomicBool::new(true),
            capture_response_bodies: AtomicBool::new(true),
            ignored_domains: RwLock::new(Vec::new()),
            insert_counter: AtomicUsize::new(0),
            mirror_writer: RwLock::new(None),
            device_sessions: Mutex::new(HashMap::new()),
        });

        store.create_tables().await?;
        store.ensure_session().await?;

        Ok(store)
    }

    /// Create an in-memory traffic store.
    ///
    /// Uses `max_connections(1)` so the in-memory database is shared across
    /// all connection acquires (each `:memory:` DB is per-connection by
    /// default in SQLite).
    pub async fn in_memory() -> crate::Result<Arc<Self>> {
        let options = SqliteConnectOptions::new()
            .in_memory(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Memory)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Off);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(Error::Sqlx)?;

        let (event_sender, _) = broadcast::channel(super::TRAFFIC_EVENT_CHANNEL_CAPACITY);
        let store = Arc::new(Self {
            pool,
            current_session_id: Mutex::new(String::new()),
            capture_enabled: AtomicBool::new(true),
            event_sender,
            max_body_size: std::sync::atomic::AtomicUsize::new(20 * 1024 * 1024),
            max_entries: AtomicUsize::new(10_000),
            max_total_size_bytes: AtomicUsize::new(0),
            capture_request_bodies: AtomicBool::new(true),
            capture_response_bodies: AtomicBool::new(true),
            ignored_domains: RwLock::new(Vec::new()),
            insert_counter: AtomicUsize::new(0),
            mirror_writer: RwLock::new(None),
            device_sessions: Mutex::new(HashMap::new()),
        });

        store.create_tables().await?;
        store.ensure_session().await?;

        Ok(store)
    }

    /// Borrow the underlying pool.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Subscribe to traffic events
    pub fn subscribe(&self) -> broadcast::Receiver<TrafficEvent> {
        self.event_sender.subscribe()
    }

    /// Get the event sender for broadcasting traffic events
    pub fn event_sender(&self) -> broadcast::Sender<TrafficEvent> {
        self.event_sender.clone()
    }

    /// Emit a traffic event to all subscribers
    fn emit_event(&self, event: TrafficEvent) {
        // Ignore send errors (no subscribers)
        let _ = self.event_sender.send(event);
    }

    /// Create database tables and run schema migrations.
    async fn create_tables(&self) -> crate::Result<()> {
        sqlx::query(SCHEMA_CORE).execute(&self.pool).await?;

        // Migration: add is_passthrough column to existing requests tables
        // that were created before this feature existed.
        let cols: Vec<String> = sqlx::query("PRAGMA table_info(requests)")
            .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(1).unwrap_or_default())
            .fetch_all(&self.pool)
            .await?;
        if !cols.iter().any(|c| c == "is_passthrough") {
            sqlx::query("ALTER TABLE requests ADD COLUMN is_passthrough INTEGER DEFAULT 0;")
                .execute(&self.pool)
                .await?;
        }

        // Migration: add http_version column to requests/responses tables.
        let cols: Vec<String> = sqlx::query("PRAGMA table_info(requests)")
            .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(1).unwrap_or_default())
            .fetch_all(&self.pool)
            .await?;
        if !cols.iter().any(|c| c == "http_version") {
            sqlx::query("ALTER TABLE requests ADD COLUMN http_version TEXT;")
                .execute(&self.pool)
                .await?;
        }

        let cols: Vec<String> = sqlx::query("PRAGMA table_info(responses)")
            .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(1).unwrap_or_default())
            .fetch_all(&self.pool)
            .await?;
        if !cols.iter().any(|c| c == "http_version") {
            sqlx::query("ALTER TABLE responses ADD COLUMN http_version TEXT;")
                .execute(&self.pool)
                .await?;
        }
        if !cols.iter().any(|c| c == "timing_json") {
            sqlx::query("ALTER TABLE responses ADD COLUMN timing_json TEXT;")
                .execute(&self.pool)
                .await?;
        }

        // Migration: add script_intercepted column to requests table.
        let cols: Vec<String> = sqlx::query("PRAGMA table_info(requests)")
            .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(1).unwrap_or_default())
            .fetch_all(&self.pool)
            .await?;
        if !cols.iter().any(|c| c == "script_intercepted") {
            sqlx::query("ALTER TABLE requests ADD COLUMN script_intercepted INTEGER DEFAULT 0;")
                .execute(&self.pool)
                .await?;
        }

        // Migration: add client_addr column to requests table (issue #103).
        // Nullable TEXT holding `ip:port`; NULL for entries captured before
        // the attribution work or created outside a proxied connection.
        let cols: Vec<String> = sqlx::query("PRAGMA table_info(requests)")
            .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(1).unwrap_or_default())
            .fetch_all(&self.pool)
            .await?;
        if !cols.iter().any(|c| c == "client_addr") {
            sqlx::query("ALTER TABLE requests ADD COLUMN client_addr TEXT;")
                .execute(&self.pool)
                .await?;
        }

        // Migration: add device_id column to requests table (issue #105).
        // Nullable TEXT referencing the enterprise `devices.id`; NULL for
        // pre-existing rows and entries from unauthenticated or
        // user-authenticated connections. Indexed — every per-device
        // filtered query hits it.
        let cols: Vec<String> = sqlx::query("PRAGMA table_info(requests)")
            .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(1).unwrap_or_default())
            .fetch_all(&self.pool)
            .await?;
        if !cols.iter().any(|c| c == "device_id") {
            sqlx::query("ALTER TABLE requests ADD COLUMN device_id TEXT;")
                .execute(&self.pool)
                .await?;
        }
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_requests_device ON requests(device_id)")
            .execute(&self.pool)
            .await?;

        // Migration safety net: ensure a unique constraint exists on
        // focus_hosts.pattern even for databases created before the column
        // was declared `UNIQUE` in `SCHEMA_CORE`. This prevents duplicate
        // focus host patterns (race condition #8) when two callers insert the
        // same pattern simultaneously. `INSERT OR IGNORE` in
        // `add_focus_host` relies on this constraint to resolve races
        // deterministically.
        sqlx::query(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_focus_hosts_pattern ON focus_hosts (pattern)",
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Ensure a session exists.
    ///
    /// Uses a deterministic session ID ("default-session") so that all
    /// instances in a multi-instance deployment sharing the same database
    /// operate on the same session.
    async fn ensure_session(&self) -> crate::Result<()> {
        const DEFAULT_SESSION_ID: &str = "default-session";
        let now = chrono::Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO sessions (id, name, created_at, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(DEFAULT_SESSION_ID)
        .bind("Default Session")
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?;

        *self.current_session_id.lock() = DEFAULT_SESSION_ID.to_string();

        Ok(())
    }

    /// Upsert the auto-created capture session for a device (issue #105)
    /// and return its id.
    ///
    /// The id is deterministic (`device-{device_id}`) so any instance
    /// capturing the device resolves to the SAME session row — no
    /// `instance_state` coordination (that table only governs the global
    /// current session). The upsert also refreshes the row's name, so a
    /// renamed device relabels its session on the next ensure. A
    /// process-local cache skips the roundtrip once the row is known to
    /// match the requested name.
    async fn ensure_device_session(&self, device_id: &str, device_name: Option<&str>) -> String {
        let display_name = device_session_name(device_id, device_name);
        let session_id = device_session_id(device_id);

        {
            let cached = self.device_sessions.lock();
            if let Some(last_name) = cached.get(device_id) {
                if *last_name == display_name {
                    return session_id;
                }
            }
        }

        let now = chrono::Utc::now().timestamp();
        let upsert = sqlx::query(
            "INSERT INTO sessions (id, name, created_at, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT (id) DO UPDATE SET name = excluded.name, updated_at = excluded.updated_at",
        )
        .bind(&session_id)
        .bind(&display_name)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await;

        match upsert {
            Ok(_) => {
                self.device_sessions
                    .lock()
                    .insert(device_id.to_string(), display_name);
            }
            Err(e) => {
                // Session bookkeeping must never break capture: fall back
                // to returning the deterministic id anyway. If the row is
                // genuinely missing the requests insert may fail its FK,
                // which the entry-construction sites already tolerate
                // (best-effort store), and the next entry retries.
                tracing::warn!("Failed to ensure device session for {device_id}: {e}");
            }
        }
        session_id
    }

    /// Resolve the capture session for an attributed entry (issue #105):
    /// device-attributed entries go to the device's per-device session,
    /// everything else to the global current session.
    pub async fn session_for_device(
        &self,
        device_id: Option<&str>,
        device_name: Option<&str>,
    ) -> String {
        match device_id {
            Some(id) => self.ensure_device_session(id, device_name).await,
            None => self.current_session_id(),
        }
    }

    // -----------------------------------------------------------------------
    // In-memory config / broadcast (sync — no pool access)
    // -----------------------------------------------------------------------

    /// Get the current session ID
    pub fn current_session_id(&self) -> String {
        self.current_session_id.lock().clone()
    }

    /// Returns whether traffic capture is currently active
    pub fn is_capture_enabled(&self) -> bool {
        self.capture_enabled.load(Ordering::Relaxed)
    }

    /// Enable or disable traffic capture (passthrough mode when false)
    pub fn set_capture_enabled(&self, enabled: bool) {
        self.capture_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Set the maximum body size (in bytes) to store. Bodies larger than
    /// this are truncated before being written to the database.
    pub fn set_max_body_size(&self, max: usize) {
        self.max_body_size.store(max, Ordering::Relaxed);
    }

    /// Get the current maximum body size (in bytes).
    pub fn max_body_size(&self) -> usize {
        self.max_body_size.load(Ordering::Relaxed)
    }

    /// Set the maximum number of traffic entries to keep. When the count
    /// exceeds this limit, the oldest entries are pruned (FIFO).
    pub fn set_max_entries(&self, max: usize) {
        self.max_entries.store(max, Ordering::Relaxed);
    }

    /// Get the current maximum entry count.
    pub fn max_entries(&self) -> usize {
        self.max_entries.load(Ordering::Relaxed)
    }

    /// Set the maximum total recording size in bytes. When `0`, no
    /// total-size limit is enforced.
    pub fn set_max_total_size_bytes(&self, max: usize) {
        self.max_total_size_bytes.store(max, Ordering::Relaxed);
    }

    /// Get the current maximum total recording size in bytes (`0` = unlimited).
    pub fn max_total_size_bytes(&self) -> usize {
        self.max_total_size_bytes.load(Ordering::Relaxed)
    }

    /// Set whether request bodies should be captured.
    pub fn set_capture_request_bodies(&self, enabled: bool) {
        self.capture_request_bodies
            .store(enabled, Ordering::Relaxed);
    }

    /// Whether request bodies are currently being captured.
    pub fn capture_request_bodies(&self) -> bool {
        self.capture_request_bodies.load(Ordering::Relaxed)
    }

    /// Set whether response bodies should be captured.
    pub fn set_capture_response_bodies(&self, enabled: bool) {
        self.capture_response_bodies
            .store(enabled, Ordering::Relaxed);
    }

    /// Whether response bodies are currently being captured.
    pub fn capture_response_bodies(&self) -> bool {
        self.capture_response_bodies.load(Ordering::Relaxed)
    }

    /// Set the list of ignored domains. Traffic from matching hosts is not
    /// recorded. Supports suffix and wildcard matching (e.g. `*.example.com`).
    pub fn set_ignored_domains(&self, domains: Vec<String>) {
        let cleaned: Vec<String> = domains
            .iter()
            .map(|d| d.trim().to_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        *self.ignored_domains.write() = cleaned;
    }

    /// Get the current list of ignored domains.
    pub fn ignored_domains(&self) -> Vec<String> {
        self.ignored_domains.read().clone()
    }

    /// Set the mirror writer used to save response bodies to disk. When set
    /// and enabled, captured responses are written to disk asynchronously
    /// after being stored in the database.
    pub fn set_mirror_writer(&self, writer: Arc<MirrorWriter>) {
        *self.mirror_writer.write() = Some(writer);
    }

    /// Get the mirror writer, if one is attached.
    pub fn mirror_writer(&self) -> Option<Arc<MirrorWriter>> {
        self.mirror_writer.read().clone()
    }

    /// Check whether a host matches any of the ignored domain patterns.
    /// Matching is case-insensitive and supports:
    /// - Exact hostname: `example.com`
    /// - Suffix matching: `example.com` matches `api.example.com`
    /// - Wildcard subdomain: `*.example.com` matches `api.example.com`
    fn is_host_ignored(&self, host: &str) -> bool {
        let domains = self.ignored_domains.read();
        if domains.is_empty() {
            return false;
        }
        let target = host.trim().trim_end_matches('.').to_lowercase();
        if target.is_empty() {
            return false;
        }
        for pattern in domains.iter() {
            let pattern = pattern.trim().trim_end_matches('.');
            if pattern.is_empty() {
                continue;
            }
            // Wildcard subdomain: *.example.com
            if let Some(suffix) = pattern.strip_prefix("*.") {
                if target == suffix || target.ends_with(&format!(".{suffix}")) {
                    return true;
                }
                continue;
            }
            // Exact or suffix match
            if target == pattern || target.ends_with(&format!(".{pattern}")) {
                return true;
            }
        }
        false
    }

    // -----------------------------------------------------------------------
    // DB-backed methods (async)
    // -----------------------------------------------------------------------

    /// Get the number of traffic entries in the current session.
    pub async fn get_entry_count(&self) -> crate::Result<usize> {
        let session_id = self.current_session_id.lock().clone();
        // Phase 10b.2: read from the session_counters table (O(1))
        // instead of COUNT(*) (O(n)). Fall back to COUNT(*) if the
        // counter row doesn't exist (old data / pre-migration).
        let count: Option<i64> =
            sqlx::query_scalar("SELECT entry_count FROM session_counters WHERE session_id = ?")
                .bind(&session_id)
                .fetch_optional(&self.pool)
                .await?;
        match count {
            Some(c) => Ok(c as usize),
            None => {
                let fallback: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM requests WHERE session_id = ?")
                        .bind(&session_id)
                        .fetch_one(&self.pool)
                        .await
                        .unwrap_or(0);
                Ok(fallback as usize)
            }
        }
    }

    /// Get the total size of all stored bodies (request + response) in the
    /// current session, in bytes.
    async fn get_total_size(&self) -> crate::Result<usize> {
        let session_id = self.current_session_id.lock().clone();
        let req_size: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(LENGTH(body)), 0) FROM requests WHERE session_id = ?",
        )
        .bind(&session_id)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);
        let resp_size: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(LENGTH(body)), 0) FROM responses WHERE request_id IN \
             (SELECT id FROM requests WHERE session_id = ?)",
        )
        .bind(&session_id)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);
        Ok((req_size + resp_size) as usize)
    }

    /// Prune the oldest `count` entries from the current session. Deletes
    /// associated responses first to avoid orphaned rows, then emits a
    /// `Deleted` event so the web UI updates via WebSocket.
    ///
    /// Note: [`enforce_entry_limit`](Self::enforce_entry_limit) now uses an
    /// atomic `DELETE ... RETURNING` within a transaction instead of calling
    /// this method, to fix race condition #4. This method is retained as a
    /// utility for explicit pruning (e.g. via API/CLI).
    #[allow(dead_code)]
    async fn prune_oldest(&self, count: usize) -> crate::Result<()> {
        if count == 0 {
            return Ok(());
        }
        let session_id = self.current_session_id.lock().clone();

        // Collect the IDs of the oldest entries to be pruned (for the event).
        let pruned_ids: Vec<String> = sqlx::query(
            "SELECT id FROM requests WHERE session_id = ? \
             ORDER BY timestamp ASC LIMIT ?",
        )
        .bind(&session_id)
        .bind(count as i64)
        .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(0).unwrap_or_default())
        .fetch_all(&self.pool)
        .await?;

        if pruned_ids.is_empty() {
            return Ok(());
        }

        // Phase 10b.2: decrement the session counter.
        let _ = sqlx::query(
            "UPDATE session_counters SET entry_count = MAX(0, entry_count - ?) WHERE session_id = ?",
        )
        .bind(pruned_ids.len() as i64)
        .bind(&session_id)
        .execute(&self.pool)
        .await;

        delete_requests_and_responses(&self.pool, &pruned_ids).await?;
        self.emit_event(TrafficEvent::Deleted(pruned_ids));

        Ok(())
    }

    /// Enforce the entry-count limit: if the current session has more
    /// entries than `max_entries`, prune the oldest surplus.
    ///
    /// The count check and prune are performed inside a single transaction
    /// so they are atomic with respect to other operations on the pool.
    /// SQLite is single-instance (no advisory lock needed), but the
    /// transaction ensures the count and delete are not interleaved with
    /// concurrent inserts on other pool connections. This mirrors the
    /// PostgreSQL fix for race condition #4.
    async fn enforce_entry_limit(&self) -> crate::Result<()> {
        let max = self.max_entries.load(Ordering::Relaxed);
        if max == 0 {
            return Ok(());
        }

        let mut tx = self.pool.begin().await?;
        let session_id = self.current_session_id.lock().clone();

        // Compute the excess count from session_counters (O(1)) within the
        // transaction, so the count and delete are atomic.
        let excess: i64 = sqlx::query_scalar(
            "SELECT MAX(0, \
                (SELECT COALESCE(entry_count, 0) FROM session_counters WHERE session_id = ?) - ? \
            )",
        )
        .bind(&session_id)
        .bind(max as i64)
        .fetch_one(&mut *tx)
        .await?;

        if excess == 0 {
            tx.commit().await?;
            return Ok(());
        }

        // Collect the IDs of the oldest entries to prune (for event +
        // deletion order). Responses must be deleted before requests to
        // satisfy the FOREIGN KEY (request_id → requests.id) constraint.
        let pruned_ids: Vec<String> = sqlx::query(
            "SELECT id FROM requests WHERE session_id = ? \
             ORDER BY timestamp ASC LIMIT ?",
        )
        .bind(&session_id)
        .bind(excess)
        .map(|row: sqlx::sqlite::SqliteRow| row.try_get::<String, _>(0).unwrap_or_default())
        .fetch_all(&mut *tx)
        .await?;

        if pruned_ids.is_empty() {
            tx.commit().await?;
            return Ok(());
        }

        // Delete responses first, then requests (FK constraint: no ON DELETE
        // CASCADE on the responses table).
        let placeholders = (0..pruned_ids.len())
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        let delete_responses_sql = format!(
            "DELETE FROM responses WHERE request_id IN ({})",
            placeholders
        );
        let mut q = sqlx::query(&delete_responses_sql);
        for id in &pruned_ids {
            q = q.bind(id);
        }
        q.execute(&mut *tx).await?;

        let delete_requests_sql = format!("DELETE FROM requests WHERE id IN ({})", placeholders);
        let mut q = sqlx::query(&delete_requests_sql);
        for id in &pruned_ids {
            q = q.bind(id);
        }
        q.execute(&mut *tx).await?;

        // Update the session counter to reflect the prune.
        let _ = sqlx::query(
            "UPDATE session_counters SET entry_count = MAX(0, entry_count - ?) WHERE session_id = ?",
        )
        .bind(pruned_ids.len() as i64)
        .bind(&session_id)
        .execute(&mut *tx)
        .await;

        tx.commit().await?;

        // Emit the Deleted event after the transaction commits.
        self.emit_event(TrafficEvent::Deleted(pruned_ids));

        Ok(())
    }

    /// Enforce the total-size limit: if the sum of all stored bodies
    /// exceeds `max_total_size_bytes`, prune oldest entries until under
    /// the limit. Only runs when `max_total_size_bytes` is non-zero.
    ///
    /// The size check and prune are performed inside a single transaction
    /// so they are atomic. This mirrors the PostgreSQL fix for race
    /// condition #4 — SQLite is single-instance so no advisory lock is
    /// needed, but the transaction prevents interleaving with concurrent
    /// inserts on other pool connections.
    async fn enforce_size_limit(&self) -> crate::Result<()> {
        let max = self.max_total_size_bytes.load(Ordering::Relaxed);
        if max == 0 {
            return Ok(());
        }

        let mut tx = self.pool.begin().await?;
        let session_id = self.current_session_id.lock().clone();

        // Compute the total body size within the transaction so the value
        // is consistent with the subsequent prune.
        let req_size: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(LENGTH(body)), 0) FROM requests WHERE session_id = ?",
        )
        .bind(&session_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap_or(0);
        let resp_size: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(LENGTH(body)), 0) FROM responses WHERE request_id IN \
             (SELECT id FROM requests WHERE session_id = ?)",
        )
        .bind(&session_id)
        .fetch_one(&mut *tx)
        .await
        .unwrap_or(0);
        let mut total = (req_size + resp_size) as usize;

        if total <= max {
            tx.commit().await?;
            return Ok(());
        }

        // Gather oldest entries with their body sizes so we can prune just
        // enough to get under the limit — all within the transaction.
        let entries: Vec<(String, i64)> = sqlx::query(
            "SELECT r.id, \
             COALESCE(LENGTH(r.body), 0) + COALESCE(\
               (SELECT LENGTH(rs.body) FROM responses rs WHERE rs.request_id = r.id), 0\
             ) AS entry_size \
             FROM requests r WHERE r.session_id = ? \
             ORDER BY r.timestamp ASC",
        )
        .bind(&session_id)
        .map(|row: sqlx::sqlite::SqliteRow| {
            (
                row.try_get::<String, _>(0).unwrap_or_default(),
                row.try_get::<i64, _>(1).unwrap_or(0),
            )
        })
        .fetch_all(&mut *tx)
        .await?;

        let mut to_prune: Vec<String> = Vec::new();
        for (id, size) in entries {
            if total <= max {
                break;
            }
            to_prune.push(id);
            total = total.saturating_sub(size as usize);
        }

        if !to_prune.is_empty() {
            // Delete responses first, then requests (no ON DELETE CASCADE).
            let placeholders = (0..to_prune.len())
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            let delete_responses_sql = format!(
                "DELETE FROM responses WHERE request_id IN ({})",
                placeholders
            );
            let mut q = sqlx::query(&delete_responses_sql);
            for id in &to_prune {
                q = q.bind(id);
            }
            q.execute(&mut *tx).await?;

            let delete_requests_sql =
                format!("DELETE FROM requests WHERE id IN ({})", placeholders);
            let mut q = sqlx::query(&delete_requests_sql);
            for id in &to_prune {
                q = q.bind(id);
            }
            q.execute(&mut *tx).await?;

            // Update the session counter to reflect the prune.
            let _ = sqlx::query(
                "UPDATE session_counters SET entry_count = MAX(0, entry_count - ?) WHERE session_id = ?",
            )
            .bind(to_prune.len() as i64)
            .bind(&session_id)
            .execute(&mut *tx)
            .await;
        }

        tx.commit().await?;

        // Emit the Deleted event after the transaction commits.
        if !to_prune.is_empty() {
            self.emit_event(TrafficEvent::Deleted(to_prune));
        }

        Ok(())
    }

    /// Get recording quota statistics for the current session.
    pub async fn get_capture_stats(&self) -> crate::Result<CaptureStats> {
        let entry_count = self.get_entry_count().await?;
        let total_size_bytes = self.get_total_size().await?;
        Ok(CaptureStats {
            entry_count,
            max_entries: self.max_entries.load(Ordering::Relaxed),
            total_size_bytes,
            max_total_size_bytes: self.max_total_size_bytes.load(Ordering::Relaxed),
            max_body_size: self.max_body_size.load(Ordering::Relaxed),
            capture_enabled: self.capture_enabled.load(Ordering::Relaxed),
            capture_request_bodies: self.capture_request_bodies.load(Ordering::Relaxed),
            capture_response_bodies: self.capture_response_bodies.load(Ordering::Relaxed),
            ignored_domains: self.ignored_domains.read().clone(),
        })
    }

    /// Truncate a body to the configured maximum size (in-place via clone).
    fn clamp_body(&self, body: &Option<Vec<u8>>) -> Option<Vec<u8>> {
        let max = self.max_body_size.load(Ordering::Relaxed);
        body.as_ref().map(|b| {
            if b.len() > max {
                let mut truncated = b.clone();
                truncated.truncate(max);
                truncated
            } else {
                b.clone()
            }
        })
    }

    /// Store a request
    pub async fn store_request(&self, entry: &TrafficEntry) -> crate::Result<()> {
        if !self.capture_enabled.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Skip storage if the host matches an ignored domain pattern.
        if self.is_host_ignored(&entry.request.host) {
            return Ok(());
        }
        let headers = crate::traffic::serialize_headers_for_storage(
            &entry.request.headers,
            &entry.request.raw_headers,
        );
        // Only store the request body if capture_request_bodies is enabled.
        let body = if self.capture_request_bodies.load(Ordering::Relaxed) {
            self.clamp_body(&entry.request.body)
        } else {
            None
        };
        let content_type = entry.request.content_type.as_ref();

        sqlx::query(
            "INSERT OR REPLACE INTO requests (id, session_id, method, url, host, path, headers, body, content_type, timestamp, modified, notes, is_passthrough, http_version, script_intercepted, client_addr, device_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&entry.id)
        .bind(&entry.session_id)
        .bind(entry.request.method.to_string())
        .bind(&entry.request.url)
        .bind(&entry.request.host)
        .bind(&entry.request.path)
        .bind(&headers)
        .bind(body)
        .bind(content_type)
        .bind(entry.timestamp.timestamp())
        .bind(entry.modified as i32)
        .bind(&entry.notes)
        .bind(entry.is_passthrough as i32)
        .bind(entry.request.http_version.as_deref())
        .bind(entry.script_intercepted as i32)
        .bind(&entry.client_addr)
        .bind(&entry.device_id)
        .execute(&self.pool)
        .await?;

        // Update session updated_at
        let now = Utc::now().timestamp();
        let _ = sqlx::query("UPDATE sessions SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(&entry.session_id)
            .execute(&self.pool)
            .await;

        // Phase 10b.2: increment the session counter (INSERT ... ON CONFLICT
        // UPDATE) — eliminates the expensive COUNT(*) on every stats request.
        let _ = sqlx::query(
            "INSERT INTO session_counters (session_id, entry_count) VALUES (?, 1) \
             ON CONFLICT(session_id) DO UPDATE SET entry_count = session_counters.entry_count + 1",
        )
        .bind(&entry.session_id)
        .execute(&self.pool)
        .await;

        // Emit traffic added event
        let snapshot = TrafficEntrySnapshot::from(entry);
        self.emit_event(TrafficEvent::Added(snapshot));

        // Enforce entry-count limit (cheap check on every insert).
        self.enforce_entry_limit().await?;

        // Enforce total-size limit periodically (expensive check).
        let prev = self.insert_counter.fetch_add(1, Ordering::Relaxed);
        if prev.is_multiple_of(SIZE_CHECK_INTERVAL) {
            self.enforce_size_limit().await?;
        }

        Ok(())
    }

    /// Store a response for a request
    pub async fn store_response(
        &self,
        request_id: &str,
        response: &crate::traffic::ResponseData,
    ) -> crate::Result<()> {
        if !self.capture_enabled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let headers =
            crate::traffic::serialize_headers_for_storage(&response.headers, &response.raw_headers);
        // Only store the response body if capture_response_bodies is enabled.
        let body = if self.capture_response_bodies.load(Ordering::Relaxed) {
            self.clamp_body(&response.body)
        } else {
            None
        };
        let content_type = response.content_type.as_ref();
        let timing_json = response
            .timing
            .as_ref()
            .and_then(|t| serde_json::to_string(t).ok());

        sqlx::query(
            "INSERT OR REPLACE INTO responses (request_id, status_code, status_message, headers, body, content_type, duration_ms, http_version, timing_json)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(request_id)
        .bind(response.status_code as i32)
        .bind(&response.status_message)
        .bind(&headers)
        .bind(body)
        .bind(content_type)
        .bind(response.duration_ms as i64)
        .bind(response.http_version.as_deref())
        .bind(timing_json.as_deref())
        .execute(&self.pool)
        .await?;

        // Emit traffic updated event with full entry data
        if let Ok(Some(entry)) = self.get_by_id(request_id).await {
            let snapshot = TrafficEntrySnapshot::from(&entry);
            self.emit_event(TrafficEvent::Updated(snapshot));

            // Mirror the response to disk if a mirror writer is attached.
            // Passthrough entries have no captured body, so they are skipped.
            // The write is spawned on a background task to avoid blocking the
            // proxy pipeline.
            if !entry.is_passthrough {
                if let Some(mirror) = self.mirror_writer.read().clone() {
                    if mirror.is_enabled() {
                        let mirror = mirror.clone();
                        let entry = entry.clone();
                        let max_body_size = self.max_body_size();
                        tokio::spawn(async move {
                            let body_truncated = entry
                                .response
                                .as_ref()
                                .and_then(|r| r.body.as_ref())
                                .map(|b| b.len() > max_body_size)
                                .unwrap_or(false);
                            if let Some(response) = &entry.response {
                                if let Err(e) = mirror.write_response(
                                    &entry.request.host,
                                    &entry.request.path,
                                    &entry.request.method.to_string(),
                                    &entry.request.url,
                                    response,
                                    entry.timestamp,
                                    body_truncated,
                                ) {
                                    tracing::warn!(
                                        "Mirror write failed for {}: {}",
                                        entry.request.url,
                                        e
                                    );
                                }
                            }
                        });
                    }
                }
            }
        }

        Ok(())
    }

    /// Get traffic with optional filter
    pub async fn get_traffic(&self, filter: &TrafficFilter) -> crate::Result<Vec<TrafficEntry>> {
        let session_id = self.current_session_id.lock().clone();

        // Phase 10b.4: lazy body loading — when include_bodies == Some(false),
        // omit body columns from the SELECT to reduce payload size.
        let include_bodies = filter.include_bodies.unwrap_or(true);
        let body_cols = if include_bodies {
            "r.body, rs.body AS resp_body"
        } else {
            "NULL AS body, NULL AS resp_body"
        };

        let mut qb = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
            "SELECT r.id, r.session_id, r.method, r.url, r.host, r.path, r.headers, ",
        );
        qb.push(body_cols);
        qb.push(", r.content_type, r.timestamp, r.modified, r.notes, r.is_passthrough, r.http_version, r.script_intercepted, r.client_addr, r.device_id, rs.status_code, rs.status_message, rs.headers AS resp_headers, rs.content_type AS resp_content_type, rs.duration_ms, rs.http_version AS resp_http_version, rs.timing_json FROM requests r LEFT JOIN responses rs ON r.id = rs.request_id ");
        // Issue #105: a device filter scopes the query by the device
        // dimension instead of the global current session — device entries
        // live in their own per-device sessions, so `session_id = current`
        // would never match them. Without a device filter the query keeps
        // its original current-session scope (OSS behavior unchanged).
        match &filter.device_id {
            Some(device_id) => {
                qb.push("WHERE r.device_id = ");
                qb.push_bind(device_id.clone());
            }
            None => {
                qb.push("WHERE r.session_id = ");
                qb.push_bind(session_id);
            }
        }

        // Phase 10b.3: cursor-based pagination — when a cursor is provided,
        // use keyset pagination instead of OFFSET (O(1) vs O(n)).
        if let Some(ref cursor_str) = filter.cursor {
            if let Some(cursor) = crate::traffic::TrafficCursor::decode(cursor_str) {
                qb.push(" AND (r.timestamp, r.id) < (")
                    .push_bind(cursor.t)
                    .push(", ")
                    .push_bind(cursor.i)
                    .push(")");
            }
        }

        if let Some(ref pattern) = filter.url_pattern {
            qb.push(" AND r.url LIKE ")
                .push_bind(format!("%{}%", pattern));
        }

        if let Some(ref method) = filter.method {
            qb.push(" AND r.method = ").push_bind(method.to_string());
        }

        if let Some(min) = filter.status_min {
            qb.push(" AND rs.status_code >= ").push_bind(min as i32);
        }

        if let Some(max) = filter.status_max {
            qb.push(" AND rs.status_code <= ").push_bind(max as i32);
        }

        if let Some(ref search) = filter.search {
            let search_pattern = format!("%{}%", search);
            qb.push(" AND (r.url LIKE ")
                .push_bind(search_pattern.clone())
                .push(" OR r.path LIKE ")
                .push_bind(search_pattern)
                .push(")");
        }

        if let Some(ref file_type) = filter.file_type {
            qb.push(" AND r.path LIKE ")
                .push_bind(format!("%{}", file_type));
        }

        if let Some(ref header) = filter.header {
            qb.push(" AND r.headers LIKE ")
                .push_bind(format!("%{}%", header));
        }

        if let Some(ref cookie) = filter.cookie {
            qb.push(" AND r.headers LIKE ")
                .push_bind(format!("%Cookie%{}%", cookie));
        }

        if let Some(passthrough) = filter.is_passthrough {
            qb.push(" AND r.is_passthrough = ")
                .push_bind(passthrough as i32);
        }

        if let Some(ref host) = filter.host {
            qb.push(" AND r.host LIKE ")
                .push_bind(format!("%{}%", host));
        }

        // When using cursor pagination, order by (timestamp DESC, id DESC)
        // so the keyset cursor is deterministic. Otherwise keep the original
        // timestamp DESC ordering for backward compatibility.
        if filter.cursor.is_some() {
            qb.push(" ORDER BY r.timestamp DESC, r.id DESC");
        } else {
            qb.push(" ORDER BY r.timestamp DESC");
        }

        if let Some(limit) = filter.limit {
            qb.push(" LIMIT ").push_bind(limit as i64);
        }

        // Only use OFFSET when cursor is not provided (backward compat).
        if filter.cursor.is_none() {
            if let Some(offset) = filter.offset {
                qb.push(" OFFSET ").push_bind(offset as i64);
            }
        }

        let rows: Vec<TrafficRow> = qb
            .build_query_as::<TrafficRow>()
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(row_to_entry).collect())
    }

    /// Get a single traffic entry by ID
    pub async fn get_by_id(&self, id: &str) -> crate::Result<Option<TrafficEntry>> {
        let row: Option<TrafficRow> = sqlx::query_as::<_, TrafficRow>(
            "SELECT r.id, r.session_id, r.method, r.url, r.host, r.path, r.headers, r.body, r.content_type,
                    r.timestamp, r.modified, r.notes, r.is_passthrough, r.http_version, r.script_intercepted, r.client_addr, r.device_id,
                    rs.status_code, rs.status_message, rs.headers AS resp_headers, rs.body AS resp_body, rs.content_type AS resp_content_type, rs.duration_ms, rs.http_version AS resp_http_version, rs.timing_json
             FROM requests r
             LEFT JOIN responses rs ON r.id = rs.request_id
             WHERE r.id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(row_to_entry))
    }

    /// Clear all traffic for the current session
    pub async fn clear_traffic(&self) -> crate::Result<()> {
        let session_id = self.current_session_id.lock().clone();

        sqlx::query(
            "DELETE FROM responses WHERE request_id IN (SELECT id FROM requests WHERE session_id = ?)",
        )
        .bind(&session_id)
        .execute(&self.pool)
        .await?;

        sqlx::query("DELETE FROM requests WHERE session_id = ?")
            .bind(&session_id)
            .execute(&self.pool)
            .await?;

        // Phase 10b.2: reset the session counter.
        let _ = sqlx::query("UPDATE session_counters SET entry_count = 0 WHERE session_id = ?")
            .bind(&session_id)
            .execute(&self.pool)
            .await;

        // Emit traffic cleared event
        self.emit_event(TrafficEvent::Cleared);

        Ok(())
    }

    /// Delete specific traffic entries by IDs
    pub async fn delete_traffic(&self, ids: &[String]) -> crate::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }

        // Phase 10b.2: decrement the session counter by the number of
        // deleted entries (best-effort — if the session counter row
        // doesn't exist, the count will be rebuilt on next fallback).
        if let Some(session_id) =
            sqlx::query_scalar::<_, String>("SELECT session_id FROM requests WHERE id = ? LIMIT 1")
                .bind(&ids[0])
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten()
        {
            let _ = sqlx::query(
                "UPDATE session_counters SET entry_count = MAX(0, entry_count - ?) WHERE session_id = ?",
            )
            .bind(ids.len() as i64)
            .bind(&session_id)
            .execute(&self.pool)
            .await;
        }

        delete_requests_and_responses(&self.pool, ids).await?;

        // Emit traffic deleted event
        self.emit_event(TrafficEvent::Deleted(ids.to_vec()));

        Ok(())
    }

    /// Get traffic count
    pub async fn count(&self) -> crate::Result<usize> {
        let session_id = self.current_session_id.lock().clone();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests WHERE session_id = ?")
            .bind(&session_id)
            .fetch_one(&self.pool)
            .await
            .unwrap_or(0);
        Ok(count as usize)
    }

    /// Export traffic as HAR format
    pub async fn export_har(&self, session_id: &str) -> crate::Result<serde_json::Value> {
        let entries = self.get_traffic_by_session(session_id).await?;

        let har = serde_json::json!({
            "log": {
                "version": "1.2",
                "creator": {
                    "name": "Madhyamas",
                    "version": "0.1.0"
                },
                "entries": entries.iter().map(|entry| {
                    serde_json::json!({
                        "startedDateTime": entry.timestamp.to_rfc3339(),
                        "request": {
                            "method": entry.request.method.to_string(),
                            "url": entry.request.url,
                            "httpVersion": entry.request.http_version_label(),
                            "headers": entry.request.header_pairs().into_iter().map(|(k, v)| {
                                serde_json::json!({"name": k, "value": v})
                            }).collect::<Vec<_>>(),
                            "bodySize": entry.request.body.as_ref().map(|b| b.len()).unwrap_or(0),
                            "postData": entry.request.body.as_ref().filter(|b| !b.is_empty()).map(|b| {
                                let mime = entry.request.content_type.clone().unwrap_or_default();
                                match std::str::from_utf8(b) {
                                    Ok(text) => serde_json::json!({
                                        "mimeType": mime,
                                        "text": text,
                                    }),
                                    Err(_) => {
                                        use base64::Engine;
                                        serde_json::json!({
                                            "mimeType": mime,
                                            "text": base64::engine::general_purpose::STANDARD.encode(b),
                                            "encoding": "base64",
                                        })
                                    }
                                }
                            }),
                        },
                        "response": entry.response.as_ref().map(|resp| {
                            let mut content = serde_json::json!({
                                "size": resp.body.as_ref().map(|b| b.len()).unwrap_or(0),
                                "mimeType": resp.content_type.clone().unwrap_or_default(),
                            });
                            if let Some(body) = resp.body.as_ref().filter(|b| !b.is_empty()) {
                                match std::str::from_utf8(body) {
                                    Ok(text) => {
                                        content["text"] = serde_json::json!(text);
                                    }
                                    Err(_) => {
                                        use base64::Engine;
                                        content["text"] = serde_json::json!(
                                            base64::engine::general_purpose::STANDARD.encode(body)
                                        );
                                        content["encoding"] = serde_json::json!("base64");
                                    }
                                }
                            }
                            serde_json::json!({
                                "status": resp.status_code,
                                "statusText": resp.status_message.clone().unwrap_or_default(),
                                "httpVersion": resp.http_version_label(),
                                "headers": resp.header_pairs().into_iter().map(|(k, v)| {
                                    serde_json::json!({"name": k, "value": v})
                                }).collect::<Vec<_>>(),
                                "content": content,
                            })
                        }).unwrap_or(serde_json::json!(null)),
                        "time": entry.response.as_ref().map(|r| r.duration_ms).unwrap_or(0),
                    })
                }).collect::<Vec<_>>()
            }
        });

        Ok(har)
    }

    /// Import traffic from a HAR (HTTP Archive) JSON document.
    ///
    /// A new session is created (named after `session_name` or
    /// `"Imported HAR"` by default) and each `log.entries[]` entry is
    /// converted into a [`TrafficEntry`] and stored via [`store_request`] /
    /// [`store_response`].
    ///
    /// Invalid entries are skipped rather than aborting the entire import;
    /// their error messages are collected in the returned [`ImportResult`].
    /// Both HAR 1.1 and 1.2 are accepted. Base64-encoded bodies
    /// (`content.encoding == "base64"`) are decoded before storage.
    ///
    /// [`store_request`]: TrafficStore::store_request
    /// [`store_response`]: TrafficStore::store_response
    pub async fn import_har(
        &self,
        har: &serde_json::Value,
        session_name: Option<&str>,
    ) -> crate::Result<ImportResult> {
        let log = har
            .get("log")
            .ok_or_else(|| Error::Config("Invalid HAR: missing 'log' field".to_string()))?;

        let entries = log
            .get("entries")
            .and_then(|e| e.as_array())
            .ok_or_else(|| Error::Config("Invalid HAR: missing 'log.entries' array".to_string()))?;

        // Create a new session for the imported traffic.
        let name = session_name.unwrap_or("Imported HAR");
        let session = self.create_session(Some(name)).await?;

        let mut imported_count = 0usize;
        let mut skipped_count = 0usize;
        let mut errors: Vec<String> = Vec::new();

        for (idx, entry) in entries.iter().enumerate() {
            match convert_har_entry(entry, &session.id) {
                Ok(entry) => {
                    if let Err(e) = self.store_request(&entry).await {
                        skipped_count += 1;
                        errors.push(format!("entry {}: failed to store request: {}", idx, e));
                        continue;
                    }
                    if let Some(ref response) = entry.response {
                        if let Err(e) = self.store_response(&entry.id, response).await {
                            skipped_count += 1;
                            errors.push(format!("entry {}: failed to store response: {}", idx, e));
                            continue;
                        }
                    }
                    imported_count += 1;
                }
                Err(e) => {
                    skipped_count += 1;
                    errors.push(format!("entry {}: {}", idx, e));
                }
            }
        }

        Ok(ImportResult {
            session_id: session.id,
            imported_count,
            skipped_count,
            errors,
        })
    }

    /// List all sessions
    pub async fn list_sessions(&self) -> crate::Result<Vec<Session>> {
        let rows: Vec<SessionRow> = sqlx::query_as::<_, SessionRow>(
            "SELECT id, name, created_at, updated_at FROM sessions ORDER BY updated_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| Session {
                id: r.id,
                name: r.name,
                created_at: parse_timestamp(r.created_at),
                updated_at: parse_timestamp(r.updated_at),
            })
            .collect())
    }

    /// Create a new session
    pub async fn create_session(&self, name: Option<&str>) -> crate::Result<Session> {
        let session = Session::new(name);

        sqlx::query("INSERT INTO sessions (id, name, created_at, updated_at) VALUES (?, ?, ?, ?)")
            .bind(&session.id)
            .bind(&session.name)
            .bind(session.created_at.timestamp())
            .bind(session.updated_at.timestamp())
            .execute(&self.pool)
            .await?;

        Ok(session)
    }

    /// Switch to a different session
    pub async fn switch_session(&self, session_id: &str) -> crate::Result<()> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_one(&self.pool)
            .await?;

        if count == 0 {
            return Err(Error::Sqlx(sqlx::Error::RowNotFound));
        }

        *self.current_session_id.lock() = session_id.to_string();
        // Persist to shared state so other instances can sync.
        self.set_shared_state("current_session_id", session_id)
            .await?;
        Ok(())
    }

    /// Get a value from the shared instance state table. Returns `None`
    /// when the key is absent or the table does not exist yet.
    pub async fn get_shared_state(&self, key: &str) -> crate::Result<Option<String>> {
        let value: Option<String> =
            match sqlx::query_scalar("SELECT value FROM instance_state WHERE key = ?")
                .bind(key)
                .fetch_optional(&self.pool)
                .await
            {
                Ok(v) => v,
                Err(sqlx::Error::Database(ref e)) => {
                    tracing::debug!("instance_state table missing, returning None: {e}");
                    None
                }
                Err(e) => return Err(e.into()),
            };
        Ok(value)
    }

    /// Set a value in the shared instance state table (upsert).
    pub async fn set_shared_state(&self, key: &str, value: &str) -> crate::Result<()> {
        let now = chrono::Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO instance_state (key, value, updated_at) VALUES (?, ?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
        )
        .bind(key)
        .bind(value)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Sync the local `current_session_id` from the shared instance state.
    pub async fn sync_current_session(&self) -> crate::Result<()> {
        if let Some(session_id) = self.get_shared_state("current_session_id").await? {
            let current = self.current_session_id.lock().clone();
            if current != session_id {
                *self.current_session_id.lock() = session_id.clone();
                tracing::info!("Synced current session from shared state: {}", session_id);
            }
        }
        Ok(())
    }

    /// Delete a session and all its traffic
    pub async fn delete_session(&self, session_id: &str) -> crate::Result<()> {
        sqlx::query(
            "DELETE FROM responses WHERE request_id IN (SELECT id FROM requests WHERE session_id = ?)",
        )
        .bind(session_id)
        .execute(&self.pool)
        .await?;

        sqlx::query("DELETE FROM requests WHERE session_id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;

        sqlx::query("DELETE FROM session_counters WHERE session_id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;

        sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    /// Get all traffic for a specific session
    pub async fn get_traffic_by_session(
        &self,
        session_id: &str,
    ) -> crate::Result<Vec<TrafficEntry>> {
        let rows: Vec<TrafficRow> = sqlx::query_as::<_, TrafficRow>(
            "SELECT r.id, r.session_id, r.method, r.url, r.host, r.path, r.headers, r.body, r.content_type,
                    r.timestamp, r.modified, r.notes, r.is_passthrough, r.http_version, r.script_intercepted, r.client_addr, r.device_id,
                    rs.status_code, rs.status_message, rs.headers AS resp_headers, rs.body AS resp_body, rs.content_type AS resp_content_type, rs.duration_ms, rs.http_version AS resp_http_version, rs.timing_json
             FROM requests r
             LEFT JOIN responses rs ON r.id = rs.request_id
             WHERE r.session_id = ?
             ORDER BY r.timestamp DESC",
        )
        .bind(session_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows.into_iter().map(row_to_entry).collect())
    }

    // -----------------------------------------------------------------------
    // Focus hosts
    // -----------------------------------------------------------------------

    /// Add a focus host pattern. If the pattern already exists (case-insensitive),
    /// the existing entry is returned without creating a duplicate.
    pub async fn add_focus_host(&self, pattern: &str) -> crate::Result<FocusHost> {
        let normalized = pattern.trim().to_lowercase();
        if normalized.is_empty() {
            return Err(Error::Config(
                "focus host pattern cannot be empty".to_string(),
            ));
        }

        let host = FocusHost::new(&normalized);

        // Atomic insert-or-ignore. `INSERT OR IGNORE` relies on the unique
        // constraint on `pattern` (declared in `SCHEMA_CORE` and backed by the
        // implicit unique index) to silently skip the insert when the pattern
        // already exists. This eliminates the check-then-insert race
        // condition (#8) where two callers could both see no existing entry
        // and both insert with different UUIDs. `rows_affected()` tells us
        // whether we actually inserted (1) or it was ignored (0); in the
        // latter case we fetch the existing row.
        let result = sqlx::query(
            "INSERT OR IGNORE INTO focus_hosts (id, pattern, created_at) VALUES (?, ?, ?)",
        )
        .bind(&host.id)
        .bind(&host.pattern)
        .bind(host.created_at.timestamp())
        .execute(&self.pool)
        .await?;

        if result.rows_affected() > 0 {
            // We inserted it.
            Ok(host)
        } else {
            // Already existed (race with another caller) — fetch it.
            let existing: FocusHostRow = sqlx::query_as::<_, FocusHostRow>(
                "SELECT id, pattern, created_at FROM focus_hosts WHERE pattern = ?",
            )
            .bind(&normalized)
            .fetch_one(&self.pool)
            .await?;
            Ok(FocusHost {
                id: existing.id,
                pattern: existing.pattern,
                created_at: parse_timestamp(existing.created_at),
            })
        }
    }

    /// Remove a focus host by ID. Returns `true` if a row was deleted.
    pub async fn remove_focus_host(&self, id: &str) -> crate::Result<bool> {
        let result = sqlx::query("DELETE FROM focus_hosts WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    /// List all focus hosts ordered by creation time (oldest first).
    pub async fn list_focus_hosts(&self) -> crate::Result<Vec<FocusHost>> {
        let rows: Vec<FocusHostRow> = sqlx::query_as::<_, FocusHostRow>(
            "SELECT id, pattern, created_at FROM focus_hosts ORDER BY created_at ASC",
        )
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| FocusHost {
                id: r.id,
                pattern: r.pattern,
                created_at: parse_timestamp(r.created_at),
            })
            .collect())
    }

    /// Remove all focus hosts.
    pub async fn clear_focus_hosts(&self) -> crate::Result<()> {
        sqlx::query("DELETE FROM focus_hosts")
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl TrafficStoreBackend for TrafficStore {
    async fn store_request(&self, entry: &TrafficEntry) -> crate::Result<()> {
        self.store_request(entry).await
    }
    async fn store_response(&self, request_id: &str, response: &ResponseData) -> crate::Result<()> {
        self.store_response(request_id, response).await
    }
    async fn get_traffic(&self, filter: &TrafficFilter) -> crate::Result<Vec<TrafficEntry>> {
        self.get_traffic(filter).await
    }
    async fn get_by_id(&self, id: &str) -> crate::Result<Option<TrafficEntry>> {
        self.get_by_id(id).await
    }
    async fn get_entry_count(&self) -> crate::Result<usize> {
        self.get_entry_count().await
    }
    async fn get_capture_stats(&self) -> crate::Result<CaptureStats> {
        self.get_capture_stats().await
    }
    async fn clear_traffic(&self) -> crate::Result<()> {
        self.clear_traffic().await
    }
    async fn delete_traffic(&self, ids: &[String]) -> crate::Result<()> {
        self.delete_traffic(ids).await
    }
    async fn count(&self) -> crate::Result<usize> {
        self.count().await
    }
    async fn export_har(&self, session_id: &str) -> crate::Result<serde_json::Value> {
        self.export_har(session_id).await
    }
    async fn import_har(
        &self,
        har: &serde_json::Value,
        session_name: Option<&str>,
    ) -> crate::Result<ImportResult> {
        self.import_har(har, session_name).await
    }
    async fn list_sessions(&self) -> crate::Result<Vec<Session>> {
        self.list_sessions().await
    }
    async fn create_session(&self, name: Option<&str>) -> crate::Result<Session> {
        self.create_session(name).await
    }
    async fn switch_session(&self, session_id: &str) -> crate::Result<()> {
        self.switch_session(session_id).await
    }
    async fn delete_session(&self, session_id: &str) -> crate::Result<()> {
        self.delete_session(session_id).await
    }
    async fn get_traffic_by_session(&self, session_id: &str) -> crate::Result<Vec<TrafficEntry>> {
        self.get_traffic_by_session(session_id).await
    }
    async fn add_focus_host(&self, pattern: &str) -> crate::Result<FocusHost> {
        self.add_focus_host(pattern).await
    }
    async fn remove_focus_host(&self, id: &str) -> crate::Result<bool> {
        self.remove_focus_host(id).await
    }
    async fn list_focus_hosts(&self) -> crate::Result<Vec<FocusHost>> {
        self.list_focus_hosts().await
    }
    async fn clear_focus_hosts(&self) -> crate::Result<()> {
        self.clear_focus_hosts().await
    }
    async fn get_shared_state(&self, key: &str) -> crate::Result<Option<String>> {
        self.get_shared_state(key).await
    }
    async fn set_shared_state(&self, key: &str, value: &str) -> crate::Result<()> {
        self.set_shared_state(key, value).await
    }
    async fn sync_current_session(&self) -> crate::Result<()> {
        self.sync_current_session().await
    }
    async fn session_for_device(
        &self,
        device_id: Option<&str>,
        device_name: Option<&str>,
    ) -> String {
        self.session_for_device(device_id, device_name).await
    }
    async fn flush(&self) -> crate::Result<()> {
        Ok(())
    }

    async fn ping(&self) -> crate::Result<()> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(crate::Error::Sqlx)?;
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<TrafficEvent> {
        self.subscribe()
    }
    fn event_sender(&self) -> broadcast::Sender<TrafficEvent> {
        self.event_sender()
    }
    fn current_session_id(&self) -> String {
        self.current_session_id()
    }
    fn is_capture_enabled(&self) -> bool {
        self.is_capture_enabled()
    }
    fn set_capture_enabled(&self, enabled: bool) {
        self.set_capture_enabled(enabled);
    }
    fn set_max_body_size(&self, max: usize) {
        self.set_max_body_size(max);
    }
    fn max_body_size(&self) -> usize {
        self.max_body_size()
    }
    fn set_max_entries(&self, max: usize) {
        self.set_max_entries(max);
    }
    fn max_entries(&self) -> usize {
        self.max_entries()
    }
    fn set_max_total_size_bytes(&self, max: usize) {
        self.set_max_total_size_bytes(max);
    }
    fn max_total_size_bytes(&self) -> usize {
        self.max_total_size_bytes()
    }
    fn set_capture_request_bodies(&self, enabled: bool) {
        self.set_capture_request_bodies(enabled);
    }
    fn capture_request_bodies(&self) -> bool {
        self.capture_request_bodies()
    }
    fn set_capture_response_bodies(&self, enabled: bool) {
        self.set_capture_response_bodies(enabled);
    }
    fn capture_response_bodies(&self) -> bool {
        self.capture_response_bodies()
    }
    fn set_ignored_domains(&self, domains: Vec<String>) {
        self.set_ignored_domains(domains);
    }
    fn ignored_domains(&self) -> Vec<String> {
        self.ignored_domains()
    }
    fn set_mirror_writer(&self, writer: Arc<MirrorWriter>) {
        self.set_mirror_writer(writer);
    }
    fn mirror_writer(&self) -> Option<Arc<MirrorWriter>> {
        self.mirror_writer()
    }
}

// -----------------------------------------------------------------------
// Row types and helpers
// -----------------------------------------------------------------------

/// Row shape for the traffic JOIN query (requests + responses).
#[derive(Debug, FromRow)]
struct TrafficRow {
    id: String,
    session_id: String,
    method: String,
    url: String,
    host: String,
    path: String,
    headers: String,
    body: Option<Vec<u8>>,
    content_type: Option<String>,
    timestamp: i64,
    modified: i32,
    notes: Option<String>,
    is_passthrough: i32,
    http_version: Option<String>,
    script_intercepted: i32,
    client_addr: Option<String>,
    device_id: Option<String>,
    status_code: Option<i32>,
    status_message: Option<String>,
    resp_headers: Option<String>,
    resp_body: Option<Vec<u8>>,
    resp_content_type: Option<String>,
    duration_ms: Option<i64>,
    resp_http_version: Option<String>,
    timing_json: Option<String>,
}

/// Convert a [`TrafficRow`] into a [`TrafficEntry`].
fn row_to_entry(row: TrafficRow) -> TrafficEntry {
    let (headers, raw_headers) = crate::traffic::deserialize_headers_from_storage(&row.headers);

    let request = RequestData {
        method: row
            .method
            .parse()
            .unwrap_or(crate::traffic::HttpMethod::Get),
        url: row.url,
        host: row.host,
        path: row.path,
        headers,
        raw_headers,
        body: row.body,
        content_type: row.content_type,
        http_version: row.http_version,
    };

    let response = row.status_code.map(|code| {
        let (resp_headers, resp_raw_headers) = row
            .resp_headers
            .as_deref()
            .map(crate::traffic::deserialize_headers_from_storage)
            .unwrap_or_default();

        let timing = row
            .timing_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());

        ResponseData {
            status_code: code as u16,
            status_message: row.status_message,
            headers: resp_headers,
            raw_headers: resp_raw_headers,
            body: row.resp_body,
            content_type: row.resp_content_type,
            duration_ms: row.duration_ms.unwrap_or(0) as u64,
            http_version: row.resp_http_version,
            timing,
        }
    });

    let request_size = request.size();
    let response_size = response.as_ref().map(|r| r.size());

    TrafficEntry {
        id: row.id,
        session_id: row.session_id,
        request,
        response,
        timestamp: parse_timestamp(row.timestamp),
        modified: row.modified != 0,
        notes: row.notes,
        request_size,
        response_size,
        is_passthrough: row.is_passthrough != 0,
        script_intercepted: row.script_intercepted != 0,
        client_addr: row.client_addr,
        device_id: row.device_id,
    }
}

/// Row shape for the `sessions` table.
#[derive(Debug, FromRow)]
struct SessionRow {
    id: String,
    name: Option<String>,
    created_at: i64,
    updated_at: i64,
}

/// Row shape for the `focus_hosts` table.
#[derive(Debug, FromRow)]
struct FocusHostRow {
    id: String,
    pattern: String,
    created_at: i64,
}

/// Convert a Unix timestamp (seconds) into a `DateTime<Utc>`, falling
/// back to the current time when the value is invalid.
fn parse_timestamp(ts: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(ts, 0).unwrap_or_else(Utc::now)
}

/// Delete the given request IDs and their associated responses from the
/// database. Responses are deleted first to avoid orphaned rows.
async fn delete_requests_and_responses(pool: &SqlitePool, ids: &[String]) -> crate::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = (0..ids.len()).map(|_| "?").collect::<Vec<_>>().join(",");

    let delete_responses_sql = format!(
        "DELETE FROM responses WHERE request_id IN ({})",
        placeholders
    );
    let mut q = sqlx::query(&delete_responses_sql);
    for id in ids {
        q = q.bind(id);
    }
    q.execute(pool).await?;

    let delete_requests_sql = format!("DELETE FROM requests WHERE id IN ({})", placeholders);
    let mut q = sqlx::query(&delete_requests_sql);
    for id in ids {
        q = q.bind(id);
    }
    q.execute(pool).await?;

    Ok(())
}

/// Convert a single HAR `log.entries[]` object into a [`TrafficEntry`]
/// belonging to `session_id`. Returns an error when the entry is missing
/// the required `request` object.
pub(crate) fn convert_har_entry(
    entry: &serde_json::Value,
    session_id: &str,
) -> crate::Result<TrafficEntry> {
    let request = entry
        .get("request")
        .ok_or_else(|| Error::Config("HAR entry missing 'request' field".to_string()))?;

    let method_str = request
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or("GET");
    let method = method_str
        .parse::<crate::traffic::HttpMethod>()
        .unwrap_or(crate::traffic::HttpMethod::Get);

    let url = request
        .get("url")
        .and_then(|u| u.as_str())
        .unwrap_or("")
        .to_string();

    let (host, path) = parse_url(&url);

    let headers = parse_har_headers(request.get("headers"));
    let content_type = header_value(&headers, "content-type");

    let body = parse_har_post_data(request.get("postData"));
    let http_version = request
        .get("httpVersion")
        .and_then(|v| v.as_str())
        .map(normalize_http_version);

    let request_data = RequestData {
        method,
        url: url.clone(),
        host,
        path,
        headers,
        raw_headers: Vec::new(),
        body,
        content_type,
        http_version,
    };

    let response = entry
        .get("response")
        .and_then(|r| r.as_object())
        .map(|resp| {
            let status_code = resp.get("status").and_then(|s| s.as_u64()).unwrap_or(0) as u16;
            let status_message = resp
                .get("statusText")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());
            let resp_headers = parse_har_headers(resp.get("headers"));
            let resp_content_type = header_value(&resp_headers, "content-type").or_else(|| {
                resp.get("content")
                    .and_then(|c| c.get("mimeType"))
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
            });
            let resp_body = parse_har_content(resp.get("content"));
            let duration_ms = entry
                .get("time")
                .and_then(|t| t.as_f64())
                .map(|t| t as u64)
                .unwrap_or(0);
            let resp_http_version = resp
                .get("httpVersion")
                .and_then(|v| v.as_str())
                .map(normalize_http_version);

            ResponseData {
                status_code,
                status_message,
                headers: resp_headers,
                raw_headers: Vec::new(),
                body: resp_body,
                content_type: resp_content_type,
                duration_ms,
                http_version: resp_http_version,
                timing: None,
            }
        });

    let timestamp = entry
        .get("startedDateTime")
        .and_then(|t| t.as_str())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(Utc::now);

    let request_size = request_data.size();
    let response_size = response.as_ref().map(|r| r.size());

    Ok(TrafficEntry {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        request: request_data,
        response,
        timestamp,
        modified: false,
        notes: None,
        request_size,
        response_size,
        is_passthrough: false,
        script_intercepted: false,
        // HAR files do not carry the capturing proxy's client address.
        client_addr: None,
        // Nor a device attribution — imported entries are unattributed.
        device_id: None,
    })
}

/// Parse a full URL string into `(host, path)` components.
///
/// Uses the `url` crate when the string is a valid absolute URL; otherwise
/// falls back to a simple manual split on the first `/` after the host.
pub(crate) fn parse_url(url: &str) -> (String, String) {
    if let Ok(parsed) = url::Url::parse(url) {
        let host = parsed.host_str().unwrap_or("").to_string();
        let path = if let Some(query) = parsed.query() {
            format!("{}?{}", parsed.path(), query)
        } else {
            parsed.path().to_string()
        };
        (host, path)
    } else {
        // Fallback: try to split manually for relative or unusual URLs.
        if let Some(rest) = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))
        {
            if let Some((h, p)) = rest.split_once('/') {
                (h.to_string(), format!("/{}", p))
            } else {
                (rest.to_string(), String::from("/"))
            }
        } else if let Some((h, p)) = url.split_once('/') {
            (h.to_string(), format!("/{}", p))
        } else {
            (url.to_string(), String::from("/"))
        }
    }
}

/// Convert a HAR `httpVersion` string (e.g. `"HTTP/1.1"`, `"http/2.0"`) into
/// the canonical form used by Madhyamas (`"HTTP/1.1"`, `"HTTP/2"`).
pub(crate) fn normalize_http_version(version: &str) -> String {
    let upper = version.to_uppercase();
    match upper.as_str() {
        "HTTP/1.0" | "HTTP/1" => "HTTP/1.0".to_string(),
        "HTTP/1.1" => "HTTP/1.1".to_string(),
        "HTTP/2" | "HTTP/2.0" | "H2" => "HTTP/2".to_string(),
        "HTTP/3" | "HTTP/3.0" | "H3" => "HTTP/3".to_string(),
        _ => version.to_string(),
    }
}

/// Parse a HAR `headers` array (`[{"name":..,"value":..}, ...]`) into a
/// `HashMap<String, String>`. Malformed entries are silently skipped.
pub(crate) fn parse_har_headers(headers: Option<&serde_json::Value>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(arr) = headers.and_then(|h| h.as_array()) {
        for h in arr {
            if let (Some(name), Some(value)) = (
                h.get("name").and_then(|n| n.as_str()),
                h.get("value").and_then(|v| v.as_str()),
            ) {
                if !name.is_empty() {
                    map.insert(name.to_string(), value.to_string());
                }
            }
        }
    }
    map
}

/// Look up a header value case-insensitively.
pub(crate) fn header_value(headers: &HashMap<String, String>, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

/// Parse a HAR request `postData` object into an optional byte body.
/// Handles `encoding: "base64"` for binary payloads.
pub(crate) fn parse_har_post_data(post_data: Option<&serde_json::Value>) -> Option<Vec<u8>> {
    let pd = post_data?;
    let text = pd.get("text").and_then(|t| t.as_str())?;
    let encoding = pd.get("encoding").and_then(|e| e.as_str()).unwrap_or("");
    if encoding.eq_ignore_ascii_case("base64") {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .ok()
            .or_else(|| Some(text.as_bytes().to_vec()))
    } else {
        Some(text.as_bytes().to_vec())
    }
}

/// Parse a HAR response `content` object into an optional byte body.
/// Handles `encoding: "base64"` for binary payloads.
pub(crate) fn parse_har_content(content: Option<&serde_json::Value>) -> Option<Vec<u8>> {
    let content = content?;
    let text = content.get("text").and_then(|t| t.as_str())?;
    let encoding = content
        .get("encoding")
        .and_then(|e| e.as_str())
        .unwrap_or("");
    if encoding.eq_ignore_ascii_case("base64") {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .ok()
            .or_else(|| Some(text.as_bytes().to_vec()))
    } else {
        Some(text.as_bytes().to_vec())
    }
}

#[cfg(test)]
mod har_import_tests {
    use super::*;

    #[test]
    fn test_parse_url_absolute() {
        let (host, path) = parse_url("https://api.example.com/v1/users?page=1");
        assert_eq!(host, "api.example.com");
        assert_eq!(path, "/v1/users?page=1");
    }

    #[test]
    fn test_parse_url_no_scheme() {
        let (host, path) = parse_url("example.com/path");
        assert_eq!(host, "example.com");
        assert_eq!(path, "/path");
    }

    #[test]
    fn test_normalize_http_version() {
        assert_eq!(normalize_http_version("HTTP/1.1"), "HTTP/1.1");
        assert_eq!(normalize_http_version("http/2.0"), "HTTP/2");
        assert_eq!(normalize_http_version("h2"), "HTTP/2");
        assert_eq!(normalize_http_version("HTTP/3"), "HTTP/3");
    }
}

#[cfg(test)]
mod recording_limits_tests {
    use super::*;
    use std::collections::HashMap;

    fn make_store() -> std::pin::Pin<Box<dyn std::future::Future<Output = Arc<TrafficStore>> + Send>>
    {
        Box::pin(async {
            TrafficStore::in_memory()
                .await
                .expect("failed to create in-memory store")
        })
    }

    fn make_entry(session_id: &str, host: &str, path: &str, body: Option<Vec<u8>>) -> TrafficEntry {
        let request = RequestData {
            method: crate::traffic::HttpMethod::Get,
            url: format!("https://{host}{path}"),
            host: host.to_string(),
            path: path.to_string(),
            headers: HashMap::new(),
            raw_headers: Vec::new(),
            body,
            content_type: None,
            http_version: Some("HTTP/1.1".to_string()),
        };
        let mut entry = TrafficEntry::new(session_id, request);
        // Ensure the entry uses the provided session_id
        entry.session_id = session_id.to_string();
        entry
    }

    #[tokio::test]
    async fn test_total_size_limit_pruning() {
        let store = make_store().await;
        let session_id = store.current_session_id();
        // Set a very small total size limit (enough for ~2 entries with bodies)
        store.set_max_total_size_bytes(30);
        // Disable entry-count limit so only size pruning applies
        store.set_max_entries(0);

        // Insert entries with bodies larger than the limit can hold
        for i in 0..10 {
            let entry = make_entry(
                &session_id,
                "example.com",
                &format!("/sz{i}"),
                Some(vec![b'x'; 20]),
            );
            store.store_request(&entry).await.expect("store request");
            // Force size check on every insert by resetting the counter
            store.insert_counter.store(0, Ordering::Relaxed);
        }

        let total = store.get_total_size().await.expect("total size");
        assert!(
            total <= 30,
            "total size {total} should be under the 30-byte limit"
        );
    }
}
