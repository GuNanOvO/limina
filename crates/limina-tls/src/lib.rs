//! Pinned-certificate mutual TLS for Limina peers.

#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::sync::{Arc, RwLock};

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
pub const ALPN_PROTOCOL: &[u8] = b"limina/1";

/// Shared, reloadable set of peer identities accepted by TLS verifiers.
pub type TrustedPeerTable = Arc<RwLock<Vec<PeerId>>>;

#[derive(Debug)]
pub enum TlsError {
    Io(io::Error),
    Rustls(rustls::Error),
    Rcgen(rcgen::Error),
    InvalidName,
    InvalidKey,
    InvalidCertificate,
}

impl TlsError {
    /// True only when the peer's certificate failed verification, not for
    /// transient I/O or protocol alerts during the handshake.
    pub fn is_certificate_mismatch(&self) -> bool {
        fn certificate_rejection(error: &rustls::Error) -> bool {
            match error {
                rustls::Error::InvalidCertificate(_) => true,
                rustls::Error::General(message) => message.contains("certificate"),
                _ => false,
            }
        }
        match self {
            Self::InvalidCertificate => true,
            Self::Rustls(error) => certificate_rejection(error),
            // rustls wraps protocol/verification failures in io::Error with
            // ErrorKind::InvalidData inside tokio_rustls handshakes.
            Self::Io(error) => error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                .is_some_and(certificate_rejection),
            _ => false,
        }
    }
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "TLS I/O error: {err}"),
            Self::Rustls(err) => write!(f, "TLS error: {err}"),
            Self::Rcgen(err) => write!(f, "certificate generation error: {err}"),
            Self::InvalidName => f.write_str("invalid TLS server name"),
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
    trusted_peers: TrustedPeerTable,
    provider: Arc<CryptoProvider>,
}

fn trusted_ed25519_certificate(cert: &[u8], trusted_peers: &TrustedPeerTable) -> bool {
    let Ok((peer_id, _)) = verify_self_signed_ed25519_cert(cert) else {
        return false;
    };
    trusted_peers
        .read()
        .map(|peer_ids| peer_ids.contains(&peer_id))
        .unwrap_or(false)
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
        if trusted_ed25519_certificate(end_entity.as_ref(), &self.trusted_peers) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "peer certificate is not a trusted Ed25519 identity".to_owned(),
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
    trusted_peers: TrustedPeerTable,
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
        if trusted_ed25519_certificate(end_entity.as_ref(), &self.trusted_peers) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "client certificate is not a trusted Ed25519 identity".to_owned(),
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
    trusted_client_peer_ids: &[PeerId],
) -> Result<ServerConfig, TlsError> {
    server_config_with_trust(
        identity,
        Arc::new(RwLock::new(trusted_client_peer_ids.to_vec())),
    )
}

pub fn server_config_with_trust(
    identity: &TlsIdentity,
    trusted_peers: TrustedPeerTable,
) -> Result<ServerConfig, TlsError> {
    let provider = provider();
    let verifier = Arc::new(PinnedClient {
        trusted_peers,
        provider: provider.clone(),
    });
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![CertificateDer::from(identity.cert.clone())],
            key(identity),
        )?;
    config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];
    config.send_tls13_tickets = 0;
    config.max_early_data_size = 0;
    Ok(config)
}

pub fn client_config(
    identity: &TlsIdentity,
    trusted_server_peer_ids: &[PeerId],
) -> Result<ClientConfig, TlsError> {
    client_config_with_trust(
        identity,
        Arc::new(RwLock::new(trusted_server_peer_ids.to_vec())),
    )
}

pub fn client_config_with_trust(
    identity: &TlsIdentity,
    trusted_peers: TrustedPeerTable,
) -> Result<ClientConfig, TlsError> {
    let provider = provider();
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer {
            trusted_peers,
            provider,
        }))
        .with_client_auth_cert(
            vec![CertificateDer::from(identity.cert.clone())],
            key(identity),
        )?;
    config.alpn_protocols = vec![ALPN_PROTOCOL.to_vec()];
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

const UDP_KEY_C2S_LABEL: &[u8] = b"limina/udp/pointer/c2s/v1";
const UDP_KEY_S2C_LABEL: &[u8] = b"limina/udp/pointer/s2c/v1";
const UDP_KEY_CONTEXT: &[u8] = b"limina-udp-pointer";

