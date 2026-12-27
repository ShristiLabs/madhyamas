//! Madhyamas API - REST and WebSocket API for the web UI

// Beta clippy (2026-08 rollout) fires `double_must_use` on #[async_trait]
// trait signatures (macro-generated boxed future is `must_use`, and so is
// the returned `Result`). Silenced until the lint behavior stabilizes.
#![allow(clippy::double_must_use, clippy::manual_clamp)]

pub mod auth;
pub mod embedded_assets;
pub mod error;
pub mod handlers;
pub mod intercept_handlers;
pub mod pubsub;
pub mod routes;
#[cfg(any(feature = "grpc", feature = "scripting", feature = "plugins"))]
pub mod tools_handlers;
pub mod validation;
pub mod ws;

pub use auth::{
    AuditError, AuditEvent, AuditEventType, AuditFilter, AuditSink, AuthError, AuthMethod,
    AuthProvider, Authorizer, Identity, Permission, ResourceType,
};
pub use pubsub::{notify, EventPublisher};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Router;
#[cfg(feature = "plugins")]
use madhyamas_core::plugin::PluginRegistry;
#[cfg(feature = "grpc")]
use madhyamas_core::GrpcManager;
#[cfg(feature = "plugins")]
use madhyamas_core::PluginManager;
#[cfg(feature = "scripting")]
use madhyamas_core::ScriptRuntime;
use madhyamas_core::{
    AutoSaveManager, BlockListManager, BreakpointManager, CertificateManager,
    InterceptStoreBackend, LogHandle, MirrorWriter, MockManager, ProxyConfig, ReplayManager,
    RewriteManager, SessionManager, ThrottleManager, TrafficEvent, TrafficStoreBackend, WsManager,
};
use parking_lot::RwLock;
use std::sync::Arc;
use tokio::sync::broadcast;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

/// Returns true if the given Origin header value points at a localhost or
/// private-network address. This prevents arbitrary websites from reading
/// captured traffic (cookies, auth headers) via the local API.
fn is_safe_origin(value: &axum::http::HeaderValue) -> bool {
    let s = match value.to_str() {
        Ok(s) => s,
        Err(_) => return false,
    };
    // Parse origin URL: scheme://host[:port]
    if let Ok(url) = url::Url::parse(s) {
        match url.host() {
            Some(url::Host::Ipv4(ip)) => {
                // localhost, loopback, private ranges (10/172.16/192.168)
                ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
            }
            Some(url::Host::Ipv6(ip)) => {
                ip.is_loopback() || ip.is_unspecified() || ip.is_unicast_link_local()
            }
            Some(url::Host::Domain(d)) => d == "localhost" || d.ends_with(".localhost"),
            None => false,
        }
    } else {
        false
    }
}

