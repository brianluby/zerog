use anyhow::{Context, Result, anyhow};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64_STANDARD};
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, KeyUsagePurpose};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{debug, info, warn};

use crate::core::config::home_dir;
use crate::core::secure_fs::{restrict_permissions, write_private_file};

const KNOWN_PEERS_FILE: &str = "known_peers.toml";
const SELF_CERT_FILE: &str = "self.der";
const SELF_KEY_FILE: &str = "self.key";
const PEERS_DIR: &str = "peers";

/// SHA-256 fingerprint of a DER certificate, as persisted in the trust store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 32]);

/// SHA-256 of the DER bytes — the only fingerprint definition in the system.
pub fn fingerprint_of(certificate_der: &[u8]) -> Fingerprint {
    let digest = Sha256::digest(certificate_der);
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest);
    Fingerprint(bytes)
}

/// Persisted trust-store form: `sha256:` + standard base64 of the 32 bytes.
pub fn fingerprint_to_persisted(fingerprint: &Fingerprint) -> String {
    format!("sha256:{}", BASE64_STANDARD.encode(fingerprint.0))
}

/// Inverse of [`fingerprint_to_persisted`]; `None` for a missing prefix, a
/// base64 decode failure, or a decoded length other than 32 bytes — the
/// trust-store load skips (with a warning) exactly those entries.
pub fn fingerprint_from_persisted(text: &str) -> Option<Fingerprint> {
    let encoded = text.strip_prefix("sha256:")?;
    let bytes = BASE64_STANDARD.decode(encoded).ok()?;
    let bytes: [u8; 32] = bytes.try_into().ok()?;
    Some(Fingerprint(bytes))
}

/// The self-signed certificate/key pair created before the endpoint exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCertificatePair {
    pub certificate_der: Vec<u8>,
    pub private_key_der: Vec<u8>,
}

/// Every certificate file location, resolved once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateLocations {
    pub cert_dir: PathBuf,
    pub self_certificate_file: PathBuf,
    pub self_key_file: PathBuf,
    pub trust_store_file: PathBuf,
    pub peer_certificate_dir: PathBuf,
}

impl CertificateLocations {
    pub fn new(cert_dir: PathBuf) -> Self {
        Self {
            self_certificate_file: cert_dir.join(SELF_CERT_FILE),
            self_key_file: cert_dir.join(SELF_KEY_FILE),
            trust_store_file: cert_dir.join(KNOWN_PEERS_FILE),
            peer_certificate_dir: cert_dir.join(PEERS_DIR),
            cert_dir,
        }
    }

    pub fn peer_certificate_file(&self, peer_id: &str) -> PathBuf {
        self.peer_certificate_dir.join(format!("{peer_id}.der"))
    }
}

/// Resolves the certificate directory: a non-empty `ZEROG_CERT_DIR` wins
/// outright; otherwise `<base>/zerog/certs`, falling back to the legacy
/// `<base>/mouse-thing/certs` only when the new directory is absent and the
/// legacy one exists.
pub fn resolve_certificate_locations() -> CertificateLocations {
    if let Some(dir) = std::env::var_os("ZEROG_CERT_DIR").filter(|p| !p.is_empty()) {
        return CertificateLocations::new(PathBuf::from(dir));
    }
    let base = home_dir()
        .map(|h| {
            #[cfg(target_os = "macos")]
            {
                h.join("Library").join("Application Support")
            }
            #[cfg(not(target_os = "macos"))]
            {
                std::env::var_os("APPDATA")
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
                    .or_else(|| {
                        std::env::var_os("XDG_CONFIG_HOME")
                            .filter(|p| !p.is_empty())
                            .map(PathBuf::from)
                    })
                    .or_else(dirs::config_dir)
                    .unwrap_or_else(|| h.join(".config"))
            }
        })
        .unwrap_or_else(|_| {
            std::env::var_os("APPDATA")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .or_else(dirs::config_dir)
                .unwrap_or_else(|| PathBuf::from("."))
        });
    let new_path = base.join("zerog").join("certs");
    if !new_path.exists() {
        let legacy_path = base.join("mouse-thing").join("certs");
        if legacy_path.exists() {
            return CertificateLocations::new(legacy_path);
        }
    }
    CertificateLocations::new(new_path)
}

