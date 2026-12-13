//! Conversion between local Windows filesystem paths and `file://` URIs.

use std::path::{Component, Path, PathBuf};

use crate::error::{LspError, Result};

/// Convert an absolute (or relative, made absolute) path into a `file://` URI.
pub fn path_to_uri(path: &Path) -> Result<String> {
    let raw_in = path.to_string_lossy();
    let raw_bytes = raw_in.as_bytes();
    let looks_like_win_abs = raw_in.starts_with(r"\\")
        || (raw_bytes.len() >= 3
            && raw_bytes[0].is_ascii_alphabetic()
            && raw_bytes[1] == b':'
            && matches!(raw_bytes[2], b'\\' | b'/'));
    let abs = if path.is_absolute() || looks_like_win_abs {
        path.to_path_buf()
    } else {
        std::path::absolute(path).map_err(|e| LspError::InvalidPath(format!("{}: {e}", path.display())))?
    };

    // Strip Windows extended-length prefix (`\\?\C:\...` -> `C:\...`).
    let raw = abs.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|rest| format!(r"\\{rest}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_string))
        .unwrap_or_else(|| raw.into_owned());

    // UNC path (`\\server\share\x` -> `file://server/share/x`).
    if let Some(unc) = stripped.strip_prefix(r"\\") {
        let unc = unc.replace('\\', "/");
        let (host, rest) = unc.split_once('/').unwrap_or((&unc, ""));
        if !host.is_empty() {
            return Ok(format!("file://{host}/{}", percent_encode_path(rest)));
        }
    }

    // Windows drive letter path (e.g. `C:\foo\bar` -> `file:///C:/foo/bar`).
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = stripped[2..].replace('\\', "/");
        let encoded = percent_encode_path(&rest);
        return Ok(format!("file:///{drive}:{encoded}"));
    }

    // Unix absolute path (`/foo/bar` -> `file:///foo/bar`).
    let unix = stripped.replace('\\', "/");
    if unix.starts_with('/') {
        let encoded = percent_encode_path(&unix);
        return Ok(format!("file://{encoded}"));
    }

    Err(LspError::InvalidPath(format!(
        "cannot convert '{}' to file:// URI",
        abs.display()
    )))
}

/// Convert a `file://` URI back into a local [`PathBuf`].
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // Compare bytes: slicing the `str` would panic inside a multi-byte character (`ç`).
    let path_part = if rest
        .as_bytes()
        .get(..10)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"localhost/"))
    {
        // The 10 bytes matched ASCII, so byte 10 is a character boundary.
        format!("/{}", &rest[10..])
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        // `file://server/share/x` names a UNC path.
        let (host, path) = rest.split_once('/')?;
        if host.is_empty() {
            return None;
        }
        let path = percent_decode(path)?;
        return Some(PathBuf::from(format!(r"\\{host}\{}", path.replace('/', "\\"))));
    };

    let decoded = percent_decode(&path_part)?;

    // Windows drive URI: `/C:/foo/bar` or `/c:/foo/bar`.
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let rest = &decoded[2..];
        return Some(PathBuf::from(format!("{drive}{}", rest.replace('/', "\\"))));
    }

    Some(PathBuf::from(decoded))
}

/// Lexically collapse `.` and `..` components without resolving symlinks.
pub(crate) fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Normalise a `file://` URI for map lookup (case-insensitive on Windows).
pub fn normalize_uri(uri: &str) -> String {
    if let Some(path) = uri_to_path(uri) {
        return clean_lexical(&path).to_string_lossy().replace('/', "\\").to_lowercase();
    }
    uri.to_string()
}