/// API state shared across handlers
#[derive(Clone)]
pub struct AppState {
    pub traffic_store: Arc<dyn TrafficStoreBackend + Send + Sync>,
    pub cert_manager: Option<Arc<CertificateManager>>,
    pub breakpoint_manager: Arc<BreakpointManager>,
    pub mock_manager: Arc<MockManager>,
    pub rewrite_manager: Arc<RewriteManager>,
    pub throttle_manager: Arc<ThrottleManager>,
    pub block_list_manager: Arc<BlockListManager>,
    pub replay_manager: Arc<ReplayManager>,
    #[cfg(feature = "grpc")]
    pub grpc_manager: Arc<GrpcManager>,
    #[cfg(feature = "scripting")]
    pub script_runtime: Arc<ScriptRuntime>,
    #[cfg(feature = "plugins")]
    pub plugin_manager: Arc<PluginManager>,
    #[cfg(feature = "plugins")]
    pub plugin_registry: Arc<tokio::sync::Mutex<PluginRegistry>>,
    pub ws_manager: Arc<WsManager>,
    pub session_manager: Arc<SessionManager>,
    pub intercept_store: Option<Arc<dyn InterceptStoreBackend + Send + Sync>>,
    pub proxy_config: Option<Arc<RwLock<ProxyConfig>>>,
    /// Auto Save manager (periodic session backup). Optional — only set
    /// when the proxy engine is running with Auto Save enabled.
    pub autosave_manager: Option<Arc<AutoSaveManager>>,
    /// Mirror writer (saves response bodies to disk). Optional — only set
    /// when the proxy engine is running with mirroring enabled.
    pub mirror_writer: Option<Arc<MirrorWriter>>,
    /// Log rotation handle. Optional — only set when the proxy server is
    /// running (not in CLI/MCP modes). Enables `GET /api/logs`,
    /// `POST /api/logs/rotate`, and `PATCH /api/logs`.
    pub log_handle: Option<Arc<LogHandle>>,
    /// Pluggable authentication provider (trait object). `None` in the
    /// simple/OSS tier; `Some` in the enterprise tier once the enterprise
    /// crate injects its `AuthManager`-backed implementation (Phase 1b).
    pub auth_provider: Option<Arc<dyn AuthProvider + Send + Sync>>,
    /// Pluggable authorization checker (trait object). `None` in the
    /// simple/OSS tier (allow-all); `Some` in the enterprise tier once the
    /// enterprise crate injects its `RbacManager`-backed implementation
    /// (Phase 1b).
    pub authorizer: Option<Arc<dyn Authorizer + Send + Sync>>,
    /// Pluggable audit sink (trait object). `None` in the simple/OSS tier
    /// (audit events dropped); `Some` in the enterprise tier once the
    /// enterprise crate injects its `AuditLogger`-backed implementation
    /// (Phase 1b).
    pub audit_sink: Option<Arc<dyn AuditSink + Send + Sync>>,
    /// Secrets service (`${ENV:}`/`${SECRET:}` substitution + management
    /// API). `None` disables the secrets subsystem entirely (issue #87).
    pub secrets: Option<Arc<madhyamas_core::secrets::SecretService>>,
    /// Redaction settings (from `Config.secrets`). Applied to traffic
    /// capture, HAR export, plugin logs, and script traces.
    pub secrets_redact_enabled: bool,
    pub secrets_redact_headers: Vec<String>,
    /// Pluggable event publisher for cross-instance pub/sub notifications
    /// (config changes, intercept rule changes). `None` in single-instance
    /// mode (no Redis); `Some` in multi-instance mode backed by Redis.
    pub event_publisher: Option<Arc<dyn EventPublisher + Send + Sync>>,
    /// Cross-instance traffic event sender. When Redis pub/sub is enabled,
    /// traffic events relayed from other instances are sent on this separate
    /// channel (NOT the traffic store's local broadcast) to prevent an
    /// infinite event loop (local → Redis → local → Redis …). The WebSocket
    /// handler subscribes to both the local traffic store events and this
    /// cross-instance channel. `None` in single-instance mode.
    pub cross_instance_sender: Option<broadcast::Sender<TrafficEvent>>,
}

impl AppState {
    pub fn new(traffic_store: Arc<dyn TrafficStoreBackend + Send + Sync>) -> Self {
        let session_manager = Arc::new(SessionManager::new(traffic_store.clone()));
        Self {
            traffic_store,
            cert_manager: None,
            breakpoint_manager: Arc::new(BreakpointManager::default()),
            mock_manager: Arc::new(MockManager::default()),
            rewrite_manager: Arc::new(RewriteManager::default()),
            throttle_manager: Arc::new(ThrottleManager::default()),
            block_list_manager: Arc::new(BlockListManager::default()),
            replay_manager: Arc::new(ReplayManager::default()),
            #[cfg(feature = "grpc")]
            grpc_manager: Arc::new(GrpcManager::default()),
            #[cfg(feature = "scripting")]
            script_runtime: Arc::new(ScriptRuntime::default()),
            #[cfg(feature = "plugins")]
            plugin_manager: Arc::new(PluginManager::default()),
            #[cfg(feature = "plugins")]
            plugin_registry: Arc::new(tokio::sync::Mutex::new(PluginRegistry::new())),
            ws_manager: Arc::new(WsManager::new()),
            session_manager,
            intercept_store: None,
            proxy_config: None,
            autosave_manager: None,
            mirror_writer: None,
            log_handle: None,
            auth_provider: None,
            authorizer: None,
            audit_sink: None,
            secrets: None,
            secrets_redact_enabled: true,
            secrets_redact_headers: madhyamas_core::secrets::redaction::DEFAULT_REDACT_HEADERS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            event_publisher: None,
            cross_instance_sender: None,
        }
    }

