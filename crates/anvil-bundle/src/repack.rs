//! Stream-repack upstream `.tar.xz`, `.tar.gz`, and `.zip` archives directly
//! into `.tar.zst` without extracting onto the host filesystem.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use anvil_core::archive::{check_symlink_target, sanitize_entry_path};
use anvil_core::hash::sha256_file;
use anvil_core::Platform;
use anvil_env::MANAGED_TOOLS;
use flate2::read::GzDecoder;
use xz2::read::XzDecoder;
use zip::ZipArchive;

use crate::error::{BundleError, Result};
use crate::recipe::UpstreamLayout;

#[derive(Debug)]
pub struct RepackResult {
    pub sha256: String,
    pub size_bytes: u64,
    pub tools: Vec<String>,
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> BundleError + '_ {
    move |source| BundleError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// Stream a list of `(cached_archive_path, layout)` directly into a single `.tar.zst` at `out_path`.
pub fn stream_repack_to_tar_zst(
    inputs: &[(PathBuf, UpstreamLayout)],
    platform: Platform,
    out_path: &Path,
    level: i32,
) -> Result<RepackResult> {
    if let Some(dir) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(dir).map_err(io_err(dir))?;
    }
    let mut tmp_name = out_path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    tmp_name.push(".tmp");
    let tmp_out = out_path.with_file_name(tmp_name);
    let result = repack_into(inputs, platform, &tmp_out, out_path, level);
    if result.is_err() {
        // Never leave a half-written archive behind.
        let _ = fs::remove_file(&tmp_out);
    }
    result
}

fn repack_into(
    inputs: &[(PathBuf, UpstreamLayout)],
    platform: Platform,
    tmp_out: &Path,
    out_path: &Path,
    level: i32,
) -> Result<RepackResult> {
    let tmp_out = tmp_out.to_path_buf();
    let file = File::create(&tmp_out).map_err(io_err(&tmp_out))?;
    let encoder = zstd::stream::write::Encoder::new(BufWriter::with_capacity(1 << 20, file), level.clamp(1, 19))
        .map_err(io_err(&tmp_out))?;
    let mut builder = tar::Builder::new(encoder);
    builder.mode(tar::HeaderMode::Deterministic);

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut found_tools: HashSet<String> = HashSet::new();
    let exe_suffix = platform.exe_suffix();

    for (archive_path, layout) in inputs {
        let name_lower = archive_path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();

        if name_lower.ends_with(".zip") {
            append_zip(
                archive_path,
                *layout,
                &mut builder,
                &mut seen_paths,
                &mut found_tools,
                exe_suffix,
            )?;
        } else if name_lower.ends_with(".tar.xz") || name_lower.ends_with(".txz") {
            let f = File::open(archive_path).map_err(io_err(archive_path))?;
            let dec = XzDecoder::new(BufReader::with_capacity(1 << 20, f));
            append_tar(
                archive_path,
                dec,
                *layout,
                &mut builder,
                &mut seen_paths,
                &mut found_tools,
                exe_suffix,
            )?;
        } else if name_lower.ends_with(".tar.gz") || name_lower.ends_with(".tgz") {
            let f = File::open(archive_path).map_err(io_err(archive_path))?;
            let dec = GzDecoder::new(BufReader::with_capacity(1 << 20, f));
            append_tar(
                archive_path,
                dec,
                *layout,
                &mut builder,
                &mut seen_paths,
                &mut found_tools,
                exe_suffix,
            )?;
        } else {
            return Err(BundleError::InvalidRecipe(format!(
                "unsupported upstream archive format: {}",
                archive_path.display()
            )));
        }
    }

    let encoder = builder.into_inner().map_err(io_err(&tmp_out))?;
    let writer = encoder.finish().map_err(io_err(&tmp_out))?;
    writer
        .into_inner()
        .map_err(|e| io_err(&tmp_out)(e.into_error()))?
        .sync_all()
        .map_err(io_err(&tmp_out))?;

    rename_with_retry(&tmp_out, out_path).map_err(io_err(out_path))?;

    let sha256 = sha256_file(out_path)?;
    let size_bytes = fs::metadata(out_path).map_err(io_err(out_path))?.len();
    let mut tools: Vec<String> = MANAGED_TOOLS
        .iter()
        .filter(|t| found_tools.contains(t.name))
        .map(|t| t.name.to_string())
        .collect();
    tools.sort();

    Ok(RepackResult {
        sha256,
        size_bytes,
        tools,
    })
}

