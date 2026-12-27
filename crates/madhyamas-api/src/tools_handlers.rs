//! Tools handlers: gRPC, Scripting, Plugins

use crate::AppState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Json},
};
use madhyamas_core::{
    GrpcDirection, GrpcFilter, Script, ScriptErrorPolicy, ScriptMatch, ScriptTemplates,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

// ============== gRPC Handlers ==============

/// Get all gRPC connections
pub async fn get_grpc_connections(
    State(state): State<Arc<AppState>>,
    device_scope: Option<axum::Extension<crate::auth::DeviceScope>>,
) -> impl IntoResponse {
    if device_scope.is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "Device-scoped keys cannot access unscoped gRPC connections"
            })),
        )
            .into_response();
    }
    Json(state.grpc_manager.get_connections()).into_response()
}

/// Get all gRPC streams
pub async fn get_grpc_streams(
    State(state): State<Arc<AppState>>,
    device_scope: Option<axum::Extension<crate::auth::DeviceScope>>,
) -> impl IntoResponse {
    if device_scope.is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "Device-scoped keys cannot access unscoped gRPC streams"
            })),
        )
            .into_response();
    }
    Json(state.grpc_manager.get_streams()).into_response()
}

/// Query parameters for gRPC frames
#[derive(Debug, Deserialize)]
pub struct GrpcFilterQuery {
    pub service: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub direction: Option<String>,
    pub search: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub status_code: Option<i32>,
}

/// Get gRPC frames with filtering
pub async fn get_grpc_frames(
    State(state): State<Arc<AppState>>,
    device_scope: Option<axum::Extension<crate::auth::DeviceScope>>,
    Query(query): Query<GrpcFilterQuery>,
) -> impl IntoResponse {
    if device_scope.is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "Device-scoped keys cannot access unscoped gRPC frames"
            })),
        )
            .into_response();
    }
    let filter = GrpcFilter {
        service: query.service,
        method: query.method,
        path_pattern: query.path,
        direction: query
            .direction
            .as_deref()
            .and_then(|d| match d.to_lowercase().as_str() {
                "request" => Some(GrpcDirection::Request),
                "response" => Some(GrpcDirection::Response),
                _ => None,
            }),
        search: query.search,
        limit: query.limit,
        offset: query.offset,
        status_code: query.status_code,
    };
    Json(state.grpc_manager.get_frames(&filter)).into_response()
}

/// Get gRPC statistics
pub async fn get_grpc_stats(
    State(state): State<Arc<AppState>>,
    device_scope: Option<axum::Extension<crate::auth::DeviceScope>>,
) -> impl IntoResponse {
    if device_scope.is_some() {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "Device-scoped keys cannot access unscoped gRPC stats"
            })),
        )
            .into_response();
    }
    Json(state.grpc_manager.stats()).into_response()
}

/// Clear all gRPC frames
pub async fn clear_grpc_frames(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    state.grpc_manager.clear();
    StatusCode::NO_CONTENT
}

// ============== Script Handlers ==============

/// Get all scripts
pub async fn get_scripts(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(state.script_runtime.get_scripts())
}

/// Get a single script
pub async fn get_script(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.script_runtime.get_script(&id) {
        Some(script) => Json(script).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Script not found" })),
        )
            .into_response(),
    }
}

/// Create script request
#[derive(Debug, Deserialize, validator::Validate)]
pub struct CreateScriptRequest {
    #[validate(length(min = 1, max = 255))]
    pub name: String,
    #[validate(length(min = 1))]
    pub source: String,
    pub description: Option<String>,
    pub hooks: Vec<String>,
    /// Optional declarative match filter.  When set, the script only fires
    /// on requests matching all specified fields.
    #[serde(default)]
    pub match_filter: Option<ScriptMatch>,
    /// Per-script error policy.  Defaults to `stop_chain`.
    #[serde(default)]
    pub on_error: Option<ScriptErrorPolicy>,
    /// Env-var names the script may read via `${ENV:VAR}` substitution
    /// (issue #87). Deny by default.
    #[serde(default)]
    pub env_grants: Option<Vec<String>>,
    /// Secret names the script may read via `${SECRET:name}` substitution
    /// (issue #87). Deny by default.
    #[serde(default)]
    pub secret_grants: Option<Vec<String>>,
}

