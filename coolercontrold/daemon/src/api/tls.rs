// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::cc_fs;
use crate::hashutil;
use crate::paths;
use anyhow::{anyhow, Context, Result};
use log::info;
use rcgen::{CertificateParams, CertifiedKey, DistinguishedName, DnType, KeyPair};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const DEFAULT_CERT_FILE: &str = "coolercontrol.crt";
const DEFAULT_KEY_FILE: &str = "coolercontrol.key";

pub fn default_cert_path() -> PathBuf {
    paths::config_dir().join(DEFAULT_CERT_FILE)
}

pub fn default_key_path() -> PathBuf {
    paths::config_dir().join(DEFAULT_KEY_FILE)
}

/// The fingerprint of the certificate this daemon is serving, once TLS has been set up.
///
/// Read-mostly and fixed for the process' lifetime, since the certificate is loaded once
/// at startup and never reloaded.
static SERVED_FINGERPRINT: OnceLock<String> = OnceLock::new();

/// Records the fingerprint being served, so the API can report it without re-reading and
/// re-parsing the certificate on every settings request.
pub fn set_served_fingerprint(fingerprint: String) {
    let _ = SERVED_FINGERPRINT.set(fingerprint);
}

/// The fingerprint this daemon serves, or `None` when TLS is disabled.
pub fn served_fingerprint() -> Option<&'static str> {
    SERVED_FINGERPRINT.get().map(String::as_str)
}

/// The SHA-256 fingerprint of the certificate this daemon serves.
///
/// A remote daemon pins this value on first contact, and the desktop app shows the same
/// value in the same format, so it has to be reachable by a user who wants to verify a
/// pin. Nothing else in the daemon publishes it: a user on a headless server has only the
/// log, which is exactly the case federation targets are deployed in.
pub async fn certificate_fingerprint(cert_path: &Path) -> Option<String> {
    let pem = cc_fs::read_txt(cert_path).await.ok()?;
    let der = CertificateDer::pem_slice_iter(pem.as_bytes())
        .next()?
        .ok()?;
    Some(hashutil::to_fingerprint(der.as_ref()))
}

pub async fn ensure_certificates(
    cert_path: Option<String>,
    key_path: Option<String>,
) -> Result<(PathBuf, PathBuf)> {
    let cert_path = cert_path.map_or_else(default_cert_path, PathBuf::from);
    let key_path = key_path.map_or_else(default_key_path, PathBuf::from);
    let cert_exists = cert_path.exists();
    let key_exists = key_path.exists();
    if cert_exists && key_exists {
        info!("Using existing TLS certificates");
        return Ok((cert_path, key_path));
    }
    if cert_exists != key_exists {
        return Err(anyhow!(
            "TLS configuration error: certificate and key files must both exist or both be absent. \
             cert exists: {cert_exists}, key exists: {key_exists}"
        ));
    }

    info!("Generating self-signed TLS certificate...");
    let CertifiedKey { cert, signing_key } = generate_self_signed_cert()?;

    cc_fs::write_string(&cert_path, cert.pem())
        .await
        .with_context(|| format!("Writing TLS certificate to {}", cert_path.display()))?;
    cc_fs::write_private_atomic(&key_path, signing_key.serialize_pem().into_bytes())
        .await
        .with_context(|| format!("Writing TLS private key to {}", key_path.display()))?;

    info!(
        "Generated self-signed TLS certificate: {}",
        cert_path.display()
    );
    info!("Generated TLS private key: {}", key_path.display());
    Ok((cert_path, key_path))
}

fn generate_self_signed_cert() -> Result<CertifiedKey<KeyPair>> {
    let params = self_signed_params()?;
    let signing_key = KeyPair::generate()?;
    let cert = params
        .self_signed(&signing_key)
        .context("Failed to generate self-signed certificate")?;
    Ok(CertifiedKey { cert, signing_key })
}