/// Whether a presented certificate matches the pin for a peer. Trust needs
/// all three facts at once: pinned, and the presented fingerprint equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinCheck {
    Trusted,
    NotPinned,
    PinnedFingerprintDiffers,
}

/// Outcome of pinning a presented certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustOutcome {
    NewlyPinned,
    AlreadyPinnedSame,
    AlreadyPinnedDifferent,
}

#[derive(Debug)]
pub enum CertificateFilesError {
    Io(String),
    Parse(String),
    AlreadyPinnedDifferent { peer_id: String },
}

impl std::fmt::Display for CertificateFilesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(message) | Self::Parse(message) => f.write_str(message),
            Self::AlreadyPinnedDifferent { peer_id } => {
                write!(f, "peer {peer_id} already trusted with different certificate")
            }
        }
    }
}

impl std::error::Error for CertificateFilesError {}

pub struct CertificateStore {
    locations: CertificateLocations,
    known_peers: HashMap<String, Fingerprint>,
    dirty: Arc<AtomicBool>,
    self_cert_der: Option<Vec<u8>>,
    self_key_der: Option<Vec<u8>>,
}

impl CertificateStore {
    pub fn load_or_create(base_path: &std::path::Path) -> Result<Self> {
        let locations = CertificateLocations::new(base_path.to_path_buf());
        fs::create_dir_all(base_path)
            .with_context(|| format!("failed to create cert directory: {:?}", base_path))?;
        if let Err(e) = restrict_permissions(base_path, 0o700) {
            warn!(error = %e, path = ?base_path, "failed to restrict cert directory permissions");
        }

        let known_peers_path = &locations.trust_store_file;
        let known_peers = if known_peers_path.exists() {
            Self::load_known_peers(known_peers_path)?
        } else {
            HashMap::new()
        };

        let self_cert_path = &locations.self_certificate_file;
        let self_key_path = &locations.self_key_file;

        let self_cert_der = if self_cert_path.exists() {
            Some(fs::read(&self_cert_path).context("failed to read self certificate")?)
        } else {
            None
        };

        let self_key_der = if self_key_path.exists() {
            // Remediate keys created before restrictive permissions were applied.
            if let Err(e) = restrict_permissions(&self_key_path, 0o600) {
                warn!(error = %e, path = ?self_key_path, "failed to restrict private key permissions");
            }
            Some(fs::read(&self_key_path).context("failed to read self private key")?)
        } else {
            None
        };

        if known_peers_path.exists()
            && let Err(e) = restrict_permissions(&known_peers_path, 0o600)
        {
            warn!(error = %e, path = ?known_peers_path, "failed to restrict known peers permissions");
        }

        Ok(Self {
            locations,
            known_peers,
            dirty: Arc::new(AtomicBool::new(false)),
            self_cert_der,
            self_key_der,
        })
    }

    /// Returns the cached pair when both halves are present; otherwise
    /// generates a fresh pair and overwrites both files (a lone half-pair
    /// is treated as no pair).
    pub fn self_certificate_pair(
        &mut self,
        peer_id: &str,
    ) -> Result<SelfCertificatePair> {
        if let (Some(cert_der), Some(key_der)) = (&self.self_cert_der, &self.self_key_der) {
            return Ok(SelfCertificatePair {
                certificate_der: cert_der.clone(),
                private_key_der: key_der.clone(),
            });
        }

        let (cert_der, key_der) = generate_self_signed_cert(peer_id)?;
        let cert_path = &self.locations.self_certificate_file;
        let key_path = &self.locations.self_key_file;

        fs::write(cert_path, &cert_der)
            .with_context(|| format!("failed to write self certificate to {:?}", cert_path))?;
        write_private_file(key_path, &key_der)
            .with_context(|| format!("failed to write self private key to {:?}", key_path))?;

        self.self_cert_der = Some(cert_der.clone());
        self.self_key_der = Some(key_der.clone());

        info!(peer_id = %peer_id, "generated new self-signed certificate");

        Ok(SelfCertificatePair {
            certificate_der: cert_der,
            private_key_der: key_der,
        })
    }

    pub fn has_pin(&self, peer_id: &str) -> bool {
        self.known_peers.contains_key(peer_id)
    }