fn append_tar<R: Read, W: io::Write>(
    src_path: &Path,
    reader: R,
    layout: UpstreamLayout,
    builder: &mut tar::Builder<W>,
    seen: &mut HashSet<String>,
    found_tools: &mut HashSet<String>,
    exe_suffix: &str,
) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries().map_err(io_err(src_path))? {
        let mut entry = entry.map_err(io_err(src_path))?;
        let etype = entry.header().entry_type();
        if matches!(
            etype,
            tar::EntryType::XGlobalHeader
                | tar::EntryType::XHeader
                | tar::EntryType::GNULongName
                | tar::EntryType::GNULongLink
        ) {
            continue;
        }
        let raw_path = entry.path().map_err(io_err(src_path))?.into_owned();
        let Some(mapped) = map_entry_path(&raw_path, layout).map_err(|reason| {
            BundleError::InvalidRecipe(format!(
                "{}: unsafe entry '{}': {reason}",
                src_path.display(),
                raw_path.display()
            ))
        })?
        else {
            continue;
        };
        let key = path_key(&mapped);
        if etype == tar::EntryType::Directory {
            if !seen.insert(key) {
                continue;
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(entry.header().mode().unwrap_or(0o755));
            header.set_mtime(entry.header().mtime().unwrap_or(0));
            header.set_cksum();
            builder
                .append_data(&mut header, &mapped, io::empty())
                .map_err(io_err(src_path))?;
            continue;
        }

        if !seen.insert(key) {
            continue;
        }
        record_tool(&mapped, exe_suffix, found_tools);

        match etype {
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(entry.size());
                header.set_mode(entry.header().mode().unwrap_or(0o644));
                header.set_mtime(entry.header().mtime().unwrap_or(0));
                header.set_cksum();
                builder
                    .append_data(&mut header, &mapped, &mut entry)
                    .map_err(io_err(src_path))?;
            }
            tar::EntryType::Symlink => {
                let Some(link) = entry.link_name().map_err(io_err(src_path))?.map(|c| c.into_owned()) else {
                    continue;
                };
                check_symlink_target(&mapped, &link).map_err(|reason| {
                    BundleError::InvalidRecipe(format!(
                        "{}: unsafe symlink '{}' -> '{}': {reason}",
                        src_path.display(),
                        mapped.display(),
                        link.display()
                    ))
                })?;
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_size(0);
                header.set_mode(0o777);
                header.set_mtime(entry.header().mtime().unwrap_or(0));
                builder
                    .append_link(&mut header, &mapped, &link)
                    .map_err(io_err(src_path))?;
            }
            tar::EntryType::Link => {
                let Some(link) = entry.link_name().map_err(io_err(src_path))?.map(|c| c.into_owned()) else {
                    continue;
                };
                let Some(mapped_target) = map_entry_path(&link, layout).map_err(|reason| {
                    BundleError::InvalidRecipe(format!(
                        "{}: unsafe hard link target '{}': {reason}",
                        src_path.display(),
                        link.display()
                    ))
                })?
                else {
                    continue;
                };
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                header.set_mode(entry.header().mode().unwrap_or(0o644));
                header.set_mtime(entry.header().mtime().unwrap_or(0));
                builder
                    .append_link(&mut header, &mapped, &mapped_target)
                    .map_err(io_err(src_path))?;
            }
            tar::EntryType::GNUSparse => {
                // Silently dropping it would ship a bundle with a missing file.
                return Err(BundleError::InvalidRecipe(format!(
                    "{}: sparse entry '{}' is not supported",
                    src_path.display(),
                    raw_path.display()
                )));
            }
            // Devices / FIFOs have no place in a toolchain bundle.
            _ => {}
        }
    }
    Ok(())
}

