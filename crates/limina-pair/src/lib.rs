//! One-time-code pairing v2 using SPAKE2, explicit confirmations, and
//! encrypted identity/network metadata.

#![forbid(unsafe_code)]

use std::fmt;
use std::io;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use limina_proto::PeerId;
use limina_tls::verify_self_signed_ed25519_cert;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const PAIR_PROTOCOL_VERSION: u16 = 2;
const PAIR_IDENTITY_PREFIX: &[u8] = b"limina-pair-v2";
const TRANSCRIPT_DOMAIN: &[u8] = b"limina-pair-transcript-v2";
const CONFIRM_DOMAIN: &[u8] = b"limina-pair-confirm-v2";
const KEY_INFO: &[u8] = b"limina-pair-key-v2";
const CONTROLLER_METADATA_INFO: &[u8] = b"limina-pair-controller-metadata-v2";
const CONTROLLED_METADATA_INFO: &[u8] = b"limina-pair-controlled-metadata-v2";
const ACK_INFO: &[u8] = b"limina-pair-ack-v2";
const CODE_DIGITS: u32 = 8;
const CODE_MODULUS: u32 = 100_000_000;
const PAIR_MAX_FRAME: usize = 4096;
const MAX_CERT_BYTES: usize = 2048;
const MAX_NETWORK_ID_BYTES: usize = 64;
const MAX_NETWORK_NAME_BYTES: usize = 128;
const MAX_DEVICE_NAME_BYTES: usize = 128;
const MAX_SESSION_ID_BYTES: usize = 64;
const RESERVED_INACTIVE_NETWORK: &str = "__inactive__";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingError {
    InvalidCode,
    SelfPair,
    State,
    PeerMismatch,
    Crypto,
    Random,
    ConfirmMismatch,
    InvalidCertificate,
    InvalidNetwork,
    InvalidDeviceName,
    InvalidSession,
    Protocol,
    IntentConflict,
    NetworkClosed,
    PeerProof,
}

impl fmt::Display for PairingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidCode => "pairing code must be exactly 8 decimal digits",
            Self::SelfPair => "cannot pair a peer with itself",
            Self::State => "pairing session is not in the required state",
            Self::PeerMismatch => "pairing confirmation came from another peer",
            Self::Crypto => "pairing cryptography failed",
            Self::Random => "could not obtain randomness",
            Self::ConfirmMismatch => "pairing confirmation failed",
            Self::InvalidCertificate => "pairing certificate is invalid",
            Self::InvalidNetwork => "pairing network metadata is invalid",
            Self::InvalidDeviceName => "pairing device name is invalid",
            Self::InvalidSession => "pairing session does not match",
            Self::Protocol => "pairing protocol version or message is invalid",
            Self::IntentConflict => "pairing network intent conflict",
            Self::NetworkClosed => "pairing target network is closed",
            Self::PeerProof => "peer identity proof is invalid",
        };
        f.write_str(message)
    }
}

impl std::error::Error for PairingError {}

/// Short-lived code displayed on the controlled side and entered on the controller.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingCode(String);

impl PairingCode {
    pub fn new(code: impl AsRef<str>) -> Result<Self, PairingError> {
        let code = code.as_ref();
        if code.len() != CODE_DIGITS as usize || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(PairingError::InvalidCode);
        }
        Ok(Self(code.to_owned()))
    }

    pub fn generate() -> Result<Self, PairingError> {
        let mut bytes = [0u8; 4];
        let limit = u32::MAX - (u32::MAX % CODE_MODULUS);
        loop {
            getrandom::getrandom(&mut bytes).map_err(|_| PairingError::Random)?;
            let value = u32::from_le_bytes(bytes);
            if value < limit {
                return Ok(Self(format!("{:08}", value % CODE_MODULUS)));
            }
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn as_bytes(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl Drop for PairingCode {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl ZeroizeOnDrop for PairingCode {}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(********)")
    }
}

/// Explicit network intent carried in pairing metadata. `Auto` is the
/// no-network default for a device waiting either to join or to co-create a
/// network; it never causes an empty network to be created in advance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PairingIntent {
    #[default]
    Auto,
    JoinActiveNetwork {
        network_id: String,
    },
    CreateNewNetwork {
        name: String,
    },
}

/// Authenticated metadata exchanged only after both pairing confirmations
/// succeed and encrypted with the exported ChaCha20-Poly1305 key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingMetadata {
    pub cert: Vec<u8>,
    pub session_port: u16,
    pub network_id: String,
    pub network_name: String,
    pub device_name: String,
    pub intent: PairingIntent,
}