/// Directional UDP pointer keys exported from one authenticated TLS session.
/// Both peers derive the same pair, then each sends with one direction and
/// receives with the other. Separate keys make cross-direction nonce reuse
/// harmless and keep the UDP fast path bound to the TLS epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpKeys {
    /// Key used by the TLS client when sending and the server when receiving.
    pub client_to_server: [u8; 32],
    /// Key used by the TLS server when sending and the client when receiving.
    pub server_to_client: [u8; 32],
}

/// Export keying material from a client or server TLS stream.
pub trait UdpKeySource {
    fn export_udp_material(&self, output: &mut [u8; 32], label: &[u8]) -> Result<(), TlsError>;
}

impl<S> UdpKeySource for tokio_rustls::client::TlsStream<S> {
    fn export_udp_material(&self, output: &mut [u8; 32], label: &[u8]) -> Result<(), TlsError> {
        self.get_ref()
            .1
            .export_keying_material(&mut *output, label, Some(UDP_KEY_CONTEXT))
            .map(|_| ())
            .map_err(TlsError::Rustls)
    }
}

impl<S> UdpKeySource for tokio_rustls::server::TlsStream<S> {
    fn export_udp_material(&self, output: &mut [u8; 32], label: &[u8]) -> Result<(), TlsError> {
        self.get_ref()
            .1
            .export_keying_material(&mut *output, label, Some(UDP_KEY_CONTEXT))
            .map(|_| ())
            .map_err(TlsError::Rustls)
    }
}

/// Derive the independent client-to-server and server-to-client UDP keys for
/// this TLS session. The exporter binds both keys to the authenticated TLS
/// connection, so reconnects rotate them and no secret is sent over UDP.
pub fn export_udp_keys<S: UdpKeySource + ?Sized>(stream: &S) -> Result<UdpKeys, TlsError> {
    let mut client_to_server = [0u8; 32];
    stream.export_udp_material(&mut client_to_server, UDP_KEY_C2S_LABEL)?;
    let mut server_to_client = [0u8; 32];
    stream.export_udp_material(&mut server_to_client, UDP_KEY_S2C_LABEL)?;
    Ok(UdpKeys {
        client_to_server,
        server_to_client,
    })
}