fn self_signed_params() -> Result<CertificateParams> {
    let mut distinguished_name = DistinguishedName::new();
    distinguished_name.push(DnType::CommonName, "CoolerControl self signed cert");
    distinguished_name.push(DnType::OrganizationName, "CoolerControl");
    let subject_alt_names = vec![
        // standard localhost DNS names
        "localhost".to_string(),
        "localhost4".to_string(),
        "localhost6".to_string(),
        "localhost.localdomain".to_string(),
        "localhost4.localdomain4".to_string(),
        "localhost6.localdomain6".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    let mut params = CertificateParams::new(subject_alt_names)?;
    params.distinguished_name = distinguished_name;
    Ok(params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::SanType;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[test]
    fn test_generate_certificates() {
        crate::rt::test_runtime(async {
            let temp_dir = tempdir().unwrap();
            let cert_path = temp_dir.path().join("test.crt");
            let key_path = temp_dir.path().join("test.key");

            let (result_cert, result_key) = ensure_certificates(
                Some(cert_path.to_str().unwrap().to_string()),
                Some(key_path.to_str().unwrap().to_string()),
            )
            .await
            .unwrap();

            assert!(result_cert.exists());
            assert!(&result_key.exists());

            let cert_content = std::fs::read_to_string(&result_cert).unwrap();
            let key_content = std::fs::read_to_string(&result_key).unwrap();

            assert!(cert_content.contains("BEGIN CERTIFICATE"));
            assert!(key_content.contains("BEGIN PRIVATE KEY"));

            let key_permissions = std::fs::metadata(&result_key).unwrap().permissions();
            assert_eq!(key_permissions.mode() & 0o777, cc_fs::PRIVATE_MODE);
        });
    }

    /// Goal: the private key never sits in a file created in place, which is readable at the
    /// umask mode until its chmod. Method: watch the directory while certificates are
    /// generated; the key must only be renamed in.
    #[cfg(feature = "gated-tests")]
    #[test]
    fn generated_key_is_renamed_into_place() {
        use std::ops::Not;
        crate::rt::test_runtime(async {
            let temp_dir = tempdir().unwrap();
            let cert_path = temp_dir.path().join("test.crt");
            let key_path = temp_dir.path().join("test.key");
            let watch = crate::cc_fs::CreateWatch::new(temp_dir.path());

            ensure_certificates(
                Some(cert_path.to_str().unwrap().to_string()),
                Some(key_path.to_str().unwrap().to_string()),
            )
            .await
            .unwrap();

            let created_names = watch.created_names();
            assert!(created_names.iter().any(|name| name == "test.crt"));
            assert!(created_names.iter().any(|name| name == "test.key").not());
        });
    }

    /// Goal: a change to the generated names never churns a certificate already in use, which
    /// a remote daemon may have pinned. Method: an existing pair comes back byte for byte.
    #[test]
    fn existing_certificates_are_kept() {
        crate::rt::test_runtime(async {
            let temp_dir = tempdir().unwrap();
            let cert_path = temp_dir.path().join("test.crt");
            let key_path = temp_dir.path().join("test.key");
            std::fs::write(&cert_path, "existing cert").unwrap();
            std::fs::write(&key_path, "existing key").unwrap();

            let (result_cert, result_key) = ensure_certificates(
                Some(cert_path.to_str().unwrap().to_string()),
                Some(key_path.to_str().unwrap().to_string()),
            )
            .await
            .unwrap();

            assert_eq!(result_cert, cert_path);
            assert_eq!(result_key, key_path);
            assert_eq!(
                std::fs::read_to_string(&cert_path).unwrap(),
                "existing cert"
            );
            assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "existing key");
        });
    }

    /// Goal: the certificate names only addresses a client can connect to. Method: every IP SAN
    /// of the generated params is loopback, and both loopback addresses are there.
    #[test]
    fn self_signed_cert_ip_names_are_loopback_only() {
        let params = self_signed_params().unwrap();
        let ips: Vec<IpAddr> = params
            .subject_alt_names
            .iter()
            .filter_map(|san| match san {
                SanType::IpAddress(ip) => Some(*ip),
                _ => None,
            })
            .collect();
        assert!(ips.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(ips.contains(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(ips.iter().all(IpAddr::is_loopback), "{ips:?}");
    }

    /// Goal: the TLS half of the claim that gRPC needs no transport of its own. gRPC
    /// requires HTTP/2, so the listener must offer `h2` via ALPN; if it advertised only
    /// `http/1.1`, every TLS gRPC client would fail to negotiate. The order matters too:
    /// `h2` must be preferred, or a client that accepts either settles on HTTP/1.1 and
    /// gRPC breaks on an otherwise working server.
    #[test]
    fn tls_config_advertises_http2_first() {
        let CertifiedKey { cert, signing_key } = generate_self_signed_cert().unwrap();
        // `from_pem` parses in memory, but is async, and the rustls config it builds is
        // the same one `tls_config` hands the server.
        let config = crate::cc_fs::sidecar_fs::test_runtime(async {
            axum_server::tls_rustls::RustlsConfig::from_pem(
                cert.pem().into_bytes(),
                signing_key.serialize_pem().into_bytes(),
            )
            .await
            .unwrap()
        });

        let alpn = &config.get_inner().alpn_protocols;
        assert_eq!(alpn.first().map(Vec::as_slice), Some(b"h2".as_slice()));
        assert!(alpn.iter().any(|protocol| protocol == b"http/1.1"));
    }
}
