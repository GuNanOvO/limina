//! Pinned-certificate mutual TLS for Limina peers.

#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::sync::Arc;

use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::{TlsAcceptor, TlsConnector};

pub const SERVER_NAME: &str = "limina";

#[derive(Debug)]
pub enum TlsError {
    Io(io::Error),
    Rustls(rustls::Error),
    Rcgen(rcgen::Error),
    InvalidName,
    NoPeerCertificate,
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "TLS I/O error: {err}"),
            Self::Rustls(err) => write!(f, "TLS error: {err}"),
            Self::Rcgen(err) => write!(f, "certificate generation error: {err}"),
            Self::InvalidName => f.write_str("invalid TLS server name"),
            Self::NoPeerCertificate => f.write_str("peer did not present a certificate"),
        }
    }
}

impl std::error::Error for TlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Rustls(err) => Some(err),
            Self::Rcgen(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for TlsError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<rustls::Error> for TlsError {
    fn from(value: rustls::Error) -> Self {
        Self::Rustls(value)
    }
}

impl From<rcgen::Error> for TlsError {
    fn from(value: rcgen::Error) -> Self {
        Self::Rcgen(value)
    }
}

/// A self-signed certificate and its private key. The certificate is pinned by
/// the peer; trust comes from the pairing transcript, not a public CA.
#[derive(Clone)]
pub struct TlsIdentity {
    cert: Vec<u8>,
    key: Vec<u8>,
}

impl TlsIdentity {
    pub fn generate() -> Result<Self, TlsError> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![SERVER_NAME.to_owned()])?;
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let cert = params.self_signed(&key)?;
        Ok(Self {
            cert: cert.der().to_vec(),
            key: key.serialize_der(),
        })
    }

    pub fn from_parts(cert: Vec<u8>, key: Vec<u8>) -> Self {
        Self { cert, key }
    }

    pub fn cert_der(&self) -> &[u8] {
        &self.cert
    }

    pub fn key_der(&self) -> &[u8] {
        &self.key
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        fingerprint(&self.cert)
    }
}

impl fmt::Debug for TlsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsIdentity")
            .field("cert_len", &self.cert.len())
            .finish_non_exhaustive()
    }
}

pub fn fingerprint(cert: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(cert);
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

#[derive(Debug)]
struct PinnedServer {
    expected: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint(end_entity.as_ref()) == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "peer certificate does not match the pinned certificate".to_owned(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct PinnedClient {
    expected: Vec<[u8; 32]>,
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for PinnedClient {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        if self
            .expected
            .iter()
            .any(|pin| *pin == fingerprint(end_entity.as_ref()))
        {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "client certificate is not pinned".to_owned(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn key(identity: &TlsIdentity) -> PrivateKeyDer<'static> {
    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key.clone()))
}

pub fn server_config(
    identity: &TlsIdentity,
    pinned_clients: &[[u8; 32]],
) -> Result<ServerConfig, TlsError> {
    let provider = provider();
    let verifier = Arc::new(PinnedClient {
        expected: pinned_clients.to_vec(),
        provider: provider.clone(),
    });
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![CertificateDer::from(identity.cert.clone())],
            key(identity),
        )?;
    config.send_tls13_tickets = 0;
    Ok(config)
}

pub fn client_config(
    identity: &TlsIdentity,
    pinned_server: [u8; 32],
) -> Result<ClientConfig, TlsError> {
    let provider = provider();
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer {
            expected: pinned_server,
            provider,
        }))
        .with_client_auth_cert(
            vec![CertificateDer::from(identity.cert.clone())],
            key(identity),
        )?;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

pub async fn connect<S>(
    stream: S,
    config: Arc<ClientConfig>,
) -> Result<tokio_rustls::client::TlsStream<S>, TlsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let name = ServerName::try_from(SERVER_NAME.to_owned()).map_err(|_| TlsError::InvalidName)?;
    let connector = TlsConnector::from(config);
    Ok(connector.connect(name, stream).await?)
}

pub async fn accept<S>(
    stream: S,
    config: Arc<ServerConfig>,
) -> Result<tokio_rustls::server::TlsStream<S>, TlsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let acceptor = TlsAcceptor::from(config);
    Ok(acceptor.accept(stream).await?)
}

/// Derive a per-connection key for the optional UDP pointer fast path.
/// The exporter binds the key to the authenticated TLS session, so reconnects
/// rotate it and no secret is sent over UDP.
pub fn client_udp_key<S>(
    stream: &tokio_rustls::client::TlsStream<S>,
) -> Result<[u8; 32], TlsError> {
    let mut key = [0u8; 32];
    stream
        .get_ref()
        .1
        .export_keying_material(
            &mut key,
            b"limina/udp/pointer/v1",
            Some(b"limina-udp-pointer"),
        )
        .map_err(TlsError::Rustls)?;
    Ok(key)
}

