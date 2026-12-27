//! Traffic data types

use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::HashMap;
use std::str::FromStr;
use uuid::Uuid;

/// HTTP method enum
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
    Connect,
    Trace,
}

impl std::fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpMethod::Get => write!(f, "GET"),
            HttpMethod::Post => write!(f, "POST"),
            HttpMethod::Put => write!(f, "PUT"),
            HttpMethod::Patch => write!(f, "PATCH"),
            HttpMethod::Delete => write!(f, "DELETE"),
            HttpMethod::Head => write!(f, "HEAD"),
            HttpMethod::Options => write!(f, "OPTIONS"),
            HttpMethod::Connect => write!(f, "CONNECT"),
            HttpMethod::Trace => write!(f, "TRACE"),
        }
    }
}

impl FromStr for HttpMethod {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_uppercase().as_str() {
            "GET" => Ok(HttpMethod::Get),
            "POST" => Ok(HttpMethod::Post),
            "PUT" => Ok(HttpMethod::Put),
            "PATCH" => Ok(HttpMethod::Patch),
            "DELETE" => Ok(HttpMethod::Delete),
            "HEAD" => Ok(HttpMethod::Head),
            "OPTIONS" => Ok(HttpMethod::Options),
            "CONNECT" => Ok(HttpMethod::Connect),
            "TRACE" => Ok(HttpMethod::Trace),
            _ => Err(format!("Unknown HTTP method: {}", s)),
        }
    }
}

impl From<&str> for HttpMethod {
    fn from(s: &str) -> Self {
        s.parse().unwrap_or(HttpMethod::Get)
    }
}

/// Request data structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestData {
    /// HTTP method
    pub method: HttpMethod,
    /// Full URL
    pub url: String,
    /// Host name
    pub host: String,
    /// Path (including query string)
    pub path: String,
    /// Request headers (deduplicated view for backward-compatible JSON APIs)
    pub headers: HashMap<String, String>,
    /// Lossless ordered header list populated only when duplicate header names
    /// exist (e.g. multiple `Set-Cookie` or `Cookie` headers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_headers: Vec<(String, String)>,
    /// Request body (as string for JSON serialization)
    #[serde(
        serialize_with = "serialize_body",
        deserialize_with = "deserialize_body"
    )]
    pub body: Option<Vec<u8>>,
    /// Content type
    pub content_type: Option<String>,
    /// HTTP protocol version used for this request (e.g. `"HTTP/1.1"`,
    /// `"HTTP/2"`). Populated by the proxy engine from the negotiated ALPN
    /// protocol. Defaults to `None` for backwards compatibility with older
    /// stored entries; the storage layer treats `None` as `"HTTP/1.1"`.
    #[serde(default)]
    pub http_version: Option<String>,
}

impl RequestData {
    /// Total size of the request in bytes, computed from headers + body.
    pub fn size(&self) -> usize {
        headers_size(&self.headers, &self.raw_headers)
            + self.body.as_ref().map(|b| b.len()).unwrap_or(0)
    }

    /// Return ordered header pairs preserving duplicates when present.
    pub fn header_pairs(&self) -> Vec<(String, String)> {
        header_pairs(&self.headers, &self.raw_headers)
    }

    /// Return the HTTP version label, defaulting to `"HTTP/1.1"` when unset.
    pub fn http_version_label(&self) -> &str {
        self.http_version.as_deref().unwrap_or("HTTP/1.1")
    }
}

impl Default for RequestData {
    fn default() -> Self {
        Self {
            method: HttpMethod::Get,
            url: String::new(),
            host: String::new(),
            path: String::new(),
            headers: HashMap::new(),
            raw_headers: Vec::new(),
            body: None,
            content_type: None,
            http_version: None,
        }
    }
}

/// Per-phase timing breakdown captured by the proxy pipeline (milliseconds).
///
/// Direct upstream requests use [`crate::proxy::timed_client::TimedHttpClient`]
/// to measure real DNS lookup, TCP handshake, TLS handshake, request send,
/// TTFB, and content download durations. When a pooled connection is reused,
/// `conn_reused` is `true` and `dns_ms`/`tcp_ms`/`tls_ms` are `None`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResponseTiming {
    /// Queueing / stalled time inside the proxy before dispatching upstream
    /// (block list, rewrites, request scripts/plugins, mock and breakpoint checks).
    #[serde(default)]
    pub prep_ms: u64,
    /// Simulated latency added by the configured throttle profile.
    #[serde(default)]
    pub throttle_ms: u64,
    /// DNS lookup time resolving the hostname into an IP address (`None` when
    /// connection was reused or sent via an upstream proxy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dns_ms: Option<u64>,
    /// Initial connection (TCP handshake) time (`None` when connection was
    /// reused or sent via an upstream proxy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_ms: Option<u64>,
    /// SSL / TLS handshake time for HTTPS connections (`None` for plain HTTP,
    /// reused connections, or upstream-proxy-chained requests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ms: Option<u64>,
    /// Time taken transmitting the HTTP request headers and body to the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_sent_ms: Option<u64>,
    /// Waiting for server response (TTFB) — network round-trip latency plus
    /// backend processing time until response headers arrive.
    #[serde(default)]
    pub waiting_ms: u64,
    /// Time spent downloading the complete upstream response body. `0` for
    /// empty or streamed responses.
    #[serde(default)]
    pub download_ms: u64,
    /// Post-response pipeline processing (response rewrites, scripts/plugins,
    /// and response breakpoints).
    #[serde(default)]
    pub processing_ms: u64,
    /// Whether an existing pooled keep-alive / HTTP/2 connection was reused.
    #[serde(default)]
    pub conn_reused: bool,
    /// Total time a streaming response (e.g. SSE, NDJSON) stayed open before
    /// closing. Kept separate from `duration_ms` so latency metrics stay
    /// aligned with TTFB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_duration_ms: Option<u64>,
    /// Whether the response was relayed incrementally as a stream.
    #[serde(default)]
    pub streaming: bool,
}

