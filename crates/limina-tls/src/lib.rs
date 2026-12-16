//! Pinned-certificate mutual TLS for Limina peers.

#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::sync::Arc;

use ed25519_dalek::{Signature, SigningKey, VerifyingKey};
use limina_proto::PeerId;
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
    InvalidKey,
    InvalidCertificate,
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "TLS I/O error: {err}"),
            Self::Rustls(err) => write!(f, "TLS error: {err}"),
            Self::Rcgen(err) => write!(f, "certificate generation error: {err}"),
            Self::InvalidName => f.write_str("invalid TLS server name"),
            Self::NoPeerCertificate => f.write_str("peer did not present a certificate"),
            Self::InvalidKey => f.write_str("Ed25519 identity key must be 32 bytes"),
            Self::InvalidCertificate => f.write_str("invalid self-signed Ed25519 certificate"),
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

/// Input accepted by [`TlsIdentity::from_ed25519_key`]: a raw 32-byte seed or
/// an existing Ed25519 signing key.
pub trait Ed25519KeySeed {
    fn ed25519_seed(&self) -> Result<[u8; 32], TlsError>;
}

impl Ed25519KeySeed for [u8; 32] {
    fn ed25519_seed(&self) -> Result<[u8; 32], TlsError> {
        Ok(*self)
    }
}

impl Ed25519KeySeed for [u8] {
    fn ed25519_seed(&self) -> Result<[u8; 32], TlsError> {
        let seed: [u8; 32] = self.try_into().map_err(|_| TlsError::InvalidKey)?;
        Ok(seed)
    }
}

impl Ed25519KeySeed for Vec<u8> {
    fn ed25519_seed(&self) -> Result<[u8; 32], TlsError> {
        self.as_slice().ed25519_seed()
    }
}

impl Ed25519KeySeed for SigningKey {
    fn ed25519_seed(&self) -> Result<[u8; 32], TlsError> {
        Ok(self.to_bytes())
    }
}

impl<T: Ed25519KeySeed + ?Sized> Ed25519KeySeed for &T {
    fn ed25519_seed(&self) -> Result<[u8; 32], TlsError> {
        (*self).ed25519_seed()
    }
}

impl TlsIdentity {
    pub fn generate() -> Result<Self, TlsError> {
        let key = KeyPair::generate()?;
        Self::from_key_pair(key)
    }

    /// Build a self-signed TLS identity from the long-lived Ed25519 identity
    /// seed. The certificate public key and the derived `PeerId` therefore
    /// match the identity that signs pairing and mesh messages.
    pub fn from_ed25519_key(key: impl Ed25519KeySeed) -> Result<Self, TlsError> {
        let seed = key.ed25519_seed()?;
        // RFC 8410 one-AsymmetricKey-version PKCS#8 wrapper around a 32-byte
        // Ed25519 seed; ring accepts v1 and v2 encodings for Ed25519.
        const PKCS8_PREFIX: [u8; 16] = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        let mut pkcs8 = [0u8; 48];
        pkcs8[..PKCS8_PREFIX.len()].copy_from_slice(&PKCS8_PREFIX);
        pkcs8[PKCS8_PREFIX.len()..].copy_from_slice(&seed);
        let key = KeyPair::from_pkcs8_der_and_sign_algo(
            &PrivatePkcs8KeyDer::from(pkcs8.as_slice()),
            &rcgen::PKCS_ED25519,
        )?;
        Self::from_key_pair(key)
    }