/// `path` (absolute) spelled as it is on disk: the letter case of every existing
/// component comes from the file system, so `SRC\MAIN.RS` becomes `src\main.rs`.
///
/// rust-analyzer's VFS is case-sensitive: a document opened under another spelling
/// is a detached copy. Junctions, symlinks and `subst` drives are kept (only the case
/// changes); a path that cannot be read is returned unchanged.
pub(crate) fn on_disk_path(path: &Path) -> PathBuf {
    let cleaned = clean_lexical(&strip_verbatim(path));
    // Fast path: `canonicalize` returns the on-disk case; use it when it only differs
    // from `cleaned` in case (no link, `subst` or 8.3 name resolved along the way).
    if let Ok(canon) = std::fs::canonicalize(&cleaned) {
        let canon = strip_verbatim(&canon);
        if canon.to_string_lossy().to_lowercase() == cleaned.to_string_lossy().replace('/', "\\").to_lowercase() {
            return canon;
        }
    }
    let mut out = PathBuf::new();
    for comp in cleaned.components() {
        match comp {
            Component::Normal(name) => {
                let found = std::fs::read_dir(if out.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    &out
                })
                .ok()
                .and_then(|entries| {
                    let want = name.to_string_lossy().to_lowercase();
                    entries
                        .flatten()
                        .map(|e| e.file_name())
                        .find(|n| *n == *name || n.to_string_lossy().to_lowercase() == want)
                });
                out.push(found.as_deref().unwrap_or(name));
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `\\?\C:\x` -> `C:\x`, `\\?\UNC\server\share` -> `\\server\share`.
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escape = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| Some((from_hex(bytes[i + 1])?, from_hex(bytes[i + 2])?)))
            .flatten();
        if let Some((hi, lo)) = escape {
            let b = (hi << 4) | lo;
            if b == 0 {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            // A stray `%` (not followed by two hex digits) is kept literally.
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_drive_uri_round_trip() {
        let uri = path_to_uri(Path::new(r"C:\Users\Eli\my project\main.rs")).unwrap();
        assert_eq!(uri, "file:///C:/Users/Eli/my%20project/main.rs");
        let back = uri_to_path(&uri).unwrap();
        assert_eq!(back, PathBuf::from(r"C:\Users\Eli\my project\main.rs"));
    }

    #[test]
    fn unc_paths_use_the_uri_authority() {
        let uri = path_to_uri(Path::new(r"\\server\share\my dir\a.c")).unwrap();
        assert_eq!(uri, "file://server/share/my%20dir/a.c");
        let extended = path_to_uri(Path::new(r"\\?\UNC\server\share\a.c")).unwrap();
        assert_eq!(extended, "file://server/share/a.c");
        assert_eq!(uri_to_path(&uri).unwrap(), PathBuf::from(r"\\server\share\my dir\a.c"));
    }

    #[test]
    fn stray_percent_is_kept_literally() {
        assert_eq!(
            uri_to_path("file:///C:/u/100%25/50%done.rs").unwrap(),
            PathBuf::from(r"C:\u\100%\50%done.rs")
        );
    }

    #[test]
    fn percent_encoded_colon_decodes_cleanly() {
        let back = uri_to_path("file:///c%3A/dev/hello.c").unwrap();
        assert_eq!(back, PathBuf::from(r"C:\dev\hello.c"));
    }

    #[test]
    fn windows_lowercase_drive_uri_normalizes_to_uppercase() {
        let back = uri_to_path("file:///c:/Users/Eli/rtest/src/main.rs").unwrap();
        assert_eq!(back, PathBuf::from(r"C:\Users\Eli\rtest\src\main.rs"));
        let d_back = uri_to_path("file:///d:/anvil/src/lib.rs").unwrap();
        assert_eq!(d_back, PathBuf::from(r"D:\anvil\src\lib.rs"));
        assert_eq!(
            uri_to_path("file://LOCALHOST/C:/dev/a.rs").unwrap(),
            PathBuf::from(r"C:\dev\a.rs")
        );
        assert_eq!(uri_to_path("file:///C:/dev/a%00.rs"), None);
        let drive_rel = path_to_uri(Path::new("C:foo.rs")).unwrap();
        assert!(drive_rel.starts_with("file:///C:/"), "{drive_rel}");
    }

    #[test]
    fn non_ascii_uris_do_not_panic() {
        // `ç` straddles byte 10, where the `localhost/` check used to slice the string.
        assert_eq!(
            uri_to_path("file:///C:/Proje\u{e7}\u{e3}o"),
            Some(PathBuf::from("C:\\Proje\u{e7}\u{e3}o"))
        );
        assert_eq!(uri_to_path("file://\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}\u{e7}"), None);
        assert_eq!(uri_to_path("file://LOCALHOST/C:/x"), Some(PathBuf::from("C:\\x")));
    }

    #[test]
    fn on_disk_path_restores_the_letter_case() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Src");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Main.rs"), "").unwrap();
        let wrong = PathBuf::from(tmp.path().to_string_lossy().to_uppercase())
            .join("SRC")
            .join("MAIN.RS");
        let fixed = on_disk_path(&wrong);
        assert!(fixed.ends_with(Path::new("Src").join("Main.rs")), "{}", fixed.display());
        assert!(fixed.is_file());
        // A missing tail keeps the caller's spelling.
        let missing = on_disk_path(&tmp.path().join("SRC").join("New.rs"));
        assert!(
            missing.ends_with(Path::new("Src").join("New.rs")),
            "{}",
            missing.display()
        );
    }
}
