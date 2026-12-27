//! SQLite-backed [`EnterpriseStore`] implementation using [`sqlx::SqlitePool`].
//!
//! The constructor runs idempotent `CREATE TABLE IF NOT EXISTS` DDL for the
//! enterprise tables (`users`, `api_keys`, `devices`, `device_keys`,
//! `auth_sessions`, `audit_events`, `secrets`). All queries use runtime SQL
//! strings with `?` placeholders so the crate compiles without a database at
//! build time.

use std::collections::HashMap;

use async_trait::async_trait;
use chrono::Utc;
use sqlx::SqlitePool;

use super::types::{AuditEventRecord, UserRecord};
use super::{
    AgentKeyRecord, ApiKeyRecord, AuditEvent, AuditFilter, AuditStats, AuthSession,
    DeviceKeyRecord, DeviceRecord, EnrollmentTokenRecord, EnterpriseStore, Result, UserUpdate,
};
use crate::user::User;

/// SQLite-backed enterprise store.
pub struct SqliteEnterpriseStore {
    pool: SqlitePool,
}

impl SqliteEnterpriseStore {
    /// Create a new store over the given pool, ensuring the schema exists.
    pub async fn new(pool: SqlitePool) -> Result<Self> {
        sqlx::query(SCHEMA_USERS).execute(&pool).await?;
        sqlx::query(SCHEMA_API_KEYS).execute(&pool).await?;
        sqlx::query(SCHEMA_DEVICES).execute(&pool).await?;
        sqlx::query(SCHEMA_DEVICE_KEYS).execute(&pool).await?;
        sqlx::query(SCHEMA_DEVICE_ENROLLMENT_TOKENS)
            .execute(&pool)
            .await?;
        sqlx::query(SCHEMA_AGENT_KEYS).execute(&pool).await?;
        sqlx::query(SCHEMA_AUTH_SESSIONS).execute(&pool).await?;
        sqlx::query(SCHEMA_AUDIT_EVENTS).execute(&pool).await?;
        sqlx::query(SCHEMA_SECRETS).execute(&pool).await?;
        sqlx::query(SCHEMA_ONBOARDING_STATE).execute(&pool).await?;
        // Phase 4e: add `hash` column to pre-existing audit_events tables.
        // ALTER TABLE ... ADD COLUMN is idempotent-safe via try/catch: if the
        // column already exists the error is ignored.
        let _ = sqlx::query("ALTER TABLE audit_events ADD COLUMN hash TEXT")
            .execute(&pool)
            .await;
        Ok(Self { pool })
    }

    /// Borrow the underlying pool (used by callers that need direct access).
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

const SCHEMA_USERS: &str = "CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    username TEXT UNIQUE NOT NULL,
    email TEXT,
    display_name TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    role TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    last_login INTEGER,
    preferences TEXT NOT NULL
)";

const SCHEMA_API_KEYS: &str = "CREATE TABLE IF NOT EXISTS api_keys (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    key_hash TEXT UNIQUE NOT NULL,
    key_prefix TEXT NOT NULL,
    scopes TEXT NOT NULL,
    expires_at TEXT,
    last_used_at TEXT,
    created_at TEXT NOT NULL
)";

const SCHEMA_DEVICES: &str = "CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    install_uuid TEXT,
    mac_address TEXT,
    status TEXT NOT NULL,
    created_at TEXT NOT NULL,
    last_seen TEXT
)";

const SCHEMA_DEVICE_KEYS: &str = "CREATE TABLE IF NOT EXISTS device_keys (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL,
    key_hash TEXT UNIQUE NOT NULL,
    key_prefix TEXT NOT NULL,
    created_at TEXT NOT NULL,
    revoked_at TEXT,
    last_used_at TEXT
)";