    pub fn pin_check(&self, peer_id: &str, presented_der: &[u8]) -> PinCheck {
        match self.known_peers.get(peer_id) {
            None => PinCheck::NotPinned,
            Some(pinned) if *pinned == fingerprint_of(presented_der) => PinCheck::Trusted,
            Some(_) => PinCheck::PinnedFingerprintDiffers,
        }
    }

    pub fn trust_presented(
        &mut self,
        peer_id: &str,
        presented_der: &[u8],
    ) -> Result<TrustOutcome, CertificateFilesError> {
        let fingerprint = fingerprint_of(presented_der);

        if let Some(existing) = self.known_peers.get(peer_id) {
            if *existing != fingerprint {
                return Err(CertificateFilesError::AlreadyPinnedDifferent {
                    peer_id: peer_id.to_string(),
                });
            }
            debug!(peer_id = %peer_id, "peer already trusted with same certificate");
            return Ok(TrustOutcome::AlreadyPinnedSame);
        }

        self.known_peers.insert(peer_id.to_string(), fingerprint);
        self.dirty.store(true, Ordering::Relaxed);

        let peer_cert_path = self.locations.peer_certificate_file(peer_id);
        if let Some(parent) = peer_cert_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CertificateFilesError::Io(format!(
                    "failed to create peer certificate directory {:?}: {}",
                    parent, e
                ))
            })?;
            if let Err(e) = restrict_permissions(parent, 0o700) {
                warn!(error = %e, path = ?parent, "failed to restrict peer certificate directory permissions");
            }
        }
        fs::write(&peer_cert_path, presented_der).map_err(|e| {
            CertificateFilesError::Io(format!(
                "failed to write peer certificate to {:?}: {}",
                peer_cert_path, e
            ))
        })?;

        info!(peer_id = %peer_id, "trusted new peer certificate");
        Ok(TrustOutcome::NewlyPinned)
    }

    pub fn remove_pin(&mut self, peer_id: &str) {
        if self.known_peers.remove(peer_id).is_some() {
            self.dirty.store(true, Ordering::Relaxed);

            let peer_cert_path = self.locations.peer_certificate_file(peer_id);
            if peer_cert_path.exists()
                && let Err(e) = fs::remove_file(&peer_cert_path)
            {
                warn!(error = %e, path = ?peer_cert_path, "failed to remove peer certificate file");
            }

            info!(peer_id = %peer_id, "removed peer from trusted list");
        }
    }

    /// Rewrites the trust store when dirty. The dirty flag is intentionally
    /// not cleared (repeated persists rewrite identical content) and `Drop`
    /// persists again — both pinned by the spec.
    pub fn persist_trust_store(&self) -> Result<()> {
        if !self.dirty.load(Ordering::Relaxed) {
            return Ok(());
        }

        let known_peers_path = &self.locations.trust_store_file;

        let mut toml_content = String::from("version = 1\n\n[peers]\n");

        for (peer_id, fingerprint) in &self.known_peers {
            toml_content.push_str(&format!(
                "{} = \"{}\"\n",
                toml::Value::String(peer_id.clone()),
                fingerprint_to_persisted(fingerprint)
            ));
        }

        write_private_file(known_peers_path, toml_content.as_bytes()).with_context(|| {
            format!("failed to write known peers to {:?}", known_peers_path)
        })?;

        debug!(path = ?known_peers_path, count = self.known_peers.len(), "persisted known peers");
        Ok(())
    }

    pub fn get_self_fingerprint(&self) -> Option<Fingerprint> {
        self.self_cert_der.as_ref().map(|der| fingerprint_of(der))
    }

    pub fn get_self_cert_der(&self) -> Option<&[u8]> {
        self.self_cert_der.as_deref()
    }

    pub fn get_self_key_der(&self) -> Option<&[u8]> {
        self.self_key_der.as_deref()
    }

    fn load_known_peers(path: &std::path::Path) -> Result<HashMap<String, Fingerprint>> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read known peers from {:?}", path))?;

        let value: toml::Value = toml::from_str(&content)
            .with_context(|| format!("failed to parse known peers TOML from {:?}", path))?;

        let mut peers = HashMap::new();

        if let Some(peers_table) = value.get("peers").and_then(|v| v.as_table()) {
            for (peer_id, fp_value) in peers_table {
                let Some(fp_str) = fp_value.as_str() else {
                    continue;
                };
                match fingerprint_from_persisted(fp_str) {
                    Some(fingerprint) => {
                        peers.insert(peer_id.clone(), fingerprint);
                    }
                    None => {
                        warn!(peer_id = %peer_id, fp = %fp_str, "malformed fingerprint, skipping");
                    }
                }
            }
        }

        debug!(path = ?path, count = peers.len(), "loaded known peers");
        Ok(peers)
    }
}

