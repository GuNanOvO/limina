//! Localized interface text.
//! Catalogs live in `locales/*.toml`; `build.rs` flattens them into a generated
//! [`Key`] enum and lookup tables compiled into the binary. There is no runtime
//! file dependency and [`t`] does not allocate.

#[cfg(test)]
use std::cell::Cell;
use std::collections::BTreeMap;
#[cfg(not(test))]
use std::sync::atomic::{AtomicU8, Ordering};

use limina_ipc::ReplyCode;
use limina_proto::{NEW_NETWORK_NAME, UNNAMED_DEVICE_NAME};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Zh,
}

impl Lang {
    pub fn from_code(code: &str) -> Self {
        if code.eq_ignore_ascii_case("zh") || code.to_ascii_lowercase().starts_with("zh-") {
            Self::Zh
        } else {
            Self::En
        }
    }
}

#[cfg(not(test))]
static LANGUAGE: AtomicU8 = AtomicU8::new(1);
#[cfg(test)]
thread_local! {
    static LANGUAGE: Cell<u8> = const { Cell::new(0) };
}

pub fn set_lang(lang: Lang) {
    let value = if lang == Lang::Zh { 1 } else { 0 };
    #[cfg(not(test))]
    LANGUAGE.store(value, Ordering::Relaxed);
    #[cfg(test)]
    LANGUAGE.with(|language| language.set(value));
}

pub fn lang() -> Lang {
    #[cfg(not(test))]
    let value = LANGUAGE.load(Ordering::Relaxed);
    #[cfg(test)]
    let value = LANGUAGE.with(Cell::get);
    if value == 1 { Lang::Zh } else { Lang::En }
}

mod generated {
    include!(concat!(env!("OUT_DIR"), "/i18n_generated.rs"));
}

use generated::format as format_lang;
pub use generated::{Key, text};

/// Look up a fixed interface string in the active language without allocating.
pub fn t(key: Key) -> &'static str {
    text(lang(), key)
}

/// Storage sentinels stay stable for migration; the display layer localizes
/// them so a Chinese UI never leaks the English storage string.
pub fn display_device_name(name: &str) -> &str {
    if name == UNNAMED_DEVICE_NAME {
        t(Key::CommonUnnamedDevice)
    } else {
        name
    }
}

pub fn display_network_name(name: &str) -> &str {
    if name == NEW_NETWORK_NAME {
        t(Key::CommonDefaultNetworkName)
    } else {
        name
    }
}

/// Render a template in the active language, replacing named placeholders.
pub fn format(key: Key, args: &[(&str, &str)]) -> String {
    format_lang(lang(), key, args)
}

