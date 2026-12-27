//! URL and header rewriting rules

use super::regex_cache;
use super::MatchCondition;
use crate::storage::InterceptStoreBackend;
use crate::traffic::{RequestData, ResponseData};
use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// Direction for rewrite rules
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RewriteDirection {
    Request,
    Response,
    Both,
}

/// A rewrite rule
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewriteRule {
    /// Unique identifier
    pub id: String,
    /// Rule name
    pub name: String,
    /// Condition to match
    pub condition: MatchCondition,
    /// Direction (request/response)
    pub direction: RewriteDirection,
    /// Rewrites to apply
    pub rewrites: Vec<RewriteAction>,
    /// Whether the rule is enabled
    pub enabled: bool,
    /// Priority (lower = higher priority)
    pub priority: u32,
    /// When the rule was created
    pub created_at: DateTime<Utc>,
    /// Number of times this rule has been applied
    pub hit_count: u64,
    /// Device scope (issue #109): `None` = user-global rule that applies to
    /// every request; `Some(id)` = the rule only applies to requests
    /// authenticated as that device.
    #[serde(default)]
    pub device_id: Option<String>,
}

impl RewriteRule {
    pub fn new(
        name: String,
        condition: MatchCondition,
        direction: RewriteDirection,
        rewrites: Vec<RewriteAction>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name,
            condition,
            direction,
            rewrites,
            enabled: true,
            priority: 100,
            created_at: Utc::now(),
            hit_count: 0,
            device_id: None,
        }
    }
}

/// Action to perform when rewriting
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RewriteAction {
    /// Replace URL using regex
    UrlRewrite {
        pattern: String,
        replacement: String,
    },
    /// Add or set a header
    SetHeader { name: String, value: String },
    /// Remove a header
    RemoveHeader { name: String },
    /// Replace header value using regex
    HeaderRewrite {
        name: String,
        pattern: String,
        replacement: String,
    },
    /// Replace body using regex
    BodyRewrite {
        pattern: String,
        replacement: String,
    },
    /// Replace query parameter
    QueryParam { name: String, value: String },
    /// Remove query parameter
    RemoveQueryParam { name: String },
    /// Map to local file (for responses)
    MapToFile { path: String },
    /// Map to different URL (for requests)
    MapToUrl { url: String },
}

/// Manages rewrite rules
pub struct RewriteManager {
    /// Active rewrite rules
    rules: RwLock<Vec<RewriteRule>>,
    /// Optional SQLite persistence backend
    store: Option<Arc<dyn InterceptStoreBackend + Send + Sync>>,
}

impl RewriteManager {
    pub fn new() -> Self {
        Self {
            rules: RwLock::new(Vec::new()),
            store: None,
        }
    }

    /// Attach a SQLite persistence backend.
    pub fn with_store(mut self, store: Arc<dyn InterceptStoreBackend + Send + Sync>) -> Self {
        self.store = Some(store);
        self
    }

    /// Add a rewrite rule
    pub async fn add_rule(&self, rule: RewriteRule) -> String {
        let id = rule.id.clone();
        if let Some(store) = &self.store {
            if let Err(e) = store.save_rewrite_rule(&rule).await {
                tracing::warn!("Failed to persist rewrite rule: {}", e);
            }
        }
        self.rules.write().push(rule);
        id
    }

    /// Remove a rewrite rule
    pub async fn remove_rule(&self, id: &str) -> bool {
        let removed = {
            let mut rules = self.rules.write();
            if let Some(pos) = rules.iter().position(|r| r.id == id) {
                rules.remove(pos);
                true
            } else {
                false
            }
        };
        if removed {
            if let Some(store) = &self.store {
                if let Err(e) = store.delete_rewrite_rule(id).await {
                    tracing::warn!("Failed to delete rewrite rule from store: {}", e);
                }
            }
        }
        removed
    }

    /// Get all rules
    pub fn get_rules(&self) -> Vec<RewriteRule> {
        self.rules.read().clone()
    }

    /// Get a specific rule
    pub fn get_rule(&self, id: &str) -> Option<RewriteRule> {
        self.rules.read().iter().find(|r| r.id == id).cloned()
    }

