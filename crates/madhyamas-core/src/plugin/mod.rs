//! Plugin system for Madhyamas
//!
//! This module provides a plugin architecture for extending Madhyamas
//! with custom functionality.
//!
//! # Current status
//!
//! What works today:
//! - **Manifest discovery & parsing** — `madhyamas-plugin.toml` / `.json`
//!   manifests are discovered from plugin search directories and parsed into
//!   [`PluginManifest`] values.
//! - **Tilde expansion** — plugin search paths starting with `~` are expanded
//!   to the user's home directory via [`dirs::home_dir`].
//! - **Registry refresh** — [`PluginRegistry::refresh`] re-scans local plugin
//!   directories and re-populates the in-memory catalog (plus built-ins), and
//!   (when a registry URL is configured and reachable) fetches the remote
//!   catalog.
//! - **Manager refresh** — [`PluginManager::refresh`] re-scans plugin
//!   directories, reloading manifests and preserving user settings.
//! - **Dependency version constraints** — plugin dependencies are validated
//!   against semver [`semver::VersionReq`] constraints.
//! - **WASM code execution** — when the `wasm-runtime` feature is enabled,
//!   [`PluginManager::execute_hook`] dispatches to the plugin's `plugin.wasm`
//!   module via a sandboxed `wasmtime` runtime (see [`WasmRuntime`]). Fuel
//!   metering bounds CPU; manifest-only plugins (no `.wasm`) are no-ops.
//! - **Persistence** — plugin enabled state, settings, and an invocation
//!   audit log are stored in SQLite via [`PluginPersistence`].
//! - **Install / uninstall** — [`PluginInstaller`] downloads a plugin zip
//!   from a URL or registry entry, verifies its SHA-256 checksum, extracts
//!   it to the plugin directory, and loads it. Ed25519 signature
//!   verification is supported when a publisher public key is configured.
//!
//! What is **not** implemented yet:
//! - **Network access for plugins** — the `http_fetch` host function is not
//!   linked in v1 (the `Network` capability is declared-only). See
//!   `docs/PLUGIN_SECURITY.md`.

mod event_bus;
mod hooks;
mod hot_reload;
mod installer;
mod manager;
mod persistence;
mod registry;
mod signing;
mod templates;
mod types;

#[cfg(feature = "wasm-runtime")]
mod wasm_runtime;

pub use event_bus::PluginEventBus;
pub use hooks::{PluginContext, PluginHook, PluginRequest, PluginResponse, PluginResult};
#[cfg(feature = "wasm-runtime")]
pub use hot_reload::HotReloader;
pub use installer::{InstallResult, InstallSource, PluginInstaller};
pub use manager::PluginManager;
pub use persistence::{PluginInvocationRow, PluginStateRow};
pub use registry::PluginRegistry;
pub use signing::{
    bytes_to_hex, generate_keypair, hex_to_bytes, sign_package, verify_package, PluginKeypair,
};
pub use templates::{PluginTemplate, PluginTemplates, TemplateId};
pub use types::{
    Plugin, PluginCapability, PluginError, PluginManifest, PluginPanel, PluginPanelContent,
    PluginPanelKind, PluginSettingField, PluginSettingType, PluginSettingsSchema, PluginState,
    PluginStats,
};

#[cfg(feature = "wasm-runtime")]
pub use wasm_runtime::WasmRuntime;

const MAX_PUBLIC_REDIRECTS: usize = 5;

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    let normalized = match ip {
        std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map(std::net::IpAddr::V4).unwrap_or(ip),
        other => other,
    };
    match normalized {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
            !v4.is_loopback()
                && !v4.is_private()
                && !v4.is_link_local()
                && !v4.is_unspecified()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && !v4.is_documentation()
                && !is_cgnat
                && octets[0] != 0
        }
        std::net::IpAddr::V6(v6) => {
            !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !v6.is_unicast_link_local()
                && !v6.is_unique_local()
        }
    }
}