/// Localized text for a structured daemon error, falling back nowhere: callers
/// keep the English `Reply::message` for protocol users and use this for the UI.
pub fn error_text(code: ReplyCode, params: &BTreeMap<String, String>) -> String {
    let key = match code {
        ReplyCode::CommandTooLarge => Key::ErrorCodeCommandTooLarge,
        ReplyCode::InvalidCommand => Key::ErrorCodeInvalidCommand,
        ReplyCode::VersionMismatch => Key::ErrorCodeVersionMismatch,
        ReplyCode::OutputsRejected => Key::ErrorCodeOutputsRejected,
        ReplyCode::DaemonStopped => Key::ErrorCodeDaemonStopped,
        ReplyCode::InvalidEdgeHint => Key::ErrorCodeInvalidEdgeHint,
        ReplyCode::PairingInvalidAddress => Key::ErrorCodePairingInvalidAddress,
        ReplyCode::PairingListenFailed => Key::ErrorCodePairingListenFailed,
        ReplyCode::PairingAddressFailed => Key::ErrorCodePairingAddressFailed,
        ReplyCode::NetworkSetupFailed => Key::ErrorCodeNetworkSetupFailed,
        ReplyCode::PairingCodeFailed => Key::ErrorCodePairingCodeFailed,
        ReplyCode::PairingCodeInvalid => Key::ErrorCodePairingCodeInvalid,
        ReplyCode::PairingConnectFailed => Key::ErrorCodePairingConnectFailed,
        ReplyCode::PairingConnectTimeout => Key::ErrorCodePairingConnectTimeout,
        ReplyCode::PairingReservedNetwork => Key::ErrorCodePairingReservedNetwork,
        ReplyCode::PeerStoreFailed => Key::ErrorCodePeerStoreFailed,
        ReplyCode::NetworkJoinFailed => Key::ErrorCodeNetworkJoinFailed,
        ReplyCode::PairingFailed => Key::ErrorCodePairingFailed,
        ReplyCode::PairingHandshakeTimeout => Key::ErrorCodePairingHandshakeTimeout,
        ReplyCode::PairingCooldown => Key::ErrorCodePairingCooldown,
        ReplyCode::PairingExpired => Key::ErrorCodePairingExpired,
        ReplyCode::PairingCancelled => Key::ErrorCodePairingCancelled,
        ReplyCode::NotImplemented => Key::ErrorCodeNotImplemented,
        ReplyCode::CaptureSuspended => Key::ErrorCodeCaptureSuspended,
        ReplyCode::EntryEdgeSuppressed => Key::ErrorCodeEntryEdgeSuppressed,
        ReplyCode::FocusNotLocal => Key::ErrorCodeFocusNotLocal,
        ReplyCode::NoPeerOnEdge => Key::ErrorCodeNoPeerOnEdge,
        ReplyCode::EdgePeerDisconnected => Key::ErrorCodeEdgePeerDisconnected,
        ReplyCode::NetworkNotActive => Key::ErrorCodeNetworkNotActive,
        ReplyCode::NoActiveNetwork => Key::ErrorCodeNoActiveNetwork,
        ReplyCode::TopologyMembersMismatch => Key::ErrorCodeTopologyMembersMismatch,
        ReplyCode::TopologyRejected => Key::ErrorCodeTopologyRejected,
        ReplyCode::InvalidSettings => Key::ErrorCodeInvalidSettings,
        ReplyCode::SettingsRejected => Key::ErrorCodeSettingsRejected,
        ReplyCode::EdgeSuppressed => Key::ErrorCodeEdgeSuppressed,
        ReplyCode::EdgeDeadzone => Key::ErrorCodeEdgeDeadzone,
        ReplyCode::EdgeDwellCancelled => Key::ErrorCodeEdgeDwellCancelled,
    };
    let args: Vec<(&str, &str)> = params
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    format_lang(lang(), key, &args)
}