fn append_zip<W: io::Write>(
    src_path: &Path,
    layout: UpstreamLayout,
    builder: &mut tar::Builder<W>,
    seen: &mut HashSet<String>,
    found_tools: &mut HashSet<String>,
    exe_suffix: &str,
) -> Result<()> {
    let file = File::open(src_path).map_err(io_err(src_path))?;
    let mut zip = ZipArchive::new(BufReader::new(file)).map_err(|e| BundleError::ExternalCommand {
        command: format!("zip open {}", src_path.display()),
        detail: e.to_string(),
    })?;

    for idx in 0..zip.len() {
        let mut entry = zip.by_index(idx).map_err(|e| BundleError::ExternalCommand {
            command: format!("zip entry #{idx}"),
            detail: e.to_string(),
        })?;
        let Some(raw_path) = entry.enclosed_name() else {
            return Err(BundleError::InvalidRecipe(format!(
                "{}: unsafe zip entry '{}'",
                src_path.display(),
                entry.name()
            )));
        };
        let Some(mapped) = map_entry_path(&raw_path, layout).map_err(|reason| {
            BundleError::InvalidRecipe(format!(
                "{}: unsafe zip entry '{}': {reason}",
                src_path.display(),
                raw_path.display()
            ))
        })?
        else {
            continue;
        };
        let key = path_key(&mapped);
        if entry.is_dir() {
            if !seen.insert(key) {
                continue;
            }
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, &mapped, io::empty())
                .map_err(io_err(src_path))?;
            continue;
        }
        if !seen.insert(key) {
            continue;
        }
        record_tool(&mapped, exe_suffix, found_tools);

        if entry.is_symlink() {
            let mut target_bytes = Vec::new();
            entry
                .by_ref()
                .take(4097)
                .read_to_end(&mut target_bytes)
                .map_err(io_err(src_path))?;
            if target_bytes.len() > 4096 {
                return Err(BundleError::InvalidRecipe(format!(
                    "{}: symlink target for '{}' is too long",
                    src_path.display(),
                    mapped.display()
                )));
            }
            let target_str = String::from_utf8(target_bytes).map_err(|_| {
                BundleError::InvalidRecipe(format!(
                    "{}: non-UTF-8 symlink target for '{}'",
                    src_path.display(),
                    mapped.display()
                ))
            })?;
            let link = Path::new(&target_str);
            check_symlink_target(&mapped, link).map_err(|reason| {
                BundleError::InvalidRecipe(format!(
                    "{}: unsafe zip symlink '{}' -> '{}': {reason}",
                    src_path.display(),
                    mapped.display(),
                    link.display()
                ))
            })?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            builder
                .append_link(&mut header, &mapped, link)
                .map_err(io_err(src_path))?;
            continue;
        }

        let mode = entry
            .unix_mode()
            .map(|m| m & 0o777)
            .filter(|&m| m != 0)
            .unwrap_or(0o644);

        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(entry.size());
        header.set_mode(mode);
        header.set_cksum();
        builder
            .append_data(&mut header, &mapped, &mut entry)
            .map_err(io_err(src_path))?;
    }
    Ok(())
}

/// Rewrite an upstream archive path according to `layout`.
///
/// Rejects path traversal (`..`), absolute paths, drive prefixes, and `:` components
/// instead of silently stripping them.
pub fn map_entry_path(raw: &Path, layout: UpstreamLayout) -> std::result::Result<Option<PathBuf>, &'static str> {
    let Some(clean) = sanitize_entry_path(raw)? else {
        return Ok(None);
    };
    let parts: Vec<String> = clean
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return Ok(None);
    }

    Ok(match layout {
        UpstreamLayout::StripTopDir => {
            if parts.len() <= 1 {
                return Ok(None);
            }
            Some(parts[1..].iter().collect())
        }
        UpstreamLayout::IntoBin => {
            let mut out = PathBuf::from("bin");
            for p in &parts {
                out.push(p);
            }
            Some(out)
        }
        UpstreamLayout::StripTopDirIntoBin => {
            if parts.len() <= 1 {
                return Ok(None);
            }
            let mut out = PathBuf::from("bin");
            for p in &parts[1..] {
                out.push(p);
            }
            Some(out)
        }
        UpstreamLayout::RustComponent => {
            // Official Rust tarballs have layout:
            // `<pkg>-<ver>-<triple>/<component-dir>/{bin,lib,share,etc}/...`
            // Plus top-level metadata files (`install.sh` of the Rust installer, `components`, `rust-installer-version`)
            // and per-component `manifest.in` that we skip.
            if parts.len() <= 2 {
                return Ok(None);
            }
            if parts[2] == "manifest.in" {
                return Ok(None);
            }
            Some(parts[2..].iter().collect())
        }
    })
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 10 && e.kind() == io::ErrorKind::PermissionDenied => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(50 * attempt));
            }
            Err(e) => return Err(e),
        }
    }
}