/// Response data structure
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResponseData {
    /// HTTP status code
    pub status_code: u16,
    /// Status message
    pub status_message: Option<String>,
    /// Response headers (deduplicated view for backward-compatible JSON APIs)
    pub headers: HashMap<String, String>,
    /// Lossless ordered header list populated only when duplicate header names
    /// exist (e.g. multiple `Set-Cookie`, `Vary`, or `Link` headers).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_headers: Vec<(String, String)>,
    /// Response body (as string for JSON serialization)
    #[serde(
        serialize_with = "serialize_body",
        deserialize_with = "deserialize_body"
    )]
    pub body: Option<Vec<u8>>,
    /// Content type
    pub content_type: Option<String>,
    /// Response time in milliseconds
    pub duration_ms: u64,
    /// HTTP protocol version of the response (e.g. `"HTTP/1.1"`, `"HTTP/2"`).
    /// Defaults to `None`; the storage layer treats `None` as `"HTTP/1.1"`.
    #[serde(default)]
    pub http_version: Option<String>,
    /// Optional per-phase timing breakdown captured by the proxy pipeline.
    /// Boxed to keep `ResponseData` compact on short-circuit and enum paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<Box<ResponseTiming>>,
}

impl ResponseData {
    /// Total size of the response in bytes, computed from headers + body.
    pub fn size(&self) -> usize {
        headers_size(&self.headers, &self.raw_headers)
            + self.body.as_ref().map(|b| b.len()).unwrap_or(0)
    }

    /// Return ordered header pairs preserving duplicates when present.
    pub fn header_pairs(&self) -> Vec<(String, String)> {
        header_pairs(&self.headers, &self.raw_headers)
    }

    /// Return the HTTP version label, defaulting to `"HTTP/1.1"` when unset.
    pub fn http_version_label(&self) -> &str {
        self.http_version.as_deref().unwrap_or("HTTP/1.1")
    }
}

/// Build the deduplicated `HashMap` view alongside a lossless ordered list.
///
/// `raw_headers` is only populated when at least one header name appears more
/// than once (case-insensitive), keeping JSON payloads compact for the common
/// case while preserving duplicate headers like multiple `Set-Cookie` lines.
pub fn build_headers_and_raw(
    pairs: Vec<(String, String)>,
) -> (HashMap<String, String>, Vec<(String, String)>) {
    let mut map: HashMap<String, String> = HashMap::with_capacity(pairs.len());
    let mut seen_lower: HashMap<String, String> = HashMap::with_capacity(pairs.len());
    let mut has_duplicates = false;

    for (key, value) in &pairs {
        let lower = key.to_ascii_lowercase();
        if let Some(existing_key) = seen_lower.get(&lower) {
            has_duplicates = true;
            if lower == "set-cookie" {
                // RFC 9110 §5.3: Set-Cookie must not be comma-joined; keep last
                // value in the flat map while `raw_headers` preserves all.
                map.insert(existing_key.clone(), value.clone());
            } else if let Some(existing_val) = map.get_mut(existing_key) {
                existing_val.push_str(", ");
                existing_val.push_str(value);
            }
        } else {
            seen_lower.insert(lower, key.clone());
            map.insert(key.clone(), value.clone());
        }
    }

    let raw = if has_duplicates { pairs } else { Vec::new() };
    (map, raw)
}