/// Create a new script
pub async fn create_script(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateScriptRequest>,
) -> impl IntoResponse {
    if let Err(e) = super::validation::validate(&req) {
        return e.into_response();
    }
    let mut script = Script::new(req.name, req.source);
    script.description = req.description;
    script.hooks = req.hooks;
    script.match_filter = req.match_filter;
    if let Some(on_error) = req.on_error {
        script.on_error = on_error;
    }
    if let Some(env_grants) = req.env_grants {
        script.env_grants = env_grants;
    }
    if let Some(secret_grants) = req.secret_grants {
        script.secret_grants = secret_grants;
    }
    let id = state.script_runtime.register_script(script.clone());
    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "id": id, "script": script })),
    )
        .into_response()
}

/// Update script request (partial update — only provided fields are applied).
#[derive(Debug, Deserialize)]
pub struct UpdateScriptRequest {
    pub source: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub hooks: Option<Vec<String>>,
    /// Set to `Some(None)` to clear the match filter, or `Some(Some(filter))`
    /// to update it.  Omit to leave unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_filter: Option<Option<ScriptMatch>>,
    /// Update the script priority (lower runs first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    /// Update the per-script error policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_error: Option<ScriptErrorPolicy>,
    /// Update the script's env-var substitution grants (issue #87).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_grants: Option<Vec<String>>,
    /// Update the script's secret substitution grants (issue #87).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_grants: Option<Vec<String>>,
}

/// Update a script
pub async fn update_script(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<UpdateScriptRequest>,
) -> impl IntoResponse {
    if let Some(ref source) = req.source {
        if source.trim().is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "source must not be empty" })),
            )
                .into_response();
        }
    }
    let fields = madhyamas_core::UpdateScriptFields {
        source: req.source,
        name: req.name,
        description: req.description,
        hooks: req.hooks,
        match_filter: req.match_filter,
        priority: req.priority,
        on_error: req.on_error,
        env_grants: req.env_grants,
        secret_grants: req.secret_grants,
    };
    if state.script_runtime.update_script_fields(&id, fields) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Script not found" })),
        )
            .into_response()
    }
}

/// Delete a script
pub async fn delete_script(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if state.script_runtime.remove_script(&id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Script not found" })),
        )
            .into_response()
    }
}

/// Toggle script request
#[derive(Debug, Deserialize)]
pub struct ToggleScriptRequest {
    pub enabled: bool,
}

/// Toggle a script on/off
pub async fn toggle_script(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<ToggleScriptRequest>,
) -> impl IntoResponse {
    if state.script_runtime.toggle_script(&id, req.enabled) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Script not found" })),
        )
            .into_response()
    }
}

/// Reorder script request — move a script up (run earlier) or down (run later).
#[derive(Debug, Deserialize)]
pub struct ReorderScriptRequest {
    /// `"up"` to run earlier (lower priority), `"down"` to run later.
    pub direction: String,
}

/// Reorder a script by swapping its priority with the adjacent script.
pub async fn reorder_script(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<ReorderScriptRequest>,
) -> impl IntoResponse {
    if state.script_runtime.reorder_script(&id, &req.direction) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "Script not found or cannot move in that direction"
            })),
        )
            .into_response()
    }
}

/// Match-preview request — check which scripts would fire for a given request.
#[derive(Debug, Deserialize)]
pub struct MatchPreviewRequest {
    pub method: String,
    pub url: String,
    pub host: String,
    pub path: String,
    /// Optional: filter by hook (e.g. "on_request").  If omitted, checks
    /// all hooks.
    #[serde(default)]
    pub hook: Option<String>,
}

/// Match-preview response item.
#[derive(Debug, serde::Serialize)]
pub struct MatchPreviewItem {
    pub id: String,
    pub name: String,
    pub priority: u32,
    pub enabled: bool,
    pub hooks: Vec<String>,
    pub match_filter: Option<ScriptMatch>,
}

