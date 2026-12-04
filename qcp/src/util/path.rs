//! Path-related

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
    #[error("invalid path: {reason}: {path}")]
    InvalidPath { reason: String, path: String },
    #[error("invalid path component '{0}' in '{1}'")]
    InvalidComponent(String, String),
}

/// Security check paths received from the remote.
///
/// This function should ensure that the path does not contain any disallowed characters or patterns
/// that could lead to security vulnerabilities, such as directory traversal attacks.
///
/// This is the logic required to fix GHSA-4fm8-w3px-6v45 fix (similar to CVE-2019-6111)
pub(crate) fn check_untrusted_path<T: AsRef<Path>>(path: T) -> Result<(), Error> {
    for comp in path.as_ref().components() {
        match comp {
            Component::Normal(comp) => {
                // Reject Windows path separators out of hand, as the wire format mandates `/`
                if comp.as_encoded_bytes().contains(&b'\\') {
                    return Err(Error::InvalidPath {
                        reason: String::from("backslash not allowed"),
                        path: path.as_ref().to_string_lossy().to_string(),
                    });
                }
            }
            // Reject `/`, `.`, `..`, and Windows prefixes
            // Note that `.` is only matched at the top of the path, not in the middle of a component sequence. This is OK.
            // Note that Windows prefixes are only matched on `cfg(windows)`.
            _ => {
                return Err(Error::InvalidComponent(
                    comp.as_os_str().to_string_lossy().to_string(),
                    path.as_ref().to_string_lossy().to_string(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::Error;
    use super::check_untrusted_path;

    #[test]
    fn test_check_remote_path() {
        assert!(check_untrusted_path("valid/path").is_ok());
    }
    #[test]
    fn test_backslash_invalid() {
        assert!(matches!(
            check_untrusted_path("invalid\\path"),
            Err(Error::InvalidPath { .. })
        ));
    }
    #[test]
    fn test_leading_dot_invalid() {
        assert!(matches!(
            check_untrusted_path("./a/b/./c"),
            Err(Error::InvalidComponent { .. })
        ));
    }
    #[test]
    fn test_dotdot_invalid() {
        assert!(matches!(
            check_untrusted_path("a/b/../c"),
            Err(Error::InvalidComponent { .. })
        ));
    }
    #[test]
    fn test_root_invalid() {
        assert!(matches!(
            check_untrusted_path("/a/b/c"),
            Err(Error::InvalidComponent { .. })
        ));
    }
    #[test]
    #[cfg(windows)]
    fn test_drive_prefix_invalid() {
        let t = check_untrusted_path("C:/a/b/c");
        println!("{t:?}");

        assert!(matches!(
            check_remote_path("C:\\a/b/c"),
            Err(Error::InvalidComponent(_, _))
        ));
    }
}
