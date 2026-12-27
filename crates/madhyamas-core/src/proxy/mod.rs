//! HTTP/HTTPS Proxy Engine

pub mod attribution;
pub(crate) mod engine;
pub mod pipeline;
pub mod socks;
pub mod timed_client;
pub mod upstream_proxy;

pub use attribution::{AttributionContext, ListenerKind};
pub use engine::{
    ProxyAuthError, ProxyAuthValidator, ProxyCredentials, ProxyEngine, ProxyPrincipal,
};