const SCHEMA_DEVICE_ENROLLMENT_TOKENS: &str =
    "CREATE TABLE IF NOT EXISTS device_enrollment_tokens (
    id TEXT PRIMARY KEY,
    device_id TEXT NOT NULL,
    token_hash TEXT UNIQUE NOT NULL,
    token_prefix TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    redeemed_at TEXT,
    revoked_at TEXT
)";

/// Device-derived agent keys (issue #108). Dedicated table (not a
/// `device_keys` kind column): agent keys have their own validation
/// lookup, their own columns (scopes, expiry, denormalized owner), and
/// their own cascade semantics — device-key rotation must NOT touch
/// them (referential binding), while device revoke/delete cascades a
/// revoke onto them.
const SCHEMA_AGENT_KEYS: &str = "CREATE TABLE IF NOT EXISTS agent_keys (
    id TEXT PRIMARY KEY,
    parent_device_id TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    name TEXT NOT NULL,
    key_hash TEXT UNIQUE NOT NULL,
    key_prefix TEXT NOT NULL,
    scopes TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT,
    revoked_at TEXT,
    last_used_at TEXT
)";

const SCHEMA_AUTH_SESSIONS: &str = "CREATE TABLE IF NOT EXISTS auth_sessions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    jwt_jti TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    last_activity TEXT NOT NULL,
    revoked INTEGER NOT NULL
)";

const SCHEMA_AUDIT_EVENTS: &str = "CREATE TABLE IF NOT EXISTS audit_events (
    id TEXT PRIMARY KEY,
    event_type TEXT NOT NULL,
    timestamp TEXT NOT NULL,
    user_id TEXT,
    api_key_id TEXT,
    client_ip TEXT,
    description TEXT NOT NULL,
    metadata TEXT NOT NULL,
    prev_hash TEXT,
    hash TEXT
)";

const SCHEMA_SECRETS: &str = "CREATE TABLE IF NOT EXISTS secrets (
    name TEXT PRIMARY KEY,
    nonce TEXT NOT NULL,
    ciphertext TEXT NOT NULL,
    updated_at TEXT NOT NULL
)";

const SCHEMA_ONBOARDING_STATE: &str = "CREATE TABLE IF NOT EXISTS onboarding_state (
    user_id TEXT PRIMARY KEY,
    completed_steps TEXT NOT NULL,
    skipped INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
)";

