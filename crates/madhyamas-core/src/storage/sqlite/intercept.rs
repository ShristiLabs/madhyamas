//! SQLite-backed [`InterceptStoreBackend`] implementation.
//!
//! [`SqliteInterceptStore`] wraps a [`sqlx::SqlitePool`] and persists
//! intercept rules (mocks, rewrites, breakpoints, throttle profile, block
//! list entries) in five SQLite tables, mirroring the schema and JSON
//! serialization used by the former `rusqlite` `InterceptStore`. All
//! queries use runtime SQL strings with `?` placeholders.

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use sqlx::{FromRow, SqlitePool};

use crate::intercept::{BlockListEntry, BreakpointRule, MockRule, RewriteRule, ThrottleProfile};
use crate::storage::InterceptStoreBackend;
use crate::Result;

/// Schema for the `mock_rules` table (new 12-column schema matching
/// [`MockRule`]).
const SCHEMA_MOCK_RULES: &str = "CREATE TABLE IF NOT EXISTS mock_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    tags TEXT NOT NULL DEFAULT '[]',
    collection_id TEXT NOT NULL DEFAULT '',
    condition TEXT NOT NULL,
    response_config TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 100,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    hit_count INTEGER NOT NULL DEFAULT 0,
    device_id TEXT,
    expiration TEXT,
    version INTEGER NOT NULL DEFAULT 1,
    version_history TEXT NOT NULL DEFAULT '[]',
    response_schema TEXT,
    response_script TEXT
)";

/// Schema for the `rewrite_rules` table.
const SCHEMA_REWRITE_RULES: &str = "CREATE TABLE IF NOT EXISTS rewrite_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    condition TEXT NOT NULL,
    direction TEXT NOT NULL,
    rewrites TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 100,
    created_at INTEGER NOT NULL,
    hit_count INTEGER NOT NULL DEFAULT 0,
    device_id TEXT
)";

/// Schema for the `breakpoint_rules` table.
const SCHEMA_BREAKPOINT_RULES: &str = "CREATE TABLE IF NOT EXISTS breakpoint_rules (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    condition TEXT NOT NULL,
    direction TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    priority INTEGER NOT NULL DEFAULT 100,
    device_id TEXT
)";

/// Schema for the `throttle_profile` table (singleton row, id = 1).
const SCHEMA_THROTTLE_PROFILE: &str = "CREATE TABLE IF NOT EXISTS throttle_profile (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    name TEXT NOT NULL,
    download_bps INTEGER NOT NULL,
    upload_bps INTEGER NOT NULL,
    latency_ms INTEGER NOT NULL,
    jitter_ms INTEGER NOT NULL,
    packet_loss_percent INTEGER NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0,
    device_id TEXT
)";

/// Schema for the `block_list_entries` table.
const SCHEMA_BLOCK_LIST_ENTRIES: &str = "CREATE TABLE IF NOT EXISTS block_list_entries (
    id TEXT PRIMARY KEY,
    pattern TEXT NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    enabled INTEGER NOT NULL DEFAULT 1,
    hit_count INTEGER NOT NULL DEFAULT 0,
    status_code INTEGER NOT NULL DEFAULT 403,
    response_body TEXT NOT NULL DEFAULT 'Blocked by Madhyamas',
    content_type TEXT NOT NULL DEFAULT 'text/plain',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    device_id TEXT
)";

/// Indexes for enabled/priority columns used during rule lookup.
const SCHEMA_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_mock_enabled ON mock_rules(enabled);
CREATE INDEX IF NOT EXISTS idx_mock_priority ON mock_rules(priority);
CREATE INDEX IF NOT EXISTS idx_rewrite_enabled ON rewrite_rules(enabled);
CREATE INDEX IF NOT EXISTS idx_rewrite_priority ON rewrite_rules(priority);
CREATE INDEX IF NOT EXISTS idx_breakpoint_enabled ON breakpoint_rules(enabled);
CREATE INDEX IF NOT EXISTS idx_block_list_enabled ON block_list_entries(enabled);
";

