//! Integration tests for the QUIC transport layer and its authentication.
//!
//! These tests require the `quic` feature:
//!   cargo test -p talos-common --features quic --test quic_transport

#![cfg(feature = "quic")]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::CertifiedKey;
use talos_common::config::{CertFingerprint, QuicClientSettings, QuicTransportConfig};
use talos_common::protocol::hello::agent_handshake;
use talos_common::session::QuicProtocolClient;
use talos_common::transport::certs;
use talos_common::transport::quic::QuicTransport;
use tempfile::TempDir;
use tokio::task::JoinHandle;

/// A certificate and key made by the same code as `talos-cli gen-cert`.
struct Identity {
    dir: TempDir,
    fingerprint: CertFingerprint,
}

impl Identity {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fingerprint = certs::write_self_signed(dir.path()).unwrap();
        Self { dir, fingerprint }
    }

    fn cert(&self) -> PathBuf {
        self.dir.path().join("cert.pem")
    }

    fn key(&self) -> PathBuf {
        self.dir.path().join("key.pem")
    }

    /// Rewrite both files as DER and return their paths.
    fn der(&self) -> (PathBuf, PathBuf) {
        let (chain, key) = certs::load_cert_and_key(self.cert(), self.key()).unwrap();
        let paths = (
            self.dir.path().join("cert.der"),
            self.dir.path().join("key.der"),
        );
        std::fs::write(&paths.0, &chain[0]).unwrap();
        std::fs::write(&paths.1, key.secret_der()).unwrap();
        paths
    }
}

fn agent_config(cert: &Path, key: &Path, allowed: &[CertFingerprint]) -> QuicTransportConfig {
    QuicTransportConfig {
        bind_addr: "127.0.0.1:0".into(),
        cert_path: Some(cert.display().to_string()),
        key_path: Some(key.display().to_string()),
        allowed_clients: allowed.to_vec(),
        insecure: false,
    }
}

fn client_settings(cert: &Path, key: &Path, pins: &[CertFingerprint]) -> QuicClientSettings {
    QuicClientSettings {
        cert_path: Some(cert.into()),
        key_path: Some(key.into()),
        server_fingerprints: pins.to_vec(),
        ..Default::default()
    }
}

/// Bind an agent endpoint that takes one client through the Hello exchange.
/// The task returns the agent's view: an error if it refused the client.
async fn serve_one(config: &QuicTransportConfig) -> (SocketAddr, JoinHandle<Result<(), String>>) {
    let endpoint = QuicTransport::bind(config).await.unwrap();
    let addr = endpoint.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let conn = endpoint
            .accept()
            .await
            .unwrap()
            .await
            .map_err(|e| e.to_string())?;
        let (mut send, mut recv) = conn.accept_bi().await.map_err(|e| e.to_string())?;
        agent_handshake(&mut recv, &mut send)
            .await
            .map_err(|e| e.to_string())?;
        // Returning drops the connection, so let our Hello arrive first.
        let _ = send.finish();
        let _ = send.stopped().await;
        Ok(())
    });
    (addr, task)
}

/// Connect as an application would; returns both sides' outcome.
async fn attempt(
    agent: &QuicTransportConfig,
    client: &QuicClientSettings,
) -> (Result<(), String>, Result<(), String>) {
    let (addr, task) = serve_one(agent).await;
    let limit = Duration::from_secs(10);
    let client = tokio::time::timeout(
        limit,
        QuicProtocolClient::connect(&addr.to_string(), client),
    )
    .await
    .expect("client timed out")
    .map(drop)
    .map_err(|e| e.to_string());
    let agent = tokio::time::timeout(limit, task)
        .await
        .expect("agent timed out")
        .unwrap();
    (client, agent)
}