impl Drop for CertificateStore {
    fn drop(&mut self) {
        if self.dirty.load(Ordering::Relaxed)
            && let Err(e) = self.persist_trust_store()
        {
            warn!(error = %e, "failed to persist certificate store on drop");
        }
    }
}

fn generate_self_signed_cert(peer_id: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut params = CertificateParams::new(vec![])
        .map_err(|e| anyhow!("failed to create certificate params: {}", e))?;
    params.distinguished_name.push(DnType::CommonName, peer_id);
    params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ClientAuth);

    let key_pair =
        KeyPair::generate().map_err(|e| anyhow!("failed to generate key pair: {}", e))?;

    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| anyhow!("failed to sign certificate: {}", e))?;

    let cert_der = cert.der().to_vec();
    let key_der = key_pair.serialize_der();

    Ok((cert_der, key_der))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn cert_store_tofu_first_connection_trusts_any_cert() {
        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();

        let (cert_der, _) = generate_self_signed_cert("test-peer").unwrap();
        assert!(!store.has_pin("test-peer"));

        store.trust_presented("test-peer", &cert_der).unwrap();
        assert!(store.has_pin("test-peer"));
        assert_eq!(store.pin_check("test-peer", &cert_der), PinCheck::Trusted);
    }

    #[test]
    fn cert_store_rejects_changed_fingerprint() {
        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();

        let (cert1, _) = generate_self_signed_cert("peer-a").unwrap();
        let (cert2, _) = generate_self_signed_cert("peer-a").unwrap();

        store.trust_presented("peer-a", &cert1).unwrap();
        assert_eq!(store.pin_check("peer-a", &cert2), PinCheck::PinnedFingerprintDiffers);
    }

    #[test]
    fn cert_store_persists_across_reloads() {
        let dir = TempDir::new().unwrap();
        let (cert_der, _) = generate_self_signed_cert("persist-peer").unwrap();

        {
            let mut store = CertificateStore::load_or_create(dir.path()).unwrap();
            store.trust_presented("persist-peer", &cert_der).unwrap();
            store.persist_trust_store().unwrap();
        }

        let store = CertificateStore::load_or_create(dir.path()).unwrap();
        assert!(store.has_pin("persist-peer"));
        assert_eq!(store.pin_check("persist-peer", &cert_der), PinCheck::Trusted);
    }

    #[test]
    fn cert_store_removes_peer() {
        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();

        let (cert_der, _) = generate_self_signed_cert("remove-peer").unwrap();
        store.trust_presented("remove-peer", &cert_der).unwrap();
        assert!(store.has_pin("remove-peer"));

        store.remove_pin("remove-peer");
        assert!(!store.has_pin("remove-peer"));
    }

    #[test]
    fn cert_store_generates_self_cert() {
        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();

        let cert_der = store
            .self_certificate_pair("my-peer-id")
            .unwrap()
            .certificate_der;
        assert!(!cert_der.is_empty());

        let fingerprint = store.get_self_fingerprint().unwrap();
        assert_ne!(fingerprint, Fingerprint([0u8; 32]));
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_restricted_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();
        let _ = store.self_certificate_pair("perm-peer").unwrap();
        store.trust_presented("other-peer", b"not-a-real-cert").unwrap();
        store.persist_trust_store().unwrap();

        let dir_mode = fs::metadata(dir.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "cert directory must not be world accessible");

        let key_mode = fs::metadata(dir.path().join(SELF_KEY_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(key_mode, 0o600, "private key must be owner-only");

        let known_peers_mode = fs::metadata(dir.path().join(KNOWN_PEERS_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(known_peers_mode, 0o600, "known peers must be owner-only");
    }

    #[test]
    fn cert_store_get_self_fingerprint_after_generation() {
        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();
        let _ = store.self_certificate_pair("peer-self").unwrap();
        assert!(store.get_self_fingerprint().is_some());
    }

    #[test]
    fn cert_store_reuses_self_cert() {
        let dir = TempDir::new().unwrap();

        let cert_der1 = {
            let mut store = CertificateStore::load_or_create(dir.path()).unwrap();
            store
                .self_certificate_pair("my-peer-id")
                .unwrap()
                .certificate_der
        };

        let cert_der2 = {
            let mut store = CertificateStore::load_or_create(dir.path()).unwrap();
            store
                .self_certificate_pair("my-peer-id")
                .unwrap()
                .certificate_der
        };

        assert_eq!(cert_der1, cert_der2);
    }

    #[test]
    fn fingerprint_is_consistent() {
        let (cert_der, _) = generate_self_signed_cert("test").unwrap();
        let fp1 = fingerprint_of(&cert_der);
        let fp2 = fingerprint_of(&cert_der);
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn different_certs_have_different_fingerprints() {
        let (cert1, _) = generate_self_signed_cert("peer1").unwrap();
        let (cert2, _) = generate_self_signed_cert("peer2").unwrap();
        let fp1 = fingerprint_of(&cert1);
        let fp2 = fingerprint_of(&cert2);
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn fingerprint_persisted_roundtrip_and_rejects_malformed() {
        let fingerprint = fingerprint_of(b"any-der-bytes");
        let persisted = fingerprint_to_persisted(&fingerprint);
        assert!(persisted.starts_with("sha256:"));
        assert_eq!(fingerprint_from_persisted(&persisted), Some(fingerprint));
        assert_eq!(fingerprint_from_persisted("no-prefix"), None);
        assert_eq!(fingerprint_from_persisted("sha256:not!base64"), None);
        assert_eq!(
            fingerprint_from_persisted(&format!("sha256:{}", BASE64_STANDARD.encode([1u8; 31]))),
            None
        );
    }

    #[test]
    fn pin_check_distinguishes_all_three_states() {
        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();
        let (cert1, _) = generate_self_signed_cert("peer-x").unwrap();
        let (cert2, _) = generate_self_signed_cert("peer-x").unwrap();

        assert_eq!(store.pin_check("peer-x", &cert1), PinCheck::NotPinned);
        assert_eq!(
            store.trust_presented("peer-x", &cert1).unwrap(),
            TrustOutcome::NewlyPinned
        );
        assert_eq!(store.pin_check("peer-x", &cert1), PinCheck::Trusted);
        assert_eq!(
            store.pin_check("peer-x", &cert2),
            PinCheck::PinnedFingerprintDiffers
        );
        assert_eq!(
            store.trust_presented("peer-x", &cert1).unwrap(),
            TrustOutcome::AlreadyPinnedSame
        );
    }

    #[test]
    fn trust_presented_different_cert_errors_with_exact_message_and_keeps_pin() {
        let dir = TempDir::new().unwrap();
        let mut store = CertificateStore::load_or_create(dir.path()).unwrap();
        let (cert1, _) = generate_self_signed_cert("peer-y").unwrap();
        let (cert2, _) = generate_self_signed_cert("peer-y").unwrap();

        store.trust_presented("peer-y", &cert1).unwrap();
        let error = store.trust_presented("peer-y", &cert2).unwrap_err();
        assert_eq!(
            error.to_string(),
            "peer peer-y already trusted with different certificate"
        );
        assert_eq!(store.pin_check("peer-y", &cert1), PinCheck::Trusted);
    }

    #[test]
    fn key_format_works_with_rustls() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let (cert_der, key_der) = generate_self_signed_cert("test").unwrap();

        let key = rustls::pki_types::PrivateKeyDer::try_from(key_der.clone())
            .expect("key should parse as PrivateKeyDer");

        let cert = rustls::pki_types::CertificateDer::from(cert_der.clone());

        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .expect("should create server config with cert and key");

        let _quic_config = quinn::crypto::rustls::QuicServerConfig::try_from(server_config)
            .expect("should create QUIC server config");
    }
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;
    use crate::platform::shared::quic::endpoint::Endpoint;

    #[test]
    fn quic_endpoint_creation_works() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime should build");

        rt.block_on(async {
            let dir = tempfile::TempDir::new().unwrap();
            let cert_store = CertificateStore::load_or_create(dir.path()).unwrap();
            let endpoint = Endpoint::create(cert_store, "test-peer", 0);

            if let Err(e) = endpoint {
                panic!("failed to create endpoint: {e:?}");
            }
        });
    }
}