/// Preview which scripts would match a given request, without executing them.
pub async fn match_preview_scripts(
    State(state): State<Arc<AppState>>,
    Json(req): Json<MatchPreviewRequest>,
) -> impl IntoResponse {
    let all_scripts = state.script_runtime.get_scripts();
    let mut matching: Vec<MatchPreviewItem> = all_scripts
        .into_iter()
        .filter(|s| {
            // If a hook filter is provided, only include scripts that
            // subscribe to that hook.
            if let Some(ref hook) = req.hook {
                if !s.hooks.iter().any(|h| h == hook) {
                    return false;
                }
            }
            // Check the match filter.  An empty/None filter matches all.
            if let Some(ref filter) = s.match_filter {
                if !filter.is_empty() {
                    return filter.matches(&req.method, &req.host, &req.path, &req.url);
                }
            }
            true
        })
        .map(|s| MatchPreviewItem {
            id: s.id,
            name: s.name,
            priority: s.priority,
            enabled: s.enabled,
            hooks: s.hooks,
            match_filter: s.match_filter,
        })
        .collect();
    // Sort by priority (execution order) so the caller sees the order
    // in which scripts would fire.
    matching.sort_by_key(|m| m.priority);
    Json(matching).into_response()
}

/// Get script execution traces for a specific traffic entry.  Returns all
/// script executions (across all scripts) that were recorded for the given
/// traffic entry ID, in execution order.  Each trace includes the script
/// ID, duration, success/error status, console output, and hook name.
///
/// Route: `GET /api/traffic/{id}/script-traces`
pub async fn get_traffic_script_traces(
    State(state): State<Arc<AppState>>,
    device_scope: Option<axum::Extension<crate::auth::DeviceScope>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(ref scope) = device_scope {
        match state.traffic_store.get_by_id(&id).await {
            Ok(Some(entry)) if entry.device_id.as_deref() == Some(scope.device_id.as_str()) => {}
            _ => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(serde_json::json!({ "error": "Traffic entry not found" })),
                )
                    .into_response();
            }
        }
    }
    let traces = state
        .script_runtime
        .get_executions_for_traffic_entry(&id, 200)
        .await;

    // Enrich each trace with the script name (if the script still exists).
    #[derive(serde::Serialize)]
    struct ScriptTrace {
        script_id: String,
        script_name: Option<String>,
        duration_ms: u64,
        success: bool,
        error: Option<String>,
        console: Vec<String>,
        timestamp: chrono::DateTime<chrono::Utc>,
        traffic_entry_id: Option<String>,
        hook: Option<String>,
    }

    // Redact substituted secret values from script traces (issue #87).
    let redactor = state.redactor();
    let enriched: Vec<ScriptTrace> = traces
        .into_iter()
        .map(|exec| {
            let script_name = state
                .script_runtime
                .get_script(&exec.script_id)
                .map(|s| s.name);
            let (error, mut console) = (exec.error, exec.console);
            if let Some(r) = &redactor {
                r.redact_lines(&mut console);
            }
            let error = match (&redactor, error) {
                (Some(r), Some(e)) => Some(r.redact_text(&e)),
                (_, e) => e,
            };
            ScriptTrace {
                script_id: exec.script_id,
                script_name,
                duration_ms: exec.duration_ms,
                success: exec.success,
                error,
                console,
                timestamp: exec.timestamp,
                traffic_entry_id: exec.traffic_entry_id,
                hook: exec.hook,
            }
        })
        .collect();

    Json(enriched).into_response()
}

/// Get script templates
pub async fn get_script_templates() -> impl IntoResponse {
    Json(vec![
        ScriptTemplates::log_requests(),
        ScriptTemplates::add_cors(),
        ScriptTemplates::block_domains(),
        ScriptTemplates::modify_headers(),
        ScriptTemplates::mock_api(),
        ScriptTemplates::inject_latency(),
        ScriptTemplates::rewrite_url(),
        ScriptTemplates::inject_auth_token(),
        ScriptTemplates::modify_json_response(),
        ScriptTemplates::override_status_code(),
        ScriptTemplates::cache_buster(),
        ScriptTemplates::strip_response_headers(),
        ScriptTemplates::conditional_mock(),
    ])
}

/// Get script configuration
pub async fn get_script_config(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(state.script_runtime.config())
}