#[tokio::test]
async fn right_credentials_connect_as_pem_and_der() {
    let (agent, client) = (Identity::new(), Identity::new());
    let (agent_cert, agent_key) = agent.der();
    let (client_cert, client_key) = client.der();
    let allowed = [client.fingerprint];
    let pins = [Identity::new().fingerprint, agent.fingerprint];

    for (agent_cfg, client_cfg) in [
        (
            agent_config(&agent.cert(), &agent.key(), &allowed),
            client_settings(&client.cert(), &client.key(), &pins),
        ),
        (
            agent_config(&agent_cert, &agent_key, &allowed),
            client_settings(&client_cert, &client_key, &pins),
        ),
    ] {
        let (c, a) = attempt(&agent_cfg, &client_cfg).await;
        c.unwrap();
        a.unwrap();
    }
}

#[tokio::test]
async fn client_without_a_certificate_is_refused() {
    let agent = Identity::new();
    let config = agent_config(&agent.cert(), &agent.key(), &[Identity::new().fingerprint]);
    // `insecure` on the client must not get it past the agent.
    let settings = QuicClientSettings {
        insecure: true,
        ..Default::default()
    };
    let (client, agent) = attempt(&config, &settings).await;
    let client = client.unwrap_err();
    assert!(
        client.contains("refused this client's certificate"),
        "{client}"
    );
    agent.unwrap_err();
}

#[tokio::test]
async fn unlisted_client_certificate_is_refused_by_name() {
    let (agent, client) = (Identity::new(), Identity::new());
    let config = agent_config(&agent.cert(), &agent.key(), &[Identity::new().fingerprint]);
    let settings = client_settings(&client.cert(), &client.key(), &[agent.fingerprint]);
    let (client_err, agent_err) = attempt(&config, &settings).await;
    for err in [client_err.unwrap_err(), agent_err.unwrap_err()] {
        assert!(err.contains("allowed_clients"), "{err}");
        assert!(err.contains(&client.fingerprint.to_string()), "{err}");
    }
}

#[tokio::test]
async fn wrong_server_pin_is_refused() {
    let (agent, client) = (Identity::new(), Identity::new());
    let config = agent_config(&agent.cert(), &agent.key(), &[client.fingerprint]);
    let settings = client_settings(&client.cert(), &client.key(), &[client.fingerprint]);
    let (client_err, agent_err) = attempt(&config, &settings).await;
    let err = client_err.unwrap_err();
    assert!(err.contains("server_fingerprints"), "{err}");
    assert!(err.contains(&agent.fingerprint.to_string()), "{err}");
    agent_err.unwrap_err();
}

/// Presents `cert` while signing with a key that doesn't belong to it.
#[derive(Debug)]
struct Impostor(Arc<CertifiedKey>);

impl Impostor {
    fn new(cert: &Path, key: &Path) -> Arc<Self> {
        let key = PrivateKeyDer::from_pem_file(key).unwrap();
        Arc::new(Self(Arc::new(CertifiedKey::new(
            vec![CertificateDer::from_pem_file(cert).unwrap()],
            rustls::crypto::ring::sign::any_supported_type(&key).unwrap(),
        ))))
    }
}

impl rustls::client::ResolvesClientCert for Impostor {
    fn resolve(&self, _: &[&[u8]], _: &[rustls::SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }

    fn has_certs(&self) -> bool {
        true
    }
}

impl rustls::server::ResolvesServerCert for Impostor {
    fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

#[allow(deprecated)] // As in the transport: ring, not aws-lc-rs.
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[tokio::test]
async fn allowed_client_certificate_without_its_key_is_refused() {
    let (agent, client, attacker) = (Identity::new(), Identity::new(), Identity::new());
    let config = agent_config(&agent.cert(), &agent.key(), &[client.fingerprint]);
    let (addr, task) = serve_one(&config).await;

    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(agent.cert()).unwrap())
        .unwrap();
    let tls = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_client_cert_resolver(Impostor::new(&client.cert(), &attacker.key()));
    let tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(tls)));

    // Keep the connection open, so only a refusal can end it.
    let connection = endpoint.connect(addr, "localhost").unwrap().await;
    let err = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(err.to_lowercase().contains("signature"), "{err}");
    drop(connection);
}

