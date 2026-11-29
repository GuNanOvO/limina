//! One-time-code pairing using SPAKE2, with explicit key confirmation.

#![forbid(unsafe_code)]

use std::fmt;

use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use limina_proto::PeerId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use zeroize::{Zeroize, ZeroizeOnDrop};

const PAIR_IDENTITY: &[u8] = b"limina-pair-v1";
const TRANSCRIPT_DOMAIN: &[u8] = b"limina-pair-transcript-v1";
const CONFIRM_DOMAIN: &[u8] = b"limina-pair-confirm-v1";
const KEY_INFO: &[u8] = b"limina-pair-key-v1";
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingConfirm {
    pub peer_id: PeerId,
    pub tag: [u8; 32],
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
    state: Option<Spake2<Ed25519Group>>,
    local: PairingHello,
    remote: Option<PairingHello>,
    transcript: Option<[u8; 32]>,
    key: Option<[u8; 32]>,
}

impl PairingSession {
    pub fn start(
        code: &PairingCode,
        local_peer: PeerId,
    ) -> Result<(Self, PairingHello), PairingError> {
        let mut nonce = [0u8; 16];
        getrandom::getrandom(&mut nonce).map_err(|_| PairingError::Random)?;
        let (state, spake_msg) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(code.as_bytes()),
            &Identity::new(PAIR_IDENTITY),
        );
        let local = PairingHello {
            peer_id: local_peer,
            nonce,
            spake_msg,
        };
        Ok((
            Self {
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
        let tag = confirm_tag(&key, &transcript)?;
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
    ) -> Result<PairingSecret, PairingError> {
        let remote = self.remote.as_ref().ok_or(PairingError::State)?;
        if confirm.peer_id != remote.peer_id {
            return Err(PairingError::PeerMismatch);
        }
        let mut key = self.key.take().ok_or(PairingError::State)?;
        let transcript = self.transcript.ok_or(PairingError::State)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| PairingError::Crypto)?;
        mac.update(CONFIRM_DOMAIN);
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
    hasher.update(second.peer_id.0);
    hasher.update(second.nonce);
    hasher.update((second.spake_msg.len() as u32).to_be_bytes());
    hasher.update(&second.spake_msg);
    let digest = hasher.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn confirm_tag(key: &[u8; 32], transcript: &[u8; 32]) -> Result<[u8; 32], PairingError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| PairingError::Crypto)?;
    mac.update(CONFIRM_DOMAIN);
    mac.update(transcript);
    let digest = mac.finalize().into_bytes();
    let mut tag = [0u8; 32];
    tag.copy_from_slice(&digest);
    Ok(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(value: &str) -> PairingCode {
        PairingCode::new(value).expect("valid code")
    }

    fn peer(value: u8) -> PeerId {
        PeerId([value; 16])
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
        let (mut alice, hello_a) =
            PairingSession::start(&code("12345678"), peer(1)).expect("alice");
        let (mut bob, hello_b) = PairingSession::start(&code("12345678"), peer(2)).expect("bob");

        let confirm_a = alice.finish(hello_b).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        assert_eq!(confirm_a.tag, confirm_b.tag);
        assert_eq!(confirm_a.peer_id, peer(1));
        assert_eq!(confirm_b.peer_id, peer(2));

        let secret_a = alice.verify_confirm(confirm_b).expect("alice verify");
        let secret_b = bob.verify_confirm(confirm_a).expect("bob verify");
        assert_eq!(secret_a.as_bytes(), secret_b.as_bytes());
        assert_eq!(secret_a.as_bytes().len(), 32);
    }

    #[test]
    fn wrong_code_fails_confirmation() {
        let (mut alice, hello_a) =
            PairingSession::start(&code("12345678"), peer(1)).expect("alice");
        let (mut bob, hello_b) = PairingSession::start(&code("87654321"), peer(2)).expect("bob");

        let confirm_a = alice.finish(hello_b).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        assert_ne!(confirm_a.tag, confirm_b.tag);
        assert_eq!(
            alice.verify_confirm(confirm_b).err(),
            Some(PairingError::ConfirmMismatch)
        );
    }

    #[test]
    fn self_pair_is_rejected() {
        let (mut alice, _hello_a) =
            PairingSession::start(&code("12345678"), peer(1)).expect("alice");
        let (_bob, hello_b) = PairingSession::start(&code("12345678"), peer(1)).expect("bob");
        assert_eq!(alice.finish(hello_b).err(), Some(PairingError::SelfPair));
    }

    #[test]
    fn tampered_peer_breaks_confirmation() {
        let (mut alice, hello_a) =
            PairingSession::start(&code("12345678"), peer(1)).expect("alice");
        let (mut bob, hello_b) = PairingSession::start(&code("12345678"), peer(2)).expect("bob");
        let mut tampered = hello_a;
        tampered.peer_id = peer(3);

        let confirm_a = alice.finish(hello_b).expect("alice finish");
        let confirm_b = bob.finish(tampered).expect("bob finish");
        assert_eq!(
            alice.verify_confirm(confirm_b).err(),
            Some(PairingError::ConfirmMismatch)
        );
        let _ = confirm_a;
    }

    #[test]
    fn session_is_single_use() {
        let (mut alice, hello_a) =
            PairingSession::start(&code("12345678"), peer(1)).expect("alice");
        let (mut bob, hello_b) = PairingSession::start(&code("12345678"), peer(2)).expect("bob");
        let _confirm_a = alice.finish(hello_b.clone()).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        assert_eq!(alice.finish(hello_b).err(), Some(PairingError::State));
        let _ = alice.verify_confirm(confirm_b.clone()).expect("verify");
        assert_eq!(
            alice.verify_confirm(confirm_b).err(),
            Some(PairingError::State)
        );
    }

    #[test]
    fn verify_before_finish_is_rejected() {
        let (mut alice, _hello_a) =
            PairingSession::start(&code("12345678"), peer(1)).expect("alice");
        assert_eq!(
            alice
                .verify_confirm(PairingConfirm {
                    peer_id: peer(2),
                    tag: [0u8; 32],
                })
                .err(),
            Some(PairingError::State)
        );
    }

    #[test]
    fn wrong_peer_confirmation_is_rejected() {
        let (mut alice, hello_a) =
            PairingSession::start(&code("12345678"), peer(1)).expect("alice");
        let (mut bob, hello_b) = PairingSession::start(&code("12345678"), peer(2)).expect("bob");
        let _confirm_a = alice.finish(hello_b).expect("alice finish");
        let confirm_b = bob.finish(hello_a).expect("bob finish");
        let mut wrong = confirm_b;
        wrong.peer_id = peer(9);
        assert_eq!(
            alice.verify_confirm(wrong).err(),
            Some(PairingError::PeerMismatch)
        );
    }
}