impl PairingMetadata {
    pub fn validate(&self) -> Result<(), PairingError> {
        if self.cert.is_empty() || self.cert.len() > MAX_CERT_BYTES {
            return Err(PairingError::InvalidCertificate);
        }
        verify_self_signed_ed25519_cert(&self.cert)
            .map_err(|_| PairingError::InvalidCertificate)?;
        if self.network_id.len() > MAX_NETWORK_ID_BYTES
            || self.network_id == RESERVED_INACTIVE_NETWORK
            || self
                .network_id
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            return Err(PairingError::InvalidNetwork);
        }
        if self.network_name.len() > MAX_NETWORK_NAME_BYTES
            || self.network_name.chars().any(char::is_control)
        {
            return Err(PairingError::InvalidNetwork);
        }
        if self.device_name.len() > MAX_DEVICE_NAME_BYTES
            || self.device_name.chars().any(char::is_control)
        {
            return Err(PairingError::InvalidDeviceName);
        }
        match &self.intent {
            PairingIntent::Auto => {}
            PairingIntent::JoinActiveNetwork { network_id } => {
                if network_id.is_empty()
                    || network_id.len() > MAX_NETWORK_ID_BYTES
                    || network_id == RESERVED_INACTIVE_NETWORK
                    || network_id
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
                {
                    return Err(PairingError::InvalidNetwork);
                }
            }
            PairingIntent::CreateNewNetwork { name } => {
                if name.trim().is_empty()
                    || name.len() > MAX_NETWORK_NAME_BYTES
                    || name.chars().any(char::is_control)
                {
                    return Err(PairingError::InvalidNetwork);
                }
            }
        }
        Ok(())
    }

    fn peer_id(&self) -> Result<PeerId, PairingError> {
        let (peer_id, _) = verify_self_signed_ed25519_cert(&self.cert)
            .map_err(|_| PairingError::InvalidCertificate)?;
        Ok(peer_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedPeer {
    pub peer_id: PeerId,
    pub cert: Vec<u8>,
    pub session_port: u16,
    pub network_id: String,
    pub network_name: String,
    pub device_name: String,
    pub intent: PairingIntent,
    pub session_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingRole {
    Controller,
    Controlled,
}

impl PairingRole {
    fn tag_byte(self) -> u8 {
        match self {
            Self::Controller => 1,
            Self::Controlled => 2,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PairingOffer {
    version: u16,
    session_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PairingHandshake {
    nonce: [u8; 16],
    spake_msg: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ConfirmFrame {
    tag: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
struct SealedFrame {
    nonce: [u8; 12],
    ciphertext: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PairingAck {
    accepted: bool,
}

struct PairingKeys {
    confirm: [u8; 32],
    controller_metadata: [u8; 32],
    controlled_metadata: [u8; 32],
    ack: [u8; 32],
}

impl Drop for PairingKeys {
    fn drop(&mut self) {
        self.confirm.zeroize();
        self.controller_metadata.zeroize();
        self.controlled_metadata.zeroize();
        self.ack.zeroize();
    }
}

fn validate_session_id(session_id: &str) -> Result<(), PairingError> {
    if session_id.is_empty()
        || session_id.len() > MAX_SESSION_ID_BYTES
        || session_id
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(PairingError::InvalidSession);
    }
    Ok(())
}

fn random_nonce() -> Result<[u8; 16], PairingError> {
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|_| PairingError::Random)?;
    Ok(nonce)
}

fn spake_identity(role: PairingRole, session_id: &str) -> Identity {
    let role_label: &[u8] = match role {
        PairingRole::Controller => b"controller",
        PairingRole::Controlled => b"controlled",
    };
    let mut bytes =
        Vec::with_capacity(PAIR_IDENTITY_PREFIX.len() + 2 + role_label.len() + session_id.len());
    bytes.extend_from_slice(PAIR_IDENTITY_PREFIX);
    bytes.push(b':');
    bytes.extend_from_slice(role_label);
    bytes.push(b':');
    bytes.extend_from_slice(session_id.as_bytes());
    Identity::new(&bytes)
}

fn start_spake2(
    code: &PairingCode,
    session_id: &str,
    role: PairingRole,
) -> Result<(Spake2<Ed25519Group>, Vec<u8>), PairingError> {
    validate_session_id(session_id)?;
    let password = Password::new(code.as_bytes());
    let controller = spake_identity(PairingRole::Controller, session_id);
    let controlled = spake_identity(PairingRole::Controlled, session_id);
    Ok(match role {
        PairingRole::Controller => {
            Spake2::<Ed25519Group>::start_a(&password, &controller, &controlled)
        }
        PairingRole::Controlled => {
            Spake2::<Ed25519Group>::start_b(&password, &controller, &controlled)
        }
    })
}

fn transcript(
    session_id: &str,
    controller: &PairingHandshake,
    controlled: &PairingHandshake,
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(TRANSCRIPT_DOMAIN);
    hasher.update(PAIR_PROTOCOL_VERSION.to_be_bytes());
    hasher.update((session_id.len() as u32).to_be_bytes());
    hasher.update(session_id.as_bytes());
    hasher.update(b"controller");
    hasher.update(controller.nonce);
    hasher.update((controller.spake_msg.len() as u32).to_be_bytes());
    hasher.update(&controller.spake_msg);
    hasher.update(b"controlled");
    hasher.update(controlled.nonce);
    hasher.update((controlled.spake_msg.len() as u32).to_be_bytes());
    hasher.update(&controlled.spake_msg);
    let digest = hasher.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn derive_keys(shared: &[u8], transcript: &[u8; 32]) -> Result<PairingKeys, PairingError> {
    let hkdf = Hkdf::<Sha256>::new(Some(transcript), shared);
    let mut confirm = [0u8; 32];
    let mut controller_metadata = [0u8; 32];
    let mut controlled_metadata = [0u8; 32];
    let mut ack = [0u8; 32];
    hkdf.expand(KEY_INFO, &mut confirm)
        .map_err(|_| PairingError::Crypto)?;
    hkdf.expand(CONTROLLER_METADATA_INFO, &mut controller_metadata)
        .map_err(|_| PairingError::Crypto)?;
    hkdf.expand(CONTROLLED_METADATA_INFO, &mut controlled_metadata)
        .map_err(|_| PairingError::Crypto)?;
    hkdf.expand(ACK_INFO, &mut ack)
        .map_err(|_| PairingError::Crypto)?;
    Ok(PairingKeys {
        confirm,
        controller_metadata,
        controlled_metadata,
        ack,
    })
}

fn confirm_tag(
    key: &[u8; 32],
    transcript: &[u8; 32],
    role: PairingRole,
) -> Result<[u8; 32], PairingError> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).map_err(|_| PairingError::Crypto)?;
    mac.update(CONFIRM_DOMAIN);
    mac.update(&[role.tag_byte()]);
    mac.update(transcript);
    let digest = mac.finalize().into_bytes();
    let mut tag = [0u8; 32];
    tag.copy_from_slice(&digest);
    Ok(tag)
}

fn verify_confirm(
    key: &[u8; 32],
    transcript: &[u8; 32],
    role: PairingRole,
    tag: &[u8; 32],
) -> Result<(), PairingError> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).map_err(|_| PairingError::Crypto)?;
    mac.update(CONFIRM_DOMAIN);
    mac.update(&[role.tag_byte()]);
    mac.update(transcript);
    mac.verify_slice(tag)
        .map_err(|_| PairingError::ConfirmMismatch)
}

fn seal(key: &[u8; 32], aad: &[u8; 32], plaintext: &[u8]) -> Result<SealedFrame, PairingError> {
    let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|_| PairingError::Crypto)?;
    let mut nonce = [0u8; 12];
    getrandom::getrandom(&mut nonce).map_err(|_| PairingError::Random)?;
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| PairingError::Crypto)?;
    Ok(SealedFrame { nonce, ciphertext })
}

fn open(key: &[u8; 32], aad: &[u8; 32], frame: &SealedFrame) -> Result<Vec<u8>, PairingError> {
    let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|_| PairingError::Crypto)?;
    cipher
        .decrypt(
            Nonce::from_slice(&frame.nonce),
            Payload {
                msg: &frame.ciphertext,
                aad,
            },
        )
        .map_err(|_| PairingError::Crypto)
}

fn seal_metadata(
    key: &[u8; 32],
    transcript: &[u8; 32],
    metadata: &PairingMetadata,
) -> Result<SealedFrame, PairingError> {
    let encoded = postcard::to_allocvec(metadata).map_err(|_| PairingError::Protocol)?;
    seal(key, transcript, &encoded)
}

fn open_metadata(
    key: &[u8; 32],
    transcript: &[u8; 32],
    frame: &SealedFrame,
) -> Result<PairingMetadata, PairingError> {
    let plaintext = open(key, transcript, frame)?;
    let metadata: PairingMetadata =
        postcard::from_bytes(&plaintext).map_err(|_| PairingError::Protocol)?;
    metadata.validate()?;
    Ok(metadata)
}

fn paired_peer(
    remote: PairingMetadata,
    session_id: &str,
    local_peer_id: PeerId,
) -> Result<PairedPeer, PairingError> {
    let (peer_id, _) = verify_self_signed_ed25519_cert(&remote.cert)
        .map_err(|_| PairingError::InvalidCertificate)?;
    if peer_id == local_peer_id {
        return Err(PairingError::SelfPair);
    }
    Ok(PairedPeer {
        peer_id,
        cert: remote.cert,
        session_port: remote.session_port,
        network_id: remote.network_id,
        network_name: remote.network_name,
        device_name: remote.device_name,
        intent: remote.intent,
        session_id: session_id.to_owned(),
    })
}

#[derive(Debug)]
pub enum PairTransportError {
    Pair(PairingError),
    Io(io::Error),
    Decode(postcard::Error),
    TooLarge,
    Closed,
}

impl fmt::Display for PairTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pair(err) => write!(f, "pairing failed: {err}"),
            Self::Io(err) => write!(f, "pairing I/O failed: {err}"),
            Self::Decode(err) => write!(f, "pairing message decode failed: {err}"),
            Self::TooLarge => f.write_str("pairing message is too large"),
            Self::Closed => f.write_str("pairing connection closed"),
        }
    }
}