/// Return ordered header pairs, preferring `raw_headers` when populated.
pub fn header_pairs(
    headers: &HashMap<String, String>,
    raw_headers: &[(String, String)],
) -> Vec<(String, String)> {
    if !raw_headers.is_empty() {
        raw_headers.to_vec()
    } else {
        headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

/// Sync `raw_headers` after an extension/script replaces `headers` with a
/// `HashMap<String, String>`. Unchanged keys retain their duplicate entries;
/// removed keys are dropped; modified or newly added keys reflect `new_map`.
pub fn sync_raw_headers_from_map(
    prev_map: &HashMap<String, String>,
    raw_headers: &mut Vec<(String, String)>,
    new_map: &HashMap<String, String>,
) {
    if raw_headers.is_empty() {
        return;
    }
    raw_headers.retain(|(k, _)| new_map.contains_key(k));
    for (k, new_v) in new_map {
        match prev_map.get(k) {
            Some(old_v) if old_v == new_v => {}
            _ => {
                raw_headers.retain(|(rk, _)| !rk.eq_ignore_ascii_case(k));
                raw_headers.push((k.clone(), new_v.clone()));
            }
        }
    }
    // If no duplicates remain, collapse back to empty so JSON stays compact.
    let mut seen = std::collections::HashSet::new();
    let has_dups = raw_headers
        .iter()
        .any(|(k, _)| !seen.insert(k.to_ascii_lowercase()));
    if !has_dups {
        raw_headers.clear();
    }
}

/// Serialize headers for database storage without requiring a schema migration:
/// stores a JSON array of `[key, value]` pairs when duplicates exist, else the
/// legacy `{key: value}` JSON object.
pub fn serialize_headers_for_storage(
    headers: &HashMap<String, String>,
    raw_headers: &[(String, String)],
) -> String {
    if !raw_headers.is_empty() {
        serde_json::to_string(raw_headers).unwrap_or_default()
    } else {
        serde_json::to_string(headers).unwrap_or_default()
    }
}

/// Deserialize headers from database storage, accepting either the legacy
/// `{key: value}` JSON object or a JSON array of `[key, value]` pairs.
pub fn deserialize_headers_from_storage(
    raw: &str,
) -> (HashMap<String, String>, Vec<(String, String)>) {
    if raw.trim_start().starts_with('[') {
        if let Ok(pairs) = serde_json::from_str::<Vec<(String, String)>>(raw) {
            return build_headers_and_raw(pairs);
        }
    }
    let map: HashMap<String, String> = serde_json::from_str(raw).unwrap_or_default();
    (map, Vec::new())
}

/// Compute the on-wire size of a header collection in bytes.
/// Each header contributes `key: value\r\n` = key.len() + 2 + value.len() + 2.
fn headers_size(headers: &HashMap<String, String>, raw_headers: &[(String, String)]) -> usize {
    if !raw_headers.is_empty() {
        raw_headers
            .iter()
            .map(|(k, v)| k.len() + 2 + v.len() + 2)
            .sum()
    } else {
        headers.iter().map(|(k, v)| k.len() + 2 + v.len() + 2).sum()
    }
}

// Custom body serializer: converts Vec<u8> to String (UTF-8 or base64 for binary)
fn serialize_body<S>(body: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    use base64::Engine;

    match body {
        Some(bytes) => {
            // Try UTF-8 first, fall back to base64 for binary data
            match String::from_utf8(bytes.clone()) {
                Ok(s) => serializer.serialize_str(&s),
                Err(_) => {
                    // Binary data - encode as base64 with prefix
                    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                    serializer.serialize_str(&format!("base64:{}", b64))
                }
            }
        }
        None => serializer.serialize_none(),
    }
}

// Custom body deserializer: converts String to Vec<u8>
fn deserialize_body<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use base64::Engine;

    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(opt.map(|s| {
        // Check if it's base64 encoded
        if let Some(b64_data) = s.strip_prefix("base64:") {
            base64::engine::general_purpose::STANDARD
                .decode(b64_data)
                .unwrap_or_else(|_| s.into_bytes())
        } else {
            s.into_bytes()
        }
    }))
}

/// A complete traffic entry (request + response)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrafficEntry {
    /// Unique identifier
    pub id: String,
    /// Session ID this entry belongs to
    pub session_id: String,
    /// Request data
    pub request: RequestData,
    /// Response data (None if request is pending)
    pub response: Option<ResponseData>,
    /// Timestamp when request was received
    #[serde(serialize_with = "serialize_datetime")]
    pub timestamp: DateTime<Utc>,
    /// Whether this entry has been modified (breakpoint)
    pub modified: bool,
    /// Notes/annotations
    pub notes: Option<String>,
    /// Total request size in bytes (headers + body).
    #[serde(default)]
    pub request_size: usize,
    /// Total response size in bytes (headers + body), if a response was received.
    #[serde(default)]
    pub response_size: Option<usize>,
    /// Whether this connection was SSL-passed-through (not intercepted).
    /// When true, the TLS connection was tunneled directly to the upstream
    /// without decryption. Only connection-level metadata is recorded.
    #[serde(default)]
    pub is_passthrough: bool,
    /// Whether at least one script ran on this request (on_request or
    /// on_response hook).  Set by the proxy pipeline after script hooks
    /// execute.  The traffic list uses this to show a script badge.
    #[serde(default)]
    pub script_intercepted: bool,
    /// Address of the directly-connected client (`ip:port`) that produced
    /// this entry (issue #103). Populated from the connection's
    /// attribution context for entries captured through the proxy or
    /// SOCKS5 listeners; `None` for entries created before the field
    /// existed or outside a proxied connection (e.g. HAR import).
    #[serde(default)]
    pub client_addr: Option<String>,
    /// Device the connection that produced this entry was attributed to
    /// (issue #105). Copied from the connection's attribution context when
    /// the proxy credential resolved to a device principal; `None` for
    /// unauthenticated and user-authenticated connections and for entries
    /// created before the field existed or outside a proxied connection
    /// (e.g. HAR import). Entries with a `device_id` belong to the device's
    /// auto-created session (see [`device_session_id`]).
    #[serde(default)]
    pub device_id: Option<String>,
}

fn serialize_datetime<S>(dt: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&dt.to_rfc3339())
}

impl TrafficEntry {
    /// Create a new traffic entry with a request
    pub fn new(session_id: &str, request: RequestData) -> Self {
        let request_size = request.size();
        Self {
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            request,
            response: None,
            timestamp: Utc::now(),
            modified: false,
            notes: None,
            request_size,
            response_size: None,
            is_passthrough: false,
            script_intercepted: false,
            client_addr: None,
            device_id: None,
        }
    }

    /// Get the total size (request + response if available)
    pub fn total_size(&self) -> usize {
        self.request_size
            + self
                .response_size
                .unwrap_or_else(|| self.response.as_ref().map(|r| r.size()).unwrap_or(0))
    }

    /// Check if this is an HTTPS request
    pub fn is_https(&self) -> bool {
        self.request.url.starts_with("https://")
    }
}

/// Session for grouping traffic entries
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// Unique identifier
    pub id: String,
    /// Session name
    pub name: Option<String>,
    /// When the session was created
    pub created_at: DateTime<Utc>,
    /// When the session was last updated
    pub updated_at: DateTime<Utc>,
}