/// Row shape for `mock_rules` (new 12-column schema).
#[derive(Debug, FromRow)]
struct MockRuleRow {
    id: String,
    name: String,
    description: String,
    tags: String,
    collection_id: String,
    condition: String,
    response_config: String,
    enabled: i32,
    priority: i64,
    created_at: i64,
    updated_at: i64,
    hit_count: i64,
    device_id: Option<String>,
    expiration: Option<String>,
    version: i64,
    version_history: String,
    response_schema: Option<String>,
    response_script: Option<String>,
}

/// Row shape for `rewrite_rules`.
#[derive(Debug, FromRow)]
struct RewriteRuleRow {
    id: String,
    name: String,
    condition: String,
    direction: String,
    rewrites: String,
    enabled: i32,
    priority: i64,
    created_at: i64,
    hit_count: i64,
    device_id: Option<String>,
}

/// Row shape for `breakpoint_rules`.
#[derive(Debug, FromRow)]
struct BreakpointRuleRow {
    id: String,
    name: String,
    condition: String,
    direction: String,
    enabled: i32,
    priority: i64,
    device_id: Option<String>,
}

/// Row shape for `throttle_profile`.
#[derive(Debug, FromRow)]
struct ThrottleProfileRow {
    name: String,
    download_bps: i64,
    upload_bps: i64,
    latency_ms: i64,
    jitter_ms: i64,
    packet_loss_percent: i32,
    enabled: i32,
    device_id: Option<String>,
}

/// Row shape for `block_list_entries`.
#[derive(Debug, FromRow)]
struct BlockListEntryRow {
    id: String,
    pattern: String,
    note: String,
    enabled: i32,
    hit_count: i64,
    status_code: i32,
    response_body: String,
    content_type: String,
    created_at: i64,
    updated_at: i64,
    device_id: Option<String>,
}

/// SQLite-backed intercept rules store.
pub struct SqliteInterceptStore {
    pool: SqlitePool,
}

impl SqliteInterceptStore {
    /// Create a new store over the given pool, ensuring all intercept tables
    /// and indexes exist.
    pub async fn new(pool: SqlitePool) -> Result<Self> {
        sqlx::query(SCHEMA_MOCK_RULES).execute(&pool).await?;
        sqlx::query(SCHEMA_REWRITE_RULES).execute(&pool).await?;
        sqlx::query(SCHEMA_BREAKPOINT_RULES).execute(&pool).await?;
        sqlx::query(SCHEMA_THROTTLE_PROFILE).execute(&pool).await?;
        sqlx::query(SCHEMA_BLOCK_LIST_ENTRIES)
            .execute(&pool)
            .await?;
        sqlx::query(SCHEMA_INDEXES).execute(&pool).await?;
        migrate_mock_rules(&pool).await?;
        migrate_device_scope_columns(&pool).await?;
        Ok(Self { pool })
    }