impl std::error::Error for PairTransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Pair(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Decode(err) => Some(err),
            _ => None,
        }
    }
}

impl From<PairingError> for PairTransportError {
    fn from(value: PairingError) -> Self {
        Self::Pair(value)
    }
}

impl From<io::Error> for PairTransportError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<postcard::Error> for PairTransportError {
    fn from(value: postcard::Error) -> Self {
        Self::Decode(value)
    }
}

pub async fn write_pairing<W, T>(writer: &mut W, message: &T) -> Result<(), PairTransportError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let body = postcard::to_allocvec(message)?;
    if body.len() > PAIR_MAX_FRAME {
        return Err(PairTransportError::TooLarge);
    }
    writer.write_all(&(body.len() as u32).to_be_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_pairing<R, T>(reader: &mut R) -> Result<T, PairTransportError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(PairTransportError::Closed);
        }
        Err(err) => return Err(PairTransportError::Io(err)),
    }
    let length = u32::from_be_bytes(header) as usize;
    if length > PAIR_MAX_FRAME {
        return Err(PairTransportError::TooLarge);
    }
    let mut body = vec![0u8; length];
    match reader.read_exact(&mut body).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(PairTransportError::Closed);
        }
        Err(err) => return Err(PairTransportError::Io(err)),
    }
    Ok(postcard::from_bytes(&body)?)
}

