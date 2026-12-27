//! Shared HTTP request/response processing pipeline.
//!
//! This module contains the common logic used by both the plain HTTP and
//! HTTPS (TLS) proxy paths. The [`Pipeline`] struct borrows the various
//! managers and stores from [`crate::proxy::ProxyEngine`] and provides a
//! single [`Pipeline::process_request`] entry point that handles:
//!
//! - Rewrite rules
//! - Script and plugin hooks
//! - gRPC traffic detection and recording
//! - Mock responses
//! - Request/response breakpoints
//! - Traffic recording and broadcasting
//! - Upstream forwarding via `reqwest`
//!
//! The engine module remains responsible for connection management (TCP
//! accept, TLS handshake, WebSocket upgrade detection) and delegates the
//! per-request processing to this pipeline.

use crate::config::ProxyConfig;
use crate::extension::{ExtensionContext, ExtensionManager, ExtensionRequest, ExtensionResponse};
#[cfg(feature = "grpc")]
use crate::grpc::{is_grpc_content_type, is_grpc_path, parse_frame, GrpcDirection, GrpcManager};
use crate::intercept::{
    BlockListManager, BreakpointDecision, BreakpointManager, InterceptAction, InterceptHandler,
    MockManager, RewriteManager, ThrottleManager,
};
use crate::performance::{MemoryManager, MemoryPressure, MetricsCollector};
#[cfg(feature = "plugins")]
use crate::plugin::{PluginContext, PluginHook, PluginManager};
use crate::proxy::attribution::AttributionContext;
use crate::proxy::timed_client::{ConnectionTimingSnapshot, TimedHttpClient};
#[cfg(feature = "scripting")]
use crate::scripting::{ScriptContext, ScriptHook, ScriptRuntime};
use crate::storage::TrafficStoreBackend;
use crate::traffic::{RequestData, ResponseData, TrafficEntry};
use crate::Error;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;
use tracing::Instrument;
use tracing::{debug, info, warn};

/// Outcome of processing a single request through the pipeline.
///
/// The caller (engine) uses this to decide whether to continue a keep-alive
/// loop or return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOutcome {
    /// The request was forwarded to the upstream server and the response was
    /// fully processed (stored, hooks run, etc.).
    Forwarded,
    /// A response was sent directly to the client without contacting the
    /// upstream server (e.g. a mock or breakpoint "respond" decision).
    Responded,
    /// The request was aborted by a breakpoint decision.
    Aborted,
}

enum UpstreamResponse {
    Hyper(hyper::Response<hyper::body::Incoming>),
    Reqwest(reqwest::Response),
}

impl UpstreamResponse {
    fn status(&self) -> http::StatusCode {
        match self {
            Self::Hyper(r) => r.status(),
            Self::Reqwest(r) => r.status(),
        }
    }

    fn headers(&self) -> &http::HeaderMap {
        match self {
            Self::Hyper(r) => r.headers(),
            Self::Reqwest(r) => r.headers(),
        }
    }

    async fn next_chunk(&mut self) -> crate::Result<Option<bytes::Bytes>> {
        match self {
            Self::Hyper(r) => {
                use http_body_util::BodyExt;
                loop {
                    match r.frame().await {
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data() {
                                return Ok(Some(data));
                            }
                            // Skip trailer frames and continue reading body data.
                        }
                        Some(Err(e)) => {
                            return Err(Error::Proxy(format!(
                                "Failed to read upstream stream chunk: {e}"
                            )));
                        }
                        None => return Ok(None),
                    }
                }
            }
            Self::Reqwest(r) => r
                .chunk()
                .await
                .map_err(|e| Error::Proxy(format!("Failed to read upstream stream chunk: {e}"))),
        }
    }

    async fn collect_bytes(mut self) -> crate::Result<bytes::Bytes> {
        const MAX_UPSTREAM_BODY_BYTES: usize = 128 * 1024 * 1024;
        let mut out = bytes::BytesMut::new();
        while let Some(chunk) = self.next_chunk().await? {
            if out.len().saturating_add(chunk.len()) > MAX_UPSTREAM_BODY_BYTES {
                return Err(Error::Proxy(format!(
                    "Upstream response body exceeds {} byte limit",
                    MAX_UPSTREAM_BODY_BYTES
                )));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out.freeze())
    }
}

/// Shared request/response processing pipeline.
///
/// Borrows the relevant managers and stores from the proxy engine for the
/// duration of processing one or more requests on a connection.
pub struct Pipeline<'a> {
    config: ProxyConfig,
    /// Shared, pooled HTTP client for upstream forwarding (used when upstream
    /// proxy chaining is enabled or no timed client is attached).
    http_client: reqwest::Client,
    /// Optional instrumented HTTP/1.1 + HTTP/2 client capturing real DNS, TCP,
    /// TLS, request-send, and TTFB timings for direct upstream connections.
    timed_client: Option<Arc<TimedHttpClient>>,
    traffic_store: &'a (dyn TrafficStoreBackend + Send + Sync),
    traffic_tx: &'a broadcast::Sender<TrafficEntry>,
    mock_manager: Option<&'a Arc<MockManager>>,
    rewrite_manager: Option<&'a Arc<RewriteManager>>,
    breakpoint_manager: Option<&'a Arc<BreakpointManager>>,
    throttle_manager: Option<&'a Arc<ThrottleManager>>,
    block_list_manager: Option<&'a Arc<BlockListManager>>,
    #[cfg(feature = "grpc")]
    grpc_manager: Option<&'a Arc<GrpcManager>>,
    #[cfg(feature = "scripting")]
    script_runtime: Option<&'a Arc<ScriptRuntime>>,
    #[cfg(feature = "plugins")]
    plugin_manager: Option<&'a Arc<PluginManager>>,
    /// Unified extension manager (wraps scripting + plugins)
    extension_manager: Option<&'a Arc<ExtensionManager>>,
    /// Optional metrics collector for request/response counters and latency.
    metrics_collector: Option<&'a Arc<MetricsCollector>>,
    /// Optional memory manager for tracking traffic memory pressure.
    memory_manager: Option<&'a Arc<MemoryManager>>,
    /// Attribution metadata (client address, listener, device slot) for
    /// the connection being processed (issue #103). Stamped onto every
    /// traffic entry the pipeline constructs. Defaults to an unknown
    /// origin when the pipeline is built outside a proxied connection
    /// (e.g. tests).
    attribution: AttributionContext,
}

/// Walk HTTP/1.1 chunked framing boundaries strictly to determine whether a
/// complete chunked message (terminating `0[;ext]\r\n` + optional trailers +
/// `\r\n`) has been received. Never scans payload bytes for `0\r\n\r\n`.
fn chunked_body_complete(data: &[u8]) -> crate::Result<bool> {
    let mut pos = 0;
    loop {
        if pos >= data.len() {
            return Ok(false);
        }
        let Some(rel_end) = data[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Ok(false);
        };
        let line_end = pos + rel_end;
        let size_line = std::str::from_utf8(&data[pos..line_end])
            .map_err(|_| Error::Proxy("Invalid UTF-8 in chunk size line".into()))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| Error::Proxy(format!("Invalid chunk size '{}'", size_hex)))?;
        pos = line_end + 2;

        if chunk_size == 0 {
            // Optional trailer fields terminated by an empty line `\r\n`.
            if data[pos..].starts_with(b"\r\n") {
                return Ok(true);
            }
            return Ok(data[pos..].windows(4).any(|w| w == b"\r\n\r\n"));
        }

        let after_data = pos
            .checked_add(chunk_size)
            .and_then(|end| end.checked_add(2))
            .ok_or_else(|| Error::Proxy("Chunk size overflow".into()))?;
        if after_data > data.len() {
            return Ok(false);
        }
        if &data[after_data - 2..after_data] != b"\r\n" {
            return Err(Error::Proxy("Missing CRLF after chunk payload".into()));
        }
        pos = after_data;
    }
}