    /// Update a rule
    pub async fn update_rule(&self, id: &str, rule: RewriteRule) -> bool {
        let rule_to_save = {
            let mut rules = self.rules.write();
            if let Some(pos) = rules.iter().position(|r| r.id == id) {
                rules[pos] = rule.clone();
                Some(rule)
            } else {
                None
            }
        };
        if let Some(rule) = rule_to_save {
            if let Some(store) = &self.store {
                if let Err(e) = store.save_rewrite_rule(&rule).await {
                    tracing::warn!("Failed to persist rewrite rule update: {}", e);
                }
            }
            true
        } else {
            false
        }
    }

    /// Toggle a rule
    pub fn toggle_rule(&self, id: &str, enabled: bool) -> bool {
        let mut rules = self.rules.write();
        if let Some(rule) = rules.iter_mut().find(|r| r.id == id) {
            rule.enabled = enabled;
            true
        } else {
            false
        }
    }

    /// Apply rewrite rules to a request.
    ///
    /// `device_id` is the connection's device attribution (issue #109);
    /// see [`crate::intercept::device_scope_applies`].
    pub fn rewrite_request(&self, request: &mut RequestData, device_id: Option<&str>) {
        let actions: Vec<RewriteAction> = {
            let mut rules = self.rules.write();
            let mut indices: Vec<usize> = rules
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    r.enabled
                        && matches!(
                            r.direction,
                            RewriteDirection::Request | RewriteDirection::Both
                        )
                        && super::device_scope_applies(r.device_id.as_deref(), device_id)
                        && r.condition.matches_request(
                            &request.url,
                            &request.method.to_string(),
                            &request.headers,
                            request.body.as_deref(),
                            request.content_type.as_deref(),
                        )
                })
                .map(|(i, _)| i)
                .collect();
            indices.sort_by_key(|&i| rules[i].priority);
            let mut collected = Vec::new();
            for i in indices {
                rules[i].hit_count += 1;
                collected.extend(rules[i].rewrites.clone());
            }
            collected
        };

        for action in &actions {
            self.apply_request_action(request, action);
        }
    }

    /// Apply rewrite rules to a response.
    ///
    /// Collects matching actions under the lock and drops it before applying
    /// them so disk I/O (`MapToFile`) never runs while holding `self.rules`.
    ///
    /// `device_id` is the connection's device attribution (issue #109);
    /// see [`crate::intercept::device_scope_applies`].
    pub fn rewrite_response(
        &self,
        request: &RequestData,
        response: &mut ResponseData,
        device_id: Option<&str>,
    ) {
        let actions: Vec<RewriteAction> = {
            let mut rules = self.rules.write();
            let mut indices: Vec<usize> = rules
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    r.enabled
                        && matches!(
                            r.direction,
                            RewriteDirection::Response | RewriteDirection::Both
                        )
                        && super::device_scope_applies(r.device_id.as_deref(), device_id)
                        && r.condition.matches_response_with_request(request, response)
                })
                .map(|(i, _)| i)
                .collect();
            indices.sort_by_key(|&i| rules[i].priority);
            let mut collected = Vec::new();
            for i in indices {
                rules[i].hit_count += 1;
                collected.extend(rules[i].rewrites.clone());
            }
            collected
        };

        for action in &actions {
            self.apply_response_action(response, action);
        }
    }

    fn apply_request_action(&self, request: &mut RequestData, action: &RewriteAction) {
        match action {
            RewriteAction::UrlRewrite {
                pattern,
                replacement,
            } => {
                let new_url = regex_cache::replace_all(pattern, &request.url, replacement);
                if new_url != request.url {
                    request.url = new_url;

                    // Update host and path
                    if let Ok(uri) = request.url.parse::<hyper::Uri>() {
                        if let Some(host) = uri.host() {
                            request.host = host.to_string();
                        }
                        if let Some(path) = uri.path_and_query() {
                            request.path = path.to_string();
                        }
                    }
                }
            }
            RewriteAction::SetHeader { name, value } => {
                set_header_ci(&mut request.headers, name, value);
            }
            RewriteAction::RemoveHeader { name } => {
                remove_header_ci(&mut request.headers, name);
            }
            RewriteAction::HeaderRewrite {
                name,
                pattern,
                replacement,
            } => {
                rewrite_header_ci(&mut request.headers, name, pattern, replacement);
            }
            RewriteAction::BodyRewrite {
                pattern,
                replacement,
            } => {
                if let Some(body) = &request.body {
                    if let Ok(body_str) = std::str::from_utf8(body) {
                        let new_body = regex_cache::replace_all(pattern, body_str, replacement);
                        if new_body != body_str {
                            request.body = Some(new_body.into_bytes());
                            remove_header_ci(&mut request.headers, "content-length");
                        }
                    }
                }
            }
            RewriteAction::QueryParam { name, value } => {
                set_query_param(request, name, value);
            }
            RewriteAction::RemoveQueryParam { name } => {
                remove_query_param(request, name);
            }
            RewriteAction::MapToFile { .. } => {
                // Not applicable to requests
            }
            RewriteAction::MapToUrl { url } => {
                request.url = url.clone();
                if let Ok(uri) = url.parse::<hyper::Uri>() {
                    if let Some(host) = uri.host() {
                        request.host = host.to_string();
                    }
                    if let Some(path) = uri.path_and_query() {
                        request.path = path.to_string();
                    }
                }
            }
        }
    }

    fn apply_response_action(&self, response: &mut ResponseData, action: &RewriteAction) {
        match action {
            RewriteAction::SetHeader { name, value } => {
                set_header_ci(&mut response.headers, name, value);
            }
            RewriteAction::RemoveHeader { name } => {
                remove_header_ci(&mut response.headers, name);
            }
            RewriteAction::HeaderRewrite {
                name,
                pattern,
                replacement,
            } => {
                rewrite_header_ci(&mut response.headers, name, pattern, replacement);
            }
            RewriteAction::BodyRewrite {
                pattern,
                replacement,
            } => {
                if let Some(body) = &response.body {
                    let encoding = response
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
                        .map(|(_, v)| v.to_ascii_lowercase());
                    let mut scratch_headers = std::collections::HashMap::new();
                    let decoded = if let Some(ref enc) = encoding {
                        crate::proxy::pipeline::Pipeline::decompress_body(
                            Some(enc.as_str()),
                            body.clone(),
                            &mut scratch_headers,
                        )
                        .unwrap_or_else(|| body.clone())
                    } else {
                        body.clone()
                    };
                    if let Ok(body_str) = std::str::from_utf8(&decoded) {
                        let new_body = regex_cache::replace_all(pattern, body_str, replacement);
                        if new_body != body_str {
                            response.body = Some(new_body.into_bytes());
                            if encoding.is_some() {
                                response
                                    .headers
                                    .retain(|k, _| !k.eq_ignore_ascii_case("content-encoding"));
                            }
                            response
                                .headers
                                .retain(|k, _| !k.eq_ignore_ascii_case("content-length"));
                        }
                    }
                }
            }
            RewriteAction::MapToFile { path } => {
                // Confine MapToFile reads to the Madhyamas data directory to
                // prevent arbitrary local file disclosure (LFI) via rules.
                let allowed_root = crate::config::get_data_dir();
                if let (Ok(canon_root), Ok(canon_target)) = (
                    std::fs::canonicalize(&allowed_root),
                    std::fs::canonicalize(path),
                ) {
                    if canon_target.starts_with(&canon_root) && canon_target.is_file() {
                        if let Ok(content) = std::fs::read(&canon_target) {
                            response.body = Some(content);
                            response.headers.retain(|k, _| {
                                !k.eq_ignore_ascii_case("content-length")
                                    && !k.eq_ignore_ascii_case("content-encoding")
                            });
                        }
                    } else {
                        tracing::warn!("Blocked MapToFile read outside data directory: {}", path);
                    }
                }
            }
            RewriteAction::UrlRewrite { .. }
            | RewriteAction::QueryParam { .. }
            | RewriteAction::RemoveQueryParam { .. }
            | RewriteAction::MapToUrl { .. } => {
                // Not applicable to responses
            }
        }
    }

    /// Clear all rules
    pub fn clear(&self) {
        self.rules.write().clear();
    }

    /// Import rules
    pub fn import_rules(&self, rules: Vec<RewriteRule>) {
        let mut current = self.rules.write();
        current.extend(rules);
    }

    /// Export rules
    pub fn export_rules(&self) -> Vec<RewriteRule> {
        self.rules.read().clone()
    }
}

