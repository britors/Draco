//! TLS setup of the PostgreSQL connections. `ssl: true` alone means "encrypt the wire, but don't
//! require a CA-trusted certificate": the handshake signature is still verified, not the chain of
//! trust, so it does not stop an active attacker. With `ssl_verify` the certificate must be issued
//! for the host by a trusted CA (libpq's `verify-full`).

use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme};

use crate::connection::TlsMode;
use crate::error::{CoreError, Result};

#[derive(Debug)]
struct AcceptAnyCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Builds the connector for `mode`, or `None` when the connection does not use TLS.
pub fn make_connector(mode: &TlsMode) -> Result<Option<tokio_postgres_rustls::MakeRustlsConnect>> {
    Ok(client_config(mode)?.map(tokio_postgres_rustls::MakeRustlsConnect::new))
}

fn client_config(mode: &TlsMode) -> Result<Option<rustls::ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let config = match mode {
        TlsMode::Disabled => return Ok(None),
        TlsMode::Encrypt => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyCert(provider)))
            .with_no_client_auth(),
        TlsMode::Verify { ca_path } => builder
            .with_root_certificates(trusted_roots(ca_path.as_deref().map(Path::new))?)
            .with_no_client_auth(),
    };
    Ok(Some(config))
}

/// The CAs in `ca_path`, which replace the system's, or the system's when there is no path.
fn trusted_roots(ca_path: Option<&Path>) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    match ca_path {
        Some(path) => {
            let certificates = CertificateDer::pem_file_iter(path)
                .and_then(|items| items.collect::<std::result::Result<Vec<_>, _>>())
                .map_err(|_| CoreError::CaCertificates)?;
            for certificate in certificates {
                roots
                    .add(certificate)
                    .map_err(|_| CoreError::CaCertificates)?;
            }
        }
        // A system store may hold a few entries rustls cannot use; the others still count.
        None => {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
    }
    if roots.is_empty() {
        return Err(CoreError::CaCertificates);
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ClientConnection, ServerConfig, ServerConnection};

    struct TestCa {
        pem: String,
        issuer: Issuer<'static, KeyPair>,
    }

    fn test_ca() -> TestCa {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let pem = params.self_signed(&key).unwrap().pem();
        TestCa {
            pem,
            issuer: Issuer::new(params, key),
        }
    }

    /// Handshakes in memory with a server whose certificate `ca` issued for `db.example.com`.
    fn handshake(ca: &TestCa, mode: &TlsMode, host: &str) -> std::result::Result<(), TlsError> {
        let key = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new(vec!["db.example.com".to_string()])
            .unwrap()
            .signed_by(&key, &ca.issuer)
            .unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server_config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        let mut server = ServerConnection::new(Arc::new(server_config)).unwrap();
        let mut client = ClientConnection::new(
            Arc::new(client_config(mode).unwrap().unwrap()),
            ServerName::try_from(host.to_string()).unwrap(),
        )
        .unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            let mut wire = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut wire).unwrap();
            }
            let mut input = wire.as_slice();
            while !input.is_empty() {
                server.read_tls(&mut input).unwrap();
                server.process_new_packets()?;
            }
            let mut wire = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut wire).unwrap();
            }
            let mut input = wire.as_slice();
            while !input.is_empty() {
                client.read_tls(&mut input).unwrap();
                client.process_new_packets()?;
            }
        }
        Ok(())
    }

    #[test]
    fn verification_requires_the_trusted_issuer_and_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let (ours, other) = (test_ca(), test_ca());
        let path = dir.path().join("ca.pem");
        std::fs::write(&path, &ours.pem).unwrap();
        let verify = TlsMode::Verify {
            ca_path: Some(path.display().to_string()),
        };
        let rejected = |result: std::result::Result<(), TlsError>| {
            let error = CoreError::from(result.unwrap_err());
            error.is_certificate_rejected()
        };

        handshake(&ours, &verify, "db.example.com").unwrap();
        assert!(rejected(handshake(&ours, &verify, "evil.example.com")));
        assert!(rejected(handshake(&other, &verify, "db.example.com")));
        // Encryption alone keeps accepting any certificate.
        handshake(&other, &TlsMode::Encrypt, "evil.example.com").unwrap();
    }

    #[test]
    fn an_unusable_ca_file_is_an_error_instead_of_a_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "no certificate here").unwrap();
        for path in [empty, dir.path().join("missing.pem")] {
            assert!(matches!(
                trusted_roots(Some(&path)),
                Err(CoreError::CaCertificates)
            ));
        }
        assert!(client_config(&TlsMode::Disabled).unwrap().is_none());
    }
}
