//! TLS certificate helpers for the QUIC transport.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use crate::config::CertFingerprint;
use crate::error::Error;

fn self_signed() -> Result<rcgen::CertifiedKey<rcgen::KeyPair>, Error> {
    rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
        .map_err(|e| Error::Config(format!("rcgen: {e}")))
}

/// Generate a self-signed certificate for use with the QUIC server endpoint.
/// Returns `(cert_chain, private_key)` ready to pass to `rustls::ServerConfig`.
pub fn generate_self_signed()
-> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), Error> {
    let rcgen::CertifiedKey { cert, signing_key } = self_signed()?;
    let key_der = PrivatePkcs8KeyDer::from(signing_key.serialize_der());

    Ok((vec![cert.der().clone()], key_der.into()))
}

/// Write a new self-signed `cert.pem` and `key.pem` into `dir`, creating it if
/// needed. Existing files are never overwritten.
pub fn write_self_signed(dir: &Path) -> Result<CertFingerprint, Error> {
    let (cert_path, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
    for path in [&cert_path, &key_path] {
        if path.exists() {
            return Err(Error::Config(format!(
                "{} already exists; not overwriting it",
                path.display()
            )));
        }
    }
    let rcgen::CertifiedKey { cert, signing_key } = self_signed()?;

    std::fs::create_dir_all(dir)?;
    for (path, mode, pem) in [
        (&key_path, 0o600, signing_key.serialize_pem()),
        (&cert_path, 0o644, cert.pem()),
    ] {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(path)
            .and_then(|mut f| f.write_all(pem.as_bytes()))
            .map_err(|e| Error::Config(format!("failed to write {}: {e}", path.display())))?;
    }
    Ok(fingerprint(cert.der()))
}

/// SHA-256 fingerprint of a certificate.
pub fn fingerprint(cert: &CertificateDer<'_>) -> CertFingerprint {
    let digest = ring::digest::digest(&ring::digest::SHA256, cert);
    CertFingerprint(digest.as_ref().try_into().expect("SHA-256 is 32 bytes"))
}

/// Load the certificates in a PEM file, or the single certificate in a DER file.
pub fn load_certs(path: impl AsRef<Path>) -> Result<Vec<CertificateDer<'static>>, Error> {
    let bytes = std::fs::read(path.as_ref());
    let path = path.as_ref().display();
    let bytes =
        bytes.map_err(|e| Error::Config(format!("failed to read cert file '{path}': {e}")))?;
    if !is_pem(&bytes) {
        return Ok(vec![CertificateDer::from(bytes)]);
    }
    let certs = CertificateDer::pem_slice_iter(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Error::Config(format!("invalid PEM in cert file '{path}': {e}")))?;
    if certs.is_empty() {
        return Err(Error::Config(format!(
            "no certificate in PEM file '{path}'"
        )));
    }
    Ok(certs)
}

/// Load a certificate (chain) and private key, each PEM or DER.
pub fn load_cert_and_key(
    cert_path: impl AsRef<Path>,
    key_path: impl AsRef<Path>,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), Error> {
    let certs = load_certs(cert_path)?;
    let key_path = key_path.as_ref();
    let shown = key_path.display();
    let bytes = std::fs::read(key_path)
        .map_err(|e| Error::Config(format!("failed to read key file '{shown}': {e}")))?;
    let key = if is_pem(&bytes) {
        PrivateKeyDer::from_pem_slice(&bytes).ok()
    } else {
        PrivateKeyDer::try_from(bytes).ok()
    };
    // The parser's error can quote the file, so it is left out.
    let key = key.ok_or_else(|| {
        Error::Config(format!(
            "no unencrypted PEM or DER private key in key file '{shown}'"
        ))
    })?;
    Ok((certs, key))
}

fn is_pem(bytes: &[u8]) -> bool {
    const MARKER: &[u8] = b"-----BEGIN ";
    bytes.windows(MARKER.len()).any(|w| w == MARKER)
}
