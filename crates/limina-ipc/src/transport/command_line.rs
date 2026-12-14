//! Win32 command-line quoting.
//! `CreateProcessAsUserW` takes one command-line string; the child's CRT or
//! `CommandLineToArgvW` splits it again. Arguments containing spaces, tabs,
//! quotes, or trailing backslashes must be quoted and escaped exactly like
//! the C runtime does, otherwise a helper path under `C:\Program Files\...`
//! arrives split in half. This module works on UTF-16 code units, so it is
//! shared by the Windows transport and host tests.

const BACKSLASH: u16 = b'\\' as u16;
const QUOTE: u16 = b'"' as u16;
const SPACE: u16 = b' ' as u16;
const TAB: u16 = b'\t' as u16;

/// Append `arg` to `command` using the quoting rules `CommandLineToArgvW`
/// and the MSVC runtime invert. The caller inserts the separating spaces.
pub(super) fn append_arg(command: &mut Vec<u16>, arg: &[u16]) {
    let needs_quotes = arg.is_empty()
        || arg
            .iter()
            .any(|&unit| unit == SPACE || unit == TAB || unit == QUOTE);
    if !needs_quotes {
        command.extend_from_slice(arg);
        return;
    }
    command.push(QUOTE);
    let mut backslashes = 0usize;
    for &unit in arg {
        match unit {
            BACKSLASH => backslashes += 1,
            QUOTE => {
                // A quote is escaped by an odd number of backslashes; the
                // preceding literal backslashes are doubled.
                command.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
                command.push(QUOTE);
                backslashes = 0;
            }
            _ => {
                command.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                command.push(unit);
                backslashes = 0;
            }
        }
    }
    // Backslashes immediately before the closing quote must not escape it.
    command.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    command.push(QUOTE);
}

/// Quote one argument in isolation.
#[cfg(test)]
pub(super) fn quote(arg: &str) -> String {
    let units: Vec<u16> = arg.encode_utf16().collect();
    let mut command = Vec::new();
    append_arg(&mut command, &units);
    String::from_utf16(&command).expect("quoted argument stays valid UTF-16")
}

#[cfg(test)]
mod tests {
    use super::{append_arg, quote};

    #[test]
    fn plain_arguments_are_left_alone() {
        assert_eq!(quote("--pipe"), "--pipe");
        assert_eq!(
            quote(r"\\.\pipe\limina-helper-1"),
            r"\\.\pipe\limina-helper-1"
        );
        assert_eq!(quote(r"a\\b"), r"a\\b");
    }

    #[test]
    fn spaces_and_tabs_force_quotes() {
        assert_eq!(
            quote(r"C:\Program Files\Limina\limina-helper.exe"),
            r#""C:\Program Files\Limina\limina-helper.exe""#
        );
        assert_eq!(quote("a\tb"), "\"a\tb\"");
        assert_eq!(quote(""), "\"\"");
    }

    #[test]
    fn embedded_quotes_are_escaped() {
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
        // One literal backslash before the quote becomes three.
        assert_eq!(quote("a\\\"b"), r#""a\\\"b""#);
    }

    #[test]
    fn trailing_backslashes_are_doubled_inside_quotes() {
        assert_eq!(quote(r"C:\temp with space\"), r#""C:\temp with space\\""#);
        // A trailing backslash alone does not require quoting.
        assert_eq!(quote("noseparator\\"), "noseparator\\");
    }

    #[test]
    fn command_joins_arguments_with_single_spaces() {
        let mut command = Vec::new();
        let args: Vec<Vec<u16>> = [
            r"C:\Program Files\Limina\limina-helper.exe",
            "--pipe",
            r"\\.\pipe\limina-helper-1",
        ]
        .iter()
        .map(|arg| arg.encode_utf16().collect())
        .collect();
        for (index, arg) in args.iter().enumerate() {
            if index > 0 {
                command.push(u16::from(b' '));
            }
            append_arg(&mut command, arg);
        }
        assert_eq!(
            String::from_utf16(&command).expect("valid UTF-16"),
            r#""C:\Program Files\Limina\limina-helper.exe" --pipe \\.\pipe\limina-helper-1"#
        );
    }
}