#[tokio::test]
async fn pinned_agent_certificate_without_its_key_is_refused() {
    let (agent, client, attacker) = (Identity::new(), Identity::new(), Identity::new());
    let tls = rustls::ServerConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Impostor::new(&agent.cert(), &attacker.key()));
    let tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let endpoint = quinn::Endpoint::server(
        quinn::ServerConfig::with_crypto(Arc::new(tls)),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let addr = endpoint.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = endpoint.accept().await.unwrap().await;
    });

    let settings = client_settings(&client.cert(), &client.key(), &[agent.fingerprint]);
    let err = QuicTransport::connect(addr, &settings)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.to_lowercase().contains("signature"), "{err}");
}

/// Issue a certificate for 127.0.0.1 from a new CA. Returns (ca, cert, key) paths.
fn ca_signed(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca_params, ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let paths = (
        dir.join("ca.pem"),
        dir.join("signed.pem"),
        dir.join("signed-key.pem"),
    );
    std::fs::write(&paths.0, ca.pem()).unwrap();
    std::fs::write(&paths.1, cert.pem()).unwrap();
    std::fs::write(&paths.2, key.serialize_pem()).unwrap();
    paths
}

#[tokio::test]
async fn ca_mode_checks_issuer_and_name() {
    let client = Identity::new();
    let dir = tempfile::tempdir().unwrap();
    let (ca, cert, key) = ca_signed(dir.path());
    let other_dir = tempfile::tempdir().unwrap();
    let (other_ca, ..) = ca_signed(other_dir.path());
    let config = agent_config(&cert, &key, &[client.fingerprint]);
    let settings = |ca: &Path, name: Option<&str>| QuicClientSettings {
        server_fingerprints: Vec::new(),
        server_ca_path: Some(ca.into()),
        server_name: name.map(Into::into),
        ..client_settings(&client.cert(), &client.key(), &[])
    };

    let (c, a) = attempt(&config, &settings(&ca, None)).await;
    c.unwrap();
    a.unwrap();
    for refused in [settings(&other_ca, None), settings(&ca, Some("robot"))] {
        attempt(&config, &refused).await.0.unwrap_err();
    }
}

#[tokio::test]
async fn insecure_on_both_sides_connects_without_credentials() {
    let config = QuicTransportConfig {
        bind_addr: "127.0.0.1:0".into(),
        insecure: true,
        ..Default::default()
    };
    let settings = QuicClientSettings {
        insecure: true,
        ..Default::default()
    };
    let (client, agent) = attempt(&config, &settings).await;
    client.unwrap();
    agent.unwrap();
}

#[tokio::test]
async fn missing_credentials_never_reach_the_network() {
    let err = QuicTransport::bind(&QuicTransportConfig::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("cert_path"), "{err}");

    let addr = "127.0.0.1:9".parse().unwrap();
    let err = QuicTransport::connect(addr, &QuicClientSettings::default())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("cert_path"), "{err}");
}

#[test]
fn bad_files_are_reported_without_key_material() {
    let id = Identity::new();
    let load = |cert: &Path, key: &Path| {
        certs::load_cert_and_key(cert, key)
            .map(drop)
            .map_err(|e| e.to_string())
    };
    load(&id.cert(), &id.key()).unwrap();

    let key_pem = std::fs::read_to_string(id.key()).unwrap();
    let secret = key_pem.lines().nth(1).unwrap();
    let broken = id.dir.path().join("broken.pem");
    // Cut off inside the body, so the parser fails while holding key text.
    std::fs::write(&broken, &key_pem[..key_pem.len() - 40]).unwrap();
    let err = load(&id.cert(), &broken).unwrap_err();
    assert!(err.contains("broken.pem") && !err.contains(secret), "{err}");

    // Swapped files.
    let err = load(&id.key(), &id.cert()).unwrap_err();
    assert!(err.contains("no certificate"), "{err}");
}

#[test]
fn generated_key_is_private_and_never_overwritten() {
    use std::os::unix::fs::PermissionsExt;
    let id = Identity::new();
    let mode = std::fs::metadata(id.key()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let before = std::fs::read(id.key()).unwrap();
    let err = certs::write_self_signed(id.dir.path()).unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(std::fs::read(id.key()).unwrap(), before);
}
