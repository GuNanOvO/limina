use std::collections::HashSet;
use std::fmt;

use limina_proto::is_bidi_control;

pub const MAX_PATH_DEPTH: usize = 64;
pub const MAX_COMPONENT_BYTES: usize = 255;
pub const MAX_PATH_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    Empty,
    Absolute,
    EmptyComponent,
    Dot,
    DotDot,
    Nul,
    Control,
    TooDeep,
    ComponentTooLong,
    TooLong,
    ReservedDevice,
    IllegalChar,
    TrailingDotOrSpace,
}

impl fmt::Display for PathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Empty => "path is empty",
            Self::Absolute => "absolute paths are rejected",
            Self::EmptyComponent => "path has an empty component",
            Self::Dot => "path contains a dot component",
            Self::DotDot => "path contains a parent component",
            Self::Nul => "path contains NUL",
            Self::Control => "path contains a control character",
            Self::TooDeep => "path exceeds the depth limit",
            Self::ComponentTooLong => "path component exceeds 255 bytes",
            Self::TooLong => "path exceeds 4096 bytes",
            Self::ReservedDevice => "path contains a Windows reserved device name",
            Self::IllegalChar => "path contains a Windows-illegal character",
            Self::TrailingDotOrSpace => "path component has a trailing dot or space",
        })
    }
}

/// Validate a slash-separated relative path and return its components. The
/// same rules apply on every platform so a sender cannot smuggle a traversal
/// or a Windows-unsafe name past a Linux receiver.
pub fn validate_components(path: &str) -> Result<Vec<&str>, PathError> {
    if path.is_empty() {
        return Err(PathError::Empty);
    }
    if path.starts_with('/') {
        return Err(PathError::Absolute);
    }
    if path.len() > MAX_PATH_BYTES {
        return Err(PathError::TooLong);
    }
    if path.contains('\0') {
        return Err(PathError::Nul);
    }
    let mut components = Vec::new();
    for component in path.split('/') {
        if component.is_empty() {
            return Err(PathError::EmptyComponent);
        }
        match component {
            "." => return Err(PathError::Dot),
            ".." => return Err(PathError::DotDot),
            _ => {}
        }
        validate_component(component)?;
        components.push(component);
        if components.len() > MAX_PATH_DEPTH {
            return Err(PathError::TooDeep);
        }
    }
    Ok(components)
}

pub fn validate_relative_path(path: &str) -> Result<(), PathError> {
    validate_components(path).map(|_| ())
}

pub fn valid_component(component: &str) -> bool {
    if component.is_empty() || component == "." || component == ".." {
        return false;
    }
    validate_component(component).is_ok()
}

pub fn valid_relative_path(path: &str) -> bool {
    validate_relative_path(path).is_ok()
}

fn validate_component(component: &str) -> Result<(), PathError> {
    if component.len() > MAX_COMPONENT_BYTES {
        return Err(PathError::ComponentTooLong);
    }
    if component
        .chars()
        .any(|character| character.is_control() || is_bidi_control(character))
    {
        return Err(PathError::Control);
    }
    if component.bytes().any(|byte| {
        matches!(
            byte,
            b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*' | b'\\' | b'/'
        )
    }) {
        return Err(PathError::IllegalChar);
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return Err(PathError::TrailingDotOrSpace);
    }
    if is_windows_reserved_device(component) {
        return Err(PathError::ReservedDevice);
    }
    Ok(())
}

/// Windows reserves device names by the stem before the first dot, so `CON`,
/// `CON.txt`, and `CON.tar.gz` are all rejected.
pub fn is_windows_reserved_device(component: &str) -> bool {
    if component.chars().any(is_bidi_control) {
        return true;
    }
    let stem = component.split('.').next().unwrap_or_default().trim_end();
    if stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
        || stem.eq_ignore_ascii_case("CONIN$")
        || stem.eq_ignore_ascii_case("CONOUT$")
        || stem.eq_ignore_ascii_case("CLOCK$")
        || stem.eq_ignore_ascii_case("CONFIG$")
    {
        return true;
    }
    stem.get(..3).is_some_and(|prefix| {
        prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT")
    }) && stem.get(3..).is_some_and(is_reserved_device_suffix)
}

fn is_reserved_device_suffix(suffix: &str) -> bool {
    let mut characters = suffix.chars();
    let Some(character) = characters.next() else {
        return false;
    };
    characters.next().is_none() && matches!(character, '1'..='9' | '¹' | '²' | '³')
}

/// Case-fold collision guard for a batch of relative paths. Comparing the
/// whole folded relative path catches collisions in both directory names and
/// file names while still allowing the same basename in different folders.
#[derive(Debug, Default)]
pub struct CaseFoldGuard {
    seen: HashSet<String>,
}

impl CaseFoldGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `false` when `relative_path` collides with an earlier entry.
    pub fn insert(&mut self, relative_path: &str) -> Result<bool, PathError> {
        validate_relative_path(relative_path)?;
        let folded = fold_path(relative_path);
        Ok(self.seen.insert(folded))
    }
}