impl Default for RewriteManager {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl crate::persistence::Persistable for RewriteManager {
    async fn save(&self) -> crate::Result<()> {
        if let Some(store) = &self.store {
            let rules = self.rules.read().clone();
            for rule in &rules {
                store.save_rewrite_rule(rule).await?;
            }
        }
        Ok(())
    }

    async fn load(&self) -> crate::Result<()> {
        if let Some(store) = &self.store {
            let loaded = store.load_rewrite_rules().await?;
            *self.rules.write() = loaded;
        }
        Ok(())
    }

    async fn clear(&self) -> crate::Result<()> {
        if let Some(store) = &self.store {
            store.clear_rewrite_rules().await?;
        }
        self.rules.write().clear();
        Ok(())
    }

    fn size(&self) -> usize {
        self.rules.read().len()
    }
}

/// Common rewrite templates
pub struct RewriteTemplates;

impl RewriteTemplates {
    /// Redirect HTTP to HTTPS
    pub fn http_to_https() -> RewriteRule {
        RewriteRule::new(
            "HTTP to HTTPS".to_string(),
            MatchCondition::UrlPattern {
                pattern: r"^http://".to_string(),
            },
            RewriteDirection::Request,
            vec![RewriteAction::UrlRewrite {
                pattern: r"^http://".to_string(),
                replacement: "https://".to_string(),
            }],
        )
    }