/// Validate that `raw` is an `http://` or `https://` URL resolving only to
/// publicly routable IP addresses (SSRF guard for plugin downloads and remote
/// registry fetches). Returns the parsed URL and resolved socket addresses so
/// callers can pin DNS resolution and prevent rebinding.
pub(crate) async fn validate_public_url(
    raw: &str,
) -> crate::Result<(url::Url, Vec<std::net::SocketAddr>)> {
    let parsed = url::Url::parse(raw)
        .map_err(|e| crate::Error::Config(format!("invalid URL '{}': {}", raw, e)))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(crate::Error::Config(format!(
                "unsupported URL scheme '{}' in '{}': only http:// and https:// are allowed",
                other, raw
            )));
        }
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs = match parsed.host() {
        Some(url::Host::Ipv4(v4)) => {
            let ip = std::net::IpAddr::V4(v4);
            if !is_public_ip(ip) {
                return Err(crate::Error::Config(format!(
                    "blocked non-public URL host '{}' in '{}'",
                    ip, raw
                )));
            }
            vec![std::net::SocketAddr::new(ip, port)]
        }
        Some(url::Host::Ipv6(v6)) => {
            let ip = std::net::IpAddr::V6(v6);
            if !is_public_ip(ip) {
                return Err(crate::Error::Config(format!(
                    "blocked non-public URL host '{}' in '{}'",
                    ip, raw
                )));
            }
            vec![std::net::SocketAddr::new(ip, port)]
        }
        Some(url::Host::Domain(domain)) => {
            let lower = domain.to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") {
                return Err(crate::Error::Config(format!(
                    "blocked localhost URL '{}' in plugin/registry fetch",
                    raw
                )));
            }
            let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|e| {
                    crate::Error::Config(format!("DNS resolution failed for '{}': {}", domain, e))
                })?
                .collect();
            if resolved.is_empty() {
                return Err(crate::Error::Config(format!(
                    "DNS resolution returned no addresses for '{}'",
                    domain
                )));
            }
            for addr in &resolved {
                if !is_public_ip(addr.ip()) {
                    return Err(crate::Error::Config(format!(
                        "blocked URL '{}' resolving to non-public address {}",
                        raw,
                        addr.ip()
                    )));
                }
            }
            resolved
        }
        None => {
            return Err(crate::Error::Config(format!(
                "URL '{}' is missing a host",
                raw
            )));
        }
    };

    Ok((parsed, addrs))
}

/// Fetch a URL after validating that every hop (initial URL and any HTTP
/// redirect) resolves strictly to publicly routable IP addresses.
pub(crate) async fn fetch_public_url(
    raw_url: &str,
    connect_timeout: Option<std::time::Duration>,
    timeout: std::time::Duration,
    user_agent: Option<&str>,
    context: &str,
) -> crate::Result<reqwest::Response> {
    let mut current = raw_url.to_string();
    for _ in 0..=MAX_PUBLIC_REDIRECTS {
        let (parsed, addrs) = validate_public_url(&current).await?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout);
        if let Some(ct) = connect_timeout {
            builder = builder.connect_timeout(ct);
        }
        if let Some(ua) = user_agent {
            builder = builder.user_agent(ua);
        }
        if let Some(url::Host::Domain(domain)) = parsed.host() {
            builder = builder.resolve_to_addrs(domain, &addrs);
        }
        let client = builder
            .build()
            .map_err(|e| crate::Error::Config(format!("{context} http client: {e}")))?;
        let resp = client
            .get(parsed.as_str())
            .send()
            .await
            .map_err(|e| crate::Error::Config(format!("{context} failed: {e}")))?;
        if resp.status().is_redirection() {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    crate::Error::Config(format!(
                        "{context} redirect missing valid Location header"
                    ))
                })?;
            let next = parsed.join(location).map_err(|e| {
                crate::Error::Config(format!("{context} invalid redirect URL '{location}': {e}"))
            })?;
            current = next.to_string();
            continue;
        }
        return Ok(resp);
    }
    Err(crate::Error::Config(format!(
        "{context} exceeded maximum redirects ({MAX_PUBLIC_REDIRECTS})"
    )))
}