fn fold_path(path: &str) -> String {
    let mut folded = String::with_capacity(path.len());
    for component in path.split('/') {
        if !folded.is_empty() {
            folded.push('/');
        }
        for character in component.chars() {
            for lower in character.to_lowercase() {
                folded.push(lower);
            }
        }
    }
    folded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_absolute_control_and_windows_names() {
        let cases = [
            ("", PathError::Empty),
            ("/etc/passwd", PathError::Absolute),
            ("a//b", PathError::EmptyComponent),
            ("a/", PathError::EmptyComponent),
            (".", PathError::Dot),
            ("a/./b", PathError::Dot),
            ("..", PathError::DotDot),
            ("a/../b", PathError::DotDot),
            ("a\0b", PathError::Nul),
            ("a\tb", PathError::Control),
            ("a\u{7f}b", PathError::Control),
            ("evil\u{202E}txt.exe", PathError::Control),
            ("dir/invoice\u{2066}txt.exe", PathError::Control),
            ("dir/\u{200E}name", PathError::Control),
            ("\u{061C}name", PathError::Control),
            ("CON", PathError::ReservedDevice),
            ("con.txt", PathError::ReservedDevice),
            ("CON.tar.gz", PathError::ReservedDevice),
            ("PRN.log", PathError::ReservedDevice),
            ("aux", PathError::ReservedDevice),
            ("nul.bin", PathError::ReservedDevice),
            ("COM1", PathError::ReservedDevice),
            ("com9.txt", PathError::ReservedDevice),
            ("LPT1.log", PathError::ReservedDevice),
            ("CONIN$", PathError::ReservedDevice),
            ("conout$.txt", PathError::ReservedDevice),
            ("CLOCK$", PathError::ReservedDevice),
            ("CONFIG$", PathError::ReservedDevice),
            ("COM¹.txt", PathError::ReservedDevice),
            ("lpt³", PathError::ReservedDevice),
            ("a<b", PathError::IllegalChar),
            ("a>b", PathError::IllegalChar),
            ("a:b", PathError::IllegalChar),
            ("a\"b", PathError::IllegalChar),
            ("a|b", PathError::IllegalChar),
            ("a?b", PathError::IllegalChar),
            ("a*b", PathError::IllegalChar),
            ("a\\b", PathError::IllegalChar),
            ("name.", PathError::TrailingDotOrSpace),
            ("name ", PathError::TrailingDotOrSpace),
            ("dir /file", PathError::TrailingDotOrSpace),
        ];
        for (path, expected) in cases {
            assert_eq!(validate_relative_path(path), Err(expected), "path {path:?}");
        }
        assert!(validate_relative_path("photos/2026/图像 1.png").is_ok());
        assert!(validate_relative_path("COM0.txt").is_ok());
        assert!(validate_relative_path("COM10.txt").is_ok());
        assert!(validate_relative_path("lpt12").is_ok());
        assert!(validate_relative_path("console.txt").is_ok());
        assert!(!valid_component("CON\u{202E}.txt"));
        assert!(!valid_component("\u{202E}CON"));
        assert!(is_windows_reserved_device("CON\u{202E}"));
        assert!(!is_windows_reserved_device("console.txt"));
    }

    #[test]
    fn depth_component_and_total_length_limits_hold() {
        let deep = vec!["a"; MAX_PATH_DEPTH + 1].join("/");
        assert_eq!(validate_relative_path(&deep), Err(PathError::TooDeep));
        let at_limit = vec!["a"; MAX_PATH_DEPTH].join("/");
        assert!(validate_relative_path(&at_limit).is_ok());

        let long_component = "x".repeat(MAX_COMPONENT_BYTES + 1);
        assert_eq!(
            validate_relative_path(&long_component),
            Err(PathError::ComponentTooLong)
        );
        let max_component = "x".repeat(MAX_COMPONENT_BYTES);
        assert!(validate_relative_path(&max_component).is_ok());

        let deep_but_legal = vec!["x".repeat(250); 20].join("/");
        assert!(deep_but_legal.len() > MAX_PATH_BYTES);
        assert_eq!(
            validate_relative_path(&deep_but_legal),
            Err(PathError::TooLong)
        );
    }

    #[test]
    fn case_fold_guard_detects_same_directory_collisions_only() {
        let mut guard = CaseFoldGuard::new();
        assert!(guard.insert("Dir/File.TXT").expect("valid"));
        assert!(!guard.insert("dir/file.txt").expect("valid"));
        assert!(!guard.insert("DIR/FILE.txt").expect("valid"));
        assert!(guard.insert("dir/other.txt").expect("valid"));
        assert!(guard.insert("Other/File.TXT").expect("valid"));
    }

    #[test]
    fn reserved_and_unsafe_paths_are_rejected() {
        for name in [
            "CON",
            "CON.txt",
            "CON.tar.gz",
            "nul.log",
            "COM1",
            "LPT9.dat",
            "prn.",
            "a ",
            "a.",
            "",
            ".",
            "..",
            "bad:name",
            "bad*name",
            "bad?name",
        ] {
            assert!(!valid_component(name), "must reject {name:?}");
        }
        assert!(valid_component("ok-name_1.bin"));
        assert!(valid_relative_path("dir/sub/file.txt"));
        assert!(!valid_relative_path("/abs/path"));
        assert!(!valid_relative_path("dir//file"));
        assert!(!valid_relative_path("dir/../file"));
        let deep = vec!["d"; MAX_PATH_DEPTH.saturating_add(1)].join("/");
        assert!(!valid_relative_path(&deep));
    }
}
