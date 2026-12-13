//! The test PKI and the TLS configuration.
//!
//! The server mirrors what was probed on `api2.cursor.sh` (protocol spec §2.2): an RSA-2048
//! leaf certificate (RSA chain), TLS 1.3 and 1.2, and for TLS 1.2 only
//! `ECDHE-RSA-AES128-GCM-SHA256`. ALPN is optional: without the extension the connection is
//! HTTP/1.1, with it `h2` is selected if offered. `max_fragment_length` is not honoured
//! (rustls does not implement the extension), so records of up to 16 kB are sent.

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SanType, SerialNumber};
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{CipherSuite, ClientConfig, RootCertStore, ServerConfig};

/// Which cipher suites the server offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsProfile {
    /// What production is known to accept: TLS 1.3 AES-GCM suites and, for TLS 1.2,
    /// `ECDHE-RSA-AES128-GCM-SHA256` only (no ChaCha20, no ECDSA).
    Production,
    /// Everything the TLS library supports (still an RSA certificate).
    Wide,
}

#[derive(Clone)]
pub struct TlsMaterial {
    pub dir: PathBuf,
    /// The CA certificate to pin in a firmware test build.
    pub ca_pem: String,
    pub ca_der: Vec<u8>,
    pub leaf_der: Vec<u8>,
    leaf_key_der: Vec<u8>,
    pub sans: Vec<String>,
}

fn new_rsa_key_pem() -> Result<String, String> {
    let key = rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).map_err(|e| format!("RSA key generation: {e}"))?;
    Ok(key.to_pkcs8_pem(LineEnding::LF).map_err(|e| format!("RSA key encoding: {e}"))?.to_string())
}

fn load_or_create_key(path: &Path) -> Result<(KeyPair, String, bool), String> {
    let (pem, created) = match fs::read_to_string(path) {
        Ok(pem) => (pem, false),
        Err(_) => {
            let pem = new_rsa_key_pem()?;
            if create_private(path, pem.as_bytes())? {
                (pem, true)
            } else {
                // Another process (tests share the state directory) was first: use its key, so
                // that the CA on disk is the one every emulator serves.
                (fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?, false)
            }
        }
    };
    let key = KeyPair::from_pem_and_sign_algo(&pem, &rcgen::PKCS_RSA_SHA256).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((key, pem, created))
}

