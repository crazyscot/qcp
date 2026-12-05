//! Path-related

use bstr::ByteSlice;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

pub(crate) fn basename_of(path: &str) -> anyhow::Result<String> {
    let path = Path::new(path);
    let Some(filename) = path.file_name() else {
        anyhow::bail!("Source path \"{}\" must contain a filename", path.display());
    };
    let filename = filename.to_string_lossy();
    anyhow::ensure!(
        !filename.is_empty(),
        "Source path \"{}\" must contain a filename",
        path.display()
    );
    Ok(filename.to_string())
}

pub(crate) fn join_local(base: &str, leaf: &str) -> String {
    if base.is_empty() {
        return leaf.to_string();
    }
    PathBuf::from(base).join(leaf).to_string_lossy().to_string()
}

/// Join a remote path using forward slashes, independent of the client's OS.
///
/// This avoids emitting `\` on Windows clients when the remote host is Unix-like.
pub(crate) fn join_remote(base: &str, leaf: &str) -> String {
    if base.is_empty() {
        return leaf.to_string();
    }
    if base.ends_with('/') {
        format!("{base}{leaf}")
    } else {
        format!("{base}/{leaf}")
    }
}

pub(crate) fn add_pathsep_if_needed(path: &mut String, local: bool) {
    let sep = if local { MAIN_SEPARATOR } else { '/' };
    if !path.is_empty() && !path.ends_with(sep) {
        path.push(sep);
    }
}

#[derive(thiserror::Error, Debug)]
pub(crate) enum Error {
    #[error("invalid path component: {reason}:  {component}")]
    InvalidComponent { reason: String, component: String },
    #[error("invalid path: {reason}:  {path}")]
    InvalidPath { reason: String, path: String },
}

/// Security check paths received from the remote.
///
/// This function should ensure that the path does not contain any disallowed characters or patterns
/// that could lead to security vulnerabilities, such as directory traversal attacks.
///
/// This is the logic required to fix GHSA-4fm8-w3px-6v45 fix (similar to CVE-2019-6111)
pub(crate) fn check_untrusted_path<T: AsRef<Path>>(
    path: T,
    allow_abs_path: bool,
) -> Result<(), Error> {
    for comp in path.as_ref().components() {
        match comp {
            Component::Normal(comp) => {
                let raw = comp.as_encoded_bytes();
                check_forbidden_chars(raw).map_err(|reason| Error::InvalidComponent {
                    reason,
                    component: comp.to_string_lossy().to_string(),
                })?;
                // Reject Windows reserved device names
                if is_windows_reserved_device_name(raw) && cfg!(windows) {
                    return Err(Error::InvalidComponent {
                        reason: String::from("Windows reserved device name not allowed"),
                        component: comp.to_string_lossy().to_string(),
                    });
                }
            }
            Component::RootDir => {
                if !allow_abs_path {
                    return Err(Error::InvalidPath {
                        reason: String::from("Absolute paths are not allowed in this context"),
                        path: path.as_ref().to_string_lossy().to_string(),
                    });
                }
            }
            // Reject `/`, `.`, `..`, and Windows prefixes
            // Note that `.` is only matched at the top of the path, not in the middle of a component sequence. This is OK.
            // Note that Windows prefixes are only matched if `cfg(windows)`.
            _ => {
                return Err(Error::InvalidComponent {
                    reason: String::from("Disallowed component"),
                    component: comp.as_os_str().to_string_lossy().to_string(),
                });
            }
        }
    }
    Ok(())
}

fn check_forbidden_chars(raw: &[u8]) -> Result<(), String> {
    // Always disallow ASCII 0
    if raw.contains(&0) {
        return Err(String::from("ASCII NUL not allowed"));
    }
    if cfg!(windows) && contains_windows_forbidden_chars(raw) {
        return Err(String::from("forbidden character detected"));
    }
    // TODO: Should we sanitise quietly? offer a power option to allow raw POSIX names?
    if cfg!(target_os = "macos") && raw.contains(&b':') {
        return Err(String::from("colon not allowed on macOS"));
    }

    Ok(())
}