/// Partial update for script configuration — only provided fields are
/// applied; the rest are left unchanged.
#[derive(Debug, Deserialize)]
pub struct UpdateScriptConfigRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_memory_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_console: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_network: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_fs: Option<bool>,
}

/// Update script configuration (partial update — only provided fields
/// are applied).
pub async fn update_script_config(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpdateScriptConfigRequest>,
) -> impl IntoResponse {
    let mut config = state.script_runtime.config();
    if let Some(v) = req.timeout_ms {
        config.timeout_ms = v;
    }
    if let Some(v) = req.max_memory_bytes {
        config.max_memory_bytes = v;
    }
    if let Some(v) = req.enable_console {
        config.enable_console = v;
    }
    if let Some(v) = req.allow_network {
        config.allow_network = v;
    }
    if let Some(v) = req.allow_fs {
        config.allow_fs = v;
    }
    state.script_runtime.set_config(config.clone());
    Json(config)
}

/// Query parameters for script history
#[derive(Debug, Deserialize)]
pub struct ScriptHistoryQuery {
    pub limit: Option<usize>,
}

/// Get execution history for a specific script
pub async fn get_script_history(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(query): Query<ScriptHistoryQuery>,
) -> impl IntoResponse {
    match state.script_runtime.get_script(&id) {
        Some(_) => {
            let history = state
                .script_runtime
                .get_script_history(&id, query.limit.unwrap_or(50))
                .await;
            let mut val = serde_json::to_value(history).unwrap_or_else(|_| serde_json::json!([]));
            if let Some(redactor) = state.redactor() {
                redactor.redact_json(&mut val);
            }
            Json(val).into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Script not found" })),
        )
            .into_response(),
    }
}

/// Get execution history for all scripts (enriched with script names).
pub async fn get_scripts_history(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ScriptHistoryQuery>,
) -> impl IntoResponse {
    let history = state.script_runtime.get_history(query.limit).await;

    // Enrich each execution with the script name (if the script still
    // exists) so the UI can display a human-readable label instead of
    // just the script ID.
    #[derive(serde::Serialize)]
    struct HistoryEntry {
        script_id: String,
        script_name: Option<String>,
        duration_ms: u64,
        success: bool,
        error: Option<String>,
        console: Vec<String>,
        timestamp: chrono::DateTime<chrono::Utc>,
        traffic_entry_id: Option<String>,
        hook: Option<String>,
    }

    let enriched: Vec<HistoryEntry> = history
        .into_iter()
        .map(|exec| {
            let script_name = state
                .script_runtime
                .get_script(&exec.script_id)
                .map(|s| s.name);
            HistoryEntry {
                script_id: exec.script_id,
                script_name,
                duration_ms: exec.duration_ms,
                success: exec.success,
                error: exec.error,
                console: exec.console,
                timestamp: exec.timestamp,
                traffic_entry_id: exec.traffic_entry_id,
                hook: exec.hook,
            }
        })
        .collect();

    Json(enriched)
}

/// Clear execution history (all scripts or a specific script)
pub async fn clear_script_history(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.script_runtime.get_script(&id) {
        Some(_) => {
            // Clear history for this specific script only (in-memory +
            // DB). Other scripts' execution history is preserved.
            state.script_runtime.clear_script_history(&id);
            StatusCode::NO_CONTENT.into_response()
        }
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Script not found" })),
        )
            .into_response(),
    }
}

/// Test script request — dry-run a script against a sample context without
/// affecting live traffic or recording history.
#[derive(Debug, Deserialize)]
pub struct TestScriptRequest {
    /// Script source code to test
    pub source: String,
    /// Hook to test (e.g. "on_request", "on_response")
    pub hook: String,
    /// Optional sample request (defaults to a simple GET /)
    #[serde(default)]
    pub request: Option<serde_json::Value>,
    /// Optional sample response (for on_response hooks)
    #[serde(default)]
    pub response: Option<serde_json::Value>,
}