/// Creates the file unless it exists (then `false`). Written to a temporary file and linked into
/// place, so that a concurrent reader never sees half a key and a key in use is never replaced.
fn create_private(path: &Path, data: &[u8]) -> Result<bool, String> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, data).map_err(|e| format!("{}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    let linked = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Replaces a public file atomically (clients of other processes read it).
fn write_public(path: &Path, data: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, data).and_then(|()| fs::rename(&tmp, path)).map_err(|e| format!("{}: {e}", path.display()))
}

fn ca_params() -> Result<CertificateParams, String> {
    // Fixed serial and dates: with the same key the CA certificate comes out byte-identical on
    // every start (RSA PKCS#1 v1.5 signatures are deterministic), so a pinned CA stays valid.
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
    params.distinguished_name.push(DnType::OrganizationName, "fakegrok");
    params.distinguished_name.push(DnType::CommonName, "fakegrok test CA (not for production)");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    params.serial_number = Some(SerialNumber::from(vec![0x46, 0x47, 0x01]));
    params.not_before = rcgen::date_time_ymd(2024, 1, 1);
    params.not_after = rcgen::date_time_ymd(2044, 1, 1);
    Ok(params)
}

/// Loads the PKI from `dir`, creating what is missing: the CA (kept across runs so that it can
/// be pinned) and a leaf certificate for `sans` (re-issued on every start).
pub fn load_or_create(dir: &Path, sans: &[String]) -> Result<TlsMaterial, String> {
    // Several emulators in one process (tests) share a state directory.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let (ca_key, _, _) = load_or_create_key(&dir.join("ca.key.pem"))?;
    let ca_cert = ca_params()?.self_signed(&ca_key).map_err(|e| format!("CA certificate: {e}"))?;
    let ca_pem = ca_cert.pem();
    let ca_der = ca_cert.der().to_vec();
    // Only rewrite if it changed, so that file watchers and mtimes stay quiet.
    if fs::read_to_string(dir.join("ca.pem")).ok().as_deref() != Some(ca_pem.as_str()) {
        write_public(&dir.join("ca.pem"), ca_pem.as_bytes())?;
        write_public(&dir.join("ca.der"), &ca_der)?;
    }

    let (leaf_key, _, _) = load_or_create_key(&dir.join("leaf.key.pem"))?;
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
    for san in sans {
        let entry = match san.parse::<IpAddr>() {
            Ok(ip) => SanType::IpAddress(ip),
            Err(_) => SanType::DnsName(san.clone().try_into().map_err(|e| format!("subject alternative name {san:?}: {e}"))?),
        };
        params.subject_alt_names.push(entry);
    }
    params.distinguished_name.push(DnType::OrganizationName, "fakegrok");
    params.distinguished_name.push(DnType::CommonName, "fakegrok");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature, KeyUsagePurpose::KeyEncipherment];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = rcgen::date_time_ymd(2024, 1, 1);
    params.not_after = rcgen::date_time_ymd(2040, 1, 1);
    let leaf = params.signed_by(&leaf_key, &ca_cert, &ca_key).map_err(|e| format!("leaf certificate: {e}"))?;
    write_public(&dir.join("leaf.pem"), leaf.pem().as_bytes())?;

    Ok(TlsMaterial {
        dir: dir.to_owned(),
        ca_pem,
        ca_der,
        leaf_der: leaf.der().to_vec(),
        leaf_key_der: leaf_key.serialize_der(),
        sans: sans.to_vec(),
    })
}

// ring is used on purpose: it builds without cmake, and post-quantum key exchange is of no
// interest when emulating this server.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// The server-side TLS configuration.
pub fn server_config(material: &TlsMaterial, profile: TlsProfile) -> Result<Arc<ServerConfig>, String> {
    let mut provider = ring_provider();
    if profile == TlsProfile::Production {
        provider.cipher_suites.retain(|s| {
            matches!(
                s.suite(),
                CipherSuite::TLS13_AES_128_GCM_SHA256 | CipherSuite::TLS13_AES_256_GCM_SHA384 | CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256
            )
        });
    }
    // The leaf alone, as a typical small chain; the client holds the CA.
    let chain = vec![CertificateDer::from(material.leaf_der.clone())];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(material.leaf_key_der.clone()));
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| e.to_string())?;
    // As production: `h2` if the client offers it (no client of this repository does).
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// A client configuration that trusts only the given CA. `alpn` empty = no ALPN extension, as
/// the device does.
pub fn client_config(ca_der: &[u8], alpn: &[&str]) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca_der.to_vec())).map_err(|e| e.to_string())?;
    let mut config = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ca_is_stable_across_starts_and_leaf_follows_the_sans() {
        let dir = tempfile::tempdir().unwrap();
        let first = load_or_create(dir.path(), &["localhost".into(), "127.0.0.1".into()]).unwrap();
        let second = load_or_create(dir.path(), &["localhost".into(), "10.0.2.2".into(), "api2.cursor.sh".into()]).unwrap();
        assert_eq!(first.ca_der, second.ca_der, "the pinned CA must not change");
        assert_ne!(first.leaf_der, second.leaf_der);
        assert_eq!(fs::read_to_string(dir.path().join("ca.pem")).unwrap(), first.ca_pem);
        assert_eq!(fs::read(dir.path().join("ca.der")).unwrap(), first.ca_der);
        assert!(first.ca_pem.starts_with("-----BEGIN CERTIFICATE-----"));
        server_config(&second, TlsProfile::Production).unwrap();
        server_config(&second, TlsProfile::Wide).unwrap();
        client_config(&second.ca_der, &[]).unwrap();
    }
}
