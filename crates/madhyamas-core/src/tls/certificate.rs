//! Certificate generation and management

use super::GeneratedCert;
use crate::Error;
use parking_lot::RwLock;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::fs;
use tracing::info;

/// Manages CA certificate and generates leaf certificates for HTTPS interception
#[allow(dead_code)]
pub struct CertificateManager {
    /// CA certificate in PEM format
    ca_cert_pem: Vec<u8>,
    /// CA private key in PEM format
    ca_key_pem: Vec<u8>,
    /// Parsed/constructed CA issuer (preserves custom Subject DN & key usages
    /// when loading an existing shared CA certificate from disk).
    ca_issuer: Issuer<'static, KeyPair>,
    /// Cached leaf certificates by hostname (with creation timestamp)
    cache: RwLock<HashMap<String, CachedCert>>,
    /// Path to store certificates
    cert_path: String,
    /// Maximum cache entries (LRU eviction)
    max_cache_size: usize,
    /// Cache TTL in seconds
    cache_ttl_secs: u64,
}

/// A cached certificate with its creation timestamp
#[derive(Clone)]
struct CachedCert {
    cert: GeneratedCert,
    created_at: std::time::Instant,
}

impl CertificateManager {
    /// Organization name for certificates
    const ORG_NAME: &'static str = "Madhyamas";

    /// Create a new certificate manager, generating or loading the CA
    pub async fn new(cert_path: &str) -> crate::Result<Arc<Self>> {
        // Ensure cert directory exists
        fs::create_dir_all(cert_path)
            .await
            .map_err(|e| Error::Certificate(format!("Failed to create cert directory: {}", e)))?;

        let ca_cert_path = Path::new(cert_path).join("madhyamas-ca.pem");
        let ca_key_path = Path::new(cert_path).join("madhyamas-ca-key.pem");

        let (ca_cert_pem, ca_key_pem, ca_issuer) = if ca_cert_path.exists() && ca_key_path.exists()
        {
            // Load existing CA
            info!("Loading existing CA certificate");
            Self::load_ca(&ca_cert_path, &ca_key_path).await?
        } else {
            // Generate new CA
            info!("Generating new CA certificate");
            let (cert_pem, key_pem, issuer) = Self::generate_ca()?;

            // Save CA to disk (create key with 0600 before writing secret material).
            fs::write(&ca_cert_path, &cert_pem)
                .await
                .map_err(|e| Error::Certificate(format!("Failed to write CA cert: {}", e)))?;
            write_private_key_file(&ca_key_path, &key_pem).await?;

            (cert_pem, key_pem, issuer)
        };

        Ok(Arc::new(Self {
            ca_cert_pem,
            ca_key_pem,
            ca_issuer,
            cache: RwLock::new(HashMap::new()),
            cert_path: cert_path.to_string(),
            max_cache_size: 10_000,
            cache_ttl_secs: 24 * 60 * 60, // 24 hours
        }))
    }

    /// Create a certificate manager using an explicitly-provided CA
    /// certificate and key file pair (Phase 6b — shared CA for multi-instance).
    ///
    /// Behaviour:
    /// - If **both** `ca_cert_file` and `ca_key_file` exist on disk, the CA is
    ///   loaded from those files (all instances share the same CA).
    /// - If the flags are provided but the files **do not** exist, a new CA is
    ///   generated and written to those paths so other instances can load it.
    /// - If either flag is `None`, this falls back to [`Self::new`] (default
    ///   in-memory / cert-path CA).
    ///
    /// For multi-instance deployments, store the CA in a Kubernetes Secret or
    /// shared volume so every instance reads the same key material.
    pub async fn new_with_ca_files(
        cert_path: &str,
        ca_cert_file: Option<&str>,
        ca_key_file: Option<&str>,
    ) -> crate::Result<Arc<Self>> {
        match (ca_cert_file, ca_key_file) {
            (Some(cert_file), Some(key_file)) => {
                let cert_p = Path::new(cert_file);
                let key_p = Path::new(key_file);
                if cert_p.exists() && key_p.exists() {
                    info!("Loading shared CA certificate from {}", cert_file);
                    let (ca_cert_pem, ca_key_pem, ca_issuer) = Self::load_ca(cert_p, key_p).await?;
                    return Ok(Arc::new(Self {
                        ca_cert_pem,
                        ca_key_pem,
                        ca_issuer,
                        cache: RwLock::new(HashMap::new()),
                        cert_path: cert_path.to_string(),
                        max_cache_size: 10_000,
                        cache_ttl_secs: 24 * 60 * 60,
                    }));
                }
                // Files don't exist yet — generate a new CA and write it.
                info!("Generating new CA certificate at {}", cert_file);
                let (cert_pem, key_pem, issuer) = Self::generate_ca()?;
                Self::save_ca(cert_p, key_p, &cert_pem, &key_pem).await?;
                Ok(Arc::new(Self {
                    ca_cert_pem: cert_pem,
                    ca_key_pem: key_pem,
                    ca_issuer: issuer,
                    cache: RwLock::new(HashMap::new()),
                    cert_path: cert_path.to_string(),
                    max_cache_size: 10_000,
                    cache_ttl_secs: 24 * 60 * 60,
                }))
            }
            // Fall back to default behaviour.
            _ => Self::new(cert_path).await,
        }
    }