    /// Borrow the underlying pool.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

fn parse_timestamp(ts: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(ts, 0).unwrap_or_else(Utc::now)
}

/// Columns added to `mock_rules` after the original 11-column schema, with
/// the defaults used when migrating an existing database. `CREATE TABLE IF
/// NOT EXISTS` is a no-op on old databases, so missing columns must be
/// added explicitly or every SELECT referencing them fails.
const MOCK_RULES_ADDED_COLUMNS: &[(&str, &str)] = &[
    ("description", "TEXT NOT NULL DEFAULT ''"),
    ("tags", "TEXT NOT NULL DEFAULT '[]'"),
    ("collection_id", "TEXT NOT NULL DEFAULT ''"),
    ("updated_at", "INTEGER NOT NULL DEFAULT 0"),
    ("device_id", "TEXT"),
    ("expiration", "TEXT"),
    ("version", "INTEGER NOT NULL DEFAULT 1"),
    ("version_history", "TEXT NOT NULL DEFAULT '[]'"),
    ("response_schema", "TEXT"),
    ("response_script", "TEXT"),
];

/// Intercept tables that gained the nullable `device_id` scope column
/// (issue #109). Pre-migration rows read `NULL` → global rules.
const DEVICE_SCOPED_TABLES: &[&str] = &[
    "rewrite_rules",
    "breakpoint_rules",
    "throttle_profile",
    "block_list_entries",
];

/// Lightweight `mock_rules` migration: `PRAGMA table_info` to inspect the
/// existing columns, then `ALTER TABLE ... ADD COLUMN` for any of the
/// 11-to-12-schema-transition columns that are missing. Fresh databases
/// already have every column, so this is a no-op for them.
async fn migrate_mock_rules(pool: &SqlitePool) -> Result<()> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT name FROM pragma_table_info('mock_rules')")
        .fetch_all(pool)
        .await?;
    let existing: Vec<&str> = rows.iter().map(|(name,)| name.as_str()).collect();
    // Legacy schema stored mock responses in `response` instead of `response_config`.
    if existing.contains(&"response") && !existing.contains(&"response_config") {
        sqlx::query("ALTER TABLE mock_rules RENAME COLUMN response TO response_config")
            .execute(pool)
            .await?;
    }
    let mut added_updated_at = false;
    for (column, definition) in MOCK_RULES_ADDED_COLUMNS {
        if !existing.contains(column) {
            sqlx::query(&format!(
                "ALTER TABLE mock_rules ADD COLUMN {column} {definition}"
            ))
            .execute(pool)
            .await?;
            if *column == "updated_at" {
                added_updated_at = true;
            }
        }
    }
    if added_updated_at {
        sqlx::query("UPDATE mock_rules SET updated_at = created_at WHERE updated_at = 0")
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Add the nullable `device_id` column (issue #109) to the remaining
/// intercept tables when upgrading a pre-issue-109 database. Same
/// `PRAGMA table_info` check as [`migrate_mock_rules`]; fresh databases
/// already declare the column, so this is a no-op for them.
async fn migrate_device_scope_columns(pool: &SqlitePool) -> Result<()> {
    for table in DEVICE_SCOPED_TABLES {
        let rows: Vec<(String,)> =
            sqlx::query_as(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .fetch_all(pool)
                .await?;
        let existing: Vec<&str> = rows.iter().map(|(name,)| name.as_str()).collect();
        if !existing.contains(&"device_id") {
            sqlx::query(&format!("ALTER TABLE {table} ADD COLUMN device_id TEXT"))
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

#[async_trait]
impl InterceptStoreBackend for SqliteInterceptStore {
    async fn save_mock_rule(&self, rule: &MockRule) -> Result<()> {
        let condition = serde_json::to_string(&rule.condition)?;
        let response_config = serde_json::to_string(&rule.response_config)?;
        let description = rule.description.as_deref().unwrap_or("");
        let tags = serde_json::to_string(&rule.tags)?;
        let collection_id = rule.collection_id.as_deref().unwrap_or("");

        let expiration = rule
            .expiration
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let version_history = serde_json::to_string(&rule.version_history)?;

        sqlx::query(
            "INSERT OR REPLACE INTO mock_rules \
             (id, name, description, tags, collection_id, condition, response_config, enabled, priority, created_at, updated_at, hit_count, device_id, expiration, version, version_history, response_schema, response_script) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&rule.id)
        .bind(&rule.name)
        .bind(description)
        .bind(&tags)
        .bind(collection_id)
        .bind(&condition)
        .bind(&response_config)
        .bind(rule.enabled as i32)
        .bind(rule.priority as i64)
        .bind(rule.created_at.timestamp())
        .bind(rule.updated_at.timestamp())
        .bind(rule.hit_count as i64)
        .bind(&rule.device_id)
        .bind(&expiration)
        .bind(rule.version as i64)
        .bind(&version_history)
        .bind(&rule.response_schema)
        .bind(&rule.response_script)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_mock_rules(&self) -> Result<Vec<MockRule>> {
        let rows: Vec<MockRuleRow> = sqlx::query_as::<_, MockRuleRow>(
            "SELECT id, name, description, tags, collection_id, condition, response_config, \
             enabled, priority, created_at, updated_at, hit_count, device_id, \
             expiration, version, version_history, response_schema, response_script \
             FROM mock_rules ORDER BY priority",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut rules = Vec::with_capacity(rows.len());
        for row in rows {
            let condition = serde_json::from_str(&row.condition)?;
            let response_config = serde_json::from_str(&row.response_config)?;
            let tags: Vec<String> = serde_json::from_str(&row.tags).unwrap_or_default();
            let expiration = row
                .expiration
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok());
            let version_history = serde_json::from_str(&row.version_history).unwrap_or_default();
            rules.push(MockRule {
                id: row.id,
                name: row.name,
                description: if row.description.is_empty() {
                    None
                } else {
                    Some(row.description)
                },
                tags,
                collection_id: if row.collection_id.is_empty() {
                    None
                } else {
                    Some(row.collection_id)
                },
                condition,
                response_config,
                enabled: row.enabled != 0,
                priority: row.priority as u32,
                created_at: parse_timestamp(row.created_at),
                updated_at: parse_timestamp(row.updated_at),
                hit_count: row.hit_count as u64,
                expiration,
                version: row.version.max(1) as u32,
                version_history,
                response_schema: row.response_schema,
                response_script: row.response_script,
                device_id: row.device_id,
            });
        }
        Ok(rules)
    }

    async fn delete_mock_rule(&self, id: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM mock_rules WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn increment_mock_hit_count(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE mock_rules SET hit_count = mock_rules.hit_count + 1 WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn save_rewrite_rule(&self, rule: &RewriteRule) -> Result<()> {
        let condition = serde_json::to_string(&rule.condition)?;
        let direction = serde_json::to_string(&rule.direction)?;
        let rewrites = serde_json::to_string(&rule.rewrites)?;

        sqlx::query(
            "INSERT OR REPLACE INTO rewrite_rules \
             (id, name, condition, direction, rewrites, enabled, priority, created_at, hit_count, device_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&rule.id)
        .bind(&rule.name)
        .bind(&condition)
        .bind(&direction)
        .bind(&rewrites)
        .bind(rule.enabled as i32)
        .bind(rule.priority as i64)
        .bind(rule.created_at.timestamp())
        .bind(rule.hit_count as i64)
        .bind(&rule.device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_rewrite_rules(&self) -> Result<Vec<RewriteRule>> {
        let rows: Vec<RewriteRuleRow> = sqlx::query_as::<_, RewriteRuleRow>(
            "SELECT id, name, condition, direction, rewrites, enabled, priority, created_at, hit_count, device_id \
             FROM rewrite_rules ORDER BY priority",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut rules = Vec::with_capacity(rows.len());
        for row in rows {
            let condition = serde_json::from_str(&row.condition)?;
            let direction = serde_json::from_str(&row.direction)?;
            let rewrites = serde_json::from_str(&row.rewrites)?;
            rules.push(RewriteRule {
                id: row.id,
                name: row.name,
                condition,
                direction,
                rewrites,
                enabled: row.enabled != 0,
                priority: row.priority as u32,
                created_at: parse_timestamp(row.created_at),
                hit_count: row.hit_count as u64,
                device_id: row.device_id,
            });
        }
        Ok(rules)
    }

    async fn delete_rewrite_rule(&self, id: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM rewrite_rules WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn save_breakpoint_rule(&self, rule: &BreakpointRule) -> Result<()> {
        let condition = serde_json::to_string(&rule.condition)?;
        let direction = serde_json::to_string(&rule.direction)?;

        sqlx::query(
            "INSERT OR REPLACE INTO breakpoint_rules \
             (id, name, condition, direction, enabled, priority, device_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&rule.id)
        .bind(&rule.name)
        .bind(&condition)
        .bind(&direction)
        .bind(rule.enabled as i32)
        .bind(rule.priority as i64)
        .bind(&rule.device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_breakpoint_rules(&self) -> Result<Vec<BreakpointRule>> {
        let rows: Vec<BreakpointRuleRow> = sqlx::query_as::<_, BreakpointRuleRow>(
            "SELECT id, name, condition, direction, enabled, priority, device_id \
             FROM breakpoint_rules ORDER BY priority",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut rules = Vec::with_capacity(rows.len());
        for row in rows {
            let condition = serde_json::from_str(&row.condition)?;
            let direction = serde_json::from_str(&row.direction)?;
            rules.push(BreakpointRule {
                id: row.id,
                name: row.name,
                condition,
                direction,
                enabled: row.enabled != 0,
                priority: row.priority as u32,
                device_id: row.device_id,
            });
        }
        Ok(rules)
    }

    async fn delete_breakpoint_rule(&self, id: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM breakpoint_rules WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn save_throttle_profile(&self, profile: &ThrottleProfile, enabled: bool) -> Result<()> {
        sqlx::query(
            "INSERT OR REPLACE INTO throttle_profile \
             (id, name, download_bps, upload_bps, latency_ms, jitter_ms, packet_loss_percent, enabled, device_id) \
             VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&profile.name)
        .bind(profile.download_bps as i64)
        .bind(profile.upload_bps as i64)
        .bind(profile.latency_ms as i64)
        .bind(profile.jitter_ms as i64)
        .bind(profile.packet_loss_percent as i32)
        .bind(enabled as i32)
        .bind(&profile.device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_throttle_profile(&self) -> Result<Option<(ThrottleProfile, bool)>> {
        let row: Option<ThrottleProfileRow> = sqlx::query_as::<_, ThrottleProfileRow>(
            "SELECT name, download_bps, upload_bps, latency_ms, jitter_ms, packet_loss_percent, enabled, device_id \
             FROM throttle_profile WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| {
            (
                ThrottleProfile {
                    name: r.name,
                    download_bps: r.download_bps as u64,
                    upload_bps: r.upload_bps as u64,
                    latency_ms: r.latency_ms as u64,
                    jitter_ms: r.jitter_ms as u64,
                    packet_loss_percent: r.packet_loss_percent as u8,
                    device_id: r.device_id,
                },
                r.enabled != 0,
            )
        }))
    }

    async fn save_block_list_entry(&self, entry: &BlockListEntry) -> Result<()> {
        let note = entry.note.as_deref().unwrap_or("");
        sqlx::query(
            "INSERT OR REPLACE INTO block_list_entries \
             (id, pattern, note, enabled, hit_count, status_code, response_body, content_type, created_at, updated_at, device_id) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&entry.id)
        .bind(&entry.pattern)
        .bind(note)
        .bind(entry.enabled as i32)
        .bind(entry.hit_count as i64)
        .bind(entry.status_code as i32)
        .bind(&entry.response_body)
        .bind(&entry.content_type)
        .bind(entry.created_at.timestamp())
        .bind(entry.updated_at.timestamp())
        .bind(&entry.device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_block_list_entries(&self) -> Result<Vec<BlockListEntry>> {
        let rows: Vec<BlockListEntryRow> = sqlx::query_as::<_, BlockListEntryRow>(
            "SELECT id, pattern, note, enabled, hit_count, status_code, response_body, content_type, created_at, updated_at, device_id \
             FROM block_list_entries ORDER BY created_at",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            entries.push(BlockListEntry {
                id: row.id,
                pattern: row.pattern,
                note: if row.note.is_empty() {
                    None
                } else {
                    Some(row.note)
                },
                enabled: row.enabled != 0,
                hit_count: row.hit_count as u64,
                status_code: row.status_code as u16,
                response_body: row.response_body,
                content_type: row.content_type,
                created_at: parse_timestamp(row.created_at),
                updated_at: parse_timestamp(row.updated_at),
                device_id: row.device_id,
            });
        }
        Ok(entries)
    }

    async fn delete_block_list_entry(&self, id: &str) -> Result<bool> {
        let result = sqlx::query("DELETE FROM block_list_entries WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn increment_block_list_hit_count(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE block_list_entries SET hit_count = block_list_entries.hit_count + 1 WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn clear_block_list_entries(&self) -> Result<()> {
        sqlx::query("DELETE FROM block_list_entries")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn clear_mock_rules(&self) -> Result<()> {
        sqlx::query("DELETE FROM mock_rules")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn clear_rewrite_rules(&self) -> Result<()> {
        sqlx::query("DELETE FROM rewrite_rules")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn clear_breakpoint_rules(&self) -> Result<()> {
        sqlx::query("DELETE FROM breakpoint_rules")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn export_all(&self) -> Result<String> {
        let mocks = self.load_mock_rules().await?;
        let rewrites = self.load_rewrite_rules().await?;
        let breakpoints = self.load_breakpoint_rules().await?;
        let throttle = self.load_throttle_profile().await?;
        let block_list = self.load_block_list_entries().await?;

        let export = serde_json::json!({
            "mocks": mocks,
            "rewrites": rewrites,
            "breakpoints": breakpoints,
            "throttle": throttle,
            "block_list": block_list,
        });

        Ok(serde_json::to_string_pretty(&export)?)
    }

    async fn import_all(&self, json: &str) -> Result<()> {
        let import: Value = serde_json::from_str(json)?;

        if let Some(mocks) = import.get("mocks") {
            let rules: Vec<MockRule> = serde_json::from_value(mocks.clone())?;
            for rule in rules {
                self.save_mock_rule(&rule).await?;
            }
        }

        if let Some(rewrites) = import.get("rewrites") {
            let rules: Vec<RewriteRule> = serde_json::from_value(rewrites.clone())?;
            for rule in rules {
                self.save_rewrite_rule(&rule).await?;
            }
        }

        if let Some(breakpoints) = import.get("breakpoints") {
            let rules: Vec<BreakpointRule> = serde_json::from_value(breakpoints.clone())?;
            for rule in rules {
                self.save_breakpoint_rule(&rule).await?;
            }
        }

        if let Some(block_list) = import.get("block_list") {
            let entries: Vec<BlockListEntry> = serde_json::from_value(block_list.clone())?;
            for entry in entries {
                self.save_block_list_entry(&entry).await?;
            }
        }

        if let Some(throttle) = import.get("throttle") {
            let parsed: Option<(ThrottleProfile, bool)> =
                serde_json::from_value(throttle.clone()).ok().or_else(|| {
                    // Fallback for legacy object format `{ name, ..., enabled }`.
                    throttle.as_object().and_then(|obj| {
                        let name = obj.get("name")?.as_str()?;
                        let profile = ThrottleProfile {
                            name: name.to_string(),
                            download_bps: obj.get("download_bps")?.as_u64()?,
                            upload_bps: obj.get("upload_bps")?.as_u64()?,
                            latency_ms: obj.get("latency_ms")?.as_u64()?,
                            jitter_ms: obj.get("jitter_ms")?.as_u64()?,
                            packet_loss_percent: obj.get("packet_loss_percent")?.as_u64()? as u8,
                            device_id: obj
                                .get("device_id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                        };
                        let enabled = obj.get("enabled")?.as_bool()?;
                        Some((profile, enabled))
                    })
                });
            if let Some((profile, enabled)) = parsed {
                self.save_throttle_profile(&profile, enabled).await?;
            }
        }

        Ok(())
    }
}