/// Test (dry-run) a script against a sample context.
pub async fn test_script(
    State(state): State<Arc<AppState>>,
    Json(req): Json<TestScriptRequest>,
) -> impl IntoResponse {
    use madhyamas_core::scripting::{RequestContext, ResponseContext, ScriptContext};
    use std::str::FromStr;

    let hook = match madhyamas_core::scripting::ScriptHook::from_str(&req.hook) {
        Ok(h) => h,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": e })),
            )
                .into_response();
        }
    };

    // Build the script context from the request or defaults.
    let mut ctx = ScriptContext::new("test-req", "test-sess", hook);

    let hook_str = ctx.hook.clone();
    if let Some(req_val) = req.request {
        if let Ok(req_ctx) = serde_json::from_value::<RequestContext>(req_val) {
            ctx.request = Some(req_ctx);
        }
    } else if hook_str == "on_request" || hook_str == "on_response" {
        // Default sample request for request/response hooks.
        ctx.request = Some(RequestContext {
            method: "GET".to_string(),
            url: "https://api.example.com/v1/users?id=42".to_string(),
            host: "api.example.com".to_string(),
            path: "/v1/users".to_string(),
            headers: std::collections::HashMap::from([
                ("Accept".to_string(), "application/json".to_string()),
                ("User-Agent".to_string(), "Madhyamas-Test".to_string()),
            ]),
            body: None,
            content_type: None,
            query: std::collections::HashMap::from([("id".to_string(), "42".to_string())]),
        });
    }

    if let Some(resp_val) = req.response {
        if let Ok(resp_ctx) = serde_json::from_value::<ResponseContext>(resp_val) {
            ctx.response = Some(resp_ctx);
        }
    } else if hook_str == "on_response" {
        // Default sample response for response hooks.
        ctx.response = Some(ResponseContext {
            status_code: 200,
            status_message: Some("OK".to_string()),
            headers: std::collections::HashMap::from([(
                "Content-Type".to_string(),
                "application/json".to_string(),
            )]),
            body: Some(r#"{"status":"ok","data":[]}"#.to_string()),
            content_type: Some("application/json".to_string()),
            duration_ms: 42,
        });
    }

    let result = state.script_runtime.test_script(&req.source, &ctx);
    Json(result).into_response()
}

/// Validate script source code without executing it.
#[derive(Debug, Deserialize)]
pub struct ValidateScriptRequest {
    pub source: String,
}

/// Validate a script's source code (syntax check).
pub async fn validate_script(Json(req): Json<ValidateScriptRequest>) -> impl IntoResponse {
    match madhyamas_core::ScriptRuntime::validate(&req.source) {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "valid": true }))).into_response(),
        Err(e) => (
            StatusCode::OK,
            Json(serde_json::json!({ "valid": false, "error": e })),
        )
            .into_response(),
    }
}

// ============== Plugin Handlers ==============

/// Get all plugins
pub async fn get_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(state.plugin_manager.get_plugins())
}

/// Get a single plugin
pub async fn get_plugin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.get_plugin(&id) {
        Some(plugin) => Json(plugin).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found" })),
        )
            .into_response(),
    }
}

/// Enable a plugin
pub async fn enable_plugin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.enable_plugin(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found or dependency error" })),
        )
            .into_response(),
    }
}

/// Disable a plugin
pub async fn disable_plugin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.disable_plugin(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found" })),
        )
            .into_response(),
    }
}

/// Get plugin statistics
pub async fn get_plugin_stats(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.get_stats(&id) {
        Some(stats) => Json(stats).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found" })),
        )
            .into_response(),
    }
}