impl Session {
    /// Create a new session
    pub fn new(name: Option<&str>) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.map(|s| s.to_string()),
            created_at: now,
            updated_at: now,
        }
    }
}

/// Deterministic session id for a device's auto-created session
/// (issue #105).
///
/// Device-attributed entries are captured into a per-device session instead
/// of the global current session, so one device's traffic never mixes with
/// another's or with unattributed capture. The id is derived from the device
/// id (not a random UUID) so the resolution is **idempotent across
/// instances**: any instance capturing the device upserts and appends to the
/// same `sessions` row in the shared database, without coordinating through
/// `instance_state` (which only tracks the global current session).
pub fn device_session_id(device_id: &str) -> String {
    format!("device-{device_id}")
}

/// Display name for a device's auto-created session (issue #105).
/// `Device: <record name>` when the device record's name is known, falling
/// back to the device id.
pub fn device_session_name(device_id: &str, device_name: Option<&str>) -> String {
    match device_name {
        Some(name) => format!("Device: {name}"),
        None => format!("Device {device_id}"),
    }
}

/// Result of importing traffic from a HAR file.
///
/// Returned by [`TrafficStore::import_har`](super::TrafficStore::import_har).
/// Because HAR import is best-effort (invalid entries are skipped rather than
/// aborting the whole import), this reports both the successfully imported
/// count and the skipped count, along with per-entry error messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportResult {
    /// ID of the newly created session that holds the imported entries.
    pub session_id: String,
    /// Number of HAR entries successfully imported.
    pub imported_count: usize,
    /// Number of HAR entries that were skipped due to errors.
    pub skipped_count: usize,
    /// Human-readable error messages for each skipped entry.
    pub errors: Vec<String>,
}

/// Recording quota statistics returned by [`TrafficStore::get_capture_stats`].
///
/// Reports the current usage of the traffic store against the configured
/// limits (`max_entries`, `max_total_size_bytes`, `max_body_size`). The web
/// UI uses this to render a quota indicator in the header.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureStats {
    /// Number of traffic entries currently stored (current session).
    pub entry_count: usize,
    /// Maximum number of entries allowed (`max_entries`).
    pub max_entries: usize,
    /// Total size of stored request/response bodies in bytes.
    pub total_size_bytes: usize,
    /// Maximum total recording size in bytes (`max_total_size_bytes`).
    /// `0` means no limit.
    pub max_total_size_bytes: usize,
    /// Maximum body size per entry in bytes.
    pub max_body_size: usize,
    /// Whether traffic capture is currently enabled.
    pub capture_enabled: bool,
    /// Whether request bodies are being captured.
    pub capture_request_bodies: bool,
    /// Whether response bodies are being captured.
    pub capture_response_bodies: bool,
    /// Domains currently on the ignore list.
    pub ignored_domains: Vec<String>,
}

/// Filter for traffic queries
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrafficFilter {
    /// Filter by URL pattern (regex)
    pub url_pattern: Option<String>,
    /// Filter by HTTP method
    pub method: Option<HttpMethod>,
    /// Filter by status code range
    pub status_min: Option<u16>,
    pub status_max: Option<u16>,
    /// Search text in headers/body
    pub search: Option<String>,
    /// Limit results
    pub limit: Option<usize>,
    /// Offset for pagination
    pub offset: Option<usize>,
    /// Filter by file extension (e.g., ".js", ".css")
    pub file_type: Option<String>,
    /// Filter by request header (format: "key:value" or "key")
    pub header: Option<String>,
    /// Filter by cookie (name or value contains)
    pub cookie: Option<String>,
    /// Filter by passthrough flag: Some(true) = only passthrough,
    /// Some(false) = only intercepted, None = both
    pub is_passthrough: Option<bool>,
    /// Filter by host pattern (exact, suffix, or wildcard `*.example.com`)
    pub host: Option<String>,
    /// Cursor for keyset pagination (Phase 10b.3). When set, the query
    /// uses `WHERE (timestamp, id) < (cursor_ts, cursor_id)` instead of
    /// `OFFSET`, which is O(1) regardless of page depth. The cursor is a
    /// base64-encoded JSON object `{"t": <unix_ts>, "i": "<id>"}`. When
    /// `None`, the first page is returned (with optional `offset`).
    pub cursor: Option<String>,
    /// When `Some(false)`, the list query omits request/response bodies
    /// (lazy body loading, Phase 10b.4). When `Some(true)` or `None`,
    /// bodies are included (backward compatible). The API maps
    /// `?include_bodies=false` to `Some(false)`.
    pub include_bodies: Option<bool>,
    /// Filter by the device a connection was attributed to (issue #105).
    /// When set, the query matches entries whose `device_id` equals this
    /// value regardless of session — device-attributed entries live in the
    /// device's own session (see [`device_session_id`]), so the device
    /// dimension, not the global current session, scopes the result. When
    /// `None`, the query is scoped to the global current session exactly as
    /// before (OSS behavior unchanged).
    pub device_id: Option<String>,
}

/// Keyset pagination cursor (Phase 10b.3). Encodes the `(timestamp, id)`
/// of the last entry on the previous page so the next page can use
/// `WHERE (timestamp, id) < (cursor.ts, cursor.id)` — O(1) regardless
/// of page depth, vs `OFFSET` which is O(n).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrafficCursor {
    /// Unix timestamp (seconds) of the last entry on the previous page.
    pub t: i64,
    /// ID of the last entry on the previous page.
    pub i: String,
}