    /// Attach the secrets service and redaction settings (issue #87).
    pub fn with_secrets(
        mut self,
        service: Arc<madhyamas_core::secrets::SecretService>,
        redact_enabled: bool,
        redact_headers: Vec<String>,
    ) -> Self {
        self.secrets = Some(service);
        self.secrets_redact_enabled = redact_enabled;
        self.secrets_redact_headers = redact_headers;
        self
    }

    /// Build the shared redactor for egress points (traffic capture, HAR
    /// export, plugin logs, script traces). Returns `None` when redaction
    /// is disabled. Header-pattern redaction applies even when no secrets
    /// service is configured (defense in depth).
    pub fn redactor(&self) -> Option<madhyamas_core::secrets::Redactor> {
        if !self.secrets_redact_enabled {
            return None;
        }
        let values: Vec<String> = match &self.secrets {
            Some(s) => s.value_snapshot(),
            None => Vec::new(),
        };
        Some(madhyamas_core::secrets::Redactor::new(
            &self.secrets_redact_headers,
            values,
        ))
    }

    pub fn with_cert_manager(mut self, cert_manager: Arc<CertificateManager>) -> Self {
        self.cert_manager = Some(cert_manager);
        self
    }

    pub fn with_breakpoint_manager(mut self, manager: Arc<BreakpointManager>) -> Self {
        self.breakpoint_manager = manager;
        self
    }

    pub fn with_mock_manager(mut self, manager: Arc<MockManager>) -> Self {
        self.mock_manager = manager;
        self
    }

    pub fn with_rewrite_manager(mut self, manager: Arc<RewriteManager>) -> Self {
        self.rewrite_manager = manager;
        self
    }

    pub fn with_throttle_manager(mut self, manager: Arc<ThrottleManager>) -> Self {
        self.throttle_manager = manager;
        self
    }

    pub fn with_block_list_manager(mut self, manager: Arc<BlockListManager>) -> Self {
        self.block_list_manager = manager;
        self
    }

    pub fn with_replay_manager(mut self, manager: Arc<ReplayManager>) -> Self {
        self.replay_manager = manager;
        self
    }

    #[cfg(feature = "grpc")]
    pub fn with_grpc_manager(mut self, manager: Arc<GrpcManager>) -> Self {
        self.grpc_manager = manager;
        self
    }

    #[cfg(feature = "scripting")]
    pub fn with_script_runtime(mut self, runtime: Arc<ScriptRuntime>) -> Self {
        self.script_runtime = runtime;
        self
    }

    #[cfg(feature = "plugins")]
    pub fn with_plugin_manager(mut self, manager: Arc<PluginManager>) -> Self {
        self.plugin_manager = manager;
        self
    }

    pub fn with_ws_manager(mut self, manager: Arc<WsManager>) -> Self {
        self.ws_manager = manager;
        self
    }

    pub fn with_session_manager(mut self, manager: Arc<SessionManager>) -> Self {
        self.session_manager = manager;
        self
    }

    pub fn with_intercept_store(
        mut self,
        store: Arc<dyn InterceptStoreBackend + Send + Sync>,
    ) -> Self {
        self.intercept_store = Some(store);
        self
    }

    pub fn with_proxy_config(mut self, config: Arc<RwLock<ProxyConfig>>) -> Self {
        self.proxy_config = Some(config);
        self
    }

    /// Attach the Auto Save manager so the API layer can query/update the
    /// live Auto Save configuration and trigger manual snapshots.
    pub fn with_autosave_manager(mut self, manager: Arc<AutoSaveManager>) -> Self {
        self.autosave_manager = Some(manager);
        self
    }

    /// Attach the mirror writer so the API layer can query/update the live
    /// mirror configuration and statistics.
    pub fn with_mirror_writer(mut self, writer: Arc<MirrorWriter>) -> Self {
        self.mirror_writer = Some(writer);
        self
    }

    /// Attach the log rotation handle so the API layer can query log status,
    /// trigger on-demand rotation, and update the rotation config at runtime.
    pub fn with_log_handle(mut self, handle: LogHandle) -> Self {
        self.log_handle = Some(Arc::new(handle));
        self
    }