    /// Write the CA certificate and key PEM bytes to the given paths and set
    /// restrictive permissions on the key file (0600 on Unix).
    async fn save_ca(
        cert_path: &Path,
        key_path: &Path,
        cert_pem: &[u8],
        key_pem: &[u8],
    ) -> crate::Result<()> {
        if let Some(parent) = cert_path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| Error::Certificate(format!("Failed to create CA cert dir: {}", e)))?;
        }
        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| Error::Certificate(format!("Failed to create CA key dir: {}", e)))?;
        }
        fs::write(cert_path, cert_pem)
            .await
            .map_err(|e| Error::Certificate(format!("Failed to write CA cert: {}", e)))?;
        write_private_key_file(key_path, key_pem).await?;
        Ok(())
    }

    /// Load existing CA certificate, preserving its actual Subject DN, key
    /// usages, and key identifier method via `rcgen::Issuer::from_ca_cert_pem`.
    async fn load_ca(
        cert_path: &Path,
        key_path: &Path,
    ) -> crate::Result<(Vec<u8>, Vec<u8>, Issuer<'static, KeyPair>)> {
        let cert_pem = fs::read(cert_path)
            .await
            .map_err(|e| Error::Certificate(format!("Failed to read CA cert: {}", e)))?;
        let key_pem = fs::read(key_path)
            .await
            .map_err(|e| Error::Certificate(format!("Failed to read CA key: {}", e)))?;

        let cert_pem_str = std::str::from_utf8(&cert_pem)
            .map_err(|e| Error::Certificate(format!("CA cert is not valid UTF-8 PEM: {}", e)))?;
        let key_pem_str = std::str::from_utf8(&key_pem)
            .map_err(|e| Error::Certificate(format!("CA key is not valid UTF-8 PEM: {}", e)))?;

        let key_pair = KeyPair::from_pem(key_pem_str)
            .map_err(|e| Error::Certificate(format!("Failed to parse CA key: {}", e)))?;

        let issuer = Issuer::from_ca_cert_pem(cert_pem_str, key_pair)
            .map_err(|e| Error::Certificate(format!("Failed to parse CA certificate: {}", e)))?;

        Ok((cert_pem, key_pem, issuer))
    }

    /// Generate a new CA certificate
    fn generate_ca() -> crate::Result<(Vec<u8>, Vec<u8>, Issuer<'static, KeyPair>)> {
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::OrganizationName, Self::ORG_NAME);
        dn.push(DnType::CommonName, "Madhyamas Root CA");
        params.distinguished_name = dn;

        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];

        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| Error::Certificate(format!("Failed to generate key pair: {}", e)))?;

        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| Error::Certificate(format!("Failed to create CA cert: {}", e)))?;

        let cert_pem = cert.pem().into_bytes();
        let key_pem = key_pair.serialize_pem().into_bytes();
        let issuer = Issuer::new(params, key_pair);

        Ok((cert_pem, key_pem, issuer))
    }

    /// Get the CA certificate in PEM format
    pub fn ca_certificate_pem(&self) -> &[u8] {
        &self.ca_cert_pem
    }

    /// Generate a leaf certificate for a specific hostname.
    ///
    /// Uses an LRU-style cache with a configurable max size (default 10K entries)
    /// and TTL (default 24h). Expired entries are evicted on access.
    pub fn generate_cert_for_host(&self, hostname: &str) -> crate::Result<GeneratedCert> {
        let hostname = crate::proxy::engine::strip_ipv6_brackets(hostname);
        // Check cache first (with TTL check)
        {
            let cache = self.cache.read();
            if let Some(entry) = cache.get(hostname) {
                let age = entry.created_at.elapsed().as_secs();
                if age < self.cache_ttl_secs {
                    return Ok(entry.cert.clone());
                }
            }
        }

        info!("Generating certificate for: {}", hostname);

        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::OrganizationName, Self::ORG_NAME);
        dn.push(DnType::CommonName, hostname);
        params.distinguished_name = dn;

        params.is_ca = rcgen::IsCa::NoCa;
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::DigitalSignature,
            rcgen::KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];

        // Add subject alternative names: emit `SanType::IpAddress` for IP
        // literals (IPv4/IPv6) and `SanType::DnsName` for DNS hostnames.
        let san = if let Ok(ip) = hostname.parse::<std::net::IpAddr>() {
            rcgen::SanType::IpAddress(ip)
        } else {
            rcgen::SanType::DnsName(
                hostname
                    .try_into()
                    .map_err(|e| Error::Certificate(format!("Invalid hostname: {:?}", e)))?,
            )
        };
        params.subject_alt_names = vec![san];

        // Generate key pair for this certificate
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| Error::Certificate(format!("Failed to generate key pair: {}", e)))?;

        // Sign with CA
        let cert = params
            .signed_by(&key_pair, &self.ca_issuer)
            .map_err(|e| Error::Certificate(format!("Failed to sign cert: {}", e)))?;

        let generated = GeneratedCert {
            certificate: cert.pem().into_bytes(),
            private_key: key_pair.serialize_pem().into_bytes(),
        };

        // Cache the certificate with eviction
        {
            let mut cache = self.cache.write();

            // Evict expired entries
            let ttl = self.cache_ttl_secs;
            cache.retain(|_, v| v.created_at.elapsed().as_secs() < ttl);

            // If still over max size, evict oldest entries
            if cache.len() >= self.max_cache_size {
                let to_remove: Vec<String> = cache
                    .iter()
                    .min_by_key(|(_, v)| v.created_at)
                    .map(|(k, _)| k.clone())
                    .into_iter()
                    .collect();
                for key in to_remove {
                    cache.remove(&key);
                }
            }

            cache.insert(
                hostname.to_string(),
                CachedCert {
                    cert: generated.clone(),
                    created_at: std::time::Instant::now(),
                },
            );
        }

        Ok(generated)
    }

    /// Clear the certificate cache
    pub fn clear_cache(&self) {
        let mut cache = self.cache.write();
        cache.clear();
        info!("Certificate cache cleared");
    }

    /// Get the path where certificates are stored
    pub fn cert_path(&self) -> &str {
        &self.cert_path
    }

    /// Get the CA private key in PEM format (for testing / verification).
    #[cfg(test)]
    fn ca_key_pem(&self) -> &[u8] {
        &self.ca_key_pem
    }
}