pub fn server_udp_key<S>(
    stream: &tokio_rustls::server::TlsStream<S>,
) -> Result<[u8; 32], TlsError> {
    let mut key = [0u8; 32];
    stream
        .get_ref()
        .1
        .export_keying_material(
            &mut key,
            b"limina/udp/pointer/v1",
            Some(b"limina-udp-pointer"),
        )
        .map_err(TlsError::Rustls)?;
    Ok(key)
}

pub fn client_peer_certificate<S>(stream: &tokio_rustls::client::TlsStream<S>) -> Option<Vec<u8>> {
    stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.as_ref().to_vec())
}

pub fn server_peer_certificate<S>(stream: &tokio_rustls::server::TlsStream<S>) -> Option<Vec<u8>> {
    stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.as_ref().to_vec())
}

pub fn client_peer_fingerprint<S>(
    stream: &tokio_rustls::client::TlsStream<S>,
) -> Result<[u8; 32], TlsError> {
    client_peer_certificate(stream)
        .map(|cert| fingerprint(&cert))
        .ok_or(TlsError::NoPeerCertificate)
}

pub fn server_peer_fingerprint<S>(
    stream: &tokio_rustls::server::TlsStream<S>,
) -> Result<[u8; 32], TlsError> {
    server_peer_certificate(stream)
        .map(|cert| fingerprint(&cert))
        .ok_or(TlsError::NoPeerCertificate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn pinned_mutual_tls_round_trip() {
        let server_id = TlsIdentity::generate().expect("server cert");
        let client_id = TlsIdentity::generate().expect("client cert");
        let server_pin = server_id.fingerprint();
        let client_pin = client_id.fingerprint();
        let server_config =
            Arc::new(server_config(&server_id, &[client_pin]).expect("server config"));
        let client_config = Arc::new(client_config(&client_id, server_pin).expect("client config"));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let mut stream = accept(server_io, server_config).await.expect("accept");
            let mut buffer = [0u8; 4];
            stream.read_exact(&mut buffer).await.expect("read");
            assert_eq!(&buffer, b"ping");
            stream.write_all(b"pong").await.expect("write");
        });
        let mut stream = connect(client_io, client_config).await.expect("connect");
        stream.write_all(b"ping").await.expect("write");
        let mut buffer = [0u8; 4];
        stream.read_exact(&mut buffer).await.expect("read");
        assert_eq!(&buffer, b"pong");
        assert_eq!(
            client_peer_fingerprint(&stream).expect("client pin"),
            server_pin
        );
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn udp_exporter_matches_both_sides() {
        let server_id = TlsIdentity::generate().expect("server cert");
        let client_id = TlsIdentity::generate().expect("client cert");
        let server_config =
            Arc::new(server_config(&server_id, &[client_id.fingerprint()]).expect("server config"));
        let client_config =
            Arc::new(client_config(&client_id, server_id.fingerprint()).expect("client config"));
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let stream = accept(server_io, server_config).await.expect("accept");
            server_udp_key(&stream).expect("server exporter")
        });
        let stream = connect(client_io, client_config).await.expect("connect");
        let client_key = client_udp_key(&stream).expect("client exporter");
        let server_key = server.await.expect("server join");
        assert_eq!(client_key, server_key);
        assert_ne!(client_key, [0u8; 32]);
    }

    #[tokio::test]
    async fn wrong_client_pin_is_rejected() {
        let server_id = TlsIdentity::generate().expect("server cert");
        let client_id = TlsIdentity::generate().expect("client cert");
        let server_config =
            Arc::new(server_config(&server_id, &[[0u8; 32]]).expect("server config"));
        let client_config =
            Arc::new(client_config(&client_id, server_id.fingerprint()).expect("client config"));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move { accept(server_io, server_config).await });
        let client = connect(client_io, client_config).await;
        assert!(client.is_err() || server.await.expect("join").is_err());
    }

    #[tokio::test]
    async fn wrong_server_pin_is_rejected() {
        let server_id = TlsIdentity::generate().expect("server cert");
        let client_id = TlsIdentity::generate().expect("client cert");
        let server_config =
            Arc::new(server_config(&server_id, &[client_id.fingerprint()]).expect("server config"));
        let client_config = Arc::new(client_config(&client_id, [0u8; 32]).expect("client config"));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let _ = accept(server_io, server_config).await;
        });
        assert!(connect(client_io, client_config).await.is_err());
        let _ = server.await;
    }
}
