//! QUIC transport implementation using `quinn` and `rustls`.

use std::sync::Arc;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Endpoint, ServerConfig, TransportConfig, VarInt};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, RootCertStore, SignatureScheme};

use crate::config::{CertFingerprint, QuicClientSettings, QuicTransportConfig};
use crate::error::Error;

use super::certs;

/// Helper providing server and client QUIC endpoint construction.
pub struct QuicTransport;

/// The `ring` crypto provider for rustls configs.
// ring is deprecated in rustls 0.23.48 (no post-quantum KX); aws-lc-rs would add a C/cmake build.
#[allow(deprecated)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

impl QuicTransport {
    /// Bind a QUIC server endpoint at the address specified in `config`.
    ///
    /// Only clients whose certificate is in `allowed_clients` can connect. With
    /// `insecure` any client can, and a missing `cert_path` is replaced by a
    /// self-signed certificate generated in memory.
    pub async fn bind(config: &QuicTransportConfig) -> Result<Endpoint, Error> {
        config.validate()?;
        let (cert_chain, key): (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) =
            if let (Some(cert_path), Some(key_path)) = (&config.cert_path, &config.key_path) {
                tracing::info!(cert = %cert_path, key = %key_path, "loading QUIC certificates");
                certs::load_cert_and_key(cert_path, key_path)?
            } else {
                tracing::info!("generating self-signed QUIC certificate");
                certs::generate_self_signed()?
            };

        let builder = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions");
        let rustls_server = if config.insecure {
            builder.with_no_client_auth()
        } else {
            let trusted = Trusted::Pinned(config.allowed_clients.clone());
            builder.with_client_cert_verifier(FingerprintVerifier::new(trusted))
        }
        .with_single_cert(cert_chain, key)
        .map_err(|e| Error::Config(format!("TLS config error: {e}")))?;

        let quic_server = QuicServerConfig::try_from(rustls_server)
            .map_err(|e| Error::Config(format!("QUIC server config error: {e}")))?;

        let server_config = ServerConfig::with_crypto(Arc::new(quic_server));

        let addr: std::net::SocketAddr = config.bind_addr.parse().map_err(|e| {
            Error::Config(format!(
                "invalid QUIC bind address '{}': {e}",
                config.bind_addr
            ))
        })?;

        Endpoint::server(server_config, addr).map_err(|e| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                e.to_string(),
            ))
        })
    }

    /// Create a QUIC client endpoint and connect to `addr`.
    ///
    /// The agent's certificate is checked against `settings`. The agent checks
    /// ours only after this returns (TLS 1.3), so a refusal shows up as the
    /// connection closing on first use; [`refused_by_agent`] recognises it.
    pub async fn connect(
        addr: std::net::SocketAddr,
        settings: &QuicClientSettings,
    ) -> Result<quinn::Connection, Error> {
        settings.validate()?;

        // Only the CA verifier looks at the name.
        let mut server_name = "localhost".to_string();
        let verifier: Arc<dyn ServerCertVerifier> = if let Some(ca_path) = &settings.server_ca_path
        {
            server_name = settings
                .server_name
                .clone()
                .unwrap_or_else(|| addr.ip().to_string());
            let bad_ca =
                |e: String| Error::Config(format!("server_ca_path {}: {e}", ca_path.display()));
            let mut roots = RootCertStore::empty();
            for cert in certs::load_certs(ca_path)? {
                roots.add(cert).map_err(|e| bad_ca(e.to_string()))?;
            }
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), crypto_provider())
                .build()
                .map_err(|e| bad_ca(e.to_string()))?
        } else if settings.insecure {
            FingerprintVerifier::new(Trusted::Any)
        } else {
            FingerprintVerifier::new(Trusted::Pinned(settings.server_fingerprints.clone()))
        };

        let builder = rustls::ClientConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .dangerous()
            .with_custom_certificate_verifier(verifier);
        let rustls_client = match (&settings.cert_path, &settings.key_path) {
            (Some(cert_path), Some(key_path)) => {
                let (cert_chain, key) = certs::load_cert_and_key(cert_path, key_path)?;
                builder
                    .with_client_auth_cert(cert_chain, key)
                    .map_err(|e| Error::Config(format!("client certificate: {e}")))?
            }
            _ => builder.with_no_client_auth(),
        };

        let quic_client = QuicClientConfig::try_from(rustls_client)
            .map_err(|e| Error::Config(format!("QUIC client config error: {e}")))?;

        let mut transport_config = TransportConfig::default();
        transport_config.max_concurrent_uni_streams(VarInt::from_u32(64));

        let mut client_config = ClientConfig::new(Arc::new(quic_client));
        client_config.transport_config(Arc::new(transport_config));

        let local: std::net::SocketAddr = "0.0.0.0:0".parse().unwrap();
        let mut endpoint = Endpoint::client(local).map_err(Error::Io)?;
        endpoint.set_default_client_config(client_config);

        endpoint
            .connect(addr, &server_name)
            .map_err(|e| Error::Config(format!("QUIC connect error: {e}")))?
            .await
            .map_err(|e| Error::Config(format!("QUIC connection error: {e}")))
    }
}

/// The agent's reason, if it closed `connection` over our certificate.
pub fn refused_by_agent(connection: &quinn::Connection) -> Option<Error> {
    // QUIC carries TLS alerts as transport error codes 0x100 to 0x1ff (RFC 9001, 4.8).
    match connection.close_reason()? {
        quinn::ConnectionError::ConnectionClosed(close)
            if (0x100..0x200).contains(&u64::from(close.error_code)) =>
        {
            Some(Error::Handshake(format!(
                "the agent refused this client's certificate: {}",
                String::from_utf8_lossy(&close.reason)
            )))
        }
        _ => None,
    }
}

/// Which peer certificates a [`FingerprintVerifier`] accepts.
#[derive(Debug)]
enum Trusted {
    Pinned(Vec<CertFingerprint>),
    /// `insecure = true`: any certificate.
    Any,
}

/// Checks a peer's certificate by fingerprint, for either side.
///
/// Handshake signatures are always verified: a certificate is public, so only
/// the signature proves that the peer holds its key.
#[derive(Debug)]
struct FingerprintVerifier {
    trusted: Trusted,
    algorithms: WebPkiSupportedAlgorithms,
}

impl FingerprintVerifier {
    fn new(trusted: Trusted) -> Arc<Self> {
        Arc::new(Self {
            trusted,
            algorithms: crypto_provider().signature_verification_algorithms,
        })
    }

    /// `hint` names the peer and the config key that lists it. It ends up in
    /// the logs of both sides.
    fn check(&self, cert: &CertificateDer<'_>, hint: &str) -> Result<(), rustls::Error> {
        let actual = certs::fingerprint(cert);
        match &self.trusted {
            Trusted::Any => Ok(()),
            Trusted::Pinned(pins) if pins.contains(&actual) => Ok(()),
            Trusted::Pinned(_) => Err(rustls::Error::General(format!("{hint}: {actual}"))),
        }
    }
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(
            end_entity,
            "agent certificate is not in server_fingerprints",
        )?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

// `client_auth_mandatory` defaults to true, so a client without a certificate is refused.
impl ClientCertVerifier for FingerprintVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity, "client certificate is not in allowed_clients")?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