    /// Add CORS headers to responses
    pub fn add_cors() -> RewriteRule {
        RewriteRule::new(
            "Add CORS Headers".to_string(),
            MatchCondition::All,
            RewriteDirection::Response,
            vec![
                RewriteAction::SetHeader {
                    name: "Access-Control-Allow-Origin".to_string(),
                    value: "*".to_string(),
                },
                RewriteAction::SetHeader {
                    name: "Access-Control-Allow-Methods".to_string(),
                    value: "GET, POST, PUT, DELETE, OPTIONS".to_string(),
                },
                RewriteAction::SetHeader {
                    name: "Access-Control-Allow-Headers".to_string(),
                    value: "*".to_string(),
                },
            ],
        )
    }

    /// Remove security headers (for testing)
    pub fn remove_security_headers() -> RewriteRule {
        RewriteRule::new(
            "Remove Security Headers".to_string(),
            MatchCondition::All,
            RewriteDirection::Response,
            vec![
                RewriteAction::RemoveHeader {
                    name: "Content-Security-Policy".to_string(),
                },
                RewriteAction::RemoveHeader {
                    name: "X-Frame-Options".to_string(),
                },
                RewriteAction::RemoveHeader {
                    name: "X-Content-Type-Options".to_string(),
                },
            ],
        )
    }

    /// Add authentication header
    pub fn add_auth_header(token: &str) -> RewriteRule {
        RewriteRule::new(
            "Add Auth Header".to_string(),
            MatchCondition::All,
            RewriteDirection::Request,
            vec![RewriteAction::SetHeader {
                name: "Authorization".to_string(),
                value: format!("Bearer {}", token),
            }],
        )
    }

    /// No Caching — prevent client and intermediary caching so that every
    /// request through the proxy always reaches the upstream server and
    /// returns the latest response.
    ///
    /// On **requests** the conditional-request headers are stripped so the
    /// server cannot answer `304 Not Modified`:
    /// - `If-Modified-Since`
    /// - `If-None-Match`
    ///
    /// On **responses** the caching headers are removed and explicit
    /// no-cache directives are added so the browser/proxy never serves a
    /// stale copy:
    /// - Remove `ETag`, `Last-Modified`, `Expires`
    /// - Set `Cache-Control: no-cache, no-store, must-revalidate`
    /// - Set `Pragma: no-cache`
    /// - Set `Expires: 0`
    pub fn no_caching() -> RewriteRule {
        RewriteRule::new(
            "No Caching".to_string(),
            MatchCondition::All,
            RewriteDirection::Both,
            vec![
                // Request: remove conditional request headers so the server
                // cannot return a 304 Not Modified.
                RewriteAction::RemoveHeader {
                    name: "If-Modified-Since".to_string(),
                },
                RewriteAction::RemoveHeader {
                    name: "If-None-Match".to_string(),
                },
                // Response: remove validators and expiration hints.
                RewriteAction::RemoveHeader {
                    name: "ETag".to_string(),
                },
                RewriteAction::RemoveHeader {
                    name: "Last-Modified".to_string(),
                },
                RewriteAction::RemoveHeader {
                    name: "Expires".to_string(),
                },
                // Response: add explicit no-cache directives.
                RewriteAction::SetHeader {
                    name: "Cache-Control".to_string(),
                    value: "no-cache, no-store, must-revalidate".to_string(),
                },
                RewriteAction::SetHeader {
                    name: "Pragma".to_string(),
                    value: "no-cache".to_string(),
                },
                RewriteAction::SetHeader {
                    name: "Expires".to_string(),
                    value: "0".to_string(),
                },
            ],
        )
    }