fn path_key(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn record_tool(mapped: &Path, exe_suffix: &str, found: &mut HashSet<String>) {
    // Binutils `dlltool` lives under `lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained/`,
    // NOT `bin/dlltool.exe` (which in `llvm-mingw` is `llvm-dlltool`, incompatible with GNU ld).
    let binutils_rel = anvil_env::tools::binutils_dlltool_rel_path(exe_suffix);
    if path_key(mapped).eq_ignore_ascii_case(&path_key(&binutils_rel)) {
        found.insert("dlltool".to_string());
        return;
    }

    let mut comps = mapped.components();
    let Some(Component::Normal(first)) = comps.next() else {
        return;
    };
    if first != "bin" {
        return;
    }
    let Some(Component::Normal(file)) = comps.next() else {
        return;
    };
    if comps.next().is_some() {
        return;
    }
    let file_str = file.to_string_lossy();
    for tool in MANAGED_TOOLS {
        if tool.name == "dlltool" {
            continue;
        }
        let expected = format!("{}{exe_suffix}", tool.name);
        if file_str.eq_ignore_ascii_case(&expected) {
            found.insert(tool.name.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_upstream_layouts() {
        assert_eq!(
            map_entry_path(Path::new("llvm-mingw-2025/bin/clang.exe"), UpstreamLayout::StripTopDir).unwrap(),
            Some(PathBuf::from("bin/clang.exe"))
        );
        assert_eq!(
            map_entry_path(Path::new("ninja.exe"), UpstreamLayout::IntoBin).unwrap(),
            Some(PathBuf::from("bin/ninja.exe"))
        );
        assert_eq!(
            map_entry_path(Path::new("nasm-3.02/nasm.exe"), UpstreamLayout::StripTopDirIntoBin).unwrap(),
            Some(PathBuf::from("bin/nasm.exe"))
        );
        assert_eq!(
            map_entry_path(Path::new("nasm-3.02/"), UpstreamLayout::StripTopDirIntoBin).unwrap(),
            None
        );
        assert_eq!(
            map_entry_path(
                Path::new("rustc-1.85.1-x86_64-pc-windows-gnu/rustc/bin/rustc.exe"),
                UpstreamLayout::RustComponent
            )
            .unwrap(),
            Some(PathBuf::from("bin/rustc.exe"))
        );
        assert_eq!(
            map_entry_path(
                Path::new("rustc-1.85.1-x86_64-pc-windows-gnu/rustc/manifest.in"),
                UpstreamLayout::RustComponent
            )
            .unwrap(),
            None
        );
        assert_eq!(
            map_entry_path(
                Path::new("rustc-1.85.1-x86_64-pc-windows-gnu/install.sh"),
                UpstreamLayout::RustComponent
            )
            .unwrap(),
            None
        );

        // Traversal, absolute paths, drive prefixes, and ADS colons are rejected instead of stripped.
        for bad in [
            "../evil.exe",
            "nasm-3.02/../../evil.exe",
            "/etc/passwd",
            r"C:\Windows\evil.exe",
            "nasm-3.02/nasm.exe:stream",
        ] {
            for layout in [
                UpstreamLayout::StripTopDir,
                UpstreamLayout::IntoBin,
                UpstreamLayout::StripTopDirIntoBin,
                UpstreamLayout::RustComponent,
            ] {
                assert!(
                    map_entry_path(Path::new(bad), layout).is_err(),
                    "should reject {bad} under {layout:?}"
                );
            }
        }
    }

    #[test]
    fn repack_zip_strip_top_dir_into_bin_and_rejects_unsafe_entries() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();

        // 1. Clean NASM-style zip repacks into bin/nasm.exe and records `nasm`.
        let good_zip = tmp.path().join("nasm-3.02-win64.zip");
        {
            let f = File::create(&good_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.add_directory("nasm-3.02/", opts).unwrap();
            zw.start_file("nasm-3.02/nasm.exe", opts).unwrap();
            zw.write_all(b"MZ-nasm").unwrap();
            zw.finish().unwrap();
        }
        let out = tmp.path().join("build-tools.tar.zst");
        let res = stream_repack_to_tar_zst(
            &[(good_zip, UpstreamLayout::StripTopDirIntoBin)],
            Platform::WindowsX86_64,
            &out,
            1,
        )
        .unwrap();
        assert_eq!(res.tools, vec!["nasm"]);
        assert!(out.is_file());
        assert!(!tmp.path().join("build-tools.tar.zst.tmp").exists());

        // 2. Hostile zip with path traversal is rejected and preserves existing `out`.
        let prev_bytes = fs::read(&out).unwrap();
        let bad_zip = tmp.path().join("evil.zip");
        {
            let f = File::create(&bad_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../escape.exe", opts).unwrap();
            zw.write_all(b"evil").unwrap();
            zw.finish().unwrap();
        }
        let err = stream_repack_to_tar_zst(&[(bad_zip, UpstreamLayout::IntoBin)], Platform::WindowsX86_64, &out, 1)
            .unwrap_err();
        assert!(matches!(err, BundleError::InvalidRecipe(_)), "{err:?}");
        assert_eq!(
            fs::read(&out).unwrap(),
            prev_bytes,
            "existing bundle preserved on failure"
        );

        // 3. Hostile tar.gz with escaping symlink is rejected.
        let bad_tar = tmp.path().join("evil.tar.gz");
        {
            let f = File::create(&bad_tar).unwrap();
            let enc = flate2::write::GzEncoder::new(f, flate2::Compression::fast());
            let mut tb = tar::Builder::new(enc);
            let mut hdr = tar::Header::new_old();
            let name = b"top/bin/escape";
            let link = b"../../outside";
            hdr.as_old_mut().name[..name.len()].copy_from_slice(name);
            hdr.as_old_mut().linkname[..link.len()].copy_from_slice(link);
            hdr.set_entry_type(tar::EntryType::Symlink);
            hdr.set_size(0);
            hdr.set_mode(0o777);
            hdr.set_cksum();
            tb.append(&hdr, io::empty()).unwrap();
            tb.into_inner().unwrap().finish().unwrap();
        }
        let err = stream_repack_to_tar_zst(
            &[(bad_tar, UpstreamLayout::StripTopDir)],
            Platform::WindowsX86_64,
            &out,
            1,
        )
        .unwrap_err();
        assert!(matches!(err, BundleError::InvalidRecipe(_)), "{err:?}");
    }

    #[test]
    fn record_tool_detects_binutils_dlltool_only_at_rust_self_contained_path() {
        let mut found = HashSet::new();
        // llvm-mingw's bin/dlltool.exe is llvm-dlltool and must NOT be recorded.
        record_tool(Path::new("bin/dlltool.exe"), ".exe", &mut found);
        record_tool(Path::new("bin/clang.exe"), ".exe", &mut found);
        assert!(found.contains("clang"));
        assert!(!found.contains("dlltool"), "llvm-dlltool must be ignored: {found:?}");

        // rust-mingw's self-contained binutils dlltool MUST be recorded.
        record_tool(
            Path::new("lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained/dlltool.exe"),
            ".exe",
            &mut found,
        );
        assert!(
            found.contains("dlltool"),
            "binutils dlltool must be detected: {found:?}"
        );
    }
}