/// Reload all plugins
pub async fn reload_plugins(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match state.plugin_manager.reload_all().await {
        Ok(count) => (
            StatusCode::OK,
            Json(serde_json::json!({ "reloaded": count })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Install a plugin from a URL or registry id.
///
/// Request body: `{ "source": "url"|"registry", "url"?: "...", "id"?: "...", "checksum"?: "..." }`
pub async fn install_plugin(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let source = body.get("source").and_then(|v| v.as_str());
    let url = body.get("url").and_then(|v| v.as_str());
    let id = body.get("id").and_then(|v| v.as_str());
    let checksum = body.get("checksum").and_then(|v| v.as_str());

    let install_source = match source {
        Some("url") => {
            let url = match url {
                Some(u) => u.to_string(),
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "missing 'url' field" })),
                    )
                        .into_response();
                }
            };
            madhyamas_core::plugin::InstallSource::Url {
                url,
                checksum: checksum.map(str::to_string),
            }
        }
        Some("registry") => {
            let id = match id {
                Some(i) => i.to_string(),
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({ "error": "missing 'id' field" })),
                    )
                        .into_response();
                }
            };
            // Resolve registry id to a URL + checksum without holding the lock across I/O.
            let _ = ensure_registry_fresh(&state, false).await;
            let registry_entry = {
                let mut registry = state.plugin_registry.lock().await;
                registry.get(&id).await
            };
            match registry_entry {
                Ok(Some(entry)) if !entry.download_url.is_empty() => {
                    madhyamas_core::plugin::InstallSource::Url {
                        url: entry.download_url.clone(),
                        checksum: Some(entry.checksum.clone()),
                    }
                }
                _ => {
                    return (
                        StatusCode::NOT_FOUND,
                        Json(serde_json::json!({ "error": format!("registry entry '{}' not found or has no download URL", id) })),
                    )
                        .into_response();
                }
            }
        }
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "missing or invalid 'source' field (expected 'url' or 'registry')" })),
            )
                .into_response();
        }
    };

    match state
        .plugin_manager
        .install_plugin(&install_source, checksum)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Uninstall a plugin.
pub async fn uninstall_plugin(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.uninstall_plugin(&id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Get a plugin's current settings.
pub async fn get_plugin_settings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.get_settings(&id) {
        Some(settings) => Json(settings).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found" })),
        )
            .into_response(),
    }
}

/// Update a plugin's settings.
pub async fn update_plugin_settings(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(settings): Json<HashMap<String, serde_json::Value>>,
) -> impl IntoResponse {
    if state.plugin_manager.update_settings(&id, settings).await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found" })),
        )
            .into_response()
    }
}

/// Get a plugin's settings schema (for UI generation).
pub async fn get_plugin_settings_schema(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.get_settings_schema(&id) {
        Some(schema) => Json(schema).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found or has no settings schema" })),
        )
            .into_response(),
    }
}

/// Get a plugin's declarative UI panels.
pub async fn get_plugin_panels(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.plugin_manager.get_plugin(&id) {
        Some(plugin) => Json(plugin.manifest.panels).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Plugin not found" })),
        )
            .into_response(),
    }
}

/// Get a plugin's recent invocation logs.
pub async fn get_plugin_logs(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let limit = params
        .get("limit")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(50);
    let mut logs = state.plugin_manager.get_invocations(&id, limit).await;
    // Redact substituted secret values from plugin logs (issue #87).
    if let Some(redactor) = state.redactor() {
        for log in logs.iter_mut() {
            redactor.redact_lines(&mut log.logs);
            if let Some(err) = &log.error {
                log.error = Some(redactor.redact_text(err));
            }
        }
    }
    Json(logs).into_response()
}

/// Refresh the plugin registry without holding the mutex across network I/O.
///
/// Concurrent read-only endpoints (e.g. `GET /api/plugins/registry/config`)
/// stay responsive even when GitHub is slow or unreachable.
async fn ensure_registry_fresh(state: &AppState, force: bool) -> madhyamas_core::Result<()> {
    let catalog_url = {
        let registry = state.plugin_registry.lock().await;
        if !force && registry.cache_valid() {
            return Ok(());
        }
        registry.catalog_url().to_string()
    };

    let (remote_entries, fetch_err) = if !catalog_url.is_empty() {
        match madhyamas_core::plugin::PluginRegistry::fetch_remote_entries(&catalog_url).await {
            Ok(entries) => (entries, None),
            Err(e) => {
                tracing::warn!(
                    "Remote registry fetch failed (using local entries only): {}",
                    e
                );
                (Vec::new(), Some(e))
            }
        }
    } else {
        (Vec::new(), None)
    };

    let mut registry = state.plugin_registry.lock().await;
    if registry.catalog_url() == catalog_url {
        registry.apply_refresh(remote_entries)?;
    }
    if force {
        if let Some(e) = fetch_err {
            return Err(e);
        }
    }
    Ok(())
}