fn contains_windows_forbidden_chars(raw: &[u8]) -> bool {
    raw.iter().any(|&c| {
        matches!(
            c,
            // Note: Forward and backward slashes '/' and '\' are not included here because they are handled separately in path parsing.
            b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*' | 0..=31
        )
    })
}

fn is_windows_reserved_device_name(filename: &[u8]) -> bool {
    // Strip extension (everything from the first dot onward) and trailing spaces
    let stem = filename
        .split_str(b".")
        .next()
        .unwrap_or(b"")
        .trim_end_with(|c| c == ' ');

    match stem.len() {
        3 => {
            stem.eq_ignore_ascii_case(b"CON")
                || stem.eq_ignore_ascii_case(b"PRN")
                || stem.eq_ignore_ascii_case(b"AUX")
                || stem.eq_ignore_ascii_case(b"NUL")
        }
        // 4 bytes for ASCII digits (e.g. COM1)
        // 5 bytes for UTF-8 superscripts ¹ (C2 B9), ² (C2 B2), ³ (C2 B3)
        4 | 5 => {
            let (prefix, suffix) = stem.split_at(3);
            let is_port =
                prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT");

            let is_valid_num = matches!(
                suffix,
                b"1" | b"2"
                    | b"3"
                    | b"4"
                    | b"5"
                    | b"6"
                    | b"7"
                    | b"8"
                    | b"9"
                    | b"\xC2\xB9" // ¹
                    | b"\xC2\xB2" // ²
                    | b"\xC2\xB3" // ³
            );

            is_port && is_valid_num
        }
        _ => false,
    }
}
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use crate::util::path::contains_windows_forbidden_chars;

    use super::{Error, check_untrusted_path, is_windows_reserved_device_name};

    #[test]
    fn test_check_remote_path() {
        assert!(check_untrusted_path("valid/path", false).is_ok());
    }
    #[test]
    fn test_leading_dot_invalid() {
        assert!(matches!(
            check_untrusted_path("./a/b/./c", false),
            Err(Error::InvalidComponent { .. })
        ));
    }
    #[test]
    fn test_dotdot_invalid() {
        assert!(matches!(
            check_untrusted_path("a/b/../c", false),
            Err(Error::InvalidComponent { .. })
        ));
    }
    #[test]
    fn test_root_invalid() {
        assert!(matches!(
            check_untrusted_path("/a/b/c", false),
            Err(Error::InvalidPath { .. })
        ));
        assert!(matches!(check_untrusted_path("/a/b/c", true), Ok(())));
    }
    #[test]
    #[cfg(windows)]
    fn test_drive_prefix_invalid() {
        let t = check_untrusted_path("C:/a/b/c", false);
        println!("{t:?}");

        assert!(matches!(
            check_untrusted_path("C:\\a/b/c", false),
            Err(Error::InvalidComponent { .. })
        ));
    }

    fn all_special_files() -> &'static [&'static str] {
        &[
            "CON", "PRN", "AUX", "NUL",
            // superscripts?! you learn something new every day.
            "COM¹", "COM²", "COM³", "LPT¹", "LPT²", "LPT³", "COM1", "COM2", "COM3", "COM4", "COM5",
            "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7",
            "LPT8", "LPT9",
        ]
    }

    #[test]
    fn test_special_files_invalid() {
        for path in all_special_files() {
            for suffix in &["", ".txt", ".xyz", " "] {
                let test = format!("{path}{suffix}");
                assert!(is_windows_reserved_device_name(test.as_bytes()));
                #[cfg(windows)]
                assert!(matches!(
                    check_untrusted_path(&test, false),
                    Err(Error::InvalidComponent { .. })
                ));
            }
        }
    }

    #[test]
    fn test_check_evil_characters() {
        for evil in &["<", ">", ":", "\"", "|", "?", "*"] {
            let test = format!("valid{evil}path");
            println!("Test case: {test}");
            assert!(contains_windows_forbidden_chars(test.as_bytes()));
            #[cfg(windows)]
            assert!(matches!(
                check_untrusted_path(&test, false),
                Err(Error::InvalidComponent { .. })
            ));
        }
    }
}