/// Replace `{name}` placeholders in one pass, leaving unknown names intact.
fn replace_named(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let name = &after[..close];
        if let Some((_, value)) = args.iter().find(|(candidate, _)| *candidate == name) {
            out.push_str(value);
        } else {
            out.push('{');
            out.push_str(name);
            out.push('}');
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::Path;

    use super::*;

    fn parse_locale(text: &str) -> BTreeMap<String, String> {
        let value: toml::Value = toml::from_str(text).expect("locale TOML");
        let mut flat = BTreeMap::new();
        flatten("", &value, &mut flat);
        flat
    }

    fn flatten(prefix: &str, value: &toml::Value, out: &mut BTreeMap<String, String>) {
        match value {
            toml::Value::Table(table) => {
                for (name, child) in table {
                    let key = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}.{name}")
                    };
                    flatten(&key, child, out);
                }
            }
            toml::Value::String(text) => {
                out.insert(prefix.to_owned(), text.clone());
            }
            _ => panic!("locale key `{prefix}` must be a string"),
        }
    }

    fn placeholders(text: &str) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            let Some(close) = after.find('}') else {
                break;
            };
            names.insert(after[..close].to_owned());
            rest = &after[close + 1..];
        }
        names
    }

    fn compare_locales(
        en: &BTreeMap<String, String>,
        zh: &BTreeMap<String, String>,
    ) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        for key in en.keys() {
            if !zh.contains_key(key) {
                errors.push(format!("missing in zh-CN: {key}"));
            }
        }
        for key in zh.keys() {
            if !en.contains_key(key) {
                errors.push(format!("extra in zh-CN: {key}"));
            }
        }
        for (key, en_text) in en {
            let Some(zh_text) = zh.get(key) else {
                continue;
            };
            let en_placeholders = placeholders(en_text);
            let zh_placeholders = placeholders(zh_text);
            if en_placeholders != zh_placeholders {
                errors.push(format!(
                    "placeholder mismatch for {key}: en={en_placeholders:?} zh-CN={zh_placeholders:?}"
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    #[test]
    fn shipped_locales_agree_on_keys_and_placeholders() {
        let en = parse_locale(include_str!("../locales/en.toml"));
        let zh = parse_locale(include_str!("../locales/zh-CN.toml"));
        assert!(
            compare_locales(&en, &zh).is_ok(),
            "{:?}",
            compare_locales(&en, &zh)
        );
        assert_eq!(en.len(), Key::ALL.len());
        for &key in Key::ALL {
            assert!(
                !text(Lang::En, key).is_empty(),
                "empty English text for {key:?}"
            );
            assert!(
                !text(Lang::Zh, key).is_empty(),
                "empty Chinese text for {key:?}"
            );
        }
    }

    fn key_references() -> BTreeSet<String> {
        fn walk(dir: &Path, out: &mut BTreeSet<String>) {
            for entry in fs::read_dir(dir).expect("read src directory") {
                let path = entry.expect("read src entry").path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    let text = fs::read_to_string(&path).expect("read source file");
                    let mut rest = text.as_str();
                    while let Some(offset) = rest.find("Key::") {
                        rest = &rest[offset + "Key::".len()..];
                        let end = rest
                            .find(|character: char| {
                                !character.is_ascii_alphanumeric() && character != '_'
                            })
                            .unwrap_or(rest.len());
                        if end > 0 {
                            out.insert(rest[..end].to_owned());
                        }
                    }
                }
            }
        }

        let mut references = BTreeSet::new();
        walk(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut references,
        );
        references
    }

    #[test]
    fn every_generated_key_is_referenced_by_source() {
        let references = key_references();
        let dead: Vec<String> = Key::ALL
            .iter()
            .map(|key| format!("{key:?}"))
            .filter(|name| !references.contains(name))
            .collect();
        assert!(
            dead.is_empty(),
            "locale keys generated but never referenced with `Key::` in src: {dead:?}"
        );
    }

    #[test]
    fn locale_comparison_rejects_deliberate_mismatches() {
        let en = BTreeMap::from([
            ("greeting.hello".to_owned(), "Hello {name}".to_owned()),
            ("greeting.bye".to_owned(), "Bye".to_owned()),
        ]);
        let zh = BTreeMap::from([
            ("greeting.hello".to_owned(), "你好 {other}".to_owned()),
            ("greeting.extra".to_owned(), "额外".to_owned()),
        ]);
        let errors = compare_locales(&en, &zh).expect_err("mismatch must be rejected");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("missing in zh-CN"))
        );
        assert!(errors.iter().any(|error| error.contains("extra in zh-CN")));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("placeholder mismatch for greeting.hello"))
        );
    }

    #[test]
    fn storage_sentinels_are_localized_for_display() {
        set_lang(Lang::Zh);
        assert_eq!(display_device_name("Unnamed device"), "未命名设备");
        assert_eq!(display_network_name("New network"), "未命名网络");
        set_lang(Lang::En);
        assert_eq!(display_device_name("Studio"), "Studio");
        assert_eq!(display_network_name("Home"), "Home");
    }

    #[test]
    fn error_text_interpolates_params() {
        set_lang(Lang::En);
        let params = BTreeMap::from([("address".to_owned(), "peer.example:29382".to_owned())]);
        assert_eq!(
            error_text(ReplyCode::PairingConnectTimeout, &params),
            "Connecting to peer.example:29382 timed out. Make sure the device is online and try again."
        );
    }

    #[test]
    fn format_replaces_named_placeholders() {
        let rendered = format_lang(Lang::En, Key::CommonMembers, &[("count", "2")]);
        assert_eq!(rendered, "2 members");
        let address = format_lang(
            Lang::En,
            Key::PairingListeningOn,
            &[("address", "peer.example:29382")],
        );
        assert_eq!(address, "Waiting at peer.example:29382");
    }
}
