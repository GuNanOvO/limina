//! Authenticated UDP pointer fast path.
//! Only pointer motion (`EV_REL`) and frame markers (`EV_SYN`) are accepted.
//! Keys are exported from the authenticated TLS session; keyboard, buttons,
//! focus, and warp remain on the reliable TCP control stream.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use limina_proto::InputEvent;

pub const UDP_PORT: u16 = 7383;
const MAGIC: [u8; 4] = *b"LMP1";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 4 + 1 + 16 + 16 + 4 + 8 + 2;
const TAG_LEN: usize = 16;
const EVENT_LEN: usize = 8;
const MAX_EVENTS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerDatagram {
    pub sender: [u8; 16],
    pub target: [u8; 16],
    pub epoch: u32,
    pub seq: u64,
    pub events: Vec<InputEvent>,
}

pub fn seal(key: &[u8; 32], packet: &PointerDatagram) -> Option<Vec<u8>> {
    if packet.events.is_empty()
        || packet.events.len() > MAX_EVENTS
        || !packet.events.iter().all(is_pointer_event)
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(HEADER_LEN + packet.events.len() * EVENT_LEN + TAG_LEN);
    bytes.extend_from_slice(&MAGIC);
    bytes.push(VERSION);
    bytes.extend_from_slice(&packet.sender);
    bytes.extend_from_slice(&packet.target);
    bytes.extend_from_slice(&packet.epoch.to_be_bytes());
    bytes.extend_from_slice(&packet.seq.to_be_bytes());
    bytes.extend_from_slice(&(packet.events.len() as u16).to_be_bytes());
    for event in &packet.events {
        bytes.extend_from_slice(&event.kind.to_be_bytes());
        bytes.extend_from_slice(&event.code.to_be_bytes());
        bytes.extend_from_slice(&event.value.to_be_bytes());
    }
    let associated = bytes[..HEADER_LEN].to_vec();
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let nonce = nonce(packet.sender, packet.seq);
    let plaintext = &bytes[HEADER_LEN..];
    let encrypted = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: &associated,
            },
        )
        .ok()?;
    bytes.truncate(HEADER_LEN);
    bytes.extend_from_slice(&encrypted);
    Some(bytes)
}

pub fn sender(bytes: &[u8]) -> Option<([u8; 16], [u8; 16])> {
    if bytes.len() < HEADER_LEN || bytes[..4] != MAGIC || bytes[4] != VERSION {
        return None;
    }
    let mut sender = [0u8; 16];
    sender.copy_from_slice(&bytes[5..21]);
    let mut target = [0u8; 16];
    target.copy_from_slice(&bytes[21..37]);
    Some((sender, target))
}

pub fn open(key: &[u8; 32], bytes: &[u8]) -> Option<PointerDatagram> {
    if bytes.len() < HEADER_LEN + TAG_LEN || bytes[..4] != MAGIC || bytes[4] != VERSION {
        return None;
    }
    let mut sender = [0u8; 16];
    sender.copy_from_slice(&bytes[5..21]);
    let mut target = [0u8; 16];
    target.copy_from_slice(&bytes[21..37]);
    let epoch = u32::from_be_bytes(bytes[37..41].try_into().ok()?);
    let seq = u64::from_be_bytes(bytes[41..49].try_into().ok()?);
    let count = u16::from_be_bytes(bytes[49..51].try_into().ok()?) as usize;
    if count == 0 || count > MAX_EVENTS {
        return None;
    }
    let expected = HEADER_LEN + count * EVENT_LEN + TAG_LEN;
    if bytes.len() != expected {
        return None;
    }
    let associated = &bytes[..HEADER_LEN];
    let nonce = nonce(sender, seq);
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &bytes[HEADER_LEN..],
                aad: associated,
            },
        )
        .ok()?;
    let mut events = Vec::with_capacity(count);
    for chunk in plaintext.as_chunks::<EVENT_LEN>().0 {
        let event = InputEvent {
            kind: u16::from_be_bytes(chunk[0..2].try_into().ok()?),
            code: u16::from_be_bytes(chunk[2..4].try_into().ok()?),
            value: i32::from_be_bytes(chunk[4..8].try_into().ok()?),
        };
        if !is_pointer_event(&event) {
            return None;
        }
        events.push(event);
    }
    Some(PointerDatagram {
        sender,
        target,
        epoch,
        seq,
        events,
    })
}