    /// Block Cookies — strip cookies from both directions of traffic so
    /// that the client never sends cookies and the server never sets them.
    ///
    /// On **requests** the `Cookie` header is removed, so the upstream
    /// server sees an unauthenticated, cookieless request.
    ///
    /// On **responses** the `Set-Cookie` header is removed, so the client
    /// never stores any cookies returned by the server.
    ///
    /// This is useful for testing how an application behaves for first-
    /// time/anonymous visitors, debugging login flows, or verifying that
    /// a site degrades gracefully without cookies.
    pub fn block_cookies() -> RewriteRule {
        RewriteRule::new(
            "Block Cookies".to_string(),
            MatchCondition::All,
            RewriteDirection::Both,
            vec![
                // Request: prevent the client from sending cookies.
                RewriteAction::RemoveHeader {
                    name: "Cookie".to_string(),
                },
                // Response: prevent the server from setting cookies.
                RewriteAction::RemoveHeader {
                    name: "Set-Cookie".to_string(),
                },
            ],
        )
    }
}

/// Set a header replacing any existing entry that matches case-insensitively
/// (important for HTTP/2 lowercase header names).
fn set_header_ci(headers: &mut std::collections::HashMap<String, String>, name: &str, value: &str) {
    headers.retain(|k, _| !k.eq_ignore_ascii_case(name));
    headers.insert(name.to_string(), value.to_string());
}

/// Remove any header entry matching `name` case-insensitively.
fn remove_header_ci(headers: &mut std::collections::HashMap<String, String>, name: &str) {
    headers.retain(|k, _| !k.eq_ignore_ascii_case(name));
}

/// Rewrite a header value matching `name` case-insensitively.
fn rewrite_header_ci(
    headers: &mut std::collections::HashMap<String, String>,
    name: &str,
    pattern: &str,
    replacement: &str,
) {
    let existing_key = headers
        .keys()
        .find(|k| k.eq_ignore_ascii_case(name))
        .cloned();
    if let Some(key) = existing_key {
        if let Some(value) = headers.get(&key) {
            let new_value = regex_cache::replace_all(pattern, value, replacement);
            if new_value != *value {
                headers.insert(key, new_value);
            }
        }
    }
}

/// Set or replace a query parameter on both `request.url` and `request.path`
/// using proper URL parsing so `?`/`&` separators and encoding stay valid.
fn set_query_param(request: &mut RequestData, name: &str, value: &str) {
    if let Ok(mut parsed) = url::Url::parse(&request.url) {
        let mut pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != name)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        pairs.push((name.to_string(), value.to_string()));
        {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
        }
        request.path = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
        request.url = parsed.to_string();
    } else {
        let base = url::Url::parse("http://localhost")
            .ok()
            .and_then(|b| b.join(&request.path).ok());
        if let Some(mut parsed) = base {
            let mut pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(k, _)| k != name)
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            pairs.push((name.to_string(), value.to_string()));
            {
                let mut qp = parsed.query_pairs_mut();
                qp.clear();
                for (k, v) in pairs {
                    qp.append_pair(&k, &v);
                }
            }
            request.path = match parsed.query() {
                Some(q) => format!("{}?{}", parsed.path(), q),
                None => parsed.path().to_string(),
            };
        }
    }
}

/// Remove a query parameter from both `request.url` and `request.path`.
fn remove_query_param(request: &mut RequestData, name: &str) {
    if let Ok(mut parsed) = url::Url::parse(&request.url) {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != name)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if pairs.is_empty() {
            parsed.set_query(None);
        } else {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
        }
        request.path = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
        request.url = parsed.to_string();
    } else if let Some(mut parsed) = url::Url::parse("http://localhost")
        .ok()
        .and_then(|b| b.join(&request.path).ok())
    {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| k != name)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if pairs.is_empty() {
            parsed.set_query(None);
        } else {
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
        }
        request.path = match parsed.query() {
            Some(q) => format!("{}?{}", parsed.path(), q),
            None => parsed.path().to_string(),
        };
    }
}