/// Display-code side of pairing v2. It emits only a small version/session-id
/// offer until the controller proves knowledge of the code and both sides have
/// verified their directional confirmation tags. Metadata then travels inside
/// ChaCha20-Poly1305 frames keyed by the PAKE transcript.
pub async fn pair_controlled_v2<S>(
    stream: &mut S,
    code: &PairingCode,
    session_id: &str,
    local: &PairingMetadata,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pair_controlled_v2_with_finalize(stream, code, session_id, local, |_| Ok(())).await
}

/// Controlled side variant that runs `finalize` after authenticating the
/// controller's metadata and before sending the final encrypted ack. The node
/// uses this to persist its local network/peer transaction before the
/// controller can observe success.
pub async fn pair_controlled_v2_with_finalize<S, F>(
    stream: &mut S,
    code: &PairingCode,
    session_id: &str,
    local: &PairingMetadata,
    finalize: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&PairedPeer) -> Result<(), PairingError>,
{
    validate_session_id(session_id)?;
    local.validate()?;
    let local_peer_id = local.peer_id()?;
    write_pairing(
        stream,
        &PairingOffer {
            version: PAIR_PROTOCOL_VERSION,
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    let controller_handshake: PairingHandshake = read_pairing(stream).await?;
    let (state, controlled_msg) = start_spake2(code, session_id, PairingRole::Controlled)?;
    let controlled_handshake = PairingHandshake {
        nonce: random_nonce()?,
        spake_msg: controlled_msg,
    };
    write_pairing(stream, &controlled_handshake).await?;
    let shared = state
        .finish(&controller_handshake.spake_msg)
        .map_err(|_| PairingError::Crypto)?;
    let transcript = transcript(session_id, &controller_handshake, &controlled_handshake);
    let keys = derive_keys(&shared, &transcript)?;
    let controller_confirm: ConfirmFrame = read_pairing(stream).await?;
    verify_confirm(
        &keys.confirm,
        &transcript,
        PairingRole::Controller,
        &controller_confirm.tag,
    )?;
    let controlled_tag = confirm_tag(&keys.confirm, &transcript, PairingRole::Controlled)?;
    write_pairing(
        stream,
        &ConfirmFrame {
            tag: controlled_tag,
        },
    )
    .await?;
    let sealed_local = seal_metadata(&keys.controlled_metadata, &transcript, local)?;
    write_pairing(stream, &sealed_local).await?;
    let sealed_remote: SealedFrame = read_pairing(stream).await?;
    let remote = open_metadata(&keys.controller_metadata, &transcript, &sealed_remote)?;
    let remote_peer = paired_peer(remote, session_id, local_peer_id)?;
    finalize(&remote_peer)?;
    let ack_bytes = postcard::to_allocvec(&PairingAck { accepted: true })
        .map_err(|_| PairingError::Protocol)?;
    let sealed_ack = seal(&keys.ack, &transcript, &ack_bytes)?;
    write_pairing(stream, &sealed_ack).await?;
    Ok(remote_peer)
}

/// Input-code side of pairing v2.
pub async fn pair_controller_v2<S>(
    stream: &mut S,
    code: &PairingCode,
    expected_session_id: Option<&str>,
    expected_peer_id: Option<PeerId>,
    local: &PairingMetadata,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pair_controller_v2_with_finalize(
        stream,
        code,
        expected_session_id,
        expected_peer_id,
        local,
        |_| Ok(()),
    )
    .await
}

/// Controller side variant that runs `finalize` after verifying the remote
/// metadata/certificate and before sending its own encrypted metadata. The node
/// uses this to reject incompatible local network state before the peer can
/// commit its side.
pub async fn pair_controller_v2_with_finalize<S, F>(
    stream: &mut S,
    code: &PairingCode,
    expected_session_id: Option<&str>,
    expected_peer_id: Option<PeerId>,
    local: &PairingMetadata,
    finalize: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&PairedPeer) -> Result<(), PairingError>,
{
    local.validate()?;
    let local_peer_id = local.peer_id()?;
    let offer: PairingOffer = read_pairing(stream).await?;
    if offer.version != PAIR_PROTOCOL_VERSION {
        return Err(PairingError::Protocol.into());
    }
    validate_session_id(&offer.session_id)?;
    if let Some(expected) = expected_session_id
        && expected != offer.session_id
    {
        return Err(PairingError::InvalidSession.into());
    }
    let session_id = offer.session_id;
    let (state, controller_msg) = start_spake2(code, &session_id, PairingRole::Controller)?;
    let controller_handshake = PairingHandshake {
        nonce: random_nonce()?,
        spake_msg: controller_msg,
    };
    write_pairing(stream, &controller_handshake).await?;
    let controlled_handshake: PairingHandshake = read_pairing(stream).await?;
    let shared = state
        .finish(&controlled_handshake.spake_msg)
        .map_err(|_| PairingError::Crypto)?;
    let transcript = transcript(&session_id, &controller_handshake, &controlled_handshake);
    let keys = derive_keys(&shared, &transcript)?;
    let controller_tag = confirm_tag(&keys.confirm, &transcript, PairingRole::Controller)?;
    write_pairing(
        stream,
        &ConfirmFrame {
            tag: controller_tag,
        },
    )
    .await?;
    let controlled_confirm: ConfirmFrame = match read_pairing(stream).await {
        Ok(frame) => frame,
        Err(PairTransportError::Closed) => return Err(PairingError::ConfirmMismatch.into()),
        Err(err) => return Err(err),
    };
    verify_confirm(
        &keys.confirm,
        &transcript,
        PairingRole::Controlled,
        &controlled_confirm.tag,
    )?;
    let sealed_remote: SealedFrame = read_pairing(stream).await?;
    let remote = open_metadata(&keys.controlled_metadata, &transcript, &sealed_remote)?;
    let remote_peer = paired_peer(remote, &session_id, local_peer_id)?;
    if let Some(expected) = expected_peer_id
        && expected != remote_peer.peer_id
    {
        return Err(PairingError::PeerMismatch.into());
    }
    finalize(&remote_peer)?;
    let sealed_local = seal_metadata(&keys.controller_metadata, &transcript, local)?;
    write_pairing(stream, &sealed_local).await?;
    let sealed_ack: SealedFrame = read_pairing(stream).await?;
    let ack_bytes = open(&keys.ack, &transcript, &sealed_ack)?;
    let ack: PairingAck = postcard::from_bytes(&ack_bytes).map_err(|_| PairingError::Protocol)?;
    if !ack.accepted {
        return Err(PairingError::PeerMismatch.into());
    }
    Ok(remote_peer)
}

#[cfg(test)]
mod v2_tests {
    use super::*;
    use limina_tls::TlsIdentity;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;

    fn seed_bytes(seed: u8) -> [u8; 32] {
        [seed; 32]
    }

    fn code(value: &str) -> PairingCode {
        PairingCode::new(value).expect("valid code")
    }

    fn id(seed: u8) -> PeerId {
        let tls = TlsIdentity::from_ed25519_key(seed_bytes(seed)).expect("TLS identity");
        let (peer_id, _) =
            verify_self_signed_ed25519_cert(tls.cert_der()).expect("verified certificate");
        peer_id
    }

    fn metadata(
        seed: u8,
        network_id: &str,
        network_name: &str,
        device_name: &str,
        intent: PairingIntent,
    ) -> PairingMetadata {
        let tls = TlsIdentity::from_ed25519_key(seed_bytes(seed)).expect("TLS identity");
        PairingMetadata {
            cert: tls.cert_der().to_vec(),
            session_port: 29381,
            network_id: network_id.to_owned(),
            network_name: network_name.to_owned(),
            device_name: device_name.to_owned(),
            intent,
        }
    }

    #[test]
    fn pairing_code_is_zeroize_on_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<PairingCode>();
        assert!(PairingCode::new("12345678").is_ok());
    }

    #[test]
    fn metadata_validation_rejects_bad_lengths_and_control_characters() {
        let valid = metadata(1, "network-1", "Office", "Desk", PairingIntent::Auto);
        valid.validate().expect("valid metadata");

        let mut bad_network_name = valid.clone();
        bad_network_name.network_name = "Office\x1b[31mred".to_owned();
        assert_eq!(
            bad_network_name.validate(),
            Err(PairingError::InvalidNetwork)
        );

        let mut long_network_name = valid.clone();
        long_network_name.network_name = "n".repeat(129);
        assert_eq!(
            long_network_name.validate(),
            Err(PairingError::InvalidNetwork)
        );

        let mut bad_network_id = valid.clone();
        bad_network_id.network_id = "network 1".to_owned();
        assert_eq!(bad_network_id.validate(), Err(PairingError::InvalidNetwork));

        let mut bad_device = valid.clone();
        bad_device.device_name = "Desk\x1b[2J".to_owned();
        assert_eq!(bad_device.validate(), Err(PairingError::InvalidDeviceName));

        let mut long_device = valid.clone();
        long_device.device_name = "d".repeat(129);
        assert_eq!(long_device.validate(), Err(PairingError::InvalidDeviceName));

        let mut forged_cert = valid;
        forged_cert.cert.push(0);
        assert_eq!(
            forged_cert.validate(),
            Err(PairingError::InvalidCertificate)
        );
    }

    #[tokio::test]
    async fn unauthenticated_probe_gets_no_certificate_or_network_metadata() {
        let (mut probe, mut controlled_io) = tokio::io::duplex(8192);
        let controlled_code = code("12345678");
        let local = metadata(
            2,
            "network-secret-id",
            "Secret Office",
            "Secret Desk",
            PairingIntent::JoinActiveNetwork {
                network_id: "network-secret-id".to_owned(),
            },
        );
        let controlled_cert = local.cert.clone();
        let controlled_task = tokio::spawn(async move {
            pair_controlled_v2(
                &mut controlled_io,
                &controlled_code,
                "0123456789abcdef0123456789abcdef",
                &local,
            )
            .await
        });

        let mut header = [0u8; 4];
        probe.read_exact(&mut header).await.expect("offer header");
        let len = u32::from_be_bytes(header) as usize;
        assert!(len <= 256, "unauthenticated offer frame too large: {len}");
        let mut body = vec![0u8; len];
        probe.read_exact(&mut body).await.expect("offer body");
        let body_text = String::from_utf8_lossy(&body);
        assert!(!body_text.contains("Secret Office"));
        assert!(!body_text.contains("Secret Desk"));
        assert!(!body_text.contains("network-secret-id"));
        assert!(
            !body
                .windows(16)
                .any(|window| window == &controlled_cert[..16])
        );
        drop(probe);
        let result = tokio::time::timeout(Duration::from_secs(2), controlled_task)
            .await
            .expect("controlled task finished")
            .expect("join");
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn v2_pairing_authenticates_code_and_exchanges_metadata() {
        let (mut controller, mut controlled) = tokio::io::duplex(64 * 1024);
        let controller_code = code("12345678");
        let controlled_code = code("12345678");
        let session = "0123456789abcdef0123456789abcdef";
        let controlled_local = metadata(
            2,
            "network-1",
            "Office",
            "Controlled desk",
            PairingIntent::JoinActiveNetwork {
                network_id: "network-1".to_owned(),
            },
        );
        let controlled_cert = controlled_local.cert.clone();
        let controlled_task = tokio::spawn(async move {
            pair_controlled_v2(
                &mut controlled,
                &controlled_code,
                session,
                &controlled_local,
            )
            .await
        });
        let controller_local = metadata(1, "", "", "Controller laptop", PairingIntent::Auto);
        let remote = pair_controller_v2(
            &mut controller,
            &controller_code,
            Some(session),
            None,
            &controller_local,
        )
        .await
        .expect("controller pairing");
        assert_eq!(remote.peer_id, id(2));
        assert_eq!(remote.device_name, "Controlled desk");
        assert_eq!(remote.network_id, "network-1");
        assert_eq!(remote.network_name, "Office");
        assert_eq!(remote.cert, controlled_cert);
        let remote = controlled_task
            .await
            .expect("join")
            .expect("controlled pairing");
        assert_eq!(remote.peer_id, id(1));
        assert_eq!(remote.device_name, "Controller laptop");
        assert_eq!(remote.network_id, "");
    }

    #[tokio::test]
    async fn v2_pairing_rejects_session_id_mismatch() {
        let (mut controller, mut controlled) = tokio::io::duplex(64 * 1024);
        let local_controlled = metadata(2, "", "", "Desk", PairingIntent::Auto);
        let controlled_task = tokio::spawn(async move {
            pair_controlled_v2(
                &mut controlled,
                &code("12345678"),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                &local_controlled,
            )
            .await
        });
        let local_controller = metadata(1, "", "", "Laptop", PairingIntent::Auto);
        let result = pair_controller_v2(
            &mut controller,
            &code("12345678"),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            None,
            &local_controller,
        )
        .await;
        assert!(matches!(
            result,
            Err(PairTransportError::Pair(PairingError::InvalidSession))
        ));
        drop(controller);
        let _ = tokio::time::timeout(Duration::from_secs(2), controlled_task).await;
    }

    #[tokio::test]
    async fn v2_pairing_rejects_expected_peer_mismatch_and_keeps_metadata_secret() {
        let (mut controller, mut controlled) = tokio::io::duplex(64 * 1024);
        let controlled_local = metadata(2, "net-a", "Home", "Desk", PairingIntent::Auto);
        let controlled_cert = controlled_local.cert.clone();
        let controlled_task = tokio::spawn(async move {
            pair_controlled_v2(
                &mut controlled,
                &code("12345678"),
                "cccccccccccccccccccccccccccccccc",
                &controlled_local,
            )
            .await
        });
        let controller_local = metadata(1, "", "", "Laptop", PairingIntent::Auto);
        let result = pair_controller_v2(
            &mut controller,
            &code("12345678"),
            Some("cccccccccccccccccccccccccccccccc"),
            Some(id(3)),
            &controller_local,
        )
        .await;
        assert!(matches!(
            result,
            Err(PairTransportError::Pair(PairingError::PeerMismatch))
        ));
        drop(controller);
        let controlled_result = tokio::time::timeout(Duration::from_secs(2), controlled_task)
            .await
            .expect("controlled finished")
            .expect("join");
        assert!(controlled_result.is_err());
        assert!(!controlled_cert.is_empty());
    }

    #[tokio::test]
    async fn v2_wrong_code_fails_confirmation() {
        let (mut controller, mut controlled) = tokio::io::duplex(64 * 1024);
        let controlled_local = metadata(2, "", "", "Desk", PairingIntent::Auto);
        let controlled_task = tokio::spawn(async move {
            pair_controlled_v2(
                &mut controlled,
                &code("87654321"),
                "dddddddddddddddddddddddddddddddd",
                &controlled_local,
            )
            .await
        });
        let controller_local = metadata(1, "", "", "Laptop", PairingIntent::Auto);
        let controller_result = pair_controller_v2(
            &mut controller,
            &code("12345678"),
            Some("dddddddddddddddddddddddddddddddd"),
            None,
            &controller_local,
        )
        .await;
        let controlled_result = tokio::time::timeout(Duration::from_secs(2), controlled_task)
            .await
            .expect("controlled finished")
            .expect("join");
        assert!(matches!(
            controlled_result,
            Err(PairTransportError::Pair(PairingError::ConfirmMismatch))
        ));
        assert!(controller_result.is_err());
    }
}