    fn from_key_pair(key: KeyPair) -> Result<Self, TlsError> {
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

/// Parse a DER-encoded self-signed Ed25519 certificate, verify its signature
/// with its own SubjectPublicKeyInfo, and derive the stable Limina `PeerId`
/// from that public key. This is used to authenticate unified identity
/// certificates without an independent CA or a separate `tls.key`.
pub fn verify_self_signed_ed25519_cert(cert_der: &[u8]) -> Result<(PeerId, [u8; 32]), TlsError> {
    let (tag, cert, trailing) = read_der_tlv(cert_der)?;
    if tag != 0x30 || !trailing.is_empty() {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, tbs, after_tbs) = read_der_tlv(cert)?;
    if tag != 0x30 {
        return Err(TlsError::InvalidCertificate);
    }
    let tbs_raw = &cert[..cert.len() - after_tbs.len()];
    let (tag, signature_algorithm, after_algorithm) = read_der_tlv(after_tbs)?;
    if tag != 0x30 || !is_ed25519_algorithm(signature_algorithm)? {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, signature_bits, trailing) = read_der_tlv(after_algorithm)?;
    if tag != 0x03 || !trailing.is_empty() {
        return Err(TlsError::InvalidCertificate);
    }
    if signature_bits.len() != 65 || signature_bits[0] != 0 {
        return Err(TlsError::InvalidCertificate);
    }
    let mut signature_bytes = [0u8; 64];
    signature_bytes.copy_from_slice(&signature_bits[1..]);

    let public_key = parse_tbs_subject_public_key(tbs)?;
    let verifier =
        VerifyingKey::from_bytes(&public_key).map_err(|_| TlsError::InvalidCertificate)?;
    let signature = Signature::from_bytes(&signature_bytes);
    verifier
        .verify_strict(tbs_raw, &signature)
        .map_err(|_| TlsError::InvalidCertificate)?;
    Ok((
        limina_proto::peer_id_from_public_key(&public_key),
        public_key,
    ))
}

fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), TlsError> {
    let Some((&tag, rest)) = input.split_first() else {
        return Err(TlsError::InvalidCertificate);
    };
    let Some((&first_length, after_first)) = rest.split_first() else {
        return Err(TlsError::InvalidCertificate);
    };
    let (length, header_length) = if first_length < 0x80 {
        (usize::from(first_length), 2usize)
    } else {
        let count = usize::from(first_length & 0x7f);
        if count == 0 || count > 4 || after_first.len() < count {
            return Err(TlsError::InvalidCertificate);
        }
        if after_first[0] == 0 {
            return Err(TlsError::InvalidCertificate);
        }
        let mut length = 0usize;
        for &byte in &after_first[..count] {
            length = length
                .checked_mul(256)
                .and_then(|value| value.checked_add(usize::from(byte)))
                .ok_or(TlsError::InvalidCertificate)?;
        }
        if length < 0x80 {
            return Err(TlsError::InvalidCertificate);
        }
        (length, 2usize + count)
    };
    let end = header_length
        .checked_add(length)
        .ok_or(TlsError::InvalidCertificate)?;
    if end > input.len() {
        return Err(TlsError::InvalidCertificate);
    }
    Ok((tag, &input[header_length..end], &input[end..]))
}

fn is_ed25519_algorithm(algorithm: &[u8]) -> Result<bool, TlsError> {
    let (tag, oid, rest) = read_der_tlv(algorithm)?;
    Ok(tag == 0x06 && rest.is_empty() && oid == [0x2b, 0x65, 0x70])
}

fn parse_tbs_subject_public_key(tbs: &[u8]) -> Result<[u8; 32], TlsError> {
    let (first_tag, _, after_first) = read_der_tlv(tbs)?;
    let after_version = if first_tag == 0xa0 { after_first } else { tbs };
    let (tag, _, after_serial) = read_der_tlv(after_version)?;
    if tag != 0x02 {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, algorithm, after_algorithm) = read_der_tlv(after_serial)?;
    if tag != 0x30 || !is_ed25519_algorithm(algorithm)? {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, _, after_issuer) = read_der_tlv(after_algorithm)?;
    if tag != 0x30 {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, _, after_validity) = read_der_tlv(after_issuer)?;
    if tag != 0x30 {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, _, after_subject) = read_der_tlv(after_validity)?;
    if tag != 0x30 {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, spki, _) = read_der_tlv(after_subject)?;
    if tag != 0x30 {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, public_algorithm, after_public_algorithm) = read_der_tlv(spki)?;
    if tag != 0x30 || !is_ed25519_algorithm(public_algorithm)? {
        return Err(TlsError::InvalidCertificate);
    }
    let (tag, public_bits, rest) = read_der_tlv(after_public_algorithm)?;
    if tag != 0x03 || !rest.is_empty() || public_bits.len() != 33 || public_bits[0] != 0 {
        return Err(TlsError::InvalidCertificate);
    }
    let mut public_key = [0u8; 32];
    public_key.copy_from_slice(&public_bits[1..]);
    Ok(public_key)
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
    trusted_peer_ids: Vec<PeerId>,
    provider: Arc<CryptoProvider>,
}

fn trusted_ed25519_certificate(cert: &[u8], trusted_peer_ids: &[PeerId]) -> bool {
    !trusted_peer_ids.is_empty()
        && verify_self_signed_ed25519_cert(cert)
            .is_ok_and(|(peer_id, _)| trusted_peer_ids.contains(&peer_id))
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
        if fingerprint(end_entity.as_ref()) == self.expected
            || trusted_ed25519_certificate(end_entity.as_ref(), &self.trusted_peer_ids)
        {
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
    trusted_peer_ids: Vec<PeerId>,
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
            || trusted_ed25519_certificate(end_entity.as_ref(), &self.trusted_peer_ids)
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
    server_config_with_trusted_peer_ids(identity, pinned_clients, &[])
}

/// Like [`server_config`], but additionally accepts a valid self-signed
/// Ed25519 certificate whose derived PeerId is in `trusted_client_peer_ids`.
/// This is the migration path for peers whose stored pin still contains the
/// pre-unification ECDSA certificate.
pub fn server_config_with_trusted_peer_ids(
    identity: &TlsIdentity,
    pinned_clients: &[[u8; 32]],
    trusted_client_peer_ids: &[PeerId],
) -> Result<ServerConfig, TlsError> {
    let provider = provider();
    let verifier = Arc::new(PinnedClient {
        expected: pinned_clients.to_vec(),
        trusted_peer_ids: trusted_client_peer_ids.to_vec(),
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
    client_config_with_trusted_peer_ids(identity, pinned_server, &[])
}

/// Like [`client_config`], but additionally accepts a valid self-signed
/// Ed25519 server certificate whose derived PeerId is trusted. Used while an
/// existing peer migrates from its legacy ECDSA pin to the unified identity.
pub fn client_config_with_trusted_peer_ids(
    identity: &TlsIdentity,
    pinned_server: [u8; 32],
    trusted_server_peer_ids: &[PeerId],
) -> Result<ClientConfig, TlsError> {
    let provider = provider();
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer {
            expected: pinned_server,
            trusted_peer_ids: trusted_server_peer_ids.to_vec(),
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
    async fn trusted_peer_ids_accept_reissued_ed25519_certificates() {
        let server_id = TlsIdentity::from_ed25519_key([0x31; 32]).expect("server cert");
        let client_id = TlsIdentity::from_ed25519_key([0x32; 32]).expect("client cert");
        let (server_peer, _) =
            verify_self_signed_ed25519_cert(server_id.cert_der()).expect("server identity");
        let (client_peer, _) =
            verify_self_signed_ed25519_cert(client_id.cert_der()).expect("client identity");
        let server_config = Arc::new(
            server_config_with_trusted_peer_ids(&server_id, &[[0u8; 32]], &[client_peer])
                .expect("server config"),
        );
        let client_config = Arc::new(
            client_config_with_trusted_peer_ids(&client_id, [0u8; 32], &[server_peer])
                .expect("client config"),
        );
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            accept(server_io, server_config).await.expect("accept");
        });
        let _client = connect(client_io, client_config)
            .await
            .expect("trusted migration handshake");
        server.await.expect("server join");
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

    #[test]
    fn ed25519_identity_derives_peer_id_from_the_identity_key() {
        let seed = [7u8; 32];
        let identity = TlsIdentity::from_ed25519_key(seed).expect("Ed25519 TLS identity");
        let (peer_id, public_key) =
            verify_self_signed_ed25519_cert(identity.cert_der()).expect("valid certificate");
        let expected_public = ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .to_bytes();
        assert_eq!(public_key, expected_public);
        assert_eq!(
            peer_id,
            limina_proto::peer_id_from_public_key(&expected_public)
        );
    }

    #[test]
    fn malformed_or_forged_certificates_are_rejected() {
        let identity = TlsIdentity::from_ed25519_key([1u8; 32]).expect("identity");
        let cert = identity.cert_der().to_vec();
        let (_, public_key) = verify_self_signed_ed25519_cert(&cert).expect("valid certificate");

        assert!(verify_self_signed_ed25519_cert(&cert[..cert.len() - 1]).is_err());
        let mut trailing = cert.clone();
        trailing.push(0);
        assert!(verify_self_signed_ed25519_cert(&trailing).is_err());

        let mut bad_signature = cert.clone();
        *bad_signature.last_mut().expect("signature byte") ^= 0x01;
        assert!(verify_self_signed_ed25519_cert(&bad_signature).is_err());

        let public_offset = cert
            .windows(public_key.len())
            .position(|window| window == public_key)
            .expect("subject public key in DER");
        let mut altered_public_key = cert.clone();
        altered_public_key[public_offset] ^= 0x01;
        assert!(verify_self_signed_ed25519_cert(&altered_public_key).is_err());

        let legacy = TlsIdentity::generate().expect("legacy ECDSA identity");
        assert!(verify_self_signed_ed25519_cert(legacy.cert_der()).is_err());
    }

    #[tokio::test]
    async fn ed25519_pinned_mutual_tls_round_trip() {
        let server_id = TlsIdentity::from_ed25519_key([11u8; 32]).expect("server cert");
        let client_id = TlsIdentity::from_ed25519_key([22u8; 32]).expect("client cert");
        assert!(verify_self_signed_ed25519_cert(server_id.cert_der()).is_ok());
        assert!(verify_self_signed_ed25519_cert(client_id.cert_der()).is_ok());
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
            assert_eq!(
                server_peer_fingerprint(&stream).expect("client pin"),
                client_pin
            );
        });
        let mut stream = connect(client_io, client_config).await.expect("connect");
        stream.write_all(b"ping").await.expect("write");
        let mut buffer = [0u8; 4];
        stream.read_exact(&mut buffer).await.expect("read");
        assert_eq!(&buffer, b"pong");
        assert_eq!(
            client_peer_fingerprint(&stream).expect("server pin"),
            server_pin
        );
        server.await.expect("server join");
    }
}
