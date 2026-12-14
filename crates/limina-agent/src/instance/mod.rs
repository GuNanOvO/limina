//! Single-instance behavior for the tray agent: a second invocation asks the
//! running agent to show its window instead of creating another GL surface.
//!
//! The platform modules own the endpoint type, so no Unix listener or Windows
//! handle leaks into `main`.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{Instance, claim, serve};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{Instance, claim, serve};

#[cfg(not(any(unix, windows)))]
compile_error!("limina-agent single-instance support requires Unix or Windows");

use crate::model::Action;

/// Window a second invocation asks the running agent to reveal. The payload
/// travels as a short ASCII token, so both single-instance backends share it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Show,
    Pair,
    Layout,
    Settings,
    /// A second minimized/autostart launch must not reveal the primary.
    Quiet,
}

impl Request {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Show => "show",
            Self::Pair => "pair",
            Self::Layout => "layout",
            Self::Settings => "settings",
            Self::Quiet => "quiet",
        }
    }

    /// Decode a request; any non-empty unknown token degrades to `Show`.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?.trim();
        if text.is_empty() {
            return None;
        }
        Some(match text {
            "pair" => Self::Pair,
            "layout" => Self::Layout,
            "settings" => Self::Settings,
            "quiet" => Self::Quiet,
            _ => Self::Show,
        })
    }

    pub(crate) fn action(self) -> Option<Action> {
        match self {
            Self::Show => Some(Action::Show),
            Self::Pair => Some(Action::Pair),
            Self::Layout => Some(Action::ShowLayout),
            Self::Settings => Some(Action::ShowSettings),
            Self::Quiet => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Request;
    use crate::model::Action;

    #[test]
    fn request_tokens_round_trip_to_actions() {
        for request in [
            Request::Show,
            Request::Pair,
            Request::Layout,
            Request::Settings,
            Request::Quiet,
        ] {
            assert_eq!(
                Request::from_bytes(request.as_str().as_bytes()),
                Some(request)
            );
            let mut line = request.as_str().as_bytes().to_vec();
            line.push(b'\n');
            assert_eq!(Request::from_bytes(&line), Some(request));
        }
        assert_eq!(Request::from_bytes(b"pair\n"), Some(Request::Pair));
        assert_eq!(Request::from_bytes(b"unknown"), Some(Request::Show));
        assert_eq!(Request::from_bytes(b"  \n"), None);
        assert_eq!(Request::from_bytes(b""), None);
        assert!(matches!(Request::Pair.action(), Some(Action::Pair)));
        assert!(matches!(Request::Layout.action(), Some(Action::ShowLayout)));
        assert!(Request::Quiet.action().is_none());
    }
}