    /// Attach a pluggable authentication provider. When set, the API layer
    /// can validate JWT/API-key credentials via the [`AuthProvider`] trait
    /// without depending on enterprise concrete types.
    pub fn with_auth_provider(mut self, provider: Arc<dyn AuthProvider + Send + Sync>) -> Self {
        self.auth_provider = Some(provider);
        self
    }

    /// Attach a pluggable authorization checker. When set, the API layer
    /// can enforce RBAC via the [`Authorizer`] trait without depending on
    /// enterprise concrete types. When unset, authorization is allow-all.
    pub fn with_authorizer(mut self, authorizer: Arc<dyn Authorizer + Send + Sync>) -> Self {
        self.authorizer = Some(authorizer);
        self
    }

    /// Attach a pluggable audit sink. When set, the API layer can record
    /// and query audit events via the [`AuditSink`] trait without depending
    /// on enterprise concrete types. When unset, audit events are dropped.
    pub fn with_audit_sink(mut self, sink: Arc<dyn AuditSink + Send + Sync>) -> Self {
        self.audit_sink = Some(sink);
        self
    }

    /// Attach a pluggable event publisher for cross-instance pub/sub
    /// notifications. When set, config and intercept rule changes are
    /// published to Redis so other instances reload from the shared store.
    /// When unset, changes are local-only (single-instance mode).
    pub fn with_event_publisher(
        mut self,
        publisher: Arc<dyn EventPublisher + Send + Sync>,
    ) -> Self {
        self.event_publisher = Some(publisher);
        self
    }

    /// Attach a cross-instance traffic event sender. Events relayed from
    /// other instances via Redis are sent on this channel so the WebSocket
    /// handler can forward them to connected clients without creating an
    /// infinite loop (local broadcast → Redis → local broadcast → …).
    pub fn with_cross_instance_sender(mut self, sender: broadcast::Sender<TrafficEvent>) -> Self {
        self.cross_instance_sender = Some(sender);
        self
    }
}

/// Rate-limiting configuration for the API server.
///
/// Rate limiting is **disabled by default**. Madhyamas is a local debugging
/// tool, and the web UI's TanStack Query fires many parallel requests on
/// page load, which can easily exhaust a low burst budget. Enable rate
/// limiting only when the API is exposed to a less-trusted network.
#[derive(Clone, Debug)]
pub struct RateLimitConfig {
    /// Enable or disable rate limiting.
    pub enabled: bool,
    /// Maximum requests per second per peer IP.
    pub requests_per_second: u32,
    /// Maximum burst size (tokens that can accumulate when idle).
    pub burst_size: u32,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            requests_per_second: 600,
            burst_size: 1000,
        }
    }
}

impl RateLimitConfig {
    /// Create a disabled config.
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Default::default()
        }
    }

    /// Create an enabled config with the given parameters.
    pub fn enabled(requests_per_second: u32, burst_size: u32) -> Self {
        Self {
            enabled: true,
            requests_per_second,
            burst_size,
        }
    }
}

/// Normalize a base path: ensure it starts with `/`, does not end with `/`,
/// and treat empty / `/` as root (no prefix). Returns `None` when the base
/// path is root (no nesting needed).
fn normalize_base_path(base: &str) -> Option<String> {
    let trimmed = base.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    let with_slash = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    let without_trailing = with_slash.trim_end_matches('/').to_string();
    Some(without_trailing)
}