pub fn server_peer_certificate<S>(stream: &tokio_rustls::server::TlsStream<S>) -> Option<Vec<u8>> {
    stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.as_ref().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn identity(seed: u8) -> TlsIdentity {
        TlsIdentity::from_ed25519_key([seed; 32]).expect("Ed25519 TLS identity")
    }

    fn peer_id_of(identity: &TlsIdentity) -> PeerId {
        verify_self_signed_ed25519_cert(identity.cert_der())
            .expect("valid Ed25519 certificate")
            .0
    }

    fn non_ed25519_identity() -> TlsIdentity {
        TlsIdentity::from_key_pair(KeyPair::generate().expect("non-Ed25519 key"))
            .expect("non-Ed25519 certificate")
    }

    #[tokio::test]
    async fn mutual_tls_round_trip() {
        let server_id = identity(1);
        let client_id = identity(2);
        let server_peer = peer_id_of(&server_id);
        let client_peer = peer_id_of(&client_id);
        let client_fingerprint = client_id.fingerprint();
        let server_config =
            Arc::new(server_config(&server_id, &[client_peer]).expect("server config"));
        let client_config =
            Arc::new(client_config(&client_id, &[server_peer]).expect("client config"));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let mut stream = accept(server_io, server_config).await.expect("accept");
            let client_cert = server_peer_certificate(&stream).expect("client certificate");
            assert_eq!(fingerprint(&client_cert), client_fingerprint);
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
        server.await.expect("server join");
    }

    #[tokio::test]
    async fn udp_exporter_matches_both_sides_with_independent_directions() {
        let server_id = identity(3);
        let client_id = identity(4);
        let server_config =
            Arc::new(server_config(&server_id, &[peer_id_of(&client_id)]).expect("server config"));
        let client_config =
            Arc::new(client_config(&client_id, &[peer_id_of(&server_id)]).expect("client config"));
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            let stream = accept(server_io, server_config).await.expect("accept");
            export_udp_keys(&stream).expect("server exporter")
        });
        let stream = connect(client_io, client_config).await.expect("connect");
        let client_keys = export_udp_keys(&stream).expect("client exporter");
        let server_keys = server.await.expect("server join");
        assert_eq!(client_keys, server_keys);
        assert_ne!(client_keys.client_to_server, [0u8; 32]);
        assert_ne!(client_keys.server_to_client, [0u8; 32]);
        assert_ne!(
            client_keys.client_to_server, client_keys.server_to_client,
            "c2s and s2c UDP keys must be independent"
        );
        // Direction mapping is deterministic across both endpoints: client
        // send == server recv and server send == client recv.
        assert_eq!(client_keys.client_to_server, server_keys.client_to_server);
        assert_eq!(client_keys.server_to_client, server_keys.server_to_client);
    }

    #[tokio::test]
    async fn wrong_client_peer_is_rejected() {
        let server_id = identity(5);
        let client_id = identity(6);
        let untrusted_client = peer_id_of(&identity(7));
        let server_config =
            Arc::new(server_config(&server_id, &[untrusted_client]).expect("server config"));
        let client_config =
            Arc::new(client_config(&client_id, &[peer_id_of(&server_id)]).expect("client config"));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move { accept(server_io, server_config).await });
        let client = connect(client_io, client_config).await;
        assert!(client.is_err() || server.await.expect("join").is_err());
    }

    #[tokio::test]
    async fn non_ed25519_server_certificate_is_rejected() {
        let server_id = non_ed25519_identity();
        let client_id = identity(8);
        let trusted_server = peer_id_of(&identity(9));
        let server_config =
            Arc::new(server_config(&server_id, &[peer_id_of(&client_id)]).expect("server config"));
        let client_config =
            Arc::new(client_config(&client_id, &[trusted_server]).expect("client config"));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move { accept(server_io, server_config).await });
        assert!(connect(client_io, client_config).await.is_err());
        let _ = server.await;
    }

    #[tokio::test]
    async fn wrong_server_peer_is_rejected() {
        let server_id = identity(10);
        let client_id = identity(11);
        let untrusted_server = peer_id_of(&identity(12));
        let server_config =
            Arc::new(server_config(&server_id, &[peer_id_of(&client_id)]).expect("server config"));
        let client_config =
            Arc::new(client_config(&client_id, &[untrusted_server]).expect("client config"));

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

        let legacy = non_ed25519_identity();
        assert!(verify_self_signed_ed25519_cert(legacy.cert_der()).is_err());
    }

    #[tokio::test]
    async fn non_ed25519_client_certificate_is_rejected() {
        let server_id = identity(13);
        let untrusted_client = peer_id_of(&identity(14));
        let server_config =
            Arc::new(server_config(&server_id, &[untrusted_client]).expect("server config"));
        let client_id = non_ed25519_identity();
        let client_config =
            Arc::new(client_config(&client_id, &[peer_id_of(&server_id)]).expect("client config"));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move { accept(server_io, server_config).await });
        let _client = connect(client_io, client_config).await;
        assert!(server.await.expect("server join").is_err());
    }

    #[tokio::test]
    async fn quic_configs_set_alpn_disable_early_data_and_use_dynamic_trust() {
        let server_id = identity(20);
        let client_id = identity(21);
        let server_peer = peer_id_of(&server_id);
        let client_peer = peer_id_of(&client_id);
        let dynamic_trust: TrustedPeerTable = Arc::new(RwLock::new(Vec::new()));
        let server_config = Arc::new(
            server_config_with_trust(&server_id, dynamic_trust.clone()).expect("server config"),
        );
        let client_config = Arc::new(
            client_config_with_trust(&client_id, Arc::new(RwLock::new(vec![server_peer])))
                .expect("client config"),
        );
        assert_eq!(server_config.alpn_protocols, vec![ALPN_PROTOCOL.to_vec()]);
        assert_eq!(server_config.max_early_data_size, 0);
        assert_eq!(server_config.send_tls13_tickets, 0);
        assert_eq!(client_config.alpn_protocols, vec![ALPN_PROTOCOL.to_vec()]);

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let rejected_server = {
            let config = server_config.clone();
            tokio::spawn(async move { accept(server_io, config).await })
        };
        let rejected_client = connect(client_io, client_config.clone()).await;
        let rejected_server = rejected_server.await.expect("server join");
        assert!(
            rejected_client.is_err() || rejected_server.is_err(),
            "untrusted client must be rejected by one side of the handshake"
        );

        dynamic_trust.write().expect("trust").push(client_peer);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let accepted_server = {
            let config = server_config.clone();
            tokio::spawn(async move { accept(server_io, config).await })
        };
        let _client = connect(client_io, client_config)
            .await
            .expect("dynamic trust connect");
        let _server = accepted_server
            .await
            .expect("server join")
            .expect("dynamic trust accept");
    }
}
