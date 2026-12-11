//! One-time-code pairing using SPAKE2, with explicit key confirmation.

#![forbid(unsafe_code)]

use std::fmt;
use std::io;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use limina_proto::{PeerId, peer_id_from_public_key};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::{Zeroize, ZeroizeOnDrop};

const PAIR_IDENTITY: &[u8] = b"limina-pair-v1";
const TRANSCRIPT_DOMAIN: &[u8] = b"limina-pair-transcript-v1";
const CONFIRM_DOMAIN: &[u8] = b"limina-pair-confirm-v1";
const KEY_INFO: &[u8] = b"limina-pair-key-v1";
const PROOF_DOMAIN: &[u8] = b"limina-peer-proof-v1";
const CODE_DIGITS: u32 = 8;
const CODE_MODULUS: u32 = 100_000_000;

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
            Self::InvalidCertificate => "pairing certificate is empty or too large",
            Self::InvalidNetwork => "pairing network id is invalid",
            Self::InvalidDeviceName => "pairing device name is invalid",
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingHello {
    pub peer_id: PeerId,
    pub nonce: [u8; 16],
    pub spake_msg: Vec<u8>,
    /// Self-signed TLS certificate, authenticated by the PAKE transcript.
    pub cert: Vec<u8>,
    /// Session listener port advertised by this peer (0 for outbound-only).
    pub session_port: u16,
    /// Ed25519 key whose hash is `peer_id`.
    pub public_key: [u8; 32],
    /// Network the inviter is admitting this peer into. Empty means the
    /// pre-network `legacy` group.
    #[serde(default)]
    pub network_id: String,
    #[serde(default)]
    pub network_name: String,
    /// Signed display name of the device that owns this hello.
    #[serde(default)]
    pub device_name: String,
    /// Signature over the certificate and PAKE transcript fields.
    pub proof: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingConfirm {
    pub peer_id: PeerId,
    pub tag: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedPeer {
    pub peer_id: PeerId,
    pub cert: Vec<u8>,
    pub session_port: u16,
    pub network_id: String,
    pub network_name: String,
    pub device_name: String,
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

    fn other(self) -> Self {
        match self {
            Self::Controller => Self::Controlled,
            Self::Controlled => Self::Controller,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct PairingSecret([u8; 32]);

impl PairingSecret {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for PairingSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingSecret([REDACTED])")
    }
}

pub struct PairingSession {
    role: PairingRole,
    state: Option<Spake2<Ed25519Group>>,
    local: PairingHello,
    remote: Option<PairingHello>,
    transcript: Option<[u8; 32]>,
    key: Option<[u8; 32]>,
}

impl PairingSession {
    pub fn start<F>(
        code: &PairingCode,
        local_peer: PeerId,
        cert: Vec<u8>,
        role: PairingRole,
        public_key: [u8; 32],
        sign: F,
    ) -> Result<(Self, PairingHello), PairingError>
    where
        F: FnOnce(&[u8]) -> [u8; 64],
    {
        Self::start_with_session_port(code, local_peer, cert, role, public_key, 0, sign)
    }

    pub fn start_with_session_port<F>(
        code: &PairingCode,
        local_peer: PeerId,
        cert: Vec<u8>,
        role: PairingRole,
        public_key: [u8; 32],
        session_port: u16,
        sign: F,
    ) -> Result<(Self, PairingHello), PairingError>
    where
        F: FnOnce(&[u8]) -> [u8; 64],
    {
        Self::start_with_session_port_network(
            code,
            local_peer,
            cert,
            role,
            public_key,
            session_port,
            String::new(),
            String::new(),
            sign,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_session_port_network<F>(
        code: &PairingCode,
        local_peer: PeerId,
        cert: Vec<u8>,
        role: PairingRole,
        public_key: [u8; 32],
        session_port: u16,
        network_id: String,
        network_name: String,
        sign: F,
    ) -> Result<(Self, PairingHello), PairingError>
    where
        F: FnOnce(&[u8]) -> [u8; 64],
    {
        Self::start_with_session_port_network_device_name(
            code,
            local_peer,
            cert,
            role,
            public_key,
            session_port,
            network_id,
            network_name,
            String::new(),
            sign,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_session_port_network_device_name<F>(
        code: &PairingCode,
        local_peer: PeerId,
        cert: Vec<u8>,
        role: PairingRole,
        public_key: [u8; 32],
        session_port: u16,
        network_id: String,
        network_name: String,
        device_name: String,
        sign: F,
    ) -> Result<(Self, PairingHello), PairingError>
    where
        F: FnOnce(&[u8]) -> [u8; 64],
    {
        if network_id.len() > 64 || network_id.chars().any(|ch| ch.is_whitespace()) {
            return Err(PairingError::InvalidNetwork);
        }
        if network_name.len() > 128 {
            return Err(PairingError::InvalidNetwork);
        }
        if device_name.len() > 128 || device_name.chars().any(char::is_control) {
            return Err(PairingError::InvalidDeviceName);
        }
        if cert.is_empty() || cert.len() > 2048 {
            return Err(PairingError::InvalidCertificate);
        }
        if peer_id_from_public_key(&public_key) != local_peer {
            return Err(PairingError::PeerProof);
        }
        let mut nonce = [0u8; 16];
        getrandom::getrandom(&mut nonce).map_err(|_| PairingError::Random)?;
        let (state, spake_msg) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(code.as_bytes()),
            &Identity::new(PAIR_IDENTITY),
        );
        let proof = sign(&proof_message(
            role,
            local_peer,
            &nonce,
            &spake_msg,
            &cert,
            session_port,
            &network_id,
            &network_name,
            &device_name,
        ));
        let local = PairingHello {
            peer_id: local_peer,
            nonce,
            spake_msg,
            cert,
            session_port,
            public_key,
            proof: proof.to_vec(),
            network_id,
            network_name,
            device_name,
        };
        Ok((
            Self {
                role,
                state: Some(state),
                local: local.clone(),
                remote: None,
                transcript: None,
                key: None,
            },
            local,
        ))
    }

    /// Consume the remote hello and produce this side's confirmation.
    pub fn finish(&mut self, remote: PairingHello) -> Result<PairingConfirm, PairingError> {
        if remote.peer_id == self.local.peer_id {
            return Err(PairingError::SelfPair);
        }
        if remote.cert.is_empty() || remote.cert.len() > 2048 {
            return Err(PairingError::InvalidCertificate);
        }
        if peer_id_from_public_key(&remote.public_key) != remote.peer_id {
            return Err(PairingError::PeerProof);
        }
        let verifying =
            VerifyingKey::from_bytes(&remote.public_key).map_err(|_| PairingError::PeerProof)?;
        let signature =
            Signature::from_slice(&remote.proof).map_err(|_| PairingError::PeerProof)?;
        verifying
            .verify(
                &proof_message(
                    self.role.other(),
                    remote.peer_id,
                    &remote.nonce,
                    &remote.spake_msg,
                    &remote.cert,
                    remote.session_port,
                    &remote.network_id,
                    &remote.network_name,
                    &remote.device_name,
                ),
                &signature,
            )
            .map_err(|_| PairingError::PeerProof)?;
        if self.remote.is_some() {
            return Err(PairingError::State);
        }
        let state = self.state.take().ok_or(PairingError::State)?;
        let shared = state
            .finish(&remote.spake_msg)
            .map_err(|_| PairingError::Crypto)?;

        let transcript = transcript(&self.local, &remote);
        let hkdf = Hkdf::<Sha256>::new(Some(&transcript), &shared);
        let mut key = [0u8; 32];
        hkdf.expand(KEY_INFO, &mut key)
            .map_err(|_| PairingError::Crypto)?;
        let tag = confirm_tag(&key, &transcript, self.role)?;
        self.remote = Some(remote);
        self.transcript = Some(transcript);
        self.key = Some(key);
        Ok(PairingConfirm {
            peer_id: self.local.peer_id,
            tag,
        })
    }

    /// Verify the peer's confirmation. The session is consumed on both success
    /// and failure so a confirmation tag cannot be retried.
    pub fn verify_confirm(
        &mut self,
        confirm: PairingConfirm,
        peer_role: PairingRole,
    ) -> Result<PairingSecret, PairingError> {
        let remote = self.remote.as_ref().ok_or(PairingError::State)?;
        if confirm.peer_id != remote.peer_id {
            return Err(PairingError::PeerMismatch);
        }
        let mut key = self.key.take().ok_or(PairingError::State)?;
        let transcript = self.transcript.ok_or(PairingError::State)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| PairingError::Crypto)?;
        mac.update(CONFIRM_DOMAIN);
        mac.update(&[peer_role.tag_byte()]);
        mac.update(&transcript);
        if mac.verify_slice(&confirm.tag).is_err() {
            key.zeroize();
            return Err(PairingError::ConfirmMismatch);
        }
        Ok(PairingSecret(key))
    }
}

impl Drop for PairingSession {
    fn drop(&mut self) {
        if let Some(key) = self.key.as_mut() {
            key.zeroize();
        }
        if let Some(transcript) = self.transcript.as_mut() {
            transcript.zeroize();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn proof_message(
    role: PairingRole,
    peer_id: PeerId,
    nonce: &[u8; 16],
    spake_msg: &[u8],
    cert: &[u8],
    session_port: u16,
    network_id: &str,
    network_name: &str,
    device_name: &str,
) -> Vec<u8> {
    let mut message = Vec::with_capacity(
        1 + 1
            + 16
            + 16
            + 4
            + spake_msg.len()
            + 4
            + cert.len()
            + 4
            + network_id.len()
            + 4
            + network_name.len()
            + 4
            + device_name.len(),
    );
    message.extend_from_slice(PROOF_DOMAIN);
    message.push(role.tag_byte());
    message.extend_from_slice(&peer_id.0);
    message.extend_from_slice(nonce);
    message.extend_from_slice(&(spake_msg.len() as u32).to_be_bytes());
    message.extend_from_slice(spake_msg);
    message.extend_from_slice(&(cert.len() as u32).to_be_bytes());
    message.extend_from_slice(cert);
    message.extend_from_slice(&session_port.to_be_bytes());
    message.extend_from_slice(&(network_id.len() as u32).to_be_bytes());
    message.extend_from_slice(network_id.as_bytes());
    message.extend_from_slice(&(network_name.len() as u32).to_be_bytes());
    message.extend_from_slice(network_name.as_bytes());
    message.extend_from_slice(&(device_name.len() as u32).to_be_bytes());
    message.extend_from_slice(device_name.as_bytes());
    message
}

fn transcript(a: &PairingHello, b: &PairingHello) -> [u8; 32] {
    let (first, second) = if a.peer_id.0 <= b.peer_id.0 {
        (a, b)
    } else {
        (b, a)
    };
    let mut hasher = Sha256::new();
    hasher.update(TRANSCRIPT_DOMAIN);
    hasher.update(first.peer_id.0);
    hasher.update(first.nonce);
    hasher.update((first.spake_msg.len() as u32).to_be_bytes());
    hasher.update(&first.spake_msg);
    hasher.update((first.cert.len() as u32).to_be_bytes());
    hasher.update(&first.cert);
    hasher.update(first.session_port.to_be_bytes());
    hasher.update((first.network_id.len() as u32).to_be_bytes());
    hasher.update(first.network_id.as_bytes());
    hasher.update((first.network_name.len() as u32).to_be_bytes());
    hasher.update(first.network_name.as_bytes());
    hasher.update((first.device_name.len() as u32).to_be_bytes());
    hasher.update(first.device_name.as_bytes());
    hasher.update(first.public_key);
    hasher.update(&first.proof);
    hasher.update(second.peer_id.0);
    hasher.update(second.nonce);
    hasher.update((second.spake_msg.len() as u32).to_be_bytes());
    hasher.update(&second.spake_msg);
    hasher.update((second.cert.len() as u32).to_be_bytes());
    hasher.update(&second.cert);
    hasher.update(second.session_port.to_be_bytes());
    hasher.update((second.network_id.len() as u32).to_be_bytes());
    hasher.update(second.network_id.as_bytes());
    hasher.update((second.network_name.len() as u32).to_be_bytes());
    hasher.update(second.network_name.as_bytes());
    hasher.update((second.device_name.len() as u32).to_be_bytes());
    hasher.update(second.device_name.as_bytes());
    hasher.update(second.public_key);
    hasher.update(&second.proof);
    let digest = hasher.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn confirm_tag(
    key: &[u8; 32],
    transcript: &[u8; 32],
    role: PairingRole,
) -> Result<[u8; 32], PairingError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| PairingError::Crypto)?;
    mac.update(CONFIRM_DOMAIN);
    mac.update(&[role.tag_byte()]);
    mac.update(transcript);
    let digest = mac.finalize().into_bytes();
    let mut tag = [0u8; 32];
    tag.copy_from_slice(&digest);
    Ok(tag)
}

const PAIR_MAX_FRAME: usize = 4096;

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

/// Controller side of a one-shot pairing exchange.
pub async fn pair_controller<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    pair_controller_with_port(stream, code, local, cert, public_key, 0, sign).await
}

/// Controller side that advertises its own session listen port to the peer.
pub async fn pair_controller_with_port<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    session_port: u16,
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    let (mut session, hello) = PairingSession::start_with_session_port(
        code,
        local,
        cert,
        PairingRole::Controller,
        public_key,
        session_port,
        sign,
    )?;
    write_pairing(stream, &hello).await?;
    let remote: PairingHello = read_pairing(stream).await?;
    let paired = PairedPeer {
        peer_id: remote.peer_id,
        cert: remote.cert.clone(),
        session_port: remote.session_port,
        network_id: remote.network_id.clone(),
        network_name: remote.network_name.clone(),
        device_name: remote.device_name.clone(),
    };
    let confirm = session.finish(remote)?;
    write_pairing(stream, &confirm).await?;
    let peer_confirm: PairingConfirm = read_pairing(stream).await?;
    session.verify_confirm(peer_confirm, PairingRole::Controlled)?;
    Ok(paired)
}

/// Controller side that joins the inviter's network. The local network id is
/// deliberately empty; the inviter's authenticated hello supplies it.
pub async fn pair_controller_with_port_network<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    session_port: u16,
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    pair_controller_with_port_network_device_name(
        stream,
        code,
        local,
        cert,
        public_key,
        session_port,
        String::new(),
        sign,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn pair_controller_with_port_network_device_name<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    session_port: u16,
    device_name: String,
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    pair_controller_inner(
        stream,
        code,
        local,
        cert,
        public_key,
        session_port,
        String::new(),
        String::new(),
        device_name,
        sign,
    )
    .await
}

/// Controlled/inviter side that stamps its active network id into the
/// authenticated pairing transcript.
#[allow(clippy::too_many_arguments)]
pub async fn pair_controlled_with_network<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    session_port: u16,
    network_id: String,
    network_name: String,
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    pair_controlled_with_network_device_name(
        stream,
        code,
        local,
        cert,
        public_key,
        session_port,
        network_id,
        network_name,
        String::new(),
        sign,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn pair_controlled_with_network_device_name<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    session_port: u16,
    network_id: String,
    network_name: String,
    device_name: String,
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    let remote: PairingHello = read_pairing(stream).await?;
    let paired = PairedPeer {
        peer_id: remote.peer_id,
        cert: remote.cert.clone(),
        session_port: remote.session_port,
        network_id: remote.network_id.clone(),
        network_name: remote.network_name.clone(),
        device_name: remote.device_name.clone(),
    };
    let (mut session, hello) = PairingSession::start_with_session_port_network_device_name(
        code,
        local,
        cert,
        PairingRole::Controlled,
        public_key,
        session_port,
        network_id,
        network_name,
        device_name,
        sign,
    )?;
    write_pairing(stream, &hello).await?;
    let confirm = session.finish(remote)?;
    write_pairing(stream, &confirm).await?;
    let peer_confirm: PairingConfirm = read_pairing(stream).await?;
    session.verify_confirm(peer_confirm, PairingRole::Controller)?;
    Ok(paired)
}

#[allow(clippy::too_many_arguments)]
async fn pair_controller_inner<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    session_port: u16,
    network_id: String,
    network_name: String,
    device_name: String,
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    let (mut session, hello) = PairingSession::start_with_session_port_network_device_name(
        code,
        local,
        cert,
        PairingRole::Controller,
        public_key,
        session_port,
        network_id,
        network_name,
        device_name,
        sign,
    )?;
    write_pairing(stream, &hello).await?;
    let remote: PairingHello = read_pairing(stream).await?;
    let paired = PairedPeer {
        peer_id: remote.peer_id,
        cert: remote.cert.clone(),
        session_port: remote.session_port,
        network_id: remote.network_id.clone(),
        network_name: remote.network_name.clone(),
        device_name: remote.device_name.clone(),
    };
    let confirm = session.finish(remote)?;
    write_pairing(stream, &confirm).await?;
    let peer_confirm: PairingConfirm = read_pairing(stream).await?;
    session.verify_confirm(peer_confirm, PairingRole::Controlled)?;
    Ok(paired)
}

/// Controlled side of a one-shot pairing exchange.
pub async fn pair_controlled<S, F>(
    stream: &mut S,
    code: &PairingCode,
    local: PeerId,
    cert: Vec<u8>,
    public_key: [u8; 32],
    session_port: u16,
    sign: F,
) -> Result<PairedPeer, PairTransportError>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> [u8; 64],
{
    let remote: PairingHello = read_pairing(stream).await?;
    let paired = PairedPeer {
        peer_id: remote.peer_id,
        cert: remote.cert.clone(),
        session_port: remote.session_port,
        network_id: remote.network_id.clone(),
        network_name: remote.network_name.clone(),
        device_name: remote.device_name.clone(),
    };
    let (mut session, hello) = PairingSession::start_with_session_port(
        code,
        local,
        cert,
        PairingRole::Controlled,
        public_key,
        session_port,
        sign,
    )?;
    write_pairing(stream, &hello).await?;
    let confirm = session.finish(remote)?;
    write_pairing(stream, &confirm).await?;
    let peer_confirm: PairingConfirm = read_pairing(stream).await?;
    session.verify_confirm(peer_confirm, PairingRole::Controller)?;
    Ok(paired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn code(value: &str) -> PairingCode {
        PairingCode::new(value).expect("valid code")
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn id(seed: u8) -> PeerId {
        peer_id_from_public_key(&key(seed).verifying_key().to_bytes())
    }

    fn cert() -> Vec<u8> {
        vec![7; 32]
    }

    fn start_test(
        seed: u8,
        code: &PairingCode,
        role: PairingRole,
    ) -> (PairingSession, PairingHello) {
        let signing = key(seed);
        let public_key = signing.verifying_key().to_bytes();
        PairingSession::start(code, id(seed), cert(), role, public_key, |message| {
            signing.sign(message).to_bytes()
        })
        .expect("test pairing start")
    }

    #[tokio::test]
    async fn pairing_over_duplex_succeeds() {
        let (mut controller, mut controlled) = tokio::io::duplex(4096);
        let controller_code = code("12345678");
        let controlled_code = code("12345678");
        let controlled_signing = key(2);
        let controlled_public = controlled_signing.verifying_key().to_bytes();
        let controlled_task = tokio::spawn(async move {
            pair_controlled(
                &mut controlled,
                &controlled_code,
                id(2),
                cert(),
                controlled_public,
                0,
                move |message| controlled_signing.sign(message).to_bytes(),
            )
            .await
        });
        let controller_signing = key(1);
        let remote = pair_controller(
            &mut controller,
            &controller_code,
            id(1),
            cert(),
            controller_signing.verifying_key().to_bytes(),
            |message| controller_signing.sign(message).to_bytes(),
        )
        .await
        .expect("controller pairing");
        assert_eq!(remote.peer_id, id(2));
        assert_eq!(remote.cert, cert());
        let remote = controlled_task
            .await
            .expect("join")
            .expect("controlled pairing");
        assert_eq!(remote.peer_id, id(1));
        assert_eq!(remote.cert, cert());
    }

    #[tokio::test]
    async fn pairing_propagates_signed_device_names() {
        let (mut controller, mut controlled) = tokio::io::duplex(4096);
        let controller_code = code("12345678");
        let controlled_code = code("12345678");
        let controlled_signing = key(2);
        let controlled_public = controlled_signing.verifying_key().to_bytes();
        let controlled_task = tokio::spawn(async move {
            pair_controlled_with_network_device_name(
                &mut controlled,
                &controlled_code,
                id(2),
                cert(),
                controlled_public,
                0,
                "network-1".to_owned(),
                "Home".to_owned(),
                "Controlled desk".to_owned(),
                move |message| controlled_signing.sign(message).to_bytes(),
            )
            .await
        });
        let controller_signing = key(1);
        let remote = pair_controller_with_port_network_device_name(
            &mut controller,
            &controller_code,
            id(1),
            cert(),
            controller_signing.verifying_key().to_bytes(),
            0,
            "Controller laptop".to_owned(),
            |message| controller_signing.sign(message).to_bytes(),
        )
        .await
        .expect("controller pairing");
        assert_eq!(remote.device_name, "Controlled desk");
        assert_eq!(remote.network_name, "Home");
        let remote = controlled_task
            .await
            .expect("join")
            .expect("controlled pairing");
        assert_eq!(remote.device_name, "Controller laptop");
        assert_eq!(remote.network_name, "");
    }

    #[test]
    fn tampered_device_name_breaks_the_signed_proof() {
        let (mut alice, _) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (_, mut hello_b) = start_test(2, &code("12345678"), PairingRole::Controlled);
        hello_b.device_name = "Mallory".to_owned();
        assert!(matches!(
            alice.finish(hello_b),
            Err(PairingError::PeerProof)
        ));
    }

    #[tokio::test]
    async fn pairing_over_duplex_rejects_wrong_code() {
        let (mut controller, mut controlled) = tokio::io::duplex(4096);
        let controller_code = code("12345678");
        let controlled_code = code("87654321");
        let controlled_signing = key(2);
        let controlled_public = controlled_signing.verifying_key().to_bytes();
        let controlled_task = tokio::spawn(async move {
            pair_controlled(
                &mut controlled,
                &controlled_code,
                id(2),
                cert(),
                controlled_public,
                0,
                move |message| controlled_signing.sign(message).to_bytes(),
            )
            .await
        });
        let controller_signing = key(1);
        let result = pair_controller(
            &mut controller,
            &controller_code,
            id(1),
            cert(),
            controller_signing.verifying_key().to_bytes(),
            |message| controller_signing.sign(message).to_bytes(),
        )
        .await;
        assert!(matches!(
            result,
            Err(PairTransportError::Pair(PairingError::ConfirmMismatch))
        ));
        let _ = controlled_task.await;
    }

    #[test]
    fn code_validation_and_generation() {
        assert!(PairingCode::new("12345678").is_ok());
        assert!(PairingCode::new("1234567").is_err());
        assert!(PairingCode::new("123456789").is_err());
        assert!(PairingCode::new("1234abcd").is_err());
        for _ in 0..8 {
            let generated = PairingCode::generate().expect("random code");
            assert_eq!(generated.as_str().len(), 8);
            assert!(generated.as_str().bytes().all(|byte| byte.is_ascii_digit()));
        }
        assert_eq!(format!("{}", code("12345678")), "12345678");
        assert_eq!(format!("{:?}", code("12345678")), "PairingCode(********)");
    }

    #[test]
    fn pairing_derives_same_secret_and_confirmations() {
        let (mut alice, hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (mut bob, hello_b) = start_test(2, &code("12345678"), PairingRole::Controlled);

        let confirm_a = alice.finish(hello_b).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        assert_ne!(confirm_a.tag, confirm_b.tag);
        assert_eq!(confirm_a.peer_id, id(1));
        assert_eq!(confirm_b.peer_id, id(2));

        let secret_a = alice
            .verify_confirm(confirm_b, PairingRole::Controlled)
            .expect("alice verify");
        let secret_b = bob
            .verify_confirm(confirm_a, PairingRole::Controller)
            .expect("bob verify");
        assert_eq!(secret_a.as_bytes(), secret_b.as_bytes());
        assert_eq!(secret_a.as_bytes().len(), 32);
    }

    #[test]
    fn confirmation_tags_are_role_directional() {
        let (mut alice, hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (mut bob, hello_b) = start_test(2, &code("12345678"), PairingRole::Controlled);
        let confirm_a = alice.finish(hello_b).expect("alice finish");
        let _confirm_b = bob.finish(hello_a).expect("bob finish");
        // A reflection of Alice's own tag must not satisfy the peer-role tag.
        assert_eq!(
            alice
                .verify_confirm(
                    PairingConfirm {
                        peer_id: id(2),
                        tag: confirm_a.tag,
                    },
                    PairingRole::Controlled,
                )
                .err(),
            Some(PairingError::ConfirmMismatch)
        );
    }

    #[test]
    fn wrong_code_fails_confirmation() {
        let (mut alice, hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (mut bob, hello_b) = start_test(2, &code("87654321"), PairingRole::Controlled);

        let confirm_a = alice.finish(hello_b).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        assert_ne!(confirm_a.tag, confirm_b.tag);
        assert_eq!(
            alice
                .verify_confirm(confirm_b, PairingRole::Controlled)
                .err(),
            Some(PairingError::ConfirmMismatch)
        );
    }

    #[test]
    fn self_pair_is_rejected() {
        let (mut alice, _hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (_bob, hello_b) = start_test(1, &code("12345678"), PairingRole::Controller);
        assert_eq!(alice.finish(hello_b).err(), Some(PairingError::SelfPair));
    }

    #[test]
    fn tampered_peer_breaks_confirmation() {
        let (mut alice, hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (mut bob, hello_b) = start_test(2, &code("12345678"), PairingRole::Controlled);
        let mut tampered = hello_a;
        tampered.peer_id = id(3);

        let _confirm_a = alice.finish(hello_b).expect("alice finish");
        assert_eq!(bob.finish(tampered).err(), Some(PairingError::PeerProof));
    }

    #[test]
    fn session_is_single_use() {
        let (mut alice, hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (mut bob, hello_b) = start_test(2, &code("12345678"), PairingRole::Controlled);
        let _confirm_a = alice.finish(hello_b.clone()).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        assert_eq!(alice.finish(hello_b).err(), Some(PairingError::State));
        let _ = alice
            .verify_confirm(confirm_b.clone(), PairingRole::Controlled)
            .expect("verify");
        assert_eq!(
            alice
                .verify_confirm(confirm_b, PairingRole::Controlled)
                .err(),
            Some(PairingError::State)
        );
    }

    #[test]
    fn verify_before_finish_is_rejected() {
        let (mut alice, _hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        assert_eq!(
            alice
                .verify_confirm(
                    PairingConfirm {
                        peer_id: id(2),
                        tag: [0u8; 32],
                    },
                    PairingRole::Controlled,
                )
                .err(),
            Some(PairingError::State)
        );
    }

    #[test]
    fn wrong_peer_confirmation_is_rejected() {
        let (mut alice, hello_a) = start_test(1, &code("12345678"), PairingRole::Controller);
        let (mut bob, hello_b) = start_test(2, &code("12345678"), PairingRole::Controlled);
        let _confirm_a = alice.finish(hello_b).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        let mut wrong = confirm_b;
        wrong.peer_id = id(9);
        assert_eq!(
            alice.verify_confirm(wrong, PairingRole::Controlled).err(),
            Some(PairingError::PeerMismatch)
        );
    }
}