#[async_trait]
impl EnterpriseStore for SqliteEnterpriseStore {
    async fn set_secret(&self, name: &str, nonce: &str, ciphertext: &str) -> Result<()> {
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO secrets (name, nonce, ciphertext, updated_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT(name) DO UPDATE SET nonce = excluded.nonce, \
             ciphertext = excluded.ciphertext, updated_at = excluded.updated_at",
        )
        .bind(name)
        .bind(nonce)
        .bind(ciphertext)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_secret(&self, name: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM secrets WHERE name = ?")
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    async fn list_secrets(&self) -> Result<Vec<(String, String, String)>> {
        let rows = sqlx::query_as::<_, (String, String, String)>(
            "SELECT name, nonce, ciphertext FROM secrets ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn get_onboarding_state(&self, user_id: &str) -> Result<super::OnboardingStateRecord> {
        let row: Option<(String, i64)> = sqlx::query_as(
            "SELECT completed_steps, skipped FROM onboarding_state WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some((steps_json, skipped)) => {
                let completed_steps: Vec<String> =
                    serde_json::from_str(&steps_json).unwrap_or_default();
                Ok(super::OnboardingStateRecord {
                    completed_steps,
                    skipped: skipped != 0,
                })
            }
            None => Ok(super::OnboardingStateRecord::default()),
        }
    }

    async fn save_onboarding_state(
        &self,
        user_id: &str,
        state: &super::OnboardingStateRecord,
    ) -> Result<()> {
        let steps_json = serde_json::to_string(&state.completed_steps)?;
        let now = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO onboarding_state (user_id, completed_steps, skipped, updated_at) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT(user_id) DO UPDATE SET completed_steps = excluded.completed_steps, \
             skipped = excluded.skipped, updated_at = excluded.updated_at",
        )
        .bind(user_id)
        .bind(&steps_json)
        .bind(if state.skipped { 1i64 } else { 0i64 })
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn create_user(&self, user: &User, password_hash: &str) -> Result<()> {
        let rec = UserRecord::from(user);
        sqlx::query(
            "INSERT INTO users \
             (id, username, email, display_name, password_hash, role, status, created_at, last_login, preferences) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&rec.id)
        .bind(&rec.username)
        .bind(&rec.email)
        .bind(&rec.display_name)
        .bind(password_hash)
        .bind(&rec.role)
        .bind(&rec.status)
        .bind(rec.created_at)
        .bind(rec.last_login)
        .bind(&rec.preferences)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_user(&self, id: &str) -> Result<Option<User>> {
        let row: Option<UserRecord> =
            sqlx::query_as::<_, UserRecord>("SELECT * FROM users WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(User::from))
    }

    async fn get_user_by_username(&self, username: &str) -> Result<Option<User>> {
        let row: Option<UserRecord> =
            sqlx::query_as::<_, UserRecord>("SELECT * FROM users WHERE username = ?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(User::from))
    }

    async fn get_user_credentials(&self, username: &str) -> Result<Option<(User, String)>> {
        let row: Option<UserRecord> =
            sqlx::query_as::<_, UserRecord>("SELECT * FROM users WHERE username = ?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| {
            let hash = r.password_hash.clone();
            (User::from(r), hash)
        }))
    }

    async fn list_users(&self) -> Result<Vec<User>> {
        let rows: Vec<UserRecord> =
            sqlx::query_as::<_, UserRecord>("SELECT * FROM users ORDER BY created_at ASC")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows.into_iter().map(User::from).collect())
    }

    async fn update_user(&self, id: &str, updates: &UserUpdate) -> Result<()> {
        let mut sets: Vec<&'static str> = Vec::new();
        if updates.username.is_some() {
            sets.push("username = ?");
        }
        if updates.email.is_some() {
            sets.push("email = ?");
        }
        if updates.password_hash.is_some() {
            sets.push("password_hash = ?");
        }
        if updates.role.is_some() {
            sets.push("role = ?");
        }
        if updates.status.is_some() {
            sets.push("status = ?");
        }
        if updates.preferences.is_some() {
            sets.push("preferences = ?");
        }
        if updates.last_login.is_some() {
            sets.push("last_login = ?");
        }
        if sets.is_empty() {
            return Ok(());
        }
        let sql = format!("UPDATE users SET {} WHERE id = ?", sets.join(", "));
        let mut q = sqlx::query(&sql);
        if let Some(ref v) = updates.username {
            q = q.bind(v);
        }
        if let Some(ref v) = updates.email {
            q = q.bind(v);
        }
        if let Some(ref v) = updates.password_hash {
            q = q.bind(v);
        }
        if let Some(ref v) = updates.role {
            q = q.bind(v);
        }
        if let Some(ref v) = updates.status {
            q = q.bind(v);
        }
        if let Some(ref v) = updates.preferences {
            q = q.bind(v);
        }
        if let Some(v) = updates.last_login {
            q = q.bind(v);
        }
        q.bind(id).execute(&self.pool).await?;
        Ok(())
    }

    async fn delete_user(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn create_api_key(&self, key: &ApiKeyRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO api_keys \
             (id, user_id, name, key_hash, key_prefix, scopes, expires_at, last_used_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&key.id)
        .bind(&key.user_id)
        .bind(&key.name)
        .bind(&key.key_hash)
        .bind(&key.key_prefix)
        .bind(&key.scopes)
        .bind(&key.expires_at)
        .bind(&key.last_used_at)
        .bind(&key.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_api_key_by_hash(&self, hash: &str) -> Result<Option<ApiKeyRecord>> {
        let row: Option<ApiKeyRecord> =
            sqlx::query_as::<_, ApiKeyRecord>("SELECT * FROM api_keys WHERE key_hash = ?")
                .bind(hash)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn get_api_key_by_id(&self, id: &str) -> Result<Option<ApiKeyRecord>> {
        let row: Option<ApiKeyRecord> =
            sqlx::query_as::<_, ApiKeyRecord>("SELECT * FROM api_keys WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn list_api_keys(&self, user_id: &str) -> Result<Vec<ApiKeyRecord>> {
        let rows: Vec<ApiKeyRecord> = sqlx::query_as::<_, ApiKeyRecord>(
            "SELECT * FROM api_keys WHERE user_id = ? ORDER BY created_at DESC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn revoke_api_key(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM api_keys WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn update_api_key_last_used(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE api_keys SET last_used_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn create_device(&self, device: &DeviceRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO devices \
             (id, name, owner_user_id, install_uuid, mac_address, status, created_at, last_seen) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&device.id)
        .bind(&device.name)
        .bind(&device.owner_user_id)
        .bind(&device.install_uuid)
        .bind(&device.mac_address)
        .bind(&device.status)
        .bind(&device.created_at)
        .bind(&device.last_seen)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_device(&self, id: &str) -> Result<Option<DeviceRecord>> {
        let row: Option<DeviceRecord> =
            sqlx::query_as::<_, DeviceRecord>("SELECT * FROM devices WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn list_devices(&self, owner_user_id: &str) -> Result<Vec<DeviceRecord>> {
        let rows: Vec<DeviceRecord> = sqlx::query_as::<_, DeviceRecord>(
            "SELECT * FROM devices WHERE owner_user_id = ? ORDER BY created_at DESC",
        )
        .bind(owner_user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn delete_device(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM devices WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn update_device_status(&self, id: &str, status: &str) -> Result<()> {
        sqlx::query("UPDATE devices SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn update_device_last_seen(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE devices SET last_seen = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn create_device_key(&self, key: &DeviceKeyRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO device_keys \
             (id, device_id, key_hash, key_prefix, created_at, revoked_at, last_used_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&key.id)
        .bind(&key.device_id)
        .bind(&key.key_hash)
        .bind(&key.key_prefix)
        .bind(&key.created_at)
        .bind(&key.revoked_at)
        .bind(&key.last_used_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_device_key_by_hash(&self, hash: &str) -> Result<Option<DeviceKeyRecord>> {
        let row: Option<DeviceKeyRecord> =
            sqlx::query_as::<_, DeviceKeyRecord>("SELECT * FROM device_keys WHERE key_hash = ?")
                .bind(hash)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn revoke_device_key(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE device_keys SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn revoke_device_keys_for_device(&self, device_id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE device_keys SET revoked_at = ? WHERE device_id = ? AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn update_device_key_last_used(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE device_keys SET last_used_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn create_agent_key(&self, key: &AgentKeyRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO agent_keys \
             (id, parent_device_id, owner_user_id, name, key_hash, key_prefix, scopes, \
              created_at, expires_at, revoked_at, last_used_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&key.id)
        .bind(&key.parent_device_id)
        .bind(&key.owner_user_id)
        .bind(&key.name)
        .bind(&key.key_hash)
        .bind(&key.key_prefix)
        .bind(&key.scopes)
        .bind(&key.created_at)
        .bind(&key.expires_at)
        .bind(&key.revoked_at)
        .bind(&key.last_used_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_agent_key_by_hash(&self, key_hash: &str) -> Result<Option<AgentKeyRecord>> {
        let row: Option<AgentKeyRecord> =
            sqlx::query_as::<_, AgentKeyRecord>("SELECT * FROM agent_keys WHERE key_hash = ?")
                .bind(key_hash)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn list_agent_keys(&self, parent_device_id: &str) -> Result<Vec<AgentKeyRecord>> {
        let rows: Vec<AgentKeyRecord> = sqlx::query_as::<_, AgentKeyRecord>(
            "SELECT * FROM agent_keys WHERE parent_device_id = ? ORDER BY created_at DESC",
        )
        .bind(parent_device_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    async fn revoke_agent_key(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE agent_keys SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn revoke_agent_keys_for_device(&self, parent_device_id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE agent_keys SET revoked_at = ? \
             WHERE parent_device_id = ? AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(parent_device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn update_agent_key_last_used(&self, id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE agent_keys SET last_used_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn create_enrollment_token(&self, token: &EnrollmentTokenRecord) -> Result<()> {
        sqlx::query(
            "INSERT INTO device_enrollment_tokens \
             (id, device_id, token_hash, token_prefix, created_at, expires_at, redeemed_at, revoked_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&token.id)
        .bind(&token.device_id)
        .bind(&token.token_hash)
        .bind(&token.token_prefix)
        .bind(&token.created_at)
        .bind(&token.expires_at)
        .bind(&token.redeemed_at)
        .bind(&token.revoked_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn redeem_enrollment_token(&self, token_hash: &str, now: &str) -> Result<bool> {
        let result = sqlx::query(
            "UPDATE device_enrollment_tokens SET redeemed_at = ? \
             WHERE token_hash = ? AND redeemed_at IS NULL AND revoked_at IS NULL \
             AND expires_at > ?",
        )
        .bind(now)
        .bind(token_hash)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    async fn get_enrollment_token_by_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<EnrollmentTokenRecord>> {
        let row: Option<EnrollmentTokenRecord> = sqlx::query_as::<_, EnrollmentTokenRecord>(
            "SELECT * FROM device_enrollment_tokens WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn revoke_enrollment_tokens_for_device(&self, device_id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE device_enrollment_tokens SET revoked_at = ? \
             WHERE device_id = ? AND redeemed_at IS NULL AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(device_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_expired_enrollment_tokens(&self, now: &str) -> Result<u64> {
        let result = sqlx::query("DELETE FROM device_enrollment_tokens WHERE expires_at < ?")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    async fn create_session(&self, session: &AuthSession) -> Result<()> {
        sqlx::query(
            "INSERT INTO auth_sessions \
             (id, user_id, jwt_jti, created_at, expires_at, last_activity, revoked) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&session.id)
        .bind(&session.user_id)
        .bind(&session.jwt_jti)
        .bind(&session.created_at)
        .bind(&session.expires_at)
        .bind(&session.last_activity)
        .bind(session.revoked)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_session(&self, id: &str) -> Result<Option<AuthSession>> {
        let row: Option<AuthSession> =
            sqlx::query_as::<_, AuthSession>("SELECT * FROM auth_sessions WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row)
    }

    async fn revoke_session(&self, id: &str) -> Result<()> {
        sqlx::query("UPDATE auth_sessions SET revoked = 1 WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn revoke_user_sessions(&self, user_id: &str) -> Result<()> {
        sqlx::query("UPDATE auth_sessions SET revoked = 1 WHERE user_id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn cleanup_expired_sessions(&self) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("DELETE FROM auth_sessions WHERE expires_at < ? AND revoked = 0")
            .bind(&now)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn update_session_activity(&self, session_id: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE auth_sessions SET last_activity = ? WHERE id = ?")
            .bind(&now)
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn log_audit_event(&self, event: &AuditEvent) -> Result<()> {
        let rec = AuditEventRecord::from(event);
        sqlx::query(
            "INSERT INTO audit_events \
             (id, event_type, timestamp, user_id, api_key_id, client_ip, description, metadata, prev_hash, hash) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&rec.id)
        .bind(&rec.event_type)
        .bind(&rec.timestamp)
        .bind(&rec.user_id)
        .bind(&rec.api_key_id)
        .bind(&rec.client_ip)
        .bind(&rec.description)
        .bind(&rec.metadata)
        .bind(&rec.prev_hash)
        .bind(&rec.hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn query_audit_events(&self, filter: &AuditFilter) -> Result<Vec<AuditEvent>> {
        let mut where_clauses: Vec<String> = Vec::new();
        if filter.event_type.is_some() {
            where_clauses.push("event_type = ?".to_string());
        }
        if filter.user_id.is_some() {
            where_clauses.push("user_id = ?".to_string());
        }
        if filter.start_time.is_some() {
            where_clauses.push("timestamp >= ?".to_string());
        }
        if filter.end_time.is_some() {
            where_clauses.push("timestamp <= ?".to_string());
        }
        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_clauses.join(" AND "))
        };
        let limit = filter.limit.unwrap_or(1000);
        let offset = filter.offset.unwrap_or(0);
        let sql = format!(
            "SELECT * FROM audit_events{} ORDER BY timestamp DESC LIMIT ? OFFSET ?",
            where_sql
        );
        let mut q = sqlx::query_as::<_, AuditEventRecord>(&sql);
        if let Some(t) = filter.event_type {
            q = q.bind(event_type_label(t));
        }
        if let Some(ref u) = filter.user_id {
            q = q.bind(u);
        }
        if let Some(t) = filter.start_time {
            q = q.bind(t.to_rfc3339());
        }
        if let Some(t) = filter.end_time {
            q = q.bind(t.to_rfc3339());
        }
        let rows = q
            .bind(limit as i64)
            .bind(offset as i64)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows.into_iter().map(AuditEvent::from).collect())
    }

    async fn get_audit_stats(&self) -> Result<AuditStats> {
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_events")
            .fetch_one(&self.pool)
            .await?;
        let today = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default()
            .and_utc()
            .to_rfc3339();
        let events_today: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE timestamp >= ?")
                .bind(&today)
                .fetch_one(&self.pool)
                .await?;
        let unique_users: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT user_id) FROM audit_events WHERE user_id IS NOT NULL",
        )
        .fetch_one(&self.pool)
        .await?;
        let type_rows: Vec<(String, i64)> = sqlx::query_as::<_, (String, i64)>(
            "SELECT event_type, COUNT(*) FROM audit_events GROUP BY event_type",
        )
        .fetch_all(&self.pool)
        .await?;
        let events_by_type: HashMap<String, i64> = type_rows.into_iter().collect();
        Ok(AuditStats {
            total_events: total,
            events_by_type,
            events_today,
            unique_users,
        })
    }

    async fn clear_audit_events(&self) -> Result<()> {
        sqlx::query("DELETE FROM audit_events")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn get_latest_audit_hash(&self) -> Result<Option<String>> {
        let hash: Option<Option<String>> =
            sqlx::query_scalar("SELECT hash FROM audit_events ORDER BY timestamp DESC LIMIT 1")
                .fetch_optional(&self.pool)
                .await?;
        Ok(hash.flatten())
    }
}

fn event_type_label(t: crate::audit::AuditEventType) -> String {
    use crate::audit::AuditEventType::*;
    match t {
        Login => "login",
        Logout => "logout",
        ApiKeyCreated => "api_key_created",
        ApiKeyRevoked => "api_key_revoked",
        DeviceRegistered => "device_registered",
        DeviceKeyRotated => "device_key_rotated",
        DeviceRevoked => "device_revoked",
        DeviceEnrollmentIssued => "device_enrollment_issued",
        DeviceEnrolled => "device_enrolled",
        TrafficExported => "traffic_exported",
        SessionCreated => "session_created",
        SessionDeleted => "session_deleted",
        MockCreated => "mock_created",
        MockDeleted => "mock_deleted",
        BreakpointCreated => "breakpoint_created",
        BreakpointDeleted => "breakpoint_deleted",
        ConfigChanged => "config_changed",
        Custom => "custom",
    }
    .to_string()
}
