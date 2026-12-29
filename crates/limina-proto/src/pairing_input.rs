//! Forgiving normalization for pairing codes, addresses, and peer ids pasted
//! from chat or terminal output.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use core::fmt;

use crate::{PeerId, parse_peer_id_hex};

const FULLWIDTH_DIGIT_ZERO: u32 = 0xFF10;
const ADDRESS_PREFIXES: [&str; 3] = ["limina://", "http://", "https://"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressNormalizeError {
    Empty,
    MissingHost,
    MissingClosingBracket,
    InvalidPort,
    InvalidAddress,
}

impl fmt::Display for AddressNormalizeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Empty => "pairing address must not be empty",
            Self::MissingHost => "pairing address must include a host",
            Self::MissingClosingBracket => "pairing address is missing a closing ']'",
            Self::InvalidPort => "pairing address port must be a number between 1 and 65535",
            Self::InvalidAddress => "pairing address is invalid",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for AddressNormalizeError {}

/// Normalize a pasted pairing code to exactly eight ASCII digits.
///
/// Full-width digits are mapped to ASCII; whitespace and common separators
/// (`-`, `_`, `:`, `·`, `/`) are ignored. Any other character rejects the
/// input.
pub fn normalize_pairing_code(raw: &str) -> Option<String> {
    let mut digits = String::with_capacity(8);
    for ch in raw.chars() {
        if ch.is_whitespace() || matches!(ch, '-' | '_' | ':' | '\u{00B7}' | '/') {
            continue;
        }
        let digit = ascii_digit(ch)?;
        if digits.len() == 8 {
            return None;
        }
        digits.push(digit);
    }
    (digits.len() == 8).then_some(digits)
}

/// Normalize a pasted pairing address and fill in `default_port` when absent.
pub fn normalize_pairing_address(
    raw: &str,
    default_port: u16,
) -> Result<String, AddressNormalizeError> {
    if default_port == 0 {
        return Err(AddressNormalizeError::InvalidPort);
    }
    let trimmed = raw.trim();
    let without_prefix = strip_address_prefix(trimmed).trim();
    let mapped = map_width_symbols(without_prefix);
    let address = mapped.trim().trim_end_matches('/');
    if address.is_empty() {
        return Err(AddressNormalizeError::Empty);
    }
    if let Some(rest) = address.strip_prefix('[') {
        return normalize_bracketed(rest, default_port);
    }
    match address.matches(':').count() {
        0 => {
            validate_host(address)?;
            Ok(format!("{address}:{default_port}"))
        }
        1 => {
            let Some((host, port_text)) = address.split_once(':') else {
                return Err(AddressNormalizeError::InvalidAddress);
            };
            validate_host(host)?;
            let port = parse_port(port_text)?;
            Ok(format!("{host}:{port}"))
        }
        _ => {
            validate_host(address)?;
            Ok(format!("[{address}]:{default_port}"))
        }
    }
}

/// Normalize a peer id that may contain whitespace, `-`, or `:` separators
/// and uppercase hex.
pub fn normalize_peer_id_input(raw: &str) -> Option<PeerId> {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_whitespace() || matches!(ch, '-' | ':') {
            continue;
        }
        if !ch.is_ascii() {
            return None;
        }
        cleaned.push(ch.to_ascii_lowercase());
    }
    parse_peer_id_hex(&cleaned)
}

fn ascii_digit(ch: char) -> Option<char> {
    let value = ch as u32;
    let digit = if (0xFF10..=0xFF19).contains(&value) {
        value - FULLWIDTH_DIGIT_ZERO
    } else if ch.is_ascii_digit() {
        value - u32::from(b'0')
    } else {
        return None;
    };
    char::from_digit(digit, 10)
}

fn strip_address_prefix(raw: &str) -> &str {
    for prefix in ADDRESS_PREFIXES {
        let Some(head) = raw.get(..prefix.len()) else {
            continue;
        };
        if head.eq_ignore_ascii_case(prefix)
            && let Some(rest) = raw.get(prefix.len()..)
        {
            return rest;
        }
    }
    raw
}

fn map_width_symbols(raw: &str) -> String {
    let mut mapped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        mapped.push(match ch {
            '\u{FF1A}' => ':',
            '\u{FF0E}' => '.',
            '\u{FF3B}' => '[',
            '\u{FF3D}' => ']',
            other => other,
        });
    }
    mapped
}

fn normalize_bracketed(rest: &str, default_port: u16) -> Result<String, AddressNormalizeError> {
    let Some((host, after)) = rest.split_once(']') else {
        return Err(AddressNormalizeError::MissingClosingBracket);
    };
    validate_host(host)?;
    if after.is_empty() {
        return Ok(format!("[{host}]:{default_port}"));
    }
    let Some(port_text) = after.strip_prefix(':') else {
        return Err(AddressNormalizeError::InvalidAddress);
    };
    let port = parse_port(port_text)?;
    Ok(format!("[{host}]:{port}"))
}

fn validate_host(host: &str) -> Result<(), AddressNormalizeError> {
    if host.is_empty() {
        return Err(AddressNormalizeError::MissingHost);
    }
    if host
        .chars()
        .any(|ch| ch.is_whitespace() || matches!(ch, '[' | ']' | '/'))
    {
        return Err(AddressNormalizeError::InvalidAddress);
    }
    Ok(())
}