impl TrafficCursor {
    /// Create a cursor from a timestamp + id.
    pub fn new(timestamp: DateTime<Utc>, id: impl Into<String>) -> Self {
        Self {
            t: timestamp.timestamp(),
            i: id.into(),
        }
    }

    /// Encode the cursor as a URL-safe base64 JSON string (opaque to
    /// clients).
    pub fn encode(&self) -> String {
        let json = serde_json::json!({ "t": self.t, "i": self.i });
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_string(&json).unwrap_or_default())
    }

    /// Decode a cursor from a base64 JSON string. Returns `None` if the
    /// string is malformed (callers fall back to the first page).
    pub fn decode(s: &str) -> Option<Self> {
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(s.trim())
            .ok()?;
        let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
        Some(Self {
            t: json.get("t")?.as_i64()?,
            i: json.get("i")?.as_str()?.to_string(),
        })
    }

    /// Create a cursor from a [`TrafficEntry`] (the last entry on the
    /// current page). Returns the encoded cursor string suitable for
    /// use as the `next_cursor` field in [`PaginatedTraffic`].
    pub fn from_entry(entry: &TrafficEntry) -> String {
        Self::new(entry.timestamp, &entry.id).encode()
    }
}

/// Paginated traffic response (Phase 10b.3). Returned by the API when
/// cursor pagination is requested (`?cursor=...`). When no cursor param
/// is provided, the API returns the legacy array format for backward
/// compatibility.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaginatedTraffic {
    /// Traffic entries on the current page.
    pub entries: Vec<TrafficEntry>,
    /// Cursor to fetch the next page, or `None` if this is the last page.
    pub next_cursor: Option<String>,
}

/// A persisted "focused" host pattern used to highlight matching traffic
/// in the traffic list. Unlike a filter, focus does not hide non-matching
/// traffic — it visually emphasizes matching rows.
///
/// Patterns support exact hostnames (`api.example.com`), wildcard subdomains
/// (`*.example.com`), and globs (`*api*`). Matching is case-insensitive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusHost {
    /// Unique identifier (UUID)
    pub id: String,
    /// Host pattern (e.g. `api.example.com`, `*.example.com`, `*api*`)
    pub pattern: String,
    /// When the focus host was created (RFC 3339)
    pub created_at: DateTime<Utc>,
}

impl FocusHost {
    /// Create a new focus host entry with a generated ID and current timestamp.
    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            pattern: pattern.into(),
            created_at: Utc::now(),
        }
    }
}

/// Check whether a host matches a focus pattern.
///
/// Matching is case-insensitive and supports:
/// - Exact hostname: `example.com`
/// - Suffix matching: `example.com` matches `api.example.com`
/// - Wildcard subdomain: `*.example.com` matches `api.example.com`
/// - Glob: `*api*` matches any host containing `api`
pub fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let target = host.trim().trim_end_matches('.').to_lowercase();
    let pat = pattern.trim().trim_end_matches('.').to_lowercase();
    if target.is_empty() || pat.is_empty() {
        return false;
    }
    // Wildcard subdomain: *.example.com (matches subdomains, not the bare domain)
    if let Some(suffix) = pat.strip_prefix("*.") {
        return target.ends_with(&format!(".{suffix}"));
    }
    // Glob pattern containing '*' (but not just "*." prefix)
    if pat.contains('*') {
        return glob_match(&target, &pat);
    }
    // Exact or suffix match
    target == pat || target.ends_with(&format!(".{pat}"))
}

/// Simple glob matcher supporting `*` wildcards (zero or more characters).
fn glob_match(text: &str, pattern: &str) -> bool {
    let text_bytes = text.as_bytes();
    let pat_bytes = pattern.as_bytes();
    glob_match_impl(text_bytes, pat_bytes)
}