/// Write a PEM private key file with restrictive permissions (`0600` on Unix)
/// applied at file creation time so the key is never world-readable.
async fn write_private_key_file(path: &Path, key_pem: &[u8]) -> crate::Result<()> {
    use tokio::io::AsyncWriteExt;
    #[cfg(unix)]
    let mut file = {
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true).mode(0o600);
        opts.open(path)
            .await
            .map_err(|e| Error::Certificate(format!("Failed to create CA key file: {}", e)))?
    };
    #[cfg(not(unix))]
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .await
        .map_err(|e| Error::Certificate(format!("Failed to create CA key file: {}", e)))?;

    file.write_all(key_pem)
        .await
        .map_err(|e| Error::Certificate(format!("Failed to write CA key: {}", e)))?;
    file.flush()
        .await
        .map_err(|e| Error::Certificate(format!("Failed to flush CA key: {}", e)))?;

    // If the file already existed with looser permissions, tighten them now.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        tokio::fs::set_permissions(path, perms)
            .await
            .map_err(|e| Error::Certificate(format!("Failed to set CA key permissions: {}", e)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_ca_load_and_save() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let cert_file = tmp.path().join("ca-cert.pem");
        let key_file = tmp.path().join("ca-key.pem");

        // Generate a CA via new_with_ca_files (files don't exist yet → generate + write).
        let cert_path = tmp.path().to_string_lossy().to_string();
        let mgr = CertificateManager::new_with_ca_files(
            &cert_path,
            cert_file.to_str(),
            key_file.to_str(),
        )
        .await
        .expect("generate + save CA");
        let original_key = mgr.ca_key_pem().to_vec();

        // Files should now exist.
        assert!(cert_file.exists(), "CA cert file should exist after save");
        assert!(key_file.exists(), "CA key file should exist after save");

        // Load the CA from the written files — the key material must match.
        let mgr2 = CertificateManager::new_with_ca_files(
            &cert_path,
            cert_file.to_str(),
            key_file.to_str(),
        )
        .await
        .expect("load CA from files");
        assert_eq!(
            mgr2.ca_key_pem(),
            original_key,
            "loaded CA key must match saved key"
        );
    }
}
