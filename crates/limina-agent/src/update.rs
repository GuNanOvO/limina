//! Manual release-update check for the About page.
//!
//! Network access is only ever initiated by an explicit user action. The
//! request uses pure-Rust TLS and Mozilla's bundled root list so no OpenSSL C
//! dependency is introduced.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::i18n::{Key, t};

const RELEASE_HOST: &str = "api.github.com";
const RELEASE_PATH: &str = "/repos/GuNanOvO/limina/releases/latest";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum UpdateCheckState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        latest: String,
    },
    Available {
        latest: String,
        url: String,
        notes: String,
    },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UpdateOutcome {
    UpToDate {
        latest: String,
    },
    Available {
        latest: String,
        url: String,
        notes: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateError {
    Timeout,
    Network,
    Server,
    InvalidData,
}

impl UpdateError {
    fn message(self) -> String {
        match self {
            Self::Timeout => t(Key::AboutUpdateTimeout).to_owned(),
            Self::Network => t(Key::AboutUpdateNetwork).to_owned(),
            Self::Server => t(Key::AboutUpdateServer).to_owned(),
            Self::InvalidData => t(Key::AboutUpdateInvalid).to_owned(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ReleaseJson {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreId {
    Numeric(u64),
    Alpha(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<PreId>,
}

fn parse_semver(input: &str) -> Option<SemVer> {
    let text = input.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    let text = text.split('+').next()?;
    let (core, suffix) = match text.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (text, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let mut prerelease = Vec::new();
    if let Some(suffix) = suffix {
        if suffix.is_empty() {
            return None;
        }
        for identifier in suffix.split('.') {
            if identifier.is_empty()
                || !identifier
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
            {
                return None;
            }
            if identifier.chars().all(|ch| ch.is_ascii_digit()) {
                prerelease.push(PreId::Numeric(identifier.parse().ok()?));
            } else {
                prerelease.push(PreId::Alpha(identifier.to_owned()));
            }
        }
    }
    Some(SemVer {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn compare_prerelease(left: &[PreId], right: &[PreId]) -> Ordering {
    for (a, b) in left.iter().zip(right) {
        let ordering = match (a, b) {
            (PreId::Numeric(a), PreId::Numeric(b)) => a.cmp(b),
            (PreId::Numeric(_), PreId::Alpha(_)) => Ordering::Less,
            (PreId::Alpha(_), PreId::Numeric(_)) => Ordering::Greater,
            (PreId::Alpha(a), PreId::Alpha(b)) => a.cmp(b),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn compare_semver(left: &SemVer, right: &SemVer) -> Ordering {
    left.major
        .cmp(&right.major)
        .then(left.minor.cmp(&right.minor))
        .then(left.patch.cmp(&right.patch))
        .then_with(
            || match (left.prerelease.is_empty(), right.prerelease.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => compare_prerelease(&left.prerelease, &right.prerelease),
            },
        )
}

fn is_newer(latest: &str, current: &str) -> Option<bool> {
    let latest = parse_semver(latest)?;
    let current = parse_semver(current)?;
    Some(compare_semver(&latest, &current) == Ordering::Greater)
}

fn parse_release(body: &str, current: &str) -> Result<UpdateOutcome, UpdateError> {
    let release: ReleaseJson = serde_json::from_str(body).map_err(|_| UpdateError::InvalidData)?;
    if release.draft || release.prerelease {
        return Err(UpdateError::InvalidData);
    }
    let latest = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned();
    if !is_newer(&latest, current).unwrap_or(false) {
        if parse_semver(&latest).is_none() {
            return Err(UpdateError::InvalidData);
        }
        return Ok(UpdateOutcome::UpToDate { latest });
    }
    let url = release.html_url.trim().to_owned();
    if url.is_empty() {
        return Err(UpdateError::InvalidData);
    }
    Ok(UpdateOutcome::Available {
        latest,
        url,
        notes: release.body.trim().to_owned(),
    })
}

struct HttpResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, UpdateError> {
    let separator = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or(UpdateError::InvalidData)?;
    let head = std::str::from_utf8(&raw[..separator]).map_err(|_| UpdateError::InvalidData)?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or(UpdateError::InvalidData)?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or(UpdateError::InvalidData)?
        .parse()
        .map_err(|_| UpdateError::InvalidData)?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Ok(HttpResponse {
        status,
        headers,
        body: raw[separator + 4..].to_vec(),
    })
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, UpdateError> {
    let mut decoded = Vec::new();
    let mut rest = body;
    loop {
        let line_end = rest
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or(UpdateError::InvalidData)?;
        let line = std::str::from_utf8(&rest[..line_end]).map_err(|_| UpdateError::InvalidData)?;
        let size_text = line.split(';').next().unwrap_or(line).trim();
        let size = usize::from_str_radix(size_text, 16).map_err(|_| UpdateError::InvalidData)?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size + 2 || &rest[size..size + 2] != b"\r\n" {
            return Err(UpdateError::InvalidData);
        }
        decoded.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    Ok(decoded)
}

async fn fetch_release_json() -> Result<String, UpdateError> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| UpdateError::InvalidData)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = TcpStream::connect((RELEASE_HOST, 443))
        .await
        .map_err(|_| UpdateError::Network)?;
    let server_name =
        ServerName::try_from(RELEASE_HOST.to_owned()).map_err(|_| UpdateError::InvalidData)?;
    let mut tls = TlsConnector::from(Arc::new(config))
        .connect(server_name, stream)
        .await
        .map_err(|_| UpdateError::Network)?;
    let request = format!(
        "GET {RELEASE_PATH} HTTP/1.1\r\nHost: {RELEASE_HOST}\r\nUser-Agent: Limina/{}\r\nAccept: application/vnd.github+json\r\nConnection: close\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    tls.write_all(request.as_bytes())
        .await
        .map_err(|_| UpdateError::Network)?;
    tls.flush().await.map_err(|_| UpdateError::Network)?;
    let mut raw = Vec::new();
    let mut limited = tls.take(MAX_RESPONSE_BYTES);
    limited
        .read_to_end(&mut raw)
        .await
        .map_err(|_| UpdateError::Network)?;
    let response = parse_http_response(&raw)?;
    if response.status != 200 {
        return Err(UpdateError::Server);
    }
    let body = if response
        .headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(&response.body)?
    } else {
        response.body
    };
    String::from_utf8(body).map_err(|_| UpdateError::InvalidData)
}

pub(crate) async fn check_latest_release(current: &str) -> Result<UpdateOutcome, String> {
    let fetch = tokio::time::timeout(REQUEST_TIMEOUT, fetch_release_json());
    let body = match fetch.await {
        Ok(Ok(body)) => body,
        Ok(Err(err)) => return Err(err.message()),
        Err(_) => return Err(UpdateError::Timeout.message()),
    };
    parse_release(&body, current).map_err(UpdateError::message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_compares_release_and_prerelease_versions() {
        assert_eq!(is_newer("v0.5.0", "0.4.0"), Some(true));
        assert_eq!(is_newer("0.4.0", "0.4.0"), Some(false));
        assert_eq!(is_newer("0.4.0-rc.1", "0.4.0"), Some(false));
        assert_eq!(is_newer("0.4.0", "0.4.0-rc.1"), Some(true));
        assert_eq!(is_newer("0.4.0+build.7", "v0.4.0"), Some(false));
        assert_eq!(is_newer("not-a-version", "0.4.0"), None);
        assert_eq!(parse_semver("1.2"), None);
    }

    #[test]
    fn release_json_selects_only_newer_stable_versions() {
        let newer = r#"{"tag_name":"v0.5.0","html_url":"https://github.com/GuNanOvO/limina/releases/tag/v0.5.0","body":"Fixes and improvements"}"#;
        assert_eq!(
            parse_release(newer, "0.4.0").expect("newer release"),
            UpdateOutcome::Available {
                latest: "0.5.0".to_owned(),
                url: "https://github.com/GuNanOvO/limina/releases/tag/v0.5.0".to_owned(),
                notes: "Fixes and improvements".to_owned(),
            }
        );
        let same = r#"{"tag_name":"v0.4.0","html_url":"https://example.invalid/release"}"#;
        assert_eq!(
            parse_release(same, "0.4.0").expect("same release"),
            UpdateOutcome::UpToDate {
                latest: "0.4.0".to_owned()
            }
        );
        let draft =
            r#"{"tag_name":"v0.9.0","html_url":"https://example.invalid/release","draft":true}"#;
        assert!(parse_release(draft, "0.4.0").is_err());
        let prerelease = r#"{"tag_name":"v0.9.0","html_url":"https://example.invalid/release","prerelease":true}"#;
        assert!(parse_release(prerelease, "0.4.0").is_err());
    }

    #[test]
    fn chunked_http_body_is_decoded_and_truncated_bodies_are_rejected() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let response = parse_http_response(raw).expect("HTTP response");
        assert_eq!(response.status, 200);
        assert!(response.headers["transfer-encoding"].contains("chunked"));
        assert_eq!(
            decode_chunked(&response.body).expect("decoded"),
            b"hello world"
        );
        assert!(decode_chunked(b"5\r\nhi\r\n").is_err());
    }
}
