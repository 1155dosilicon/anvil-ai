//! Atomic writes and backups for files outside `ANVIL_HOME`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anvil_core::error::IoContext;

use crate::error::{AgentError, Result};

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Decode a text file strictly: a UTF-8 BOM is stripped (and reported), anything
/// that is not UTF-8 is an error, so a file is never rewritten with U+FFFD.
fn decode(path: &Path, bytes: Vec<u8>) -> Result<(String, bool)> {
    let not_utf8 = |detail| AgentError::NotUtf8 {
        path: path.to_path_buf(),
        detail,
    };
    if bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF") {
        return Err(not_utf8("it is UTF-16 text"));
    }
    let bom = bytes.starts_with(UTF8_BOM);
    let body = if bom { bytes[UTF8_BOM.len()..].to_vec() } else { bytes };
    let text = String::from_utf8(body).map_err(|_| not_utf8("it contains bytes that are not valid UTF-8"))?;
    Ok((text, bom))
}

/// Read a UTF-8 text file; `Ok(None)` if it does not exist. A UTF-8 BOM is stripped.
/// A file that is not UTF-8 is an [`AgentError::NotUtf8`] error.
pub fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => decode(path, bytes).map(|(text, _)| Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).at(path).map_err(Into::into),
    }
}

/// A configuration file's text (BOM stripped, line endings normalized to `\n`)
/// plus the byte-level style to restore when it is written back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigText {
    pub text: String,
    /// The file started with a UTF-8 BOM.
    pub bom: bool,
    /// Most line breaks were `\r\n`.
    pub crlf: bool,
}

impl ConfigText {
    pub fn parse(text: &str, bom: bool) -> Self {
        let crlf_count = text.matches("\r\n").count();
        let lf_only = text.matches('\n').count() - crlf_count;
        Self {
            text: text.replace("\r\n", "\n"),
            bom,
            crlf: crlf_count > lf_only,
        }
    }

    /// `new` (an edit of [`Self::text`]) with the original line endings and BOM.
    pub fn restyle(&self, new: &str) -> String {
        let lf = new.replace("\r\n", "\n");
        let body = if self.crlf { lf.replace('\n', "\r\n") } else { lf };
        if self.bom {
            format!("\u{feff}{body}")
        } else {
            body
        }
    }
}

/// Read a configuration file for editing; `Ok(None)` if it does not exist.
pub fn read_config(path: &Path) -> Result<Option<ConfigText>> {
    match fs::read(path) {
        Ok(bytes) => decode(path, bytes).map(|(text, bom)| Some(ConfigText::parse(&text, bom))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).at(path).map_err(Into::into),
    }
}

/// The file that is actually written for `path`: symlinks (dotfile managers)
/// are followed so the link itself is preserved.
fn write_target(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
        _ => path.to_path_buf(),
    }
}

/// Retries of the final rename (antivirus, indexers and editors briefly lock files).
const PERSIST_RETRIES: u64 = 8;

/// Access denied (5), sharing violation (32) or lock violation (33).
fn is_transient(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Write `contents` to `path` atomically: temp file in the same directory,
/// fsync, then rename over the destination. Readers never see a partial file.
/// A destination that is briefly locked by another process is retried.
pub fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let target = write_target(path);
    let dir = target.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).at(dir)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".anvil-tmp-")
        .tempfile_in(dir)
        .at(dir)?;
    tmp.write_all(contents).at(tmp.path())?;
    tmp.as_file().sync_all().at(tmp.path())?;
    let mut attempt = 0;
    loop {
        match tmp.persist(&target) {
            Ok(_) => return Ok(()),
            Err(e) if attempt < PERSIST_RETRIES && is_transient(&e.error) => {
                attempt += 1;
                tmp = e.file;
                std::thread::sleep(Duration::from_millis(50 * attempt));
            }
            // Dropping `e.file` deletes the temp file.
            Err(e) => return Err(e.error).at(&target).map_err(Into::into),
        }
    }
}

/// `20261127T161230Z` (UTC, filesystem-safe).
pub fn timestamp() -> String {
    anvil_core::state::now_rfc3339().replace(['-', ':'], "")
}

/// Copy `path` to `<backups_dir>/<agent>-<file name>-<timestamp>.bak`
/// (with a numeric suffix if that name is taken). Returns the backup path.
pub fn backup(backups_dir: &Path, agent: &str, path: &Path) -> Result<PathBuf> {
    fs::create_dir_all(backups_dir).at(backups_dir)?;
    let file = path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".into());
    let stem = format!("{agent}-{file}-{}", timestamp());
    let mut dest = backups_dir.join(format!("{stem}.bak"));
    let mut n = 1;
    while dest.exists() {
        dest = backups_dir.join(format!("{stem}-{n}.bak"));
        n += 1;
    }
    fs::copy(path, &dest).at(&dest)?;
    Ok(dest)
}

/// Remove `dir` if it exists and is empty.
pub fn remove_dir_if_empty(dir: &Path) {
    if fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none()) {
        let _ = fs::remove_dir(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec!["config.json"]);
    }

    #[test]
    fn atomic_write_waits_for_a_briefly_locked_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, "old").unwrap();
        // No sharing at all: renaming over the file fails until the handle is closed.
        let locked = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(locked);
        });
        write_atomic(&path, b"new").unwrap();
        release.join().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "no temp file left");
    }

    #[test]
    fn backups_never_collide() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(".claude.json");
        fs::write(&src, "{}").unwrap();
        let backups = dir.path().join("backups");
        let a = backup(&backups, "claude", &src).unwrap();
        let b = backup(&backups, "claude", &src).unwrap();
        assert_ne!(a, b);
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("claude-.claude.json-") && name.ends_with(".bak"),
            "{name}"
        );
        assert_eq!(fs::read_to_string(b).unwrap(), "{}");
    }

    #[test]
    fn bom_is_stripped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        fs::write(&path, "\u{feff}{}").unwrap();
        assert_eq!(read_optional(&path).unwrap().as_deref(), Some("{}"));
        assert_eq!(read_optional(&dir.path().join("missing")).unwrap(), None);
    }

    #[test]
    fn non_utf8_files_are_rejected_not_decoded_lossily() {
        let dir = tempfile::tempdir().unwrap();
        let ansi = dir.path().join("ansi.toml");
        fs::write(&ansi, b"# caf\xE9\n").unwrap();
        let err = read_optional(&ansi).unwrap_err();
        assert!(matches!(err, AgentError::NotUtf8 { .. }), "{err}");
        assert!(
            err.to_string().contains("not UTF-8") && err.to_string().contains("untouched"),
            "{err}"
        );
        let utf16 = dir.path().join("utf16.json");
        fs::write(&utf16, b"\xFF\xFE{\x00}\x00").unwrap();
        assert!(read_config(&utf16).unwrap_err().to_string().contains("UTF-16"));
    }

    #[test]
    fn config_text_keeps_crlf_and_bom() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, b"\xEF\xBB\xBFa = 1\r\nb = 2\r\n").unwrap();
        let cfg = read_config(&path).unwrap().unwrap();
        assert_eq!(cfg.text, "a = 1\nb = 2\n");
        assert!(cfg.bom && cfg.crlf);
        assert_eq!(
            cfg.restyle("a = 1\nb = 2\nc = 3\n"),
            "\u{feff}a = 1\r\nb = 2\r\nc = 3\r\n"
        );

        let lf = ConfigText::parse("x\ny\r\nz\n", false);
        assert!(!lf.crlf, "LF is dominant");
        assert_eq!(lf.restyle("x\r\ny\n"), "x\ny\n");
    }
}