fn parse_port(text: &str) -> Result<u16, AddressNormalizeError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(AddressNormalizeError::InvalidPort);
    }
    let port = text
        .parse::<u16>()
        .map_err(|_| AddressNormalizeError::InvalidPort)?;
    if port == 0 {
        return Err(AddressNormalizeError::InvalidPort);
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_codes_accept_delimiters_fullwidth_digits_and_reject_other_input() {
        assert_eq!(
            normalize_pairing_code("12345678").as_deref(),
            Some("12345678")
        );
        for raw in [
            " 1234 5678 ",
            "1234-5678",
            "1234_5678",
            "1234:5678",
            "1234·5678",
            "1234/5678",
            "１２３４　５６７８",
            "１ ２３-４５６７８",
        ] {
            assert_eq!(
                normalize_pairing_code(raw).as_deref(),
                Some("12345678"),
                "raw: {raw:?}"
            );
        }
        for raw in [
            "",
            "1234567",
            "123456789",
            "1234567a",
            "123456７",
            "12中345678",
            "1234 5678（备注）",
        ] {
            assert_eq!(normalize_pairing_code(raw), None, "raw: {raw:?}");
        }
    }

    #[test]
    fn pairing_addresses_normalize_hosts_prefixes_fullwidth_and_ipv6() {
        for (raw, expected) in [
            ("192.0.2.10", "192.0.2.10:29382"),
            ("desk.example", "desk.example:29382"),
            ("192.0.2.10:7420", "192.0.2.10:7420"),
            ("  Limina://192.0.2.10:7420/ ", "192.0.2.10:7420"),
            ("HTTPS://desk.example/", "desk.example:29382"),
            ("http://desk.example:7420", "desk.example:7420"),
            ("192．0．2．10：7420", "192.0.2.10:7420"),
            ("［2001:db8::1］", "[2001:db8::1]:29382"),
            ("［2001:db8::1］：7420", "[2001:db8::1]:7420"),
            ("2001:db8::1", "[2001:db8::1]:29382"),
            ("[2001:db8::1]", "[2001:db8::1]:29382"),
            ("[2001:db8::1]:7420", "[2001:db8::1]:7420"),
            ("desk.example:1", "desk.example:1"),
            ("desk.example:65535", "desk.example:65535"),
        ] {
            assert_eq!(
                normalize_pairing_address(raw, 29382),
                Ok(expected.to_owned()),
                "raw: {raw:?}"
            );
        }
        assert_eq!(
            normalize_pairing_address("desk.example", 8080),
            Ok("desk.example:8080".to_owned())
        );
    }

    #[test]
    fn pairing_addresses_reject_invalid_hosts_brackets_and_ports() {
        for raw in ["", "   ", "limina://", "http:///"] {
            assert_eq!(
                normalize_pairing_address(raw, 29382),
                Err(AddressNormalizeError::Empty),
                "raw: {raw:?}"
            );
        }
        for raw in [":29382", "[]", "[]:29382"] {
            assert_eq!(
                normalize_pairing_address(raw, 29382),
                Err(AddressNormalizeError::MissingHost),
                "raw: {raw:?}"
            );
        }
        for raw in ["[::1", "［::1"] {
            assert_eq!(
                normalize_pairing_address(raw, 29382),
                Err(AddressNormalizeError::MissingClosingBracket),
                "raw: {raw:?}"
            );
        }
        for raw in [
            "192.0.2.10:0",
            "192.0.2.10:65536",
            "192.0.2.10:70000",
            "192.0.2.10:abc",
            "192.0.2.10:",
            "[::1]:0",
            "[::1]:70000",
            "desk.example:99999999999999999999",
            "中：文",
        ] {
            assert_eq!(
                normalize_pairing_address(raw, 29382),
                Err(AddressNormalizeError::InvalidPort),
                "raw: {raw:?}"
            );
        }
        for raw in ["[::1]extra", "[::1]：", "host name", "host/path"] {
            let error = normalize_pairing_address(raw, 29382);
            assert!(error.is_err(), "raw: {raw:?}");
        }
        assert_eq!(
            normalize_pairing_address("desk.example", 0),
            Err(AddressNormalizeError::InvalidPort)
        );
    }

    #[test]
    fn peer_ids_accept_separators_and_reject_invalid_or_multibyte_input() {
        assert_eq!(
            normalize_peer_id_input("ABAB-ABAB-ABAB-ABAB-ABAB-ABAB-ABAB-ABAB"),
            Some(PeerId([0xab; 16]))
        );
        assert_eq!(
            normalize_peer_id_input(" ABAB:ABAB ABAB-ABAB\nABAB ABAB ABAB ABAB "),
            Some(PeerId([0xab; 16]))
        );
        assert_eq!(
            normalize_peer_id_input("000102030405060708090a0b0c0d0e0f"),
            Some(PeerId([
                0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15
            ]))
        );
        for raw in [
            "",
            "abab",
            "abab-abab-abab-abab-abab-abab-abab-aba",
            "abab-abab-abab-abab-abab-abab-abab-abag",
            "中文字符abcdef0123456789中文字符",
        ] {
            assert_eq!(normalize_peer_id_input(raw), None, "raw: {raw:?}");
        }
        assert_eq!(
            AddressNormalizeError::Empty.to_string(),
            "pairing address must not be empty"
        );
    }
}