fn glob_match_impl(text: &[u8], pattern: &[u8]) -> bool {
    let mut ti = 0;
    let mut pi = 0;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(spi) = star_pi {
            pi = spi + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    mod http_method_tests {
        use super::*;

        #[test]
        fn test_display() {
            assert_eq!(HttpMethod::Get.to_string(), "GET");
            assert_eq!(HttpMethod::Post.to_string(), "POST");
            assert_eq!(HttpMethod::Put.to_string(), "PUT");
            assert_eq!(HttpMethod::Patch.to_string(), "PATCH");
            assert_eq!(HttpMethod::Delete.to_string(), "DELETE");
            assert_eq!(HttpMethod::Head.to_string(), "HEAD");
            assert_eq!(HttpMethod::Options.to_string(), "OPTIONS");
            assert_eq!(HttpMethod::Connect.to_string(), "CONNECT");
            assert_eq!(HttpMethod::Trace.to_string(), "TRACE");
        }

        #[test]
        fn test_from_str() {
            assert_eq!("GET".parse::<HttpMethod>().unwrap(), HttpMethod::Get);
            assert_eq!("get".parse::<HttpMethod>().unwrap(), HttpMethod::Get);
            assert_eq!("POST".parse::<HttpMethod>().unwrap(), HttpMethod::Post);
            assert_eq!("post".parse::<HttpMethod>().unwrap(), HttpMethod::Post);
            assert_eq!("DELETE".parse::<HttpMethod>().unwrap(), HttpMethod::Delete);
        }

        #[test]
        fn test_from_str_invalid() {
            assert!("INVALID".parse::<HttpMethod>().is_err());
            assert!("".parse::<HttpMethod>().is_err());
        }

        #[test]
        fn test_from_str_case_insensitive() {
            assert_eq!(HttpMethod::from("get"), HttpMethod::Get);
            assert_eq!(HttpMethod::from("GET"), HttpMethod::Get);
            assert_eq!(HttpMethod::from("GeT"), HttpMethod::Get);
        }

        #[test]
        fn test_from_invalid_defaults_to_get() {
            assert_eq!(HttpMethod::from("invalid"), HttpMethod::Get);
            assert_eq!(HttpMethod::from(""), HttpMethod::Get);
        }

        #[test]
        fn test_serialize() {
            let method = HttpMethod::Post;
            let json = serde_json::to_string(&method).unwrap();
            assert_eq!(json, "\"POST\"");
        }

        #[test]
        fn test_deserialize() {
            let method: HttpMethod = serde_json::from_str("\"PUT\"").unwrap();
            assert_eq!(method, HttpMethod::Put);
        }
    }

    mod request_data_tests {
        use super::*;

        #[test]
        fn test_request_data_creation() {
            let mut headers = HashMap::new();
            headers.insert("Content-Type".to_string(), "application/json".to_string());

            let request = RequestData {
                method: HttpMethod::Post,
                url: "https://example.com/api/test".to_string(),
                host: "example.com".to_string(),
                path: "/api/test".to_string(),
                headers: headers.clone(),
                raw_headers: Vec::new(),
                body: Some(b"{\"key\":\"value\"}".to_vec()),
                content_type: Some("application/json".to_string()),
                http_version: None,
            };

            assert_eq!(request.method, HttpMethod::Post);
            assert_eq!(request.url, "https://example.com/api/test");
            assert_eq!(request.host, "example.com");
            assert_eq!(request.path, "/api/test");
            assert_eq!(
                request.headers.get("Content-Type"),
                Some(&"application/json".to_string())
            );
            assert!(request.body.is_some());
        }

        #[test]
        fn test_request_data_serialization() {
            let request = RequestData {
                method: HttpMethod::Get,
                url: "https://example.com/test".to_string(),
                host: "example.com".to_string(),
                path: "/test".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                http_version: None,
            };

            let json = serde_json::to_string(&request).unwrap();
            assert!(json.contains("\"method\":\"GET\""));
            assert!(json.contains("\"url\":\"https://example.com/test\""));
        }

        #[test]
        fn test_request_data_deserialization() {
            let json = r#"{
                "method": "POST",
                "url": "https://api.example.com/users",
                "host": "api.example.com",
                "path": "/users",
                "headers": {"Authorization": "Bearer token"},
                "body": "{\"name\":\"test\"}",
                "content_type": "application/json"
            }"#;

            let request: RequestData = serde_json::from_str(json).unwrap();
            assert_eq!(request.method, HttpMethod::Post);
            assert_eq!(request.body, Some(b"{\"name\":\"test\"}".to_vec()));
        }
    }

    mod response_data_tests {
        use super::*;

        #[test]
        fn test_response_data_creation() {
            let mut headers = HashMap::new();
            headers.insert("Content-Type".to_string(), "application/json".to_string());

            let response = ResponseData {
                status_code: 200,
                status_message: Some("OK".to_string()),
                headers: headers.clone(),
                raw_headers: Vec::new(),
                body: Some(b"{\"success\":true}".to_vec()),
                content_type: Some("application/json".to_string()),
                duration_ms: 150,
                http_version: None,
                timing: None,
            };

            assert_eq!(response.status_code, 200);
            assert_eq!(response.status_message, Some("OK".to_string()));
            assert_eq!(response.duration_ms, 150);
        }

        #[test]
        fn test_response_data_serialization() {
            let response = ResponseData {
                status_code: 404,
                status_message: Some("Not Found".to_string()),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                duration_ms: 50,
                http_version: None,
                timing: None,
            };

            let json = serde_json::to_string(&response).unwrap();
            assert!(json.contains("\"status_code\":404"));
            assert!(json.contains("\"duration_ms\":50"));
        }
    }

    mod http_version_tests {
        use super::*;

        #[test]
        fn test_request_http_version_label_default() {
            let request = RequestData {
                method: HttpMethod::Get,
                url: "https://example.com/".to_string(),
                host: "example.com".to_string(),
                path: "/".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                http_version: None,
            };
            assert_eq!(request.http_version_label(), "HTTP/1.1");
        }

        #[test]
        fn test_request_http_version_label_h2() {
            let request = RequestData {
                method: HttpMethod::Get,
                url: "https://example.com/".to_string(),
                host: "example.com".to_string(),
                path: "/".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                http_version: Some("HTTP/2".to_string()),
            };
            assert_eq!(request.http_version_label(), "HTTP/2");
        }

        #[test]
        fn test_response_http_version_label_default() {
            let response = ResponseData {
                status_code: 200,
                status_message: None,
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                duration_ms: 0,
                http_version: None,
                timing: None,
            };
            assert_eq!(response.http_version_label(), "HTTP/1.1");
        }

        #[test]
        fn test_response_http_version_label_h2() {
            let response = ResponseData {
                status_code: 200,
                status_message: None,
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                duration_ms: 0,
                http_version: Some("HTTP/2".to_string()),
                timing: None,
            };
            assert_eq!(response.http_version_label(), "HTTP/2");
        }

        #[test]
        fn test_request_http_version_serde_roundtrip() {
            let request = RequestData {
                method: HttpMethod::Post,
                url: "https://api.example.com/graphql".to_string(),
                host: "api.example.com".to_string(),
                path: "/graphql".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: Some("application/grpc".to_string()),
                http_version: Some("HTTP/2".to_string()),
            };
            let json = serde_json::to_string(&request).unwrap();
            assert!(json.contains("\"http_version\":\"HTTP/2\""));

            let decoded: RequestData = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.http_version, Some("HTTP/2".to_string()));
        }

        #[test]
        fn test_request_http_version_missing_defaults_to_none() {
            // JSON without http_version should deserialize to None (serde default).
            // `body` is required by the custom deserializer, so include it.
            let json = r#"{
                "method": "GET",
                "url": "https://example.com/",
                "host": "example.com",
                "path": "/",
                "headers": {},
                "body": null
            }"#;
            let request: RequestData = serde_json::from_str(json).unwrap();
            assert_eq!(request.http_version, None);
            assert_eq!(request.http_version_label(), "HTTP/1.1");
        }
    }

    mod body_serialization_tests {
        use super::*;

        // Helper struct to test body serialization through the custom serializer
        #[derive(Serialize, Deserialize, Debug, PartialEq)]
        struct BodyWrapper {
            #[serde(
                serialize_with = "serialize_body",
                deserialize_with = "deserialize_body"
            )]
            body: Option<Vec<u8>>,
        }

        #[test]
        fn test_serialize_utf8_body() {
            let wrapper = BodyWrapper {
                body: Some(b"Hello, World!".to_vec()),
            };
            let json = serde_json::to_string(&wrapper).unwrap();
            assert!(json.contains("\"body\":\"Hello, World!\""));
        }

        #[test]
        fn test_serialize_none_body() {
            let wrapper = BodyWrapper { body: None };
            let json = serde_json::to_string(&wrapper).unwrap();
            assert!(json.contains("\"body\":null"));
        }

        #[test]
        fn test_serialize_binary_body_as_base64() {
            let wrapper = BodyWrapper {
                body: Some(vec![0x00, 0x01, 0x02, 0xFF, 0xFE]),
            };
            let json = serde_json::to_string(&wrapper).unwrap();
            assert!(json.contains("\"body\":\"base64:"));
        }

        #[test]
        fn test_deserialize_utf8_body() {
            let json = r#"{"body":"Test content"}"#;
            let wrapper: BodyWrapper = serde_json::from_str(json).unwrap();
            assert_eq!(wrapper.body, Some(b"Test content".to_vec()));
        }

        #[test]
        fn test_deserialize_base64_body() {
            let json = r#"{"body":"base64:SGVsbG8gV29ybGQ="}"#;
            let wrapper: BodyWrapper = serde_json::from_str(json).unwrap();
            assert_eq!(wrapper.body, Some(b"Hello World".to_vec()));
        }

        #[test]
        fn test_deserialize_null_body() {
            let json = r#"{"body":null}"#;
            let wrapper: BodyWrapper = serde_json::from_str(json).unwrap();
            assert!(wrapper.body.is_none());
        }

        #[test]
        fn test_roundtrip_utf8_body() {
            let original = BodyWrapper {
                body: Some("Test UTF-8 content with émojis 🎉".as_bytes().to_vec()),
            };
            let json = serde_json::to_string(&original).unwrap();
            let decoded: BodyWrapper = serde_json::from_str(&json).unwrap();
            assert_eq!(original, decoded);
        }

        #[test]
        fn test_roundtrip_binary_body() {
            let original = BodyWrapper {
                body: Some(vec![0x00, 0x01, 0x02, 0x80, 0xFF]),
            };
            let json = serde_json::to_string(&original).unwrap();
            let decoded: BodyWrapper = serde_json::from_str(&json).unwrap();
            assert_eq!(original, decoded);
        }
    }

    mod traffic_entry_tests {
        use super::*;

        fn create_test_request() -> RequestData {
            RequestData {
                method: HttpMethod::Get,
                url: "https://example.com/api/data".to_string(),
                host: "example.com".to_string(),
                path: "/api/data".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: Some(b"request body".to_vec()),
                content_type: None,
                http_version: None,
            }
        }

        fn create_test_response() -> ResponseData {
            ResponseData {
                status_code: 200,
                status_message: Some("OK".to_string()),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: Some(b"response body".to_vec()),
                content_type: Some("application/json".to_string()),
                duration_ms: 100,
                http_version: None,
                timing: None,
            }
        }

        #[test]
        fn test_traffic_entry_new() {
            let request = create_test_request();
            let entry = TrafficEntry::new("session-123", request.clone());

            assert!(!entry.id.is_empty());
            assert_eq!(entry.session_id, "session-123");
            assert_eq!(entry.request.method, HttpMethod::Get);
            assert!(entry.response.is_none());
            assert!(!entry.modified);
            assert!(entry.notes.is_none());
        }

        #[test]
        fn test_traffic_entry_total_size() {
            let request = create_test_request();
            let mut entry = TrafficEntry::new("session-1", request);

            // Without response, only request body size
            assert_eq!(entry.total_size(), 12); // "request body".len() = 12

            // With response
            entry.response = Some(create_test_response());
            assert_eq!(entry.total_size(), 25); // 12 + 13 ("response body".len() = 13)
        }

        #[test]
        fn test_traffic_entry_total_size_no_bodies() {
            let request = RequestData {
                method: HttpMethod::Get,
                url: "https://example.com/".to_string(),
                host: "example.com".to_string(),
                path: "/".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                http_version: None,
            };
            let entry = TrafficEntry::new("session-1", request);

            assert_eq!(entry.total_size(), 0);
        }

        #[test]
        fn test_traffic_entry_is_https() {
            let https_request = RequestData {
                method: HttpMethod::Get,
                url: "https://secure.example.com/api".to_string(),
                host: "secure.example.com".to_string(),
                path: "/api".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                http_version: None,
            };
            let https_entry = TrafficEntry::new("session-1", https_request);
            assert!(https_entry.is_https());

            let http_request = RequestData {
                method: HttpMethod::Get,
                url: "http://insecure.example.com/api".to_string(),
                host: "insecure.example.com".to_string(),
                path: "/api".to_string(),
                headers: HashMap::new(),
                raw_headers: Vec::new(),
                body: None,
                content_type: None,
                http_version: None,
            };
            let http_entry = TrafficEntry::new("session-2", http_request);
            assert!(!http_entry.is_https());
        }

        #[test]
        fn test_traffic_entry_serialization() {
            let request = create_test_request();
            let entry = TrafficEntry::new("session-123", request);

            let json = serde_json::to_string(&entry).unwrap();
            assert!(json.contains("\"session_id\":\"session-123\""));
            assert!(json.contains("\"modified\":false"));

            let decoded: TrafficEntry = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.session_id, "session-123");
            assert_eq!(decoded.id, entry.id);
        }

        #[test]
        fn test_traffic_entry_with_response() {
            let request = create_test_request();
            let mut entry = TrafficEntry::new("session-1", request);
            entry.response = Some(create_test_response());
            entry.modified = true;
            entry.notes = Some("Test note".to_string());

            let json = serde_json::to_string(&entry).unwrap();
            let decoded: TrafficEntry = serde_json::from_str(&json).unwrap();

            assert!(decoded.response.is_some());
            assert_eq!(decoded.response.unwrap().status_code, 200);
            assert!(decoded.modified);
            assert_eq!(decoded.notes, Some("Test note".to_string()));
        }
    }

    mod session_tests {
        use super::*;

        #[test]
        fn test_session_new() {
            let session = Session::new(Some("My Session"));

            assert!(!session.id.is_empty());
            assert_eq!(session.name, Some("My Session".to_string()));
            assert_eq!(session.created_at, session.updated_at);
        }

        #[test]
        fn test_session_new_without_name() {
            let session = Session::new(None);

            assert!(!session.id.is_empty());
            assert!(session.name.is_none());
        }

        #[test]
        fn test_session_serialization() {
            let session = Session::new(Some("Test Session"));
            let json = serde_json::to_string(&session).unwrap();

            assert!(json.contains("\"name\":\"Test Session\""));

            let decoded: Session = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.name, Some("Test Session".to_string()));
            assert_eq!(decoded.id, session.id);
        }

        #[test]
        fn test_session_unique_ids() {
            let session1 = Session::new(None);
            let session2 = Session::new(None);

            assert_ne!(session1.id, session2.id);
        }

        #[test]
        fn test_device_session_id_is_deterministic_and_distinct() {
            // Deterministic: any instance derives the same id for the same
            // device (issue #105 cross-instance property).
            assert_eq!(device_session_id("dev-abc"), device_session_id("dev-abc"));
            assert_eq!(device_session_id("dev-abc"), "device-dev-abc");
            // Distinct per device.
            assert_ne!(device_session_id("dev-abc"), device_session_id("dev-xyz"));
            // Never collides with the global default session.
            assert_ne!(device_session_id("default-session"), "default-session");
        }

        #[test]
        fn test_device_session_name_uses_record_name_with_fallback() {
            assert_eq!(
                device_session_name("dev-abc", Some("Hari's Pixel")),
                "Device: Hari's Pixel"
            );
            assert_eq!(
                device_session_name("dev-abc", None),
                "Device dev-abc",
                "unknown record names fall back to the device id"
            );
        }
    }

    mod traffic_filter_tests {
        use super::*;

        #[test]
        fn test_traffic_filter_default() {
            let filter = TrafficFilter::default();

            assert!(filter.url_pattern.is_none());
            assert!(filter.method.is_none());
            assert!(filter.status_min.is_none());
            assert!(filter.status_max.is_none());
            assert!(filter.search.is_none());
            assert!(filter.limit.is_none());
            assert!(filter.offset.is_none());
            assert!(filter.file_type.is_none());
            assert!(filter.header.is_none());
            assert!(filter.cookie.is_none());
        }

        #[test]
        fn test_traffic_filter_with_fields() {
            let filter = TrafficFilter {
                url_pattern: Some("api".to_string()),
                method: Some(HttpMethod::Post),
                status_min: Some(200),
                status_max: Some(299),
                search: Some("error".to_string()),
                limit: Some(100),
                offset: Some(0),
                file_type: Some(".json".to_string()),
                header: Some("Authorization".to_string()),
                cookie: Some("session".to_string()),
                is_passthrough: None,
                host: Some("example.com".to_string()),
                cursor: None,
                include_bodies: None,
                device_id: Some("dev-1".to_string()),
            };

            assert_eq!(filter.url_pattern, Some("api".to_string()));
            assert_eq!(filter.method, Some(HttpMethod::Post));
            assert_eq!(filter.status_min, Some(200));
            assert_eq!(filter.status_max, Some(299));
            assert_eq!(filter.limit, Some(100));
        }

        #[test]
        fn test_traffic_filter_serialization() {
            let filter = TrafficFilter {
                method: Some(HttpMethod::Get),
                limit: Some(50),
                ..Default::default()
            };

            let json = serde_json::to_string(&filter).unwrap();
            assert!(json.contains("\"method\":\"GET\""));
            assert!(json.contains("\"limit\":50"));

            let decoded: TrafficFilter = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.method, Some(HttpMethod::Get));
            assert_eq!(decoded.limit, Some(50));
        }
    }
}