/// Boxed authentication middleware applied to the whole `/api` nest
/// (issue #107).
///
/// The API crate must stay independent of the enterprise crate, so the
/// middleware itself is defined there and handed over as a boxed function
/// by the main binary (the OSS build passes `None` and gets the previous
/// unauthenticated behavior). The function receives the request (path
/// already stripped of the `/api` — and base-path — prefixes by the nest)
/// and the remaining middleware chain, and returns the final response.
pub type ApiAuthMiddleware = Arc<
    dyn Fn(
            axum::extract::Request,
            axum::middleware::Next,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = axum::response::Response> + Send>>
        + Send
        + Sync,
>;

/// Create the API router.
///
/// `rate_limit` controls whether the [`tower_governor`] rate-limiting layer
/// is applied. When [`RateLimitConfig::enabled`] is `false` (the default),
/// no rate limiting is applied.
///
/// `enterprise_router` is an optional set of additional API routes (keyed on
/// `Arc<AppState>`) to merge under the `/api` prefix. The main binary passes
/// the enterprise router when the `enterprise` feature is enabled and `None`
/// for the OSS build, keeping all `#[cfg]` gates in the binary rather than
/// the API crate.
///
/// `base_path` configures context-path routing for load-balancer / reverse-
/// proxy deployments. When set to e.g. `/madhyamas`, all routes are served
/// under `/madhyamas/api/...`, `/madhyamas/health`, `/madhyamas/ws`, and the
/// web UI at `/madhyamas/`. When `/` or empty, routes are served at root
/// (default behaviour).
///
/// `api_auth` is an optional authentication middleware applied to the whole
/// `/api` nest (issue #107): the enterprise main binary passes the
/// enterprise `auth_middleware` (boxed, see [`ApiAuthMiddleware`]) so every
/// API route — OSS surface and enterprise surface alike — is guarded when
/// `--enable-auth` is on; unauthenticated `/api` requests then return `401`.
/// The OSS build and auth-off deployments pass `None` and behave exactly as
/// before.
pub fn create_router(
    state: AppState,
    rate_limit: RateLimitConfig,
    enterprise_router: Option<Router<Arc<AppState>>>,
    base_path: &str,
    api_auth: Option<ApiAuthMiddleware>,
) -> Router<()> {
    let state = Arc::new(state);

    let mut api_routes = routes::create_routes();
    if let Some(ent) = enterprise_router {
        api_routes = api_routes.merge(ent);
    } else {
        // OSS build: provide a community-tier detailed health endpoint.
        // The enterprise build gets its richer handler from the enterprise
        // router (which includes tier/auth/license info).
        api_routes = api_routes.route(
            "/health/detailed",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "healthy": true,
                    "version": env!("CARGO_PKG_VERSION"),
                    "uptime_secs": 0u64,
                    "memory_usage_mb": 0u64,
                    "active_connections": 0u64,
                    "details": {},
                    "tier": "community",
                    "auth_mode": "none",
                    "auth_required": false,
                }))
            }),
        );
    }

    // Enterprise builds wrap the merged /api surface (OSS + enterprise
    // routes) in the authentication middleware (issue #107). The layer is
    // applied BEFORE nesting so the middleware observes the /api-stripped
    // path — the same form the enterprise route-scope map matches on —
    // regardless of any base path configured below.
    if let Some(api_auth) = api_auth {
        api_routes = api_routes.layer(axum::middleware::from_fn(move |request, next| {
            api_auth(request, next)
        }));
    }

    let inner = Router::new()
        // Top-level health check for quick status. Verifies database
        // connectivity so the load balancer (nginx) does not route traffic
        // to an instance whose schema initialization has not completed.
        // This endpoint is unauthenticated — it must be reachable by
        // Docker/nginx health probes without credentials.
        .route(
            "/health",
            axum::routing::get(|State(state): State<Arc<AppState>>| async move {
                match state.traffic_store.ping().await {
                    Ok(()) => (StatusCode::OK, "OK").into_response(),
                    Err(e) => {
                        tracing::error!("Health check failed: database not ready: {e}");
                        (StatusCode::SERVICE_UNAVAILABLE, "Database not ready").into_response()
                    }
                }
            }),
        )
        .nest("/api", api_routes)
        // Serve embedded web assets (compiled into the binary via rust-embed).
        // Falls back to disk-based serving via MADHYAMAS_WEB_DIR for dev.
        .fallback(embedded_assets::embedded_fallback)
        .layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::predicate(|origin, _| is_safe_origin(origin)))
                .allow_methods(Any)
                .allow_headers(Any),
        )
        // Security headers (Phase 9.3). These apply to BOTH OSS and
        // enterprise builds — defense-in-depth for every deployment.
        //
        // Content-Security-Policy: restricts resource loading to 'self'.
        //   - `'unsafe-inline'` for styles is required because shadcn/ui
        //     and Tailwind emit inline styles at runtime.
        //   - `connect-src ws: wss:` allows the web UI's WebSocket
        //     connection to the traffic stream.
        //   - `img-src 'self' data: blob:` allows inline data-URI images
        //     and object-URL previews used by the UI.
        //   - `object-src 'none'` and `base-uri 'self'` block plugins and
        //     <base> hijacking.
        //   - `frame-ancestors 'none'` prevents clickjacking via embedding
        //     (stronger than X-Frame-Options and understood by modern
        //     browsers).
        .layer(SetResponseHeaderLayer::if_not_present(
            axum::http::header::CONTENT_SECURITY_POLICY,
            axum::http::HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; \
                 style-src 'self' 'unsafe-inline'; \
                 img-src 'self' data: blob:; \
                 connect-src 'self' ws: wss:; \
                 font-src 'self' data:; \
                 object-src 'none'; base-uri 'self'; \
                 frame-ancestors 'none'",
            ),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            axum::http::header::X_FRAME_OPTIONS,
            axum::http::HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            axum::http::HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            axum::http::HeaderName::from_static("x-xss-protection"),
            axum::http::HeaderValue::from_static("1; mode=block"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            axum::http::header::REFERRER_POLICY,
            axum::http::HeaderValue::from_static("strict-origin-when-cross-origin"),
        ))
        // Limit request bodies to 10MB to prevent OOM from large payloads
        .layer(RequestBodyLimitLayer::new(10 * 1024 * 1024));

    // Apply base-path nesting. When base_path is root, no nesting is needed.
    let mut router = match normalize_base_path(base_path) {
        Some(prefix) => {
            tracing::info!("Serving API and web UI under base path: {}", prefix);
            // Set the global base path so embedded_assets can inject the
            // <meta> tag into index.html at runtime.
            embedded_assets::set_base_path(&prefix);
            Router::new().nest(prefix.as_str(), inner)
        }
        None => inner,
    };

    // Rate limiting is opt-in. When enabled, apply the governor layer with
    // the configured requests-per-second and burst size.
    if rate_limit.enabled {
        let rps = rate_limit.requests_per_second.max(1);
        let burst = rate_limit.burst_size.max(1);
        tracing::info!("API rate limiting enabled: {} req/s, burst {}", rps, burst);
        if let Some(conf) = tower_governor::governor::GovernorConfigBuilder::default()
            .const_per_second(rps as u64)
            .burst_size(burst)
            .finish()
        {
            router = router.layer(tower_governor::GovernorLayer::new(conf));
        } else {
            tracing::warn!("Invalid rate limit config (rps={rps}, burst={burst}); skipping layer");
        }
    } else {
        tracing::debug!("API rate limiting disabled (default)");
    }

    // Enforce IP allowlist on the API listener as well as the proxy listener.
    // Loopback is always permitted by AccessControlList::is_allowed. When
    // ConnectInfo is absent (e.g. unit tests via tower::ServiceExt::oneshot),
    // skip the check.
    let acl_state = Arc::clone(&state);
    router = router.layer(axum::middleware::from_fn(
        move |request: axum::http::Request<axum::body::Body>, next: axum::middleware::Next| {
            let state = Arc::clone(&acl_state);
            async move {
                if let (Some(connect_info), Some(proxy_config)) = (
                    request
                        .extensions()
                        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>(),
                    state.proxy_config.as_ref(),
                ) {
                    let (enabled, acl_res) = {
                        let cfg = proxy_config.read();
                        (cfg.access_control_enabled(), cfg.access_control_list())
                    };
                    if enabled {
                        match acl_res {
                            Ok(acl) if !acl.is_allowed(connect_info.0.ip()) => {
                                tracing::warn!(
                                    "API access denied by IP allowlist: {}",
                                    connect_info.0.ip()
                                );
                                return (
                                    StatusCode::FORBIDDEN,
                                    "Forbidden: client IP is not in allowed_ips",
                                )
                                    .into_response();
                            }
                            Err(e) => {
                                tracing::error!("Invalid access control list: {e}");
                                return (
                                    StatusCode::FORBIDDEN,
                                    "Forbidden: invalid access control configuration",
                                )
                                    .into_response();
                            }
                            Ok(_) => {}
                        }
                    }
                }
                next.run(request).await
            }
        },
    ));

    // Log only method, URI path (omitting query string so ?token= / ?api_key=
    // are never leaked into logs), and status — exclude headers and body.
    router = router.layer(TraceLayer::new_for_http().make_span_with(
        |request: &axum::http::Request<_>| {
            tracing::info_span!(
                "api",
                method = %request.method(),
                path = %request.uri().path(),
            )
        },
    ));

    router.with_state(state)
}