fn nonce(sender: [u8; 16], seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&sender[..4]);
    nonce[4..].copy_from_slice(&seq.to_be_bytes());
    nonce
}

fn is_pointer_event(event: &InputEvent) -> bool {
    event.kind == 0 || event.kind == 2
}

/// Replay protection for one peer and TLS session.
#[derive(Debug, Default)]
pub struct ReplayWindow {
    initialized: bool,
    highest: u64,
    seen: u64,
}

impl ReplayWindow {
    pub fn accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest = seq;
            self.seen = 1;
            return true;
        }
        if seq > self.highest {
            let shift = seq - self.highest;
            self.seen = if shift >= 64 {
                1
            } else {
                (self.seen << shift) | 1
            };
            self.highest = seq;
            true
        } else {
            let distance = self.highest - seq;
            if distance >= 64 {
                return false;
            }
            let bit = 1u64 << distance;
            if self.seen & bit != 0 {
                return false;
            }
            self.seen |= bit;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet() -> PointerDatagram {
        PointerDatagram {
            sender: [1u8; 16],
            target: [2u8; 16],
            epoch: 7,
            seq: 99,
            events: vec![
                InputEvent {
                    kind: 2,
                    code: 0,
                    value: 12,
                },
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ],
        }
    }

    #[test]
    fn sealed_pointer_packet_round_trips() {
        let key = [9u8; 32];
        let bytes = seal(&key, &packet()).expect("seal");
        assert_eq!(open(&key, &bytes).expect("open"), packet());
    }

    #[test]
    fn wrong_key_tamper_and_keyboard_are_rejected() {
        let key = [9u8; 32];
        let bytes = seal(&key, &packet()).expect("seal");
        assert!(open(&[8u8; 32], &bytes).is_none());
        let mut tampered = bytes.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open(&key, &tampered).is_none());
        let mut keyboard = packet();
        keyboard.events = vec![InputEvent {
            kind: 1,
            code: 30,
            value: 1,
        }];
        assert!(seal(&key, &keyboard).is_none());
    }

    #[test]
    fn replay_window_rejects_duplicates_and_old_packets() {
        let mut replay = ReplayWindow::default();
        assert!(replay.accept(10));
        assert!(replay.accept(12));
        assert!(!replay.accept(12));
        assert!(replay.accept(11));
        assert!(replay.accept(9));
        assert!(!replay.accept(10));
        assert!(replay.accept(100));
        assert!(!replay.accept(10));
    }

    #[test]
    fn u64_sequences_round_trip_beyond_u32_and_change_ciphertext() {
        let key = [9u8; 32];
        let low = packet();
        let mut high = packet();
        high.seq = u64::from(u32::MAX) + 42;
        let high_bytes = seal(&key, &high).expect("seal high seq");
        assert_eq!(
            open(&key, &high_bytes).expect("open high seq").seq,
            high.seq
        );
        assert_ne!(
            seal(&key, &low).expect("seal low seq"),
            high_bytes,
            "different sequence numbers must produce different nonces"
        );
        let mut replay = ReplayWindow::default();
        let high_seq = high.seq;
        assert!(replay.accept(high_seq));
        assert!(!replay.accept(high_seq));
        assert!(replay.accept(high_seq + 1));
    }
}

#[cfg(test)]
mod socket_tests {
    use super::*;

    #[tokio::test]
    async fn sealed_packet_crosses_loopback_udp() {
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("sender");
        let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .expect("receiver");
        let addr = receiver.local_addr().expect("receiver addr");
        let key = [4u8; 32];
        let packet = PointerDatagram {
            sender: [1u8; 16],
            target: [2u8; 16],
            epoch: 1,
            seq: 8,
            events: vec![
                InputEvent {
                    kind: 2,
                    code: 0,
                    value: 3,
                },
                InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                },
            ],
        };
        let bytes = seal(&key, &packet).expect("seal");
        sender.send_to(&bytes, addr).await.expect("send");
        let mut buffer = [0u8; 1024];
        let (len, _) = receiver.recv_from(&mut buffer).await.expect("recv");
        assert_eq!(open(&key, &buffer[..len]).expect("open"), packet);
    }
}