impl<'a> Pipeline<'a> {
    /// Create a new pipeline from the shared engine state.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: ProxyConfig,
        http_client: reqwest::Client,
        traffic_store: &'a (dyn TrafficStoreBackend + Send + Sync),
        traffic_tx: &'a broadcast::Sender<TrafficEntry>,
        mock_manager: Option<&'a Arc<MockManager>>,
        rewrite_manager: Option<&'a Arc<RewriteManager>>,
        breakpoint_manager: Option<&'a Arc<BreakpointManager>>,
        throttle_manager: Option<&'a Arc<ThrottleManager>>,
        block_list_manager: Option<&'a Arc<BlockListManager>>,
        #[cfg(feature = "grpc")] grpc_manager: Option<&'a Arc<GrpcManager>>,
        #[cfg(feature = "scripting")] script_runtime: Option<&'a Arc<ScriptRuntime>>,
        #[cfg(feature = "plugins")] plugin_manager: Option<&'a Arc<PluginManager>>,
        extension_manager: Option<&'a Arc<ExtensionManager>>,
        metrics_collector: Option<&'a Arc<MetricsCollector>>,
        memory_manager: Option<&'a Arc<MemoryManager>>,
    ) -> Self {
        Self {
            config,
            http_client,
            timed_client: None,
            traffic_store,
            traffic_tx,
            mock_manager,
            rewrite_manager,
            breakpoint_manager,
            throttle_manager,
            block_list_manager,
            #[cfg(feature = "grpc")]
            grpc_manager,
            #[cfg(feature = "scripting")]
            script_runtime,
            #[cfg(feature = "plugins")]
            plugin_manager,
            extension_manager,
            metrics_collector,
            memory_manager,
            attribution: AttributionContext::default(),
        }
    }

    /// Attach the connection's attribution context (issue #103).
    ///
    /// Called by the engine with the context built at accept time; every
    /// traffic entry constructed by this pipeline is stamped with it
    /// (currently the `client_addr`; the `device_id` slot is populated by
    /// later credential-onboarding issues).
    pub fn with_attribution(mut self, attribution: AttributionContext) -> Self {
        self.attribution = attribution;
        self
    }

    /// Attach an instrumented direct upstream client for real DNS/TCP/TLS
    /// phase timing measurements.
    pub fn with_timed_client(mut self, timed_client: Option<Arc<TimedHttpClient>>) -> Self {
        self.timed_client = timed_client;
        self
    }

    /// Record a response in the metrics collector (if attached). Accounts for
    /// both header and body bytes plus the request/response latency.
    fn record_response_metrics(&self, response: &ResponseData, duration: std::time::Duration) {
        if let Some(metrics) = self.metrics_collector {
            let body_bytes = response.body.as_ref().map(|b| b.len() as u64).unwrap_or(0);
            let header_bytes: u64 = response
                .headers
                .iter()
                .map(|(k, v)| (k.len() + v.len() + 4) as u64)
                .sum();
            metrics.record_response(body_bytes + header_bytes, duration);
        }
    }

    /// Check whether any enabled script would fire for the given request
    /// on the specified hook.  Used to set the `script_intercepted` flag
    /// on traffic entries.
    #[cfg(feature = "scripting")]
    fn scripts_would_run(&self, hook: &str, request_data: &RequestData) -> bool {
        if let Some(script_runtime) = self.script_runtime {
            let scripts = script_runtime.get_scripts_for_hook(hook);
            let method_str = request_data.method.to_string();
            for script in &scripts {
                if let Some(ref filter) = script.match_filter {
                    if !filter.is_empty()
                        && !filter.matches(
                            &method_str,
                            request_data.host.as_str(),
                            request_data.path.as_str(),
                            request_data.url.as_str(),
                        )
                    {
                        continue;
                    }
                }
                return true;
            }
        }
        false
    }

    /// Check if a request should be excluded from traffic capture.
    /// Excludes Madhyamas's own API requests to prevent feedback loops without
    /// falsely excluding external hosts that happen to use the same port.
    pub fn should_exclude_from_capture(&self, request: &RequestData) -> bool {
        let api_port = self.config.api_port;

        // Check Host header against both local/self host AND api_port.
        if let Some(host_hdr) = request.headers.get("Host").or(request.headers.get("host")) {
            let (host, port) = crate::proxy::engine::parse_authority(host_hdr, 80);
            if port == api_port
                && crate::proxy::engine::is_local_or_self_host(
                    host,
                    &self.config.host,
                    self.config.public_ip.as_deref(),
                )
            {
                return true;
            }
        }

        // Also check the parsed URL authority directly.
        if let Ok(parsed) = url::Url::parse(&request.url) {
            if let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default()) {
                if port == api_port
                    && crate::proxy::engine::is_local_or_self_host(
                        host,
                        &self.config.host,
                        self.config.public_ip.as_deref(),
                    )
                {
                    return true;
                }
            }
        }

        false
    }

    /// Return all attached intercept handlers sorted by priority (ascending).
    ///
    /// This gives a uniform `Vec<Arc<dyn InterceptHandler>>` view of the
    /// mock, breakpoint, rewrite, and throttle managers. New interceptors
    /// that implement [`InterceptHandler`] can be added here without
    /// touching the pipeline's request/response loops.
    pub fn handlers(&self) -> Vec<Arc<dyn InterceptHandler>> {
        let mut handlers: Vec<Arc<dyn InterceptHandler>> = Vec::new();
        if let Some(m) = self.block_list_manager {
            handlers.push(m.clone() as Arc<dyn InterceptHandler>);
        }
        if let Some(m) = self.rewrite_manager {
            handlers.push(m.clone() as Arc<dyn InterceptHandler>);
        }
        if let Some(m) = self.mock_manager {
            handlers.push(m.clone() as Arc<dyn InterceptHandler>);
        }
        if let Some(m) = self.breakpoint_manager {
            handlers.push(m.clone() as Arc<dyn InterceptHandler>);
        }
        if let Some(m) = self.throttle_manager {
            handlers.push(m.clone() as Arc<dyn InterceptHandler>);
        }
        handlers.sort_by_key(|h| h.priority());
        handlers
    }

    /// Ship a short-circuit response to the client.
    ///
    /// This centralizes the "store request → store response → broadcast →
    /// write to client → record metrics" sequence that was previously
    /// duplicated in the mock-match and breakpoint-respond branches of
    /// [`process_request`](Self::process_request).
    ///
    /// Returns `Ok(RequestOutcome::Responded)` on success.
    async fn short_circuit_response<W>(
        &self,
        request_data: &RequestData,
        response: &ResponseData,
        client_stream: &mut W,
        log_tag: &str,
        corr: &crate::debug_log::LogCorrelation<'_>,
        script_intercepted: bool,
    ) -> crate::Result<RequestOutcome>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let device_id = self.attribution.device_id.clone();
        let session_id = self
            .traffic_store
            .session_for_device(
                device_id.as_deref(),
                self.attribution.device_name.as_deref(),
            )
            .await;
        let mut entry = TrafficEntry::new(&session_id, request_data.clone());
        entry.id = corr.request_id.to_string();
        entry.script_intercepted = script_intercepted;
        entry.client_addr = self.attribution.client_addr_string();
        entry.device_id = device_id;
        self.traffic_store.store_request(&entry).await?;
        self.traffic_store
            .store_response(&entry.id, response)
            .await?;
        let _ = self.traffic_tx.send(entry);

        let is_head = request_data.method == crate::traffic::HttpMethod::Head;
        let response_bytes = self.build_response_bytes_for_method(response, is_head);
        client_stream.write_all(&response_bytes).await?;

        self.record_response_metrics(
            response,
            std::time::Duration::from_millis(response.duration_ms),
        );

        crate::debug_log::log_response(
            &self.config.debug_logging,
            self.config.max_body_size,
            request_data,
            response,
            log_tag,
            corr,
        );

        info!(
            "{} {} -> {} ({})",
            request_data.method, request_data.url, response.status_code, log_tag
        );
        Ok(RequestOutcome::Responded)
    }

    /// Process a single request through the full pipeline.
    ///
    /// This applies rewrite rules, runs hooks, checks for mocks and
    /// breakpoints, forwards to the upstream server (if not short-circuited),
    /// records traffic, and writes the response to `client_stream`.
    ///
    /// The caller is responsible for parsing the request and reading the full
    /// request body before calling this method.
    pub async fn process_request<W>(
        &self,
        request_data: &mut RequestData,
        client_stream: &mut W,
    ) -> crate::Result<RequestOutcome>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        // Fallback correlation: a standalone request without a known
        // connection gets its own connection id.
        let connection_id = uuid::Uuid::new_v4().to_string();
        self.process_request_with_conn(request_data, client_stream, &connection_id)
            .await
    }

    /// Process a single request with explicit connection correlation.
    ///
    /// All `tracing` events emitted while processing this request run
    /// inside a `proxy_request` span carrying `request_id` and
    /// `connection_id`, so every log line for the request is correlated
    /// automatically (in addition to the explicit fields on the
    /// `madhyamas::debug_log` events).
    pub async fn process_request_with_conn<W>(
        &self,
        request_data: &mut RequestData,
        client_stream: &mut W,
        connection_id: &str,
    ) -> crate::Result<RequestOutcome>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let span = tracing::info_span!(
            "proxy_request",
            request_id = tracing::field::Empty,
            connection_id = %connection_id
        );
        self.process_request_inner(request_data, client_stream, connection_id)
            .instrument(span)
            .await
    }

    /// Request-processing implementation, always run inside the
    /// `proxy_request` span created by [`Self::process_request_with_conn`].
    async fn process_request_inner<W>(
        &self,
        request_data: &mut RequestData,
        client_stream: &mut W,
        connection_id: &str,
    ) -> crate::Result<RequestOutcome>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        // Stable per-request id, generated before any branch so every
        // debug-log event (including block-list short-circuits) correlates.
        let prep_start = std::time::Instant::now();
        let request_id = uuid::Uuid::new_v4().to_string();
        tracing::Span::current().record("request_id", &request_id);
        let corr = crate::debug_log::LogCorrelation {
            request_id: &request_id,
            connection_id,
            rule_hit: None,
        };

        // Record the incoming request in metrics (bytes = headers + body).
        if let Some(metrics) = self.metrics_collector {
            let body_bytes = request_data
                .body
                .as_ref()
                .map(|b| b.len() as u64)
                .unwrap_or(0);
            // Approximate header size for accounting.
            let header_bytes: u64 = request_data
                .headers
                .iter()
                .map(|(k, v)| (k.len() + v.len() + 4) as u64)
                .sum();
            metrics.record_request(body_bytes + header_bytes);
        }

        // Emit a proxied-traffic debug event (target `madhyamas::debug_log`)
        // when debug logging is enabled in the runtime config. This is the
        // proxy's own diagnostic logging, distinct from traffic capture.
        crate::debug_log::log_request(
            &self.config.debug_logging,
            self.config.max_body_size,
            request_data,
            &corr,
        );

        // Enforce memory limits: if the memory manager reports pressure,
        // log a warning so operators know traffic retention is constrained.
        // (Actual pruning of stored traffic is delegated to the store's own
        // max_requests limit; the memory manager tracks aggregate pressure.)
        if let Some(memory) = self.memory_manager {
            match memory.check_memory() {
                MemoryPressure::Cleanup { target_bytes } => {
                    warn!(
                        "Memory pressure: cleanup recommended (target {} bytes) for {}",
                        target_bytes, request_data.url
                    );
                }
                MemoryPressure::Pressure => {
                    debug!("Memory pressure elevated for {}", request_data.url);
                }
                MemoryPressure::Normal => {}
            }
        }

        // Check block list (priority 5 — before rewrites, mocks, breakpoints).
        // A blocked request is short-circuited immediately without forwarding
        // upstream or running any other intercept handlers. Device-scoped
        // entries block only the matching device's requests (issue #109).
        if let Some(block_list_manager) = self.block_list_manager {
            let action = block_list_manager
                .evaluate(request_data, self.attribution.device_id.as_deref())
                .await;
            if let InterceptAction::Respond(response) = action {
                debug!(
                    "Request blocked by block list: {} for {}",
                    request_data.host, request_data.url
                );
                if let Some(metrics) = self.metrics_collector {
                    metrics.record_mock_hit();
                }
                return self
                    .short_circuit_response(
                        request_data,
                        &response,
                        client_stream,
                        "blocked",
                        &corr,
                        false,
                    )
                    .await;
            }
        }

        // Generate the session ID early so script executions can be linked
        // to the traffic entry that will be created later.  Also check
        // whether any scripts would fire on this request so we can set the
        // `script_intercepted` flag.  Issue #105: device-attributed
        // connections resolve to the device's per-device session here (and
        // in short-circuit paths), so the script context and the stored
        // entry agree on the session.
        let device_id = self.attribution.device_id.clone();
        let session_id = self
            .traffic_store
            .session_for_device(
                device_id.as_deref(),
                self.attribution.device_name.as_deref(),
            )
            .await;
        #[cfg(feature = "scripting")]
        let script_intercepted = self.scripts_would_run("on_request", request_data)
            || self.scripts_would_run("on_response", request_data);
        #[cfg(not(feature = "scripting"))]
        let script_intercepted = false;

        // Apply rewrite rules to request
        if let Some(rewrite_manager) = self.rewrite_manager {
            rewrite_manager.rewrite_request(request_data, self.attribution.device_id.as_deref());
        }

        // Run script and plugin request hooks
        #[cfg(any(feature = "scripting", feature = "plugins"))]
        {
            let hook_ctx = self.run_request_hooks(request_data, &request_id, &session_id);
            if let Some(ctx) = hook_ctx {
                // Apply request modifications (headers, body, etc.) back to
                // the live request data so downstream pipeline stages
                // (mocks, forwarding, etc.) see the modified values.
                if let Some(ref ext_req) = ctx.request {
                    let prev_headers = std::mem::take(&mut request_data.headers);
                    crate::traffic::sync_raw_headers_from_map(
                        &prev_headers,
                        &mut request_data.raw_headers,
                        &ext_req.headers,
                    );
                    request_data.method = ext_req.method.as_str().into();
                    request_data.url = ext_req.url.clone();
                    request_data.host = ext_req.host.clone();
                    request_data.path = ext_req.path.clone();
                    request_data.headers = ext_req.headers.clone();
                    if let Some(ref body) = ext_req.body {
                        request_data.body = Some(body.clone());
                    }
                    request_data.content_type = ext_req.content_type.clone();
                }

                // If a script short-circuited (returned { continue: false,
                // response: {...} }), send the custom response to the client
                // instead of forwarding upstream.
                if let Some(ref ext_resp) = ctx.response {
                    debug!(
                        "Script short-circuit response: {} {} -> {}",
                        request_data.method, request_data.url, ext_resp.status_code
                    );
                    let response = ResponseData {
                        status_code: ext_resp.status_code,
                        status_message: ext_resp.status_message.clone(),
                        headers: ext_resp.headers.clone(),
                        raw_headers: Vec::new(),
                        body: ext_resp.body.clone(),
                        content_type: ext_resp
                            .content_type
                            .clone()
                            .or_else(|| ext_resp.headers.get("Content-Type").cloned()),
                        duration_ms: 0,
                        http_version: request_data.http_version.clone(),
                        timing: None,
                    };
                    if let Some(metrics) = self.metrics_collector {
                        metrics.record_mock_hit();
                    }
                    return self
                        .short_circuit_response(
                            request_data,
                            &response,
                            client_stream,
                            "script",
                            &corr,
                            true,
                        )
                        .await;
                }
            }
        }

        // Detect and record gRPC traffic
        #[cfg(feature = "grpc")]
        let grpc_stream = self.detect_and_record_grpc_request(request_data);

        // Check for mock response
        if let Some(mock_manager) = self.mock_manager {
            if let Some(mock) =
                mock_manager.find_matching_mock(request_data, self.attribution.device_id.as_deref())
            {
                debug!("Mock matched: {} for {}", mock.name, request_data.url);

                if let Some(metrics) = self.metrics_collector {
                    metrics.record_mock_hit();
                }

                if let Some(throttle_manager) = self.throttle_manager {
                    throttle_manager
                        .apply_latency(self.attribution.device_id.as_deref())
                        .await;
                }

                let mut response = self.build_mock_response(&mock.response()).await;
                // Mocks are protocol-agnostic; inherit the downstream HTTP
                // version from the request so the traffic list shows the
                // correct protocol label.
                response.http_version = request_data.http_version.clone();

                let mock_corr = crate::debug_log::LogCorrelation {
                    request_id: corr.request_id,
                    connection_id: corr.connection_id,
                    rule_hit: Some(mock.name.as_str()),
                };
                return self
                    .short_circuit_response(
                        request_data,
                        &response,
                        client_stream,
                        "mocked",
                        &mock_corr,
                        script_intercepted,
                    )
                    .await;
            }
        }

        // Check for breakpoint on request. A device-scoped rule pauses only
        // the bound device's matching request; other devices flow through
        // (issue #109).
        if let Some(breakpoint_manager) = self.breakpoint_manager {
            if let Some(rule) = breakpoint_manager
                .check_request(request_data, self.attribution.device_id.as_deref())
            {
                debug!("Breakpoint hit: {} for {}", rule.name, request_data.url);

                if let Some(metrics) = self.metrics_collector {
                    metrics.record_breakpoint_hit();
                }

                let entry_id = request_id.clone();

                let decision = breakpoint_manager
                    .pause_and_wait(
                        entry_id,
                        crate::intercept::InterceptDirection::Request,
                        request_data.clone(),
                        None,
                        rule.id.clone(),
                    )
                    .await;

                match decision {
                    BreakpointDecision::Abort => {
                        warn!("Request aborted by breakpoint: {}", request_data.url);
                        return Ok(RequestOutcome::Aborted);
                    }
                    BreakpointDecision::Continue => {}
                    BreakpointDecision::Modify { modifications } => {
                        BreakpointManager::apply_request_modifications(
                            request_data,
                            &modifications,
                        );
                    }
                    BreakpointDecision::Respond {
                        status_code,
                        headers,
                        body,
                    } => {
                        let response = ResponseData {
                            status_code,
                            status_message: None,
                            headers,
                            raw_headers: Vec::new(),
                            body: body.map(|b| b.into_bytes()),
                            content_type: Some("application/json".to_string()),
                            duration_ms: 0,
                            http_version: request_data.http_version.clone(),
                            timing: None,
                        };

                        return self
                            .short_circuit_response(
                                request_data,
                                &response,
                                client_stream,
                                "breakpoint response",
                                &corr,
                                script_intercepted,
                            )
                            .await;
                    }
                }
            }
        }

        // Request-side pipeline preparation (block list, rewrites, request
        // scripts/plugins, mock and breakpoint checks).
        let prep_ms = prep_start.elapsed().as_millis() as u64;

        // Skip storing Madhyamas's own API requests to prevent feedback loops
        let should_capture = !self.should_exclude_from_capture(request_data);

        // Store the request (if not excluded)
        let mut entry = TrafficEntry::new(&session_id, request_data.clone());
        entry.id = request_id.clone();
        entry.script_intercepted = script_intercepted;
        entry.client_addr = self.attribution.client_addr_string();
        entry.device_id = device_id;
        if should_capture {
            self.traffic_store.store_request(&entry).await?;
            // Broadcast to WebSocket clients
            let _ = self.traffic_tx.send(entry.clone());
        }

        // Apply throttle latency if enabled
        let throttle_ms = if let Some(throttle_manager) = self.throttle_manager {
            let throttle_start = std::time::Instant::now();
            throttle_manager
                .apply_latency(self.attribution.device_id.as_deref())
                .await;
            throttle_start.elapsed().as_millis() as u64
        } else {
            0
        };

        // Forward to upstream server (streaming SSE/NDJSON responses through
        // live instead of buffering the entire body until timeout).
        let start = std::time::Instant::now();

        let (upstream_resp, conn_timing) = match self.send_upstream_request(request_data).await {
            Ok(r) => r,
            Err(e) => {
                let waiting_ms = start.elapsed().as_millis() as u64;
                warn!("Failed to forward request to {}: {}", request_data.url, e);
                if let Some(metrics) = self.metrics_collector {
                    metrics.record_error();
                }
                let error_detail = format!(
                    "Proxy error forwarding request to upstream server.\n\n\
                     Request: {} {}\n\
                     Error: {}\n\n\
                     Request headers:\n{}",
                    request_data.method,
                    request_data.url,
                    e,
                    request_data
                        .headers
                        .iter()
                        .map(|(k, v)| format!("  {}: {}", k, v))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                let error_response = ResponseData {
                    status_code: 502,
                    status_message: Some("Bad Gateway".to_string()),
                    headers: std::collections::HashMap::new(),
                    raw_headers: Vec::new(),
                    body: Some(error_detail.into_bytes()),
                    content_type: Some("text/plain".to_string()),
                    duration_ms: waiting_ms,
                    http_version: request_data.http_version.clone(),
                    timing: Some(Box::new(crate::traffic::ResponseTiming {
                        prep_ms,
                        throttle_ms,
                        dns_ms: None,
                        tcp_ms: None,
                        tls_ms: None,
                        request_sent_ms: None,
                        waiting_ms,
                        download_ms: 0,
                        processing_ms: 0,
                        conn_reused: false,
                        stream_duration_ms: None,
                        streaming: false,
                    })),
                };
                if should_capture {
                    self.traffic_store
                        .store_response(&entry.id, &error_response)
                        .await?;
                    crate::debug_log::log_response(
                        &self.config.debug_logging,
                        self.config.max_body_size,
                        request_data,
                        &error_response,
                        "error",
                        &corr,
                    );
                }
                if let Err(write_err) = self
                    .write_response_to_client(&error_response, client_stream)
                    .await
                {
                    debug!("Failed to write 502 response to client: {}", write_err);
                    return Ok(RequestOutcome::Aborted);
                }
                return Ok(RequestOutcome::Forwarded);
            }
        };
        let waiting_ms = conn_timing.waiting_ms;
        let ttfb_total_ms = start.elapsed().as_millis() as u64;

        let resp_content_type = upstream_resp
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok());

        if Self::is_streaming_content_type(resp_content_type) {
            return self
                .stream_upstream_response(
                    upstream_resp,
                    request_data,
                    &entry.id,
                    should_capture,
                    start,
                    prep_ms,
                    throttle_ms,
                    ttfb_total_ms,
                    conn_timing,
                    client_stream,
                    &corr,
                )
                .await;
        }

        match self
            .read_upstream_response(upstream_resp, request_data.http_version.clone())
            .await
        {
            Ok((mut response, download_ms)) => {
                let duration_ms = start.elapsed().as_millis() as u64;
                response.duration_ms = duration_ms;
                let processing_start = std::time::Instant::now();

                // Apply rewrite rules to response
                if let Some(rewrite_manager) = self.rewrite_manager {
                    rewrite_manager.rewrite_response(
                        request_data,
                        &mut response,
                        self.attribution.device_id.as_deref(),
                    );
                }

                // Run script and plugin response hooks.
                // Decompress the body into a scratch copy so JS scripts and
                // WASM plugins can `JSON.parse(response.body)` on gzip/deflate/
                // brotli/zstd responses; only overwrite the wire body (and
                // drop `Content-Encoding`) if a hook actually modifies it.
                #[cfg(any(feature = "scripting", feature = "plugins"))]
                {
                    let encoding = response
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
                        .map(|(_, v)| v.to_ascii_lowercase());
                    let decoded_response =
                        if let (Some(ref enc), Some(ref body)) = (&encoding, &response.body) {
                            let mut scratch_headers = std::collections::HashMap::new();
                            let decoded_body = Pipeline::decompress_body(
                                Some(enc.as_str()),
                                body.clone(),
                                &mut scratch_headers,
                            )
                            .unwrap_or_else(|| body.clone());
                            let mut cloned = response.clone();
                            cloned.body = Some(decoded_body);
                            Some(cloned)
                        } else {
                            None
                        };
                    let hook_ctx = {
                        let hook_input = decoded_response.as_ref().unwrap_or(&response);
                        self.run_response_hooks(request_data, hook_input, &request_id, &session_id)
                    };
                    if let Some(ctx) = hook_ctx {
                        if let Some(ref ext_resp) = ctx.response {
                            let input_body = decoded_response
                                .as_ref()
                                .map(|r| r.body.as_deref())
                                .unwrap_or(response.body.as_deref());
                            let body_changed = ext_resp.body.as_deref() != input_body;
                            let prev_headers = std::mem::take(&mut response.headers);
                            crate::traffic::sync_raw_headers_from_map(
                                &prev_headers,
                                &mut response.raw_headers,
                                &ext_resp.headers,
                            );
                            response.status_code = ext_resp.status_code;
                            response.headers = ext_resp.headers.clone();
                            if body_changed {
                                response.body = ext_resp.body.clone();
                                if encoding.is_some() {
                                    response
                                        .headers
                                        .retain(|k, _| !k.eq_ignore_ascii_case("content-encoding"));
                                    response.raw_headers.retain(|(k, _)| {
                                        !k.eq_ignore_ascii_case("content-encoding")
                                    });
                                }
                                response
                                    .headers
                                    .retain(|k, _| !k.eq_ignore_ascii_case("content-length"));
                                response
                                    .raw_headers
                                    .retain(|(k, _)| !k.eq_ignore_ascii_case("content-length"));
                            }
                            response.content_type = ext_resp
                                .content_type
                                .clone()
                                .or_else(|| response.headers.get("Content-Type").cloned());
                            if let Some(ref msg) = ext_resp.status_message {
                                response.status_message = Some(msg.clone());
                            }
                        }
                    }
                }

                // Record gRPC response frames
                #[cfg(feature = "grpc")]
                self.record_grpc_response(request_data, &response, grpc_stream.as_ref());

                // Check for breakpoint on response
                if let Some(breakpoint_manager) = self.breakpoint_manager {
                    if let Some(rule) = breakpoint_manager.check_response(
                        request_data,
                        &response,
                        self.attribution.device_id.as_deref(),
                    ) {
                        debug!(
                            "Breakpoint hit on response: {} for {}",
                            rule.name, request_data.url
                        );

                        if let Some(metrics) = self.metrics_collector {
                            metrics.record_breakpoint_hit();
                        }

                        let decision = breakpoint_manager
                            .pause_and_wait(
                                entry.id.clone(),
                                crate::intercept::InterceptDirection::Response,
                                request_data.clone(),
                                Some(response.clone()),
                                rule.id.clone(),
                            )
                            .await;

                        match decision {
                            BreakpointDecision::Abort => {
                                warn!("Response aborted by breakpoint: {}", request_data.url);
                                return Ok(RequestOutcome::Aborted);
                            }
                            BreakpointDecision::Continue => {}
                            BreakpointDecision::Modify { modifications } => {
                                BreakpointManager::apply_response_modifications(
                                    &mut response,
                                    &modifications,
                                );
                            }
                            BreakpointDecision::Respond { .. } => {
                                // Already have the response, just continue
                            }
                        }
                    }
                }

                let processing_ms = processing_start.elapsed().as_millis() as u64;
                response.timing = Some(Box::new(crate::traffic::ResponseTiming {
                    prep_ms,
                    throttle_ms,
                    dns_ms: conn_timing.dns_ms,
                    tcp_ms: conn_timing.tcp_ms,
                    tls_ms: conn_timing.tls_ms,
                    request_sent_ms: Some(conn_timing.request_sent_ms),
                    waiting_ms,
                    download_ms,
                    processing_ms,
                    conn_reused: conn_timing.conn_reused,
                    stream_duration_ms: None,
                    streaming: false,
                }));

                // Store the response (if not excluded)
                if should_capture {
                    self.traffic_store
                        .store_response(&entry.id, &response)
                        .await?;
                }

                // Record as mock if recording is enabled
                if let Some(mock_manager) = self.mock_manager {
                    if mock_manager.is_recording() {
                        mock_manager.record_from_traffic(
                            request_data,
                            response.status_code,
                            response.headers.clone(),
                            response.body.clone(),
                        );
                        debug!("Recorded mock for: {}", request_data.url);
                    }
                }

                // Write the (possibly modified) response to the client.
                // This is done AFTER all intercept hooks (scripts, rewrites,
                // breakpoints) have run so that response modifications are
                // visible to the client.
                let is_head = request_data.method == crate::traffic::HttpMethod::Head;
                if let Err(e) = self
                    .write_response_to_client_for_method(&response, client_stream, is_head)
                    .await
                {
                    warn!("Failed to write response to client: {}", e);
                    return Ok(RequestOutcome::Aborted);
                }

                info!(
                    "{} {} -> {} ({}ms)",
                    request_data.method, request_data.url, response.status_code, duration_ms
                );

                crate::debug_log::log_response(
                    &self.config.debug_logging,
                    self.config.max_body_size,
                    request_data,
                    &response,
                    "upstream",
                    &corr,
                );

                // Record the response in metrics (bytes + latency).
                self.record_response_metrics(
                    &response,
                    std::time::Duration::from_millis(duration_ms),
                );
            }
            Err(e) => {
                warn!("Failed to forward request to {}: {}", request_data.url, e);
                // Record the error in metrics.
                if let Some(metrics) = self.metrics_collector {
                    metrics.record_error();
                }
                // Build a 502 Bad Gateway response so both the traffic store
                // (never stuck in "pending") and the client (never hanging on
                // HTTP/1.1 keep-alive) receive the failure immediately.
                let error_detail = format!(
                    "Proxy error forwarding request to upstream server.\n\n\
                     Request: {} {}\n\
                     Error: {}\n\n\
                     Request headers:\n{}",
                    request_data.method,
                    request_data.url,
                    e,
                    request_data
                        .headers
                        .iter()
                        .map(|(k, v)| format!("  {}: {}", k, v))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                let total_ms = start.elapsed().as_millis() as u64;
                let error_response = ResponseData {
                    status_code: 502,
                    status_message: Some("Bad Gateway".to_string()),
                    headers: std::collections::HashMap::new(),
                    raw_headers: Vec::new(),
                    body: Some(error_detail.into_bytes()),
                    content_type: Some("text/plain".to_string()),
                    duration_ms: total_ms,
                    http_version: request_data.http_version.clone(),
                    timing: Some(Box::new(crate::traffic::ResponseTiming {
                        prep_ms,
                        throttle_ms,
                        dns_ms: conn_timing.dns_ms,
                        tcp_ms: conn_timing.tcp_ms,
                        tls_ms: conn_timing.tls_ms,
                        request_sent_ms: Some(conn_timing.request_sent_ms),
                        waiting_ms,
                        download_ms: total_ms.saturating_sub(ttfb_total_ms),
                        processing_ms: 0,
                        conn_reused: conn_timing.conn_reused,
                        stream_duration_ms: None,
                        streaming: false,
                    })),
                };
                if should_capture {
                    self.traffic_store
                        .store_response(&entry.id, &error_response)
                        .await?;
                    crate::debug_log::log_response(
                        &self.config.debug_logging,
                        self.config.max_body_size,
                        request_data,
                        &error_response,
                        "error",
                        &corr,
                    );
                }
                if let Err(write_err) = self
                    .write_response_to_client(&error_response, client_stream)
                    .await
                {
                    debug!("Failed to write 502 response to client: {}", write_err);
                    return Ok(RequestOutcome::Aborted);
                }
            }
        }

        Ok(RequestOutcome::Forwarded)
    }

    /// Build a full origin URL preserving scheme and non-default port.
    ///
    /// Handles IPv4, hostnames, and bracketed IPv6 literals, and avoids
    /// duplicating the port when `host` already includes one.
    pub fn format_origin_url(scheme: &str, host: &str, port: u16, path: &str) -> String {
        let is_default_port =
            (scheme == "https" && port == 443) || (scheme == "http" && port == 80);
        let has_port = if host.starts_with('[') {
            host.rsplit_once("]:").is_some()
        } else {
            host.contains(':')
        };
        let authority = if !has_port && !is_default_port {
            format!("{host}:{port}")
        } else {
            host.to_string()
        };
        format!("{scheme}://{authority}{path}")
    }

    /// Parse HTTP request from bytes
    pub fn parse_http_request(
        &self,
        data: &[u8],
        host: &str,
        port: u16,
        is_tls: bool,
    ) -> crate::Result<RequestData> {
        let request_str = String::from_utf8_lossy(data);
        let mut lines = request_str.lines();

        // Parse request line
        let request_line = lines.next().unwrap_or("");
        let parts: Vec<&str> = request_line.split_whitespace().collect();

        if parts.len() < 3 {
            return Err(Error::Proxy("Invalid request line".into()));
        }

        let method = parts[0];
        let path = parts[1];

        // Parse headers with strict framing validation (RFC 9112 §6.1 / §6.3)
        // to reject request-smuggling ambiguities.
        let mut raw_pairs: Vec<(String, String)> = Vec::new();
        let mut content_length: Option<usize> = None;
        let mut content_type = None;
        let mut has_transfer_encoding = false;
        let mut is_chunked = false;

        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_string();
                let value = value.trim().to_string();

                if key.eq_ignore_ascii_case("content-length") {
                    let parsed: usize = value.parse().map_err(|_| {
                        Error::Proxy(format!("Invalid Content-Length header: '{}'", value))
                    })?;
                    if let Some(prev) = content_length {
                        if prev != parsed {
                            return Err(Error::Proxy(
                                "Conflicting duplicate Content-Length headers".into(),
                            ));
                        }
                    }
                    content_length = Some(parsed);
                } else if key.eq_ignore_ascii_case("transfer-encoding") {
                    has_transfer_encoding = true;
                    if value
                        .split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
                    {
                        is_chunked = true;
                    }
                } else if key.eq_ignore_ascii_case("content-type") {
                    content_type = Some(value.clone());
                }

                raw_pairs.push((key, value));
            }
        }
        let (headers, raw_headers) = crate::traffic::build_headers_and_raw(raw_pairs);

        if has_transfer_encoding && content_length.is_some() {
            return Err(Error::Proxy(
                "Rejecting request with both Transfer-Encoding and Content-Length".into(),
            ));
        }

        let content_length = content_length.unwrap_or(0);

        // Find where headers end and body begins
        let header_end = data
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4);

        // Extract body if present
        let body = if content_length > 0 {
            // Content-Length based body: only take up to content_length bytes
            // (the initial read may contain less than the full body, or may
            // contain pipelined request data beyond the body)
            if let Some(start) = header_end {
                let available = data.len().saturating_sub(start);
                let take = available.min(content_length);
                Some(data[start..start + take].to_vec())
            } else {
                None
            }
        } else if is_chunked {
            // Chunked transfer encoding: extract raw chunked data after headers.
            // The body may be incomplete in the initial read; the caller will
            // read more data and decode the chunks.
            header_end.map(|start| data[start..].to_vec())
        } else {
            None
        };

        // In HTTP proxy mode, path contains full URL - use it directly
        let (url, actual_path) = if path.starts_with("http://") || path.starts_with("https://") {
            // path is already a full URL, extract just the path component
            if let Ok(uri) = path.parse::<hyper::Uri>() {
                let uri_path = uri
                    .path_and_query()
                    .map(|p| p.to_string())
                    .unwrap_or("/".to_string());
                (path.to_string(), uri_path)
            } else {
                (path.to_string(), path.to_string())
            }
        } else {
            // path is just a path component — preserve TLS scheme and any
            // non-default port (e.g. HTTPS CONNECT to host:4318).
            let scheme = if is_tls || port == 443 {
                "https"
            } else {
                "http"
            };
            (
                Self::format_origin_url(scheme, host, port, path),
                path.to_string(),
            )
        };

        Ok(RequestData {
            method: method.into(),
            url,
            host: host.to_string(),
            path: actual_path,
            headers,
            raw_headers,
            body,
            content_type,
            http_version: Some("HTTP/1.1".to_string()),
        })
    }

    /// Read the full request body from the client, handling both
    /// Content-Length and chunked transfer encoding. The initial body
    /// bytes (from the first read) are supplemented with additional
    /// reads as needed.
    pub async fn read_full_request_body<R: AsyncReadExt + Unpin>(
        &self,
        reader: &mut R,
        body: Option<Vec<u8>>,
        headers: &std::collections::HashMap<String, String>,
    ) -> crate::Result<Option<Vec<u8>>> {
        const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024 * 1024;

        // Check for chunked transfer encoding (comma-separated token match).
        let is_chunked = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding")
                && v.split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
        });

        if is_chunked {
            // Walk real chunk boundaries (never scan raw payload bytes for
            // `0\r\n\r\n` or `\r\n0`) and cap total buffered bytes.
            let mut raw = body.unwrap_or_default();

            while !chunked_body_complete(&raw)? {
                if raw.len() >= MAX_REQUEST_BODY_BYTES {
                    return Err(Error::Proxy(format!(
                        "Chunked request body exceeds {} byte limit",
                        MAX_REQUEST_BODY_BYTES
                    )));
                }
                let mut chunk = vec![0u8; 65536];
                match tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    reader.read(&mut chunk),
                )
                .await
                {
                    Ok(Ok(0)) => break, // client closed
                    Ok(Ok(n)) => {
                        if raw.len().saturating_add(n) > MAX_REQUEST_BODY_BYTES {
                            return Err(Error::Proxy(format!(
                                "Chunked request body exceeds {} byte limit",
                                MAX_REQUEST_BODY_BYTES
                            )));
                        }
                        raw.extend_from_slice(&chunk[..n]);
                    }
                    Ok(Err(e)) => {
                        return Err(Error::Proxy(format!(
                            "Failed to read chunked request body: {}",
                            e
                        )))
                    }
                    Err(_) => {
                        return Err(Error::Proxy(
                            "Timed out reading chunked request body".into(),
                        ))
                    }
                }
            }

            // Decode chunked encoding into raw body bytes
            let decoded = Self::decode_chunked(&raw);
            Ok(Some(decoded))
        } else {
            // Content-Length based: read until we have the full body (bounded).
            let content_length = match headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            {
                Some((_, v)) => v
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| Error::Proxy(format!("Invalid Content-Length header: '{}'", v)))?,
                None => 0,
            };

            if content_length > MAX_REQUEST_BODY_BYTES {
                return Err(Error::Proxy(format!(
                    "Request Content-Length {} exceeds {} byte limit",
                    content_length, MAX_REQUEST_BODY_BYTES
                )));
            }

            if content_length == 0 {
                return Ok(body);
            }

            let mut buf = body.unwrap_or_default();

            // Read more in bounded chunks (never allocate the full declared
            // Content-Length upfront, which enables instant OOM DoS).
            const MAX_READ_CHUNK: usize = 64 * 1024;
            while buf.len() < content_length {
                let remaining = content_length - buf.len();
                let mut chunk = vec![0u8; remaining.min(MAX_READ_CHUNK)];
                match tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    reader.read(&mut chunk),
                )
                .await
                {
                    Ok(Ok(0)) => break, // client closed
                    Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
                    Ok(Err(e)) => {
                        return Err(Error::Proxy(format!("Failed to read request body: {}", e)))
                    }
                    Err(_) => return Err(Error::Proxy("Timed out reading request body".into())),
                }
            }

            // Truncate to content_length in case we over-read (pipelined requests)
            buf.truncate(content_length);
            Ok(Some(buf))
        }
    }

    /// Forward a request to the upstream server using `reqwest`.
    ///
    /// This replaces the previous manual TCP+TLS+HTTP/1.1 parsing and provides:
    /// - HTTP/2 support (via ALPN negotiation)
    /// - Chunked transfer encoding
    /// - gzip/deflate/brotli decompression (handled by reqwest)
    /// - Connection pooling / keep-alive
    /// - Proper header handling (case-insensitive, duplicate headers)
    ///
    /// Forward the request to the upstream server via the pooled reqwest
    /// client and return the response **without** writing it to the client
    /// stream.
    ///
    /// The caller is responsible for writing the (possibly modified by
    /// script/rewrite hooks) response to `client_stream` after all
    /// intercept hooks have run.  This ensures that response modifications
    /// made by `on_response` scripts are visible to the client.
    /// Returns true for long-lived streaming content types (SSE, NDJSON,
    /// multipart push streams) that must be relayed incrementally instead of
    /// buffered into memory until EOF.
    fn is_streaming_content_type(content_type: Option<&str>) -> bool {
        let Some(ct) = content_type else {
            return false;
        };
        let lower = ct.to_ascii_lowercase();
        lower.contains("text/event-stream")
            || lower.contains("application/x-ndjson")
            || lower.contains("multipart/x-mixed-replace")
    }

    /// Stream an upstream response (e.g. Server-Sent Events) directly to the
    /// client using HTTP/1.1 chunked encoding, flushing every chunk immediately.
    /// Records status + headers right away so the UI never stays on `PENDING`.
    #[allow(clippy::too_many_arguments)]
    async fn stream_upstream_response<W: AsyncWriteExt + Unpin>(
        &self,
        mut response: UpstreamResponse,
        request_data: &RequestData,
        entry_id: &str,
        should_capture: bool,
        start: std::time::Instant,
        prep_ms: u64,
        throttle_ms: u64,
        ttfb_ms: u64,
        conn_timing: ConnectionTimingSnapshot,
        client_stream: &mut W,
        corr: &crate::debug_log::LogCorrelation<'_>,
    ) -> crate::Result<RequestOutcome> {
        let status_code = response.status().as_u16();
        let status_reason = response.status().canonical_reason().unwrap_or("OK");
        let (response_headers, response_raw_headers) =
            Self::extract_response_headers(response.headers());
        let content_type = response_headers
            .get("content-type")
            .or_else(|| response_headers.get("Content-Type"))
            .cloned();

        // Write headers immediately with chunked transfer encoding so the
        // client receives the stream without buffering.
        let mut head = format!("HTTP/1.1 {} {}\r\n", status_code, status_reason);
        let pairs = crate::traffic::header_pairs(&response_headers, &response_raw_headers);
        for (k, v) in &pairs {
            head.push_str(&format!("{}: {}\r\n", k, v));
        }
        head.push_str("Transfer-Encoding: chunked\r\n");
        head.push_str("Connection: close\r\n\r\n");

        if let Err(e) = client_stream.write_all(head.as_bytes()).await {
            debug!("Failed to write streaming response headers: {}", e);
            return Ok(RequestOutcome::Aborted);
        }
        if let Err(e) = client_stream.flush().await {
            debug!("Failed to flush streaming response headers: {}", e);
            return Ok(RequestOutcome::Aborted);
        }

        // Persist initial status/headers immediately so the traffic entry
        // shows `200` (not `PENDING`) while the stream remains open.
        if should_capture {
            let initial_response = ResponseData {
                status_code,
                status_message: Some(status_reason.to_string()),
                headers: response_headers.clone(),
                raw_headers: response_raw_headers.clone(),
                body: None,
                content_type: content_type.clone(),
                duration_ms: ttfb_ms,
                http_version: request_data.http_version.clone(),
                timing: Some(Box::new(crate::traffic::ResponseTiming {
                    prep_ms,
                    throttle_ms,
                    dns_ms: conn_timing.dns_ms,
                    tcp_ms: conn_timing.tcp_ms,
                    tls_ms: conn_timing.tls_ms,
                    request_sent_ms: Some(conn_timing.request_sent_ms),
                    waiting_ms: conn_timing.waiting_ms,
                    download_ms: 0,
                    processing_ms: 0,
                    conn_reused: conn_timing.conn_reused,
                    stream_duration_ms: None,
                    streaming: true,
                })),
            };
            let _ = self
                .traffic_store
                .store_response(entry_id, &initial_response)
                .await;
        }

        info!(
            "{} {} -> {} (streaming, {}ms TTFB)",
            request_data.method, request_data.url, status_code, ttfb_ms
        );

        let max_capture = self.config.max_body_size.min(256 * 1024);
        let mut captured = Vec::new();
        let mut truncated = false;

        loop {
            match response.next_chunk().await {
                Ok(Some(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    if captured.len() < max_capture {
                        let remaining = max_capture - captured.len();
                        let take = remaining.min(chunk.len());
                        captured.extend_from_slice(&chunk[..take]);
                        if take < chunk.len() {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }

                    let frame_head = format!("{:x}\r\n", chunk.len());
                    if client_stream
                        .write_all(frame_head.as_bytes())
                        .await
                        .is_err()
                        || client_stream.write_all(&chunk).await.is_err()
                        || client_stream.write_all(b"\r\n").await.is_err()
                        || client_stream.flush().await.is_err()
                    {
                        debug!("Streaming client closed for {}", request_data.url);
                        break;
                    }
                }
                Ok(None) => {
                    let _ = client_stream.write_all(b"0\r\n\r\n").await;
                    let _ = client_stream.flush().await;
                    break;
                }
                Err(e) => {
                    debug!("Upstream stream ended for {}: {}", request_data.url, e);
                    break;
                }
            }
        }

        let total_ms = start.elapsed().as_millis() as u64;
        if truncated {
            captured.extend_from_slice(b"\n...[stream preview truncated]");
        }
        let captured_len = captured.len();
        // Keep `duration_ms` as TTFB so the UI Time column and latency metrics
        // reflect proxy/upstream response latency, not how long the SSE stream
        // stayed open waiting for push events.
        let final_response = ResponseData {
            status_code,
            status_message: Some(status_reason.to_string()),
            headers: response_headers,
            raw_headers: Vec::new(),
            body: if captured.is_empty() {
                None
            } else {
                Some(captured)
            },
            content_type,
            duration_ms: ttfb_ms,
            http_version: request_data.http_version.clone(),
            timing: Some(Box::new(crate::traffic::ResponseTiming {
                prep_ms,
                throttle_ms,
                dns_ms: conn_timing.dns_ms,
                tcp_ms: conn_timing.tcp_ms,
                tls_ms: conn_timing.tls_ms,
                request_sent_ms: Some(conn_timing.request_sent_ms),
                waiting_ms: conn_timing.waiting_ms,
                download_ms: 0,
                processing_ms: 0,
                conn_reused: conn_timing.conn_reused,
                stream_duration_ms: Some(total_ms),
                streaming: true,
            })),
        };
        if should_capture {
            let _ = self
                .traffic_store
                .store_response(entry_id, &final_response)
                .await;
            crate::debug_log::log_response(
                &self.config.debug_logging,
                self.config.max_body_size,
                request_data,
                &final_response,
                "upstream-stream",
                corr,
            );
        }
        self.record_response_metrics(&final_response, std::time::Duration::from_millis(ttfb_ms));
        info!(
            "{} {} stream closed after {}ms (TTFB {}ms, captured {} bytes{})",
            request_data.method,
            request_data.url,
            total_ms,
            ttfb_ms,
            captured_len,
            if truncated { ", truncated" } else { "" }
        );

        // Connection: close was sent for the chunked stream.
        Ok(RequestOutcome::Aborted)
    }

    /// Copy non-hop-by-hop response headers from a header map, preserving
    /// duplicate header lines (e.g. multiple `Set-Cookie`, `Vary`, `Link`).
    fn extract_response_headers(
        raw_headers: &reqwest::header::HeaderMap,
    ) -> (
        std::collections::HashMap<String, String>,
        Vec<(String, String)>,
    ) {
        let mut pairs = Vec::with_capacity(raw_headers.len());
        for (name, value) in raw_headers {
            let name_lower = name.as_str().to_lowercase();
            if !matches!(
                name_lower.as_str(),
                "transfer-encoding" | "content-length" | "connection" | "keep-alive"
            ) {
                pairs.push((
                    name.as_str().to_string(),
                    value.to_str().unwrap_or("").to_string(),
                ));
            }
        }
        crate::traffic::build_headers_and_raw(pairs)
    }

    /// Send an upstream request and wait for the response headers (120s timeout).
    ///
    /// Uses [`TimedHttpClient`] when available (direct upstream connections) to
    /// capture real DNS, TCP, TLS, request-send, and TTFB timings. Falls back to
    /// `reqwest::Client` when upstream proxy chaining is enabled.
    async fn send_upstream_request(
        &self,
        request_data: &RequestData,
    ) -> crate::Result<(UpstreamResponse, ConnectionTimingSnapshot)> {
        let is_hop_by_hop_or_host = |key: &str, value: &str| {
            let lower = key.to_ascii_lowercase();
            if lower == "te" {
                // Preserve `TE: trailers` (required by strict gRPC / HTTP/2).
                return !value.trim().eq_ignore_ascii_case("trailers");
            }
            matches!(
                lower.as_str(),
                "connection"
                    | "keep-alive"
                    | "transfer-encoding"
                    | "upgrade"
                    | "content-length"
                    | "proxy-connection"
                    | "proxy-authenticate"
                    | "proxy-authorization"
                    | "trailers"
                    | "host" // client sets Host / :authority from URI
            )
        };

        let use_upstream_proxy = self.config.upstream_proxy_active()
            && !self.config.should_bypass_upstream(&request_data.host);
        if !use_upstream_proxy {
            if let Some(ref timed_client) = self.timed_client {
                let method = http::Method::from_bytes(request_data.method.to_string().as_bytes())
                    .map_err(|e| Error::Proxy(format!("Invalid HTTP method: {}", e)))?;
                let uri: http::Uri = request_data.url.parse().map_err(|e| {
                    Error::Proxy(format!(
                        "Invalid upstream URL '{}': {}",
                        request_data.url, e
                    ))
                })?;

                let mut builder = http::Request::builder().method(method).uri(uri);
                for (key, value) in &request_data.header_pairs() {
                    if !is_hop_by_hop_or_host(key, value) {
                        if let (Ok(name), Ok(val)) = (
                            http::header::HeaderName::from_bytes(key.as_bytes()),
                            http::header::HeaderValue::from_str(value),
                        ) {
                            builder = builder.header(name, val);
                        }
                    }
                }

                let body_bytes = request_data
                    .body
                    .as_ref()
                    .map(|b| bytes::Bytes::copy_from_slice(b))
                    .unwrap_or_default();
                let req = builder.body(body_bytes).map_err(|e| {
                    Error::Proxy(format!("Failed to build upstream request: {}", e))
                })?;

                let (resp, timing) = timed_client.send(req).await.inspect_err(|e| {
                    tracing::error!("Upstream request to {} failed: {}", request_data.url, e);
                })?;
                return Ok((UpstreamResponse::Hyper(resp), timing));
            }
        }

        // Fallback path (upstream proxy chaining or uninstrumented tests).
        let client = &self.http_client;
        let method = reqwest::Method::from_bytes(request_data.method.to_string().as_bytes())
            .map_err(|e| Error::Proxy(format!("Invalid HTTP method: {}", e)))?;
        let mut req_builder = client.request(method, &request_data.url);

        for (key, value) in &request_data.header_pairs() {
            if !is_hop_by_hop_or_host(key, value) {
                if let (Ok(name), Ok(val)) = (
                    reqwest::header::HeaderName::from_bytes(key.as_bytes()),
                    reqwest::header::HeaderValue::from_str(value),
                ) {
                    req_builder = req_builder.header(name, val);
                }
            }
        }

        if let Some(body) = &request_data.body {
            req_builder = req_builder.body(body.clone());
        }

        let send_start = std::time::Instant::now();
        match tokio::time::timeout(std::time::Duration::from_secs(120), req_builder.send()).await {
            Ok(Ok(r)) => {
                let waiting_ms = send_start.elapsed().as_millis() as u64;
                let timing = ConnectionTimingSnapshot {
                    dns_ms: None,
                    tcp_ms: None,
                    tls_ms: None,
                    conn_reused: false,
                    request_sent_ms: 0,
                    waiting_ms,
                };
                Ok((UpstreamResponse::Reqwest(r), timing))
            }
            Ok(Err(e)) => {
                tracing::error!("Upstream request to {} failed: {:?}", request_data.url, e);
                Err(Error::Proxy(format!("Upstream request failed: {}", e)))
            }
            Err(_) => {
                tracing::error!(
                    "Upstream request to {} timed out waiting for headers",
                    request_data.url
                );
                Err(Error::Proxy("Upstream request timed out".into()))
            }
        }
    }

    /// Buffer a non-streaming upstream response body with a 120s timeout.
    /// Returns the buffered response and the body download duration in ms.
    async fn read_upstream_response(
        &self,
        response: UpstreamResponse,
        http_version: Option<String>,
    ) -> crate::Result<(ResponseData, u64)> {
        let status_code = response.status().as_u16();
        let (response_headers, response_raw_headers) =
            Self::extract_response_headers(response.headers());
        let content_type = response_headers
            .get("content-type")
            .or_else(|| response_headers.get("Content-Type"))
            .cloned();

        let download_start = std::time::Instant::now();
        let body_bytes = match tokio::time::timeout(
            std::time::Duration::from_secs(120),
            response.collect_bytes(),
        )
        .await
        {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                return Err(e);
            }
            Err(_) => {
                return Err(Error::Proxy("Timed out reading response body".into()));
            }
        };
        let download_ms = download_start.elapsed().as_millis() as u64;

        let body = if body_bytes.is_empty() {
            None
        } else {
            Some(body_bytes.to_vec())
        };

        Ok((
            ResponseData {
                status_code,
                status_message: None,
                headers: response_headers,
                raw_headers: response_raw_headers,
                body,
                content_type,
                duration_ms: 0, // Set by caller
                // The response is delivered to the client over the same protocol
                // the request arrived on, so mirror the downstream HTTP version.
                http_version,
                timing: None, // Set by caller
            },
            download_ms,
        ))
    }

    pub async fn fetch_upstream_response(
        &self,
        request_data: &RequestData,
    ) -> crate::Result<ResponseData> {
        let (response, _) = self.send_upstream_request(request_data).await?;
        let (resp, _) = self
            .read_upstream_response(response, request_data.http_version.clone())
            .await?;
        Ok(resp)
    }

    /// Write a [`ResponseData`] to the client stream as HTTP/1.1.
    ///
    /// This is called **after** all intercept hooks (scripts, rewrites,
    /// breakpoints) have had a chance to modify the response, ensuring
    /// that script `on_response` modifications are visible to the client.
    pub async fn write_response_to_client<W>(
        &self,
        response: &ResponseData,
        client_stream: &mut W,
    ) -> crate::Result<()>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        self.write_response_to_client_for_method(response, client_stream, false)
            .await
    }

    pub async fn write_response_to_client_for_method<W>(
        &self,
        response: &ResponseData,
        client_stream: &mut W,
        is_head: bool,
    ) -> crate::Result<()>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let response_bytes = self.build_response_bytes_for_method(response, is_head);
        client_stream
            .write_all(&response_bytes)
            .await
            .map_err(|e| Error::Proxy(format!("Failed to write response to client: {}", e)))?;
        client_stream
            .flush()
            .await
            .map_err(|e| Error::Proxy(format!("Failed to flush response to client: {}", e)))?;
        Ok(())
    }

    /// Build a mock response from mock configuration
    pub async fn build_mock_response(
        &self,
        mock_response: &crate::intercept::MockResponse,
    ) -> ResponseData {
        // Apply delay if specified
        if let Some(delay_ms) = mock_response.delay_ms {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }

        ResponseData {
            status_code: mock_response.status_code,
            status_message: None,
            headers: mock_response.headers.clone(),
            raw_headers: Vec::new(),
            body: mock_response.body_bytes(),
            content_type: mock_response.headers.get("Content-Type").cloned(),
            duration_ms: mock_response.delay_ms.unwrap_or(0),
            // Inherit the downstream protocol version from the request at the
            // call site (mocks are protocol-agnostic).
            http_version: None,
            timing: None,
        }
    }

    /// Build HTTP response bytes from ResponseData
    pub fn build_response_bytes(&self, response: &ResponseData) -> Vec<u8> {
        self.build_response_bytes_for_method(response, false)
    }

    /// Build HTTP response bytes from ResponseData, respecting `HEAD` requests
    /// (never emit a body or a fabricated `Content-Length: 0` for `HEAD`).
    pub fn build_response_bytes_for_method(
        &self,
        response: &ResponseData,
        is_head: bool,
    ) -> Vec<u8> {
        let reason = response
            .status_message
            .as_deref()
            .or_else(|| {
                http::StatusCode::from_u16(response.status_code)
                    .ok()
                    .and_then(|s| s.canonical_reason())
            })
            .unwrap_or("OK");
        let mut bytes = format!("HTTP/1.1 {} {}\r\n", response.status_code, reason).into_bytes();

        // Add headers (skip any pre-existing Content-Length so we never emit
        // duplicate framing headers when mocks/scripts override the body).
        // For HEAD responses, preserve any upstream Content-Length header.
        for (key, value) in &response.header_pairs() {
            if is_head || !key.eq_ignore_ascii_case("content-length") {
                bytes.extend(format!("{}: {}\r\n", key, value).as_bytes());
            }
        }

        // RFC 9112 §6.3: always emit Content-Length (including `Content-Length: 0`
        // for empty-body responses like CORS `OPTIONS 200 OK`) except for status
        // codes that forbid a message body (1xx, 204, 304) and HEAD responses.
        let forbids_body = is_head
            || (100..200).contains(&response.status_code)
            || matches!(response.status_code, 204 | 304);
        if !forbids_body {
            let len = response.body.as_ref().map_or(0, |b| b.len());
            bytes.extend(format!("Content-Length: {}\r\n", len).as_bytes());
        }

        bytes.extend(b"\r\n");

        // Add body
        if !forbids_body {
            if let Some(ref body) = response.body {
                bytes.extend(body);
            }
        }

        bytes
    }

    /// Build HTTP request bytes (used for WebSocket upstream connections)
    #[allow(dead_code)]
    pub fn build_http_request(&self, request_data: &RequestData) -> Vec<u8> {
        let mut request = format!("{} {} HTTP/1.1\r\n", request_data.method, request_data.path);

        for (key, value) in &request_data.header_pairs() {
            // Skip hop-by-hop headers and content-length (we recompute it
            // from the actual body to avoid mismatches when the body has
            // been modified by rewrites/breakpoints or decoded from chunked)
            if !matches!(
                key.to_lowercase().as_str(),
                "connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "content-length"
            ) {
                request.push_str(&format!("{}: {}\r\n", key, value));
            }
        }

        // Add Content-Length based on the actual body length
        if let Some(ref body) = request_data.body {
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }

        request.push_str("Connection: close\r\n");
        request.push_str("\r\n");

        let mut bytes = request.into_bytes();

        if let Some(ref body) = request_data.body {
            bytes.extend(body);
        }

        bytes
    }

    /// Parse HTTP response from raw bytes (kept for WebSocket upstream parsing)
    #[allow(dead_code)]
    pub fn parse_http_response(&self, data: &[u8]) -> crate::Result<ResponseData> {
        let response_str = String::from_utf8_lossy(data);
        let mut lines = response_str.lines();

        // Parse status line
        let status_line = lines.next().unwrap_or("");
        let parts: Vec<&str> = status_line.split_whitespace().collect();

        if parts.len() < 2 {
            return Err(Error::Proxy("Invalid response line".into()));
        }

        let status_code: u16 = parts[1].parse().unwrap_or(0);
        let status_message = parts.get(2).map(|s| s.to_string());

        // Parse headers
        let mut raw_pairs: Vec<(String, String)> = Vec::new();
        let mut content_type = None;
        let mut is_chunked = false;
        let mut content_length: Option<usize> = None;

        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_string();
                let value = value.trim().to_string();

                if key.eq_ignore_ascii_case("content-type") {
                    content_type = Some(value.clone());
                } else if key.eq_ignore_ascii_case("transfer-encoding") {
                    if value.eq_ignore_ascii_case("chunked") {
                        is_chunked = true;
                    }
                } else if key.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().ok();
                }

                raw_pairs.push((key, value));
            }
        }

        // Extract body (everything after \r\n\r\n)
        let body = data
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| &data[p + 4..]);

        // Process body based on transfer encoding
        let body = if let Some(raw_body) = body {
            if is_chunked {
                // Decode chunked transfer encoding and remove the header
                // so the stored response is consistent (decoded body + no TE)
                let decoded = Self::decode_chunked(raw_body);
                // Remove Transfer-Encoding header (case-insensitive)
                raw_pairs.retain(|(k, _)| !k.eq_ignore_ascii_case("transfer-encoding"));
                raw_pairs.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length"));
                // Add Content-Length based on decoded body
                raw_pairs.push(("Content-Length".to_string(), decoded.len().to_string()));
                Some(decoded)
            } else if let Some(cl) = content_length {
                // Truncate to Content-Length in case extra data was read
                let take = raw_body.len().min(cl);
                Some(raw_body[..take].to_vec())
            } else {
                Some(raw_body.to_vec())
            }
        } else {
            None
        };

        let (headers, raw_headers) = crate::traffic::build_headers_and_raw(raw_pairs);

        // Note: we do NOT decompress the body here. The raw compressed
        // body is stored with the Content-Encoding header preserved, so
        // the frontend can toggle between compressed and decompressed views.
        // (This method is currently dead code — kept for WebSocket upstream
        // parsing if needed in the future.)

        Ok(ResponseData {
            status_code,
            status_message,
            headers,
            raw_headers,
            body,
            content_type,
            duration_ms: 0, // Will be set by caller
            http_version: Some("HTTP/1.1".to_string()),
            timing: None,
        })
    }

    /// Decompress response body based on Content-Encoding header.
    /// On success, removes the Content-Encoding header and updates
    /// Content-Length to match the decompressed body. Returns the
    /// decompressed body, or the original body if decompression fails
    /// or no encoding is present.
    pub fn decompress_body(
        content_encoding: Option<&str>,
        body: Vec<u8>,
        out_headers: &mut std::collections::HashMap<String, String>,
    ) -> Option<Vec<u8>> {
        let encoding = match content_encoding {
            Some(e) => e,
            None => return Some(body), // no encoding, return as-is
        };

        const MAX_DECOMPRESSED_BYTES: usize = 128 * 1024 * 1024;
        fn read_bounded<R: std::io::Read>(reader: R, hint: usize) -> std::io::Result<Vec<u8>> {
            use std::io::Read;
            let mut out = Vec::with_capacity(hint.min(1024 * 1024));
            reader
                .take((MAX_DECOMPRESSED_BYTES + 1) as u64)
                .read_to_end(&mut out)?;
            if out.len() > MAX_DECOMPRESSED_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "decompressed body exceeds maximum allowed size",
                ));
            }
            Ok(out)
        }

        let decompressed = match encoding {
            "gzip" | "x-gzip" => {
                let decoder = flate2::read::GzDecoder::new(&body[..]);
                match read_bounded(decoder, body.len().saturating_mul(4)) {
                    Ok(out) => Some(out),
                    Err(e) => {
                        debug!("Failed to decompress gzip body: {}", e);
                        None
                    }
                }
            }
            "deflate" => {
                // Try zlib-wrapped deflate first (most common), then raw deflate
                let result = read_bounded(
                    flate2::read::ZlibDecoder::new(&body[..]),
                    body.len().saturating_mul(4),
                )
                .or_else(|_| {
                    read_bounded(
                        flate2::read::DeflateDecoder::new(&body[..]),
                        body.len().saturating_mul(4),
                    )
                });
                match result {
                    Ok(out) => Some(out),
                    Err(e) => {
                        debug!("Failed to decompress deflate body: {}", e);
                        None
                    }
                }
            }
            "br" => {
                let decoder = brotli::Decompressor::new(&body[..], 4096);
                match read_bounded(decoder, body.len().saturating_mul(4)) {
                    Ok(out) => Some(out),
                    Err(e) => {
                        debug!("Failed to decompress brotli body: {}", e);
                        None
                    }
                }
            }
            "zstd" => {
                let decoder = match zstd::stream::read::Decoder::new(&body[..]) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        debug!("Failed to create zstd decoder: {}", e);
                        None
                    }
                };
                match decoder {
                    Some(dec) => match read_bounded(dec, body.len().saturating_mul(4)) {
                        Ok(out) => Some(out),
                        Err(e) => {
                            debug!("Failed to decompress zstd body: {}", e);
                            None
                        }
                    },
                    None => None,
                }
            }
            _ => {
                // Unknown encoding — leave body as-is
                return Some(body);
            }
        };

        match decompressed {
            Some(dec) => {
                // Remove Content-Encoding header and update Content-Length
                out_headers.retain(|k, _| !k.eq_ignore_ascii_case("content-encoding"));
                out_headers.insert("Content-Length".to_string(), dec.len().to_string());
                Some(dec)
            }
            None => Some(body), // decompression failed, keep original
        }
    }

    /// Decode HTTP chunked transfer encoding into the raw body bytes
    fn decode_chunked(data: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        let mut pos = 0;

        while pos < data.len() {
            // Find the end of the chunk size line
            let line_end = match data[pos..].windows(2).position(|w| w == b"\r\n") {
                Some(p) => pos + p,
                None => break,
            };

            // Parse chunk size (hex, may have extensions after ';')
            let size_str = std::str::from_utf8(&data[pos..line_end]).unwrap_or("");
            let size_hex = size_str.split(';').next().unwrap_or("").trim();
            let chunk_size = match usize::from_str_radix(size_hex, 16) {
                Ok(n) => n,
                Err(_) => break,
            };

            pos = line_end + 2; // skip \r\n after size

            if chunk_size == 0 {
                break; // last chunk
            }

            // Copy chunk data using overflow-safe arithmetic.
            let end = pos
                .checked_add(chunk_size)
                .unwrap_or(data.len())
                .min(data.len());
            if end < pos {
                break;
            }
            result.extend_from_slice(&data[pos..end]);
            pos = end;

            // Skip trailing \r\n after chunk data
            if pos + 2 <= data.len() && &data[pos..pos + 2] == b"\r\n" {
                pos += 2;
            }
        }

        result
    }

    /// Run script and plugin request hooks (on_request) before the request is
    /// forwarded to the upstream server.
    ///
    /// When an [`ExtensionManager`] is attached, hooks are dispatched
    /// through it (which internally calls the scripting runtime and plugin
    /// manager via adapter trait objects).  Otherwise the legacy direct
    /// calls to `script_runtime` and `plugin_manager` are used.
    ///
    /// Returns `Some(ExtensionContext)` when the unified extension manager
    /// path was used (the context may contain modified request fields and/or
    /// a short-circuit response).  Returns `None` for the legacy path
    /// (results are logged but not applied — callers should migrate to the
    /// extension manager).
    #[cfg(any(feature = "scripting", feature = "plugins"))]
    fn run_request_hooks(
        &self,
        request_data: &RequestData,
        request_id: &str,
        session_id: &str,
    ) -> Option<ExtensionContext> {
        // Unified extension manager path.
        if let Some(ext_mgr) = self.extension_manager {
            let mut ctx =
                build_extension_context(request_data, None, "on_request", request_id, session_id);
            let handled = ext_mgr.on_request(&mut ctx);
            if handled {
                debug!(
                    "Script/plugin short-circuited request: {}",
                    request_data.url
                );
            }
            return Some(ctx);
        }

        // Legacy direct-call path.
        // Script on_request hook
        if let Some(script_runtime) = self.script_runtime {
            let mut context = ScriptContext::new(request_id, session_id, ScriptHook::OnRequest)
                .with_request(request_data);
            let results = script_runtime.execute_hook(ScriptHook::OnRequest.as_str(), &mut context);
            for result in &results {
                if let Some(ref err) = result.error {
                    debug!("Script on_request error: {}", err);
                } else {
                    debug!(
                        "Script on_request executed (modified={}, continue={})",
                        result.modified, result.continue_
                    );
                }
            }
        }

        // Plugin on_request hook
        if let Some(plugin_manager) = self.plugin_manager {
            if plugin_manager.is_enabled() {
                let mut context =
                    PluginContext::new("", PluginHook::OnRequest).with_request(request_data);
                context.request_id = Some(request_id.to_string());
                context.session_id = Some(session_id.to_string());
                let results = plugin_manager.execute_hook(PluginHook::OnRequest, context);
                for (plugin_id, result) in &results {
                    if let Some(ref err) = result.error {
                        debug!("Plugin {} on_request error: {}", plugin_id, err);
                    } else {
                        debug!("Plugin {} on_request executed", plugin_id);
                    }
                }
            }
        }
        None
    }

    /// Run script and plugin response hooks (on_response) after a response is
    /// received from the upstream server.
    ///
    /// When an [`ExtensionManager`] is attached, hooks are dispatched
    /// through it.  Otherwise the legacy direct calls are used.
    ///
    /// Returns `Some(ExtensionContext)` when the extension manager path was
    /// used (the context may contain a modified response).  Returns `None`
    /// for the legacy path.
    #[cfg(any(feature = "scripting", feature = "plugins"))]
    fn run_response_hooks(
        &self,
        request_data: &RequestData,
        response: &ResponseData,
        request_id: &str,
        session_id: &str,
    ) -> Option<ExtensionContext> {
        // Unified extension manager path.
        if let Some(ext_mgr) = self.extension_manager {
            let mut ctx = build_extension_context(
                request_data,
                Some(response),
                "on_response",
                request_id,
                session_id,
            );
            ext_mgr.on_response(&mut ctx);
            return Some(ctx);
        }

        // Legacy direct-call path.
        // Script on_response hook
        if let Some(script_runtime) = self.script_runtime {
            let mut context = ScriptContext::new(request_id, session_id, ScriptHook::OnResponse)
                .with_request(request_data)
                .with_response(response);
            let results =
                script_runtime.execute_hook(ScriptHook::OnResponse.as_str(), &mut context);
            for result in &results {
                if let Some(ref err) = result.error {
                    debug!("Script on_response error: {}", err);
                } else {
                    debug!(
                        "Script on_response executed (modified={}, continue={})",
                        result.modified, result.continue_
                    );
                }
            }
        }

        // Plugin on_response hook
        if let Some(plugin_manager) = self.plugin_manager {
            if plugin_manager.is_enabled() {
                let mut context = PluginContext::new("", PluginHook::OnResponse)
                    .with_request(request_data)
                    .with_response(response);
                context.request_id = Some(request_id.to_string());
                context.session_id = Some(session_id.to_string());
                let results = plugin_manager.execute_hook(PluginHook::OnResponse, context);
                for (plugin_id, result) in &results {
                    if let Some(ref err) = result.error {
                        debug!("Plugin {} on_response error: {}", plugin_id, err);
                    } else {
                        debug!("Plugin {} on_response executed", plugin_id);
                    }
                }
            }
        }
        None
    }

    /// Detect gRPC traffic on a request and register the connection/stream and
    /// record request frames with the gRPC manager. Returns the
    /// `(connection_id, stream_id)` so the response path can reuse the same
    /// stream, or `None` if no gRPC manager is attached or the request is not
    /// gRPC.
    #[cfg(feature = "grpc")]
    fn detect_and_record_grpc_request(
        &self,
        request_data: &RequestData,
    ) -> Option<(String, String)> {
        let grpc_manager = self.grpc_manager?;

        let content_type = request_data.content_type.as_deref();
        let is_grpc = is_grpc_content_type(content_type) || is_grpc_path(&request_data.path);
        if !is_grpc {
            return None;
        }

        debug!(
            "gRPC request detected: {} {}",
            request_data.method, request_data.url
        );

        let conn_id = grpc_manager.register_connection("client", &request_data.host);
        let stream_id = grpc_manager.register_stream(&conn_id, Some(&request_data.path));

        // Record request metadata (HTTP/2 headers / pseudo-headers)
        grpc_manager.update_stream_metadata(
            &stream_id,
            GrpcDirection::Request,
            request_data.headers.clone(),
        );

        // Parse and record gRPC frames from the request body
        if let Some(ref body) = request_data.body {
            let mut offset = 0;
            while offset < body.len() {
                match parse_frame(
                    &body[offset..],
                    &stream_id,
                    &conn_id,
                    GrpcDirection::Request,
                ) {
                    Ok(Some((frame, consumed))) => {
                        grpc_manager.record_frame(frame);
                        offset += consumed;
                    }
                    _ => break,
                }
            }
        }

        Some((conn_id, stream_id))
    }

    /// Record gRPC response frames for a detected gRPC stream. If no stream
    /// info is provided (the request wasn't detected as gRPC), a new stream is
    /// registered only when the response itself looks like gRPC.
    #[cfg(feature = "grpc")]
    fn record_grpc_response(
        &self,
        request_data: &RequestData,
        response: &ResponseData,
        stream: Option<&(String, String)>,
    ) {
        let grpc_manager = match self.grpc_manager {
            Some(m) => m,
            None => return,
        };

        let (conn_id, stream_id) = match stream {
            Some((c, s)) => (c.clone(), s.clone()),
            None => {
                let content_type = response.content_type.as_deref();
                if !is_grpc_content_type(content_type) && !is_grpc_path(&request_data.path) {
                    return;
                }
                debug!(
                    "gRPC response detected (no request stream): {} {}",
                    request_data.method, request_data.url
                );
                let conn_id = grpc_manager.register_connection("client", &request_data.host);
                let stream_id = grpc_manager.register_stream(&conn_id, Some(&request_data.path));
                (conn_id, stream_id)
            }
        };

        // Record response metadata
        grpc_manager.update_stream_metadata(
            &stream_id,
            GrpcDirection::Response,
            response.headers.clone(),
        );

        // Parse and record gRPC frames from the response body
        if let Some(ref body) = response.body {
            let mut offset = 0;
            while offset < body.len() {
                match parse_frame(
                    &body[offset..],
                    &stream_id,
                    &conn_id,
                    GrpcDirection::Response,
                ) {
                    Ok(Some((frame, consumed))) => {
                        grpc_manager.record_frame(frame);
                        offset += consumed;
                    }
                    _ => break,
                }
            }
        }
    }
}

/// Build an [`ExtensionContext`] from pipeline request/response data.
#[cfg(any(feature = "scripting", feature = "plugins"))]
fn build_extension_context(
    request_data: &RequestData,
    response: Option<&ResponseData>,
    hook: &'static str,
    request_id: &str,
    session_id: &str,
) -> ExtensionContext {
    let request = ExtensionRequest {
        method: request_data.method.to_string(),
        url: request_data.url.clone(),
        host: request_data.host.clone(),
        path: request_data.path.clone(),
        headers: request_data.headers.clone(),
        body: request_data.body.clone(),
        content_type: request_data.content_type.clone(),
    };

    let response = response.map(|r| ExtensionResponse {
        status_code: r.status_code,
        status_message: r.status_message.clone(),
        headers: r.headers.clone(),
        body: r.body.clone(),
        content_type: r.content_type.clone(),
        duration_ms: r.duration_ms,
    });

    ExtensionContext {
        request_id: request_id.to_string(),
        session_id: session_id.to_string(),
        hook,
        request: Some(request),
        response,
        data: std::collections::HashMap::new(),
        timestamp: chrono::Utc::now(),
    }
}
