//! Authenticated UDP pointer fast path.
//! Only continuous pointer motion (`REL_X`/`REL_Y`) and frame markers
//! (`EV_SYN`) are accepted. Discrete wheel events are reliable control-lane
//! messages, and keys/buttons/focus/warp remain on the reliable TCP stream.

use chacha20poly1305::aead::{AeadInPlace, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use limina_proto::InputEvent;

pub const UDP_PORT: u16 = 7383;
const MAGIC: [u8; 4] = *b"LMP1";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 4 + 1 + 16 + 16 + 4 + 8 + 2;
const TAG_LEN: usize = 16;
const EVENT_LEN: usize = 8;
const MAX_EVENTS: usize = 64;
const MAX_PAYLOAD: usize = MAX_EVENTS * EVENT_LEN;
/// Largest valid UDP datagram accepted by the fast path.
pub const MAX_DATAGRAM: usize = HEADER_LEN + MAX_PAYLOAD + TAG_LEN;

const REL_X: u16 = 0;
const REL_Y: u16 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerDatagram {
    pub sender: [u8; 16],
    pub target: [u8; 16],
    pub epoch: u32,
    pub seq: u64,
    pub events: Vec<InputEvent>,
}

/// Cached AEAD key schedule for one UDP direction. Constructing this when the
/// TLS session is installed avoids rebuilding the ChaCha20 key schedule for
/// every pointer datagram.
pub struct PacketCipher {
    cipher: ChaCha20Poly1305,
}

impl PacketCipher {
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            cipher: ChaCha20Poly1305::new(Key::from_slice(key)),
        }
    }

    /// Seal a pointer batch directly into `out` with no intermediate heap
    /// allocations. Returns the number of bytes written.
    pub fn seal_into(
        &self,
        sender: [u8; 16],
        target: [u8; 16],
        epoch: u32,
        seq: u64,
        events: &[InputEvent],
        out: &mut [u8],
    ) -> Option<usize> {
        if events.is_empty() || events.len() > MAX_EVENTS || !events.iter().all(is_pointer_event) {
            return None;
        }
        let payload_len = events.len() * EVENT_LEN;
        let total = HEADER_LEN + payload_len + TAG_LEN;
        if out.len() < total {
            return None;
        }
        let (header, rest) = out[..total].split_at_mut(HEADER_LEN);
        let (payload, tag_slot) = rest.split_at_mut(payload_len);
        header[0..4].copy_from_slice(&MAGIC);
        header[4] = VERSION;
        header[5..21].copy_from_slice(&sender);
        header[21..37].copy_from_slice(&target);
        header[37..41].copy_from_slice(&epoch.to_be_bytes());
        header[41..49].copy_from_slice(&seq.to_be_bytes());
        header[49..51].copy_from_slice(&(events.len() as u16).to_be_bytes());
        for (slot, event) in payload
            .as_chunks_mut::<EVENT_LEN>()
            .0
            .iter_mut()
            .zip(events)
        {
            slot[0..2].copy_from_slice(&event.kind.to_be_bytes());
            slot[2..4].copy_from_slice(&event.code.to_be_bytes());
            slot[4..8].copy_from_slice(&event.value.to_be_bytes());
        }
        let nonce = nonce(sender, seq);
        let tag = self
            .cipher
            .encrypt_in_place_detached(Nonce::from_slice(&nonce), header, payload)
            .ok()?;
        tag_slot.copy_from_slice(&tag);
        Some(total)
    }

    /// Authenticate and decode one datagram using the cached key schedule.
    /// Plaintext is decrypted in a stack buffer; only the delivered event
    /// vector is allocated.
    pub fn open(&self, bytes: &[u8]) -> Option<PointerDatagram> {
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
        let payload_len = count * EVENT_LEN;
        let expected = HEADER_LEN + payload_len + TAG_LEN;
        if bytes.len() != expected {
            return None;
        }
        let mut plaintext = [0u8; MAX_PAYLOAD];
        plaintext[..payload_len].copy_from_slice(&bytes[HEADER_LEN..HEADER_LEN + payload_len]);
        let mut tag = Tag::default();
        tag.copy_from_slice(&bytes[HEADER_LEN + payload_len..]);
        let nonce = nonce(sender, seq);
        self.cipher
            .decrypt_in_place_detached(
                Nonce::from_slice(&nonce),
                &bytes[..HEADER_LEN],
                &mut plaintext[..payload_len],
                &tag,
            )
            .ok()?;
        let mut events = Vec::with_capacity(count);
        for chunk in plaintext[..payload_len].as_chunks::<EVENT_LEN>().0 {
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
}

#[cfg(test)]
pub fn seal(key: &[u8; 32], packet: &PointerDatagram) -> Option<Vec<u8>> {
    let cipher = PacketCipher::new(key);
    let mut buffer = [0u8; MAX_DATAGRAM];
    let len = cipher.seal_into(
        packet.sender,
        packet.target,
        packet.epoch,
        packet.seq,
        &packet.events,
        &mut buffer,
    )?;
    Some(buffer[..len].to_vec())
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

#[cfg(test)]
pub fn open(key: &[u8; 32], bytes: &[u8]) -> Option<PointerDatagram> {
    PacketCipher::new(key).open(bytes)
}

fn nonce(sender: [u8; 16], seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&sender[..4]);
    nonce[4..].copy_from_slice(&seq.to_be_bytes());
    nonce
}

fn is_pointer_event(event: &InputEvent) -> bool {
    event.kind == 0 || (event.kind == 2 && matches!(event.code, REL_X | REL_Y))
}

/// Replay protection for one peer and TLS session. A 256-bit sliding window
/// tolerates four times more out-of-order pointer traffic than the former
/// 64-bit window.
#[derive(Debug, Default)]
pub struct ReplayWindow {
    initialized: bool,
    highest: u64,
    seen: [u64; 4],
    /// Number of sequence positions represented in `seen`, ending at
    /// `highest`. Capped at 256; shorter while the stream is young.
    span: u32,
}

impl ReplayWindow {
    fn mark(&mut self, distance: u64) {
        if distance >= 256 {
            return;
        }
        let word = (distance / 64) as usize;
        let bit = (distance % 64) as u32;
        self.seen[word] |= 1u64 << bit;
        self.span = self.span.max((distance + 1).min(256) as u32);
    }

    fn advance(&mut self, seq: u64) {
        let shift = seq - self.highest;
        if shift >= 256 {
            self.seen = [1, 0, 0, 0];
            self.span = 1;
        } else {
            let word_shift = (shift / 64) as usize;
            let bit_shift = (shift % 64) as u32;
            let mut next = [0u64; 4];
            for (index, word) in self.seen.into_iter().enumerate() {
                let destination = index + word_shift;
                if destination >= 4 {
                    continue;
                }
                next[destination] |= word << bit_shift;
                if bit_shift > 0 && destination + 1 < 4 {
                    next[destination + 1] |= word >> (64 - bit_shift);
                }
            }
            self.seen = next;
            self.seen[0] |= 1;
            self.span = (self.span + shift as u32).min(256);
        }
        self.highest = seq;
    }

    /// Validate and record one authenticated pointer datagram sequence number.
    pub fn accept(&mut self, seq: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.highest = seq;
            self.seen = [1, 0, 0, 0];
            self.span = 1;
            return true;
        }
        if seq > self.highest {
            self.advance(seq);
            return true;
        }
        let distance = self.highest - seq;
        if distance >= 256 {
            return false;
        }
        let word = (distance / 64) as usize;
        let mask = 1u64 << (distance % 64) as u32;
        if self.seen[word] & mask != 0 {
            return false;
        }
        self.mark(distance);
        true
    }

    /// Record a reliable input sequence number in the same loss window. The
    /// pointer and reliable input lanes share one monotonic source sequence.
    pub fn observe(&mut self, seq: u64) {
        if !self.initialized {
            self.initialized = true;
            self.highest = seq;
            self.seen = [1, 0, 0, 0];
            self.span = 1;
            return;
        }
        if seq > self.highest {
            self.advance(seq);
            return;
        }
        self.mark(self.highest - seq);
    }

    /// Missing-sequence ratio over the sliding window, with reordered packets
    /// inside the window counted as received once they arrive.
    pub fn loss_hint(&self) -> f64 {
        if !self.initialized || self.span == 0 {
            return 0.0;
        }
        let full = (self.span / 64) as usize;
        let remainder = self.span % 64;
        let mut received = self.seen[..full]
            .iter()
            .map(|word| word.count_ones())
            .sum::<u32>();
        if remainder > 0 {
            let mask = (1u64 << remainder) - 1;
            received += (self.seen[full] & mask).count_ones();
        }
        1.0 - f64::from(received) / f64::from(self.span)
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
    fn cached_cipher_seals_into_scratch_without_changing_wire_format() {
        let key = [9u8; 32];
        let cipher = PacketCipher::new(&key);
        let packet = packet();
        let mut buffer = [0u8; MAX_DATAGRAM];
        let len = cipher
            .seal_into(
                packet.sender,
                packet.target,
                packet.epoch,
                packet.seq,
                &packet.events,
                &mut buffer,
            )
            .expect("seal_into");
        assert_eq!(buffer[..len], seal(&key, &packet).expect("seal"));
        assert_eq!(cipher.open(&buffer[..len]).expect("open"), packet);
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
    fn wheel_events_are_reliable_not_pointer_fast_path() {
        let key = [9u8; 32];
        for code in [6, 7, 8, 11] {
            let mut wheel = packet();
            wheel.events = vec![InputEvent {
                kind: 2,
                code,
                value: 1,
            }];
            assert!(
                seal(&key, &wheel).is_none(),
                "REL code {code} must use the reliable lane"
            );
        }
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
    fn replay_window_accepts_two_hundred_reordered_packets() {
        let mut replay = ReplayWindow::default();
        assert!(replay.accept(500));
        for seq in (301..=499).rev() {
            assert!(replay.accept(seq), "reordered seq {seq} must be accepted");
        }
        for seq in 301..=500 {
            assert!(!replay.accept(seq), "duplicate seq {seq} must be rejected");
        }
        assert_eq!(replay.highest, 500);
    }

    #[test]
    fn replay_window_reports_gap_loss_and_recovers_after_reordering() {
        let mut replay = ReplayWindow::default();
        assert!(replay.accept(10));
        assert_eq!(replay.loss_hint(), 0.0);
        assert!(replay.accept(13));
        let lossy = replay.loss_hint();
        assert!(lossy > 0.0, "missing 11/12 must report loss: {lossy}");
        assert!(replay.accept(12));
        assert!(replay.accept(11));
        assert_eq!(replay.loss_hint(), 0.0, "reordered packets clear the gap");
        replay.observe(15);
        assert!(replay.loss_hint() > 0.0);
        replay.observe(14);
        assert_eq!(replay.loss_hint(), 0.0);
    }

    #[test]
    fn replay_window_boundary_is_256_packets() {
        let mut replay = ReplayWindow::default();
        assert!(replay.accept(300));
        assert!(replay.accept(45), "distance 255 is inside the window");
        assert!(!replay.accept(44), "distance 256 is outside the window");
        assert!(replay.accept(556));
        assert!(!replay.accept(300), "old bit shifted out past 256");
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