/// List all registry entries (refreshes cache if stale).
pub async fn list_registry(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    if let Err(e) = ensure_registry_fresh(&state, false).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    let mut registry = state.plugin_registry.lock().await;
    match registry.list().await {
        Ok(entries) => Json(entries).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Search the registry.
pub async fn search_registry(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let query = params.get("q").cloned().unwrap_or_default();
    if let Err(e) = ensure_registry_fresh(&state, false).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    let mut registry = state.plugin_registry.lock().await;
    match registry.search(&query).await {
        Ok(results) => Json(results).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Get a single registry entry by id.
pub async fn get_registry_entry(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = ensure_registry_fresh(&state, false).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response();
    }
    let mut registry = state.plugin_registry.lock().await;
    match registry.get(&id).await {
        Ok(Some(entry)) => Json(entry).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Registry entry not found" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Get the current registry configuration (repo, catalog URL).
pub async fn get_registry_config(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let registry = state.plugin_registry.lock().await;
    Json(serde_json::json!({
        "repo": registry.repo(),
        "catalog_url": registry.catalog_url(),
        "entry_count": registry.len(),
    }))
}

/// Update the registry repo (e.g. "owner/repo" or "owner/repo@branch").
pub async fn set_registry_config(
    State(state): State<Arc<AppState>>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let repo = body.get("repo").and_then(|v| v.as_str());
    let Some(repo) = repo else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "missing 'repo' field" })),
        )
            .into_response();
    };

    {
        let mut registry = state.plugin_registry.lock().await;
        registry.set_repo(repo.to_string());
    }
    // Force a refresh with the new repo outside the lock.
    let refresh_result = ensure_registry_fresh(&state, true).await;
    let registry = state.plugin_registry.lock().await;
    if let Err(e) = refresh_result {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("registry set but refresh failed: {}", e),
                "repo": registry.repo(),
                "catalog_url": registry.catalog_url(),
            })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "repo": registry.repo(),
            "catalog_url": registry.catalog_url(),
            "entry_count": registry.len(),
        })),
    )
        .into_response()
}

/// Force-refresh the registry cache.
pub async fn refresh_registry(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let result = ensure_registry_fresh(&state, true).await;
    let registry = state.plugin_registry.lock().await;
    match result {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "refreshed": true,
                "entry_count": registry.len(),
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// List available plugin templates.
pub async fn list_plugin_templates() -> impl IntoResponse {
    use madhyamas_core::PluginTemplates;
    let templates: Vec<serde_json::Value> = PluginTemplates::all()
        .into_iter()
        .map(|t| {
            serde_json::json!({
                "id": t.id.as_str(),
                "name": t.name,
                "description": t.description,
                "hooks": t.hooks,
            })
        })
        .collect();
    Json(templates).into_response()
}

/// Scaffold a new plugin project from a template.
pub async fn scaffold_plugin(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
    use madhyamas_core::{PluginTemplates, TemplateId};
    let template = body.get("template").and_then(|v| v.as_str());
    let name = body.get("name").and_then(|v| v.as_str());
    let output = body.get("output").and_then(|v| v.as_str()).unwrap_or(".");

    let (template_id, name, output_dir) = match (template, name) {
        (Some(t), Some(n)) => match TemplateId::from_id(t) {
            Some(id) => {
                let valid_name = !n.is_empty()
                    && n.len() <= 64
                    && n.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
                if !valid_name {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": "invalid plugin name (use 1-64 ASCII letters, digits, '-' or '_')"
                        })),
                    )
                        .into_response();
                }
                let out_path = std::path::PathBuf::from(output);
                if output.contains('\0')
                    || out_path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": "invalid output directory (must not contain '..' or null bytes)"
                        })),
                    )
                        .into_response();
                }
                (id, n.to_string(), out_path)
            }
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({ "error": format!("unknown template: {}", t) })),
                )
                    .into_response();
            }
        },
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "missing 'template' or 'name' field" })),
            )
                .into_response();
        }
    };

    match PluginTemplates::scaffold(&template_id, &name, &output_dir) {
        Ok(()) => {
            let plugin_dir = output_dir.join(&name);
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "scaffolded": true,
                    "path": plugin_dir.to_string_lossy(),
                    "template": template_id.as_str(),
                    "name": name,
                })),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}
