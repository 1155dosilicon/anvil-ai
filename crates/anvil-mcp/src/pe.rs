//! Minimal PE (Windows `.exe`/`.dll`) import-table reader, used to name the DLL a
//! program could not load (`STATUS_DLL_NOT_FOUND`) and to warn when a fresh build is
//! not standalone.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Longest PE file read (larger images are not inspected).
const MAX_IMAGE_BYTES: u64 = 512 * 1024 * 1024;
/// How deep dependencies of found (non-system) DLLs are followed.
const MAX_DEPTH: usize = 4;

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

/// Names of the DLLs in the import table and the delay-load import table of a PE image.
pub fn imported_dlls(image: &[u8]) -> Option<Vec<String>> {
    if image.get(0..2)? != b"MZ" {
        return None;
    }
    let pe = u32_at(image, 0x3C)? as usize;
    if image.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let coff = pe + 4;
    let sections_count = u16_at(image, coff + 2)? as usize;
    let opt_size = u16_at(image, coff + 16)? as usize;
    let opt = coff + 20;
    // Data directories: PE32 at +96 (count at +92), PE32+ at +112 (count at +108).
    let dirs = match u16_at(image, opt)? {
        0x10B => opt + 96,
        0x20B => opt + 112,
        _ => return None,
    };
    let num_dirs = u32_at(image, dirs - 4)? as usize;
    let section_table = opt.checked_add(opt_size)?;
    let sections: Vec<(u32, u32, u32)> = (0..sections_count)
        .filter_map(|i| {
            let s = section_table + i * 40;
            let virtual_size = u32_at(image, s + 8)?;
            let virtual_addr = u32_at(image, s + 12)?;
            let raw_size = u32_at(image, s + 16)?;
            let raw_ptr = u32_at(image, s + 20)?;
            if raw_ptr == 0 || raw_size == 0 {
                return None;
            }
            // Only file-backed bytes can hold initialized import tables / DLL names.
            let mapped_size = if virtual_size == 0 {
                raw_size
            } else {
                raw_size.min(virtual_size)
            };
            Some((virtual_addr, mapped_size, raw_ptr))
        })
        .collect();
    let to_offset = |rva: u32| -> Option<usize> {
        sections
            .iter()
            .find(|(va, size, _)| rva >= *va && rva < va.saturating_add(*size))
            .and_then(|(va, _, raw)| rva.checked_sub(*va)?.checked_add(*raw))
            .map(|off| off as usize)
    };
    let c_string = |rva: u32| -> Option<String> {
        let off = to_offset(rva)?;
        let bytes = image.get(off..)?;
        let end = bytes.iter().position(|&b| b == 0)?;
        std::str::from_utf8(&bytes[..end]).ok().map(str::to_string)
    };

    let mut names = Vec::new();
    // (directory index, descriptor size, offset of the name RVA in a descriptor)
    for (index, desc_size, name_field) in [(1usize, 20usize, 12usize), (13, 32, 4)] {
        let dir_end = dirs.checked_add((index + 1) * 8)?;
        if index >= num_dirs || dir_end > section_table {
            continue;
        }
        let Some(dir_rva) = u32_at(image, dirs + index * 8) else {
            continue;
        };
        if dir_rva == 0 {
            continue;
        }
        let Some(mut off) = to_offset(dir_rva) else {
            continue;
        };
        for _ in 0..4096 {
            let Some(desc) = image.get(off..off + desc_size) else {
                break;
            };
            if desc.iter().all(|&b| b == 0) {
                break;
            }
            // Delay-load descriptors use RVAs only when grAttrs bit 0 (`dlattrRva`) is set.
            if index == 13 && u32_at(desc, 0).is_some_and(|attrs| attrs & 1 == 0) {
                off += desc_size;
                continue;
            }
            if let Some(name) = u32_at(desc, name_field).and_then(c_string) {
                if !names.iter().any(|n: &String| n.eq_ignore_ascii_case(&name)) {
                    names.push(name);
                }
            }
            off += desc_size;
        }
    }
    Some(names)
}

fn read_imports(path: &Path) -> Option<Vec<String>> {
    let len = std::fs::metadata(path).ok()?.len();
    if len > MAX_IMAGE_BYTES {
        return None;
    }
    imported_dlls(&std::fs::read(path).ok()?)
}

/// API sets (`api-ms-win-*`, `ext-ms-*`) are virtual and resolved by the loader.
fn is_api_set(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("api-ms-") || lower.starts_with("ext-ms-")
}

fn windows_dirs() -> Vec<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    vec![root.join("System32"), root]
}

/// Where the Windows loader looks for a program's DLLs (simplified: application
/// directory, system directories, working directory, then `PATH`).
pub fn dll_search_dirs(program: &Path, cwd: &Path, path_var: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = program.parent() {
        dirs.push(dir.to_path_buf());
    }
    dirs.extend(windows_dirs());
    dirs.push(cwd.to_path_buf());
    if let Some(p) = path_var {
        dirs.extend(std::env::split_paths(p));
    }
    dirs
}

fn find_dll(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', ':', '\0']) {
        return None;
    }
    dirs.iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// DLLs that `program` (or a DLL it loads) imports and that are on none of `dirs`.
/// Dependencies of system DLLs are not followed.
pub fn missing_dlls(program: &Path, dirs: &[PathBuf]) -> Vec<String> {
    let system = windows_dirs();
    let is_system = |p: &Path| {
        system.iter().any(|s| {
            p.parent()
                .is_some_and(|d| d.as_os_str().eq_ignore_ascii_case(s.as_os_str()))
        })
    };
    let mut missing: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue: Vec<(PathBuf, usize)> = vec![(program.to_path_buf(), 0)];
    while let Some((image, depth)) = queue.pop() {
        let Some(imports) = read_imports(&image) else {
            continue;
        };
        for name in imports {
            if is_api_set(&name) || !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            match find_dll(&name, dirs) {
                Some(found) if depth < MAX_DEPTH && !is_system(&found) => queue.push((found, depth + 1)),
                Some(_) => {}
                None => missing.push(name),
            }
        }
    }
    missing
}

/// Directory of `name` among `dirs`, if any.
pub fn locate_dll(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    find_dll(name, dirs).and_then(|p| p.parent().map(Path::to_path_buf))
}

fn is_msvcrt_dll(name: &str) -> bool {
    name.eq_ignore_ascii_case("msvcrt.dll")
}

fn is_ucrt_dll(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "ucrtbase.dll" || lower.starts_with("api-ms-win-crt-")
}

/// Result of detecting both `msvcrt.dll` and UCRT (`ucrtbase.dll` / `api-ms-win-crt-*`)
/// across a binary and its non-system DLL dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrtMix {
    /// Non-system images (executable / DLLs) importing `msvcrt.dll`.
    pub msvcrt_users: Vec<String>,
    /// Non-system images importing `ucrtbase.dll` or `api-ms-win-crt-*`.
    pub ucrt_users: Vec<String>,
}

/// Detect whether `program` (together with any non-system DLLs it loads) mixes
/// legacy `msvcrt.dll` and modern UCRT (`ucrtbase.dll` / `api-ms-win-crt-*`).
/// System DLLs under `System32` / `Windows` are never inspected.
pub fn detect_crt_mix(program: &Path, dirs: &[PathBuf]) -> Option<CrtMix> {
    let system = windows_dirs();
    let is_system = |p: &Path| {
        system.iter().any(|s| {
            p.parent()
                .is_some_and(|d| d.as_os_str().eq_ignore_ascii_case(s.as_os_str()))
        })
    };

    let mut msvcrt_users: Vec<String> = Vec::new();
    let mut ucrt_users: Vec<String> = Vec::new();
    let mut seen_images: HashSet<String> = HashSet::new();
    let mut queue: Vec<(PathBuf, usize)> = vec![(program.to_path_buf(), 0)];

    while let Some((image, depth)) = queue.pop() {
        let key = image.to_string_lossy().to_ascii_lowercase();
        if !seen_images.insert(key) {
            continue;
        }
        let Some(imports) = read_imports(&image) else {
            continue;
        };
        let label = image
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| image.display().to_string());
        let mut uses_msvcrt = false;
        let mut uses_ucrt = false;

        for name in imports {
            if is_msvcrt_dll(&name) {
                uses_msvcrt = true;
            } else if is_ucrt_dll(&name) {
                uses_ucrt = true;
            }
            if is_api_set(&name) || depth >= MAX_DEPTH {
                continue;
            }
            if let Some(found) = find_dll(&name, dirs) {
                if !is_system(&found) {
                    queue.push((found, depth + 1));
                }
            }
        }

        if uses_msvcrt && !msvcrt_users.iter().any(|u| u.eq_ignore_ascii_case(&label)) {
            msvcrt_users.push(label.clone());
        }
        if uses_ucrt && !ucrt_users.iter().any(|u| u.eq_ignore_ascii_case(&label)) {
            ucrt_users.push(label);
        }
    }

    if !msvcrt_users.is_empty() && !ucrt_users.is_empty() {
        Some(CrtMix {
            msvcrt_users,
            ucrt_users,
        })
    } else {
        None
    }
}

/// Summary of a COFF object (`.o`/`.obj`) or archive (`.lib`/`.a`) inspected after a link failure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkInputInfo {
    /// Non-AMD64 machine architectures seen (e.g. `"i386 (32-bit x86)"`, `"arm64"`).
    pub foreign_machines: Vec<String>,
    /// True if any member is an MSVC `/GL` LTCG anonymous object or LLVM bitcode.
    pub is_msvc_ltcg: bool,
    /// True if any member is a regular static COFF object (not just a DLL import stub).
    pub has_static_objects: bool,
    /// True if any member is a short-format DLL import header.
    pub has_import_members: bool,
    /// MSVC CRT default libraries requested via `.drectve` (`LIBCMT`, `MSVCRT`, `OLDNAMES`, `MSVCPRT`, ...).
    pub msvc_crt_directives: Vec<String>,
}

impl LinkInputInfo {
    /// Human-readable compatibility problems for an x86_64 `llvm-mingw` UCRT link, if any.
    pub fn compatibility_notes(&self, path: &Path) -> Vec<String> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let mut notes = Vec::new();
        if !self.foreign_machines.is_empty() {
            notes.push(format!(
                "{name} targets {} and cannot be linked into an x86_64 binary",
                self.foreign_machines.join(", ")
            ));
        }
        if self.is_msvc_ltcg {
            notes.push(format!(
                "{name} contains MSVC /GL (LTCG / Whole Program Optimization) objects that lld cannot link; rebuild without /GL or use a DLL"
            ));
        }
        if self.has_static_objects && !self.msvc_crt_directives.is_empty() {
            notes.push(format!(
                "{name} is an MSVC static library requesting {} (not link-compatible with llvm-mingw; prefer a DLL + gendef/llvm-lib, or rebuild with /GS- /Zl)",
                self.msvc_crt_directives.join(", ")
            ));
        }
        notes
    }
}

/// Cap on archive/object inspection size (64 MiB).
const MAX_LINK_INPUT_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum archive members scanned for headers and `.drectve` sections.
const MAX_ARCHIVE_MEMBERS: usize = 64;

/// Inspect a `.lib`, `.a`, `.obj`, or `.o` file for architecture mismatch, MSVC `/GL` LTCG,
/// and MSVC CRT `/DEFAULTLIB:` directives.
pub fn inspect_link_input(path: &Path) -> Option<LinkInputInfo> {
    let len = std::fs::metadata(path).ok()?.len();
    if len == 0 || len > MAX_LINK_INPUT_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(inspect_link_input_bytes(&bytes))
}

/// Pure-byte version of [`inspect_link_input`].
pub fn inspect_link_input_bytes(bytes: &[u8]) -> LinkInputInfo {
    let mut info = LinkInputInfo::default();
    if bytes.starts_with(b"!<arch>\n") {
        let mut off = 8usize;
        let mut inspected = 0usize;
        while off + 60 <= bytes.len() && inspected < MAX_ARCHIVE_MEMBERS {
            let hdr = &bytes[off..off + 60];
            if &hdr[58..60] != b"`\n" {
                break;
            }
            let name = std::str::from_utf8(&hdr[0..16]).unwrap_or("").trim();
            let size_str = std::str::from_utf8(&hdr[48..58]).unwrap_or("").trim();
            let Ok(size) = size_str.parse::<usize>() else {
                break;
            };
            let data_start = off + 60;
            let Some(data_end) = data_start.checked_add(size).filter(|&e| e <= bytes.len()) else {
                break;
            };
            // Skip archive symbol/string tables (`/`, `//`, `/<64>/`).
            if !matches!(name, "/" | "//" | "/<64>/" | "/SYM64/") {
                inspect_coff_member(&bytes[data_start..data_end], &mut info);
                inspected += 1;
            }
            // Archive members are 2-byte aligned.
            off = data_end + (size & 1);
        }
    } else {
        inspect_coff_member(bytes, &mut info);
    }
    info
}

fn machine_label(machine: u16) -> Option<&'static str> {
    match machine {
        0x8664 | 0x0000 => None, // AMD64 (expected) or unknown/headerless
        0x014c => Some("i386 (32-bit x86)"),
        0xAA64 => Some("ARM64"),
        0xA641 => Some("ARM64EC"),
        0x01c4 => Some("ARMv7"),
        _ => Some("a non-x86_64 architecture"),
    }
}

fn push_unique(vec: &mut Vec<String>, item: &str) {
    if !vec.iter().any(|x| x.eq_ignore_ascii_case(item)) {
        vec.push(item.to_string());
    }
}

/// Inspect a single COFF object, bigobj, short import header, or MSVC `/GL` anonymous object.
fn inspect_coff_member(data: &[u8], info: &mut LinkInputInfo) {
    if data.len() < 20 {
        return;
    }
    let sig1 = u16_at(data, 0).unwrap_or(0);
    let sig2 = u16_at(data, 2).unwrap_or(0);

    // Import library header or Anonymous Object header (`Sig1 == 0, Sig2 == 0xFFFF`).
    if sig1 == 0 && sig2 == 0xFFFF {
        let version = u16_at(data, 4).unwrap_or(0);
        let machine = u16_at(data, 6).unwrap_or(0);
        if let Some(label) = machine_label(machine) {
            push_unique(&mut info.foreign_machines, label);
        }
        match version {
            0 => {
                // IMPORT_OBJECT_HEADER (short import library stub for a DLL)
                info.has_import_members = true;
            }
            1 => {
                // ANON_OBJECT_HEADER (MSVC /GL LTCG IL object)
                info.is_msvc_ltcg = true;
            }
            _ => {
                // BigObj (Version >= 2) or extended anon object: check BigObj UUID vs MSVC LTCG.
                // BigObj ClassID: {D1BAA1C7-BAEE-4ba9-AF20-FAF66AA4DCB8}
                const BIGOBJ_UUID: [u8; 16] = [
                    0xc7, 0xa1, 0xba, 0xd1, 0xee, 0xba, 0xa9, 0x4b, 0xaf, 0x20, 0xfa, 0xf6, 0x6a, 0xa4, 0xdc, 0xb8,
                ];
                if data.get(12..28) == Some(&BIGOBJ_UUID) {
                    info.has_static_objects = true;
                } else {
                    info.is_msvc_ltcg = true;
                }
            }
        }
        return;
    }

    // Standard COFF object header.
    let machine = sig1;
    if !matches!(machine, 0x8664 | 0x014c | 0xAA64 | 0xA641 | 0x01c4) {
        return;
    }
    info.has_static_objects = true;
    if let Some(label) = machine_label(machine) {
        push_unique(&mut info.foreign_machines, label);
    }

    let num_sections = u16_at(data, 2).unwrap_or(0) as usize;
    let opt_size = u16_at(data, 16).unwrap_or(0) as usize;
    let Some(sec_table) = 20usize.checked_add(opt_size) else {
        return;
    };
    for i in 0..num_sections.min(256) {
        let Some(s) = sec_table.checked_add(i * 40) else {
            break;
        };
        let Some(name_bytes) = data.get(s..s + 8) else {
            break;
        };
        if name_bytes == b".drectve" {
            let raw_size = u32_at(data, s + 16).unwrap_or(0) as usize;
            let raw_ptr = u32_at(data, s + 20).unwrap_or(0) as usize;
            if let Some(drectve) = raw_ptr
                .checked_add(raw_size)
                .filter(|&end| end <= data.len())
                .map(|end| &data[raw_ptr..end])
            {
                scan_drectve_msvc_crt(drectve, &mut info.msvc_crt_directives);
            }
        }
    }
}

/// Scan COFF `.drectve` text for MSVC CRT `/DEFAULTLIB:` entries.
fn scan_drectve_msvc_crt(bytes: &[u8], out: &mut Vec<String>) {
    const MSVC_CRTS: &[&str] = &[
        "LIBCMT",
        "LIBCMTD",
        "MSVCRT",
        "MSVCRTD",
        "OLDNAMES",
        "MSVCPRT",
        "MSVCPRTD",
        "LIBCPMT",
        "LIBCPMTD",
        "VCRUNTIME",
        "LIBVCRUNTIME",
    ];
    let text = String::from_utf8_lossy(bytes);
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches('"');
        let Some(lib) = trimmed
            .strip_prefix("/DEFAULTLIB:")
            .or_else(|| trimmed.strip_prefix("-DEFAULTLIB:"))
            .or_else(|| trimmed.strip_prefix("/defaultlib:"))
            .or_else(|| trimmed.strip_prefix("-defaultlib:"))
        else {
            continue;
        };
        let lib = lib.trim_matches('"');
        let stem = lib
            .strip_suffix(".lib")
            .or_else(|| lib.strip_suffix(".LIB"))
            .unwrap_or(lib);
        if let Some(&matched) = MSVC_CRTS.iter().find(|c| c.eq_ignore_ascii_case(stem)) {
            push_unique(out, matched);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn system_exe(name: &str) -> PathBuf {
        windows_dirs()[0].join(name)
    }

    #[test]
    fn reads_imports_of_a_system_executable() {
        let imports = read_imports(&system_exe("cmd.exe")).expect("cmd.exe is a PE image");
        assert!(
            imports
                .iter()
                .any(|n| n.eq_ignore_ascii_case("KERNEL32.dll") || is_api_set(n)),
            "{imports:?}"
        );
        assert!(imported_dlls(b"not a pe file").is_none());
    }

    #[test]
    fn reports_a_dll_missing_from_the_search_path() {
        let tmp = tempfile::tempdir().unwrap();
        // Copy a real executable and patch one imported DLL name to something absent.
        let mut image = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let imports = imported_dlls(&image).unwrap();
        let victim = imports
            .iter()
            .find(|n| !is_api_set(n))
            .expect("a non-API-set import")
            .clone();
        let fake = format!("{}.dll", "q".repeat(victim.len() - 4));
        let positions: Vec<usize> = image
            .windows(victim.len() + 1)
            .enumerate()
            .filter(|(_, w)| w[..victim.len()].eq_ignore_ascii_case(victim.as_bytes()) && w[victim.len()] == 0)
            .map(|(i, _)| i)
            .collect();
        assert!(!positions.is_empty());
        for pos in positions {
            image[pos..pos + victim.len()].copy_from_slice(fake.as_bytes());
        }
        let exe = tmp.path().join("patched.exe");
        std::fs::write(&exe, &image).unwrap();

        let dirs = dll_search_dirs(&exe, tmp.path(), None);
        let missing = missing_dlls(&exe, &dirs);
        assert!(missing.iter().any(|m| m.eq_ignore_ascii_case(&fake)), "{missing:?}");
        assert!(locate_dll(&fake, &dirs).is_none());
        assert!(locate_dll("kernel32.dll", &dirs).is_some());
        // Path traversal or absolute import names in a crafted PE are refused.
        assert!(locate_dll(r"..\..\Windows\System32\cmd.exe", &dirs).is_none());
        assert!(locate_dll(r"C:\Windows\System32\cmd.exe", &dirs).is_none());
    }

    #[test]
    fn detects_crt_mix_when_binary_imports_both_msvcrt_and_ucrt() {
        let tmp = tempfile::tempdir().unwrap();
        let me = std::env::current_exe().unwrap();
        let dirs = dll_search_dirs(&me, tmp.path(), None);
        // A clean test binary built by Anvil (or MSVC) uses a single CRT.
        assert!(detect_crt_mix(&me, &dirs).is_none());

        // Patch a copy that already imports an `api-ms-win-crt-*` or `ucrtbase.dll` so one
        // non-CRT import name becomes `msvcrt.dll` (same length as `kernel32.dll` / `advapi32.dll`?
        // Actually `msvcrt.dll` is 10 chars; find any >= 10-char non-CRT DLL name and NUL-terminate!).
        let mut image = std::fs::read(&me).unwrap();
        let imports = imported_dlls(&image).unwrap();
        if !imports.iter().any(|n| is_ucrt_dll(n)) {
            return;
        }
        let victim = imports
            .iter()
            .find(|n| !is_ucrt_dll(n) && !is_msvcrt_dll(n) && n.len() >= "msvcrt.dll".len())
            .expect("non-crt import >= 10 chars")
            .clone();
        let pos = image
            .windows(victim.len() + 1)
            .position(|w| w[..victim.len()].eq_ignore_ascii_case(victim.as_bytes()) && w[victim.len()] == 0)
            .unwrap();
        let replacement = b"msvcrt.dll\0";
        image[pos..pos + replacement.len()].copy_from_slice(replacement);
        let mixed = tmp.path().join("mixed.exe");
        std::fs::write(&mixed, &image).unwrap();

        let mix = detect_crt_mix(&mixed, &dll_search_dirs(&mixed, tmp.path(), None))
            .expect("mixed msvcrt + ucrt should be detected");
        assert_eq!(mix.msvcrt_users, vec!["mixed.exe"]);
        assert_eq!(mix.ucrt_users, vec!["mixed.exe"]);
    }

    fn make_archive(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = b"!<arch>\n".to_vec();
        for (name, data) in members {
            let mut hdr = [b' '; 60];
            let nb = name.as_bytes();
            hdr[..nb.len().min(16)].copy_from_slice(&nb[..nb.len().min(16)]);
            let sz = data.len().to_string();
            hdr[48..48 + sz.len()].copy_from_slice(sz.as_bytes());
            hdr[58..60].copy_from_slice(b"`\n");
            out.extend_from_slice(&hdr);
            out.extend_from_slice(data);
            if data.len() & 1 == 1 {
                out.push(b'\n');
            }
        }
        out
    }

    fn make_coff_with_drectve(machine: u16, drectve: &[u8]) -> Vec<u8> {
        let mut obj = vec![0u8; 20 + 40];
        obj[0..2].copy_from_slice(&machine.to_le_bytes());
        obj[2..4].copy_from_slice(&1u16.to_le_bytes()); // 1 section
        obj[20..28].copy_from_slice(b".drectve");
        obj[20 + 16..20 + 20].copy_from_slice(&(drectve.len() as u32).to_le_bytes());
        obj[20 + 20..20 + 24].copy_from_slice(&60u32.to_le_bytes());
        obj.extend_from_slice(drectve);
        obj
    }

    #[test]
    fn inspects_coff_archives_for_x86_ltcg_and_msvc_crt_directives() {
        // 1. Static x64 MSVC archive requesting LIBCMT + OLDNAMES.
        let msvc_obj = make_coff_with_drectve(0x8664, b" /DEFAULTLIB:\"LIBCMT\" /DEFAULTLIB:OLDNAMES ");
        let archive = make_archive(&[("/", b"symtab"), ("foo.obj/", &msvc_obj)]);
        let info = inspect_link_input_bytes(&archive);
        assert!(info.foreign_machines.is_empty());
        assert!(!info.is_msvc_ltcg);
        assert!(info.has_static_objects);
        assert_eq!(info.msvc_crt_directives, vec!["LIBCMT", "OLDNAMES"]);
        let notes = info.compatibility_notes(Path::new("vendor.lib"));
        assert!(
            notes.iter().any(|n| n.contains("LIBCMT") && n.contains("gendef")),
            "{notes:?}"
        );

        // 2. 32-bit x86 COFF object.
        let x86_obj = make_coff_with_drectve(0x014c, b"");
        let x86_info = inspect_link_input_bytes(&x86_obj);
        assert_eq!(x86_info.foreign_machines, vec!["i386 (32-bit x86)"]);
        assert!(x86_info
            .compatibility_notes(Path::new("old32.obj"))
            .iter()
            .any(|n| n.contains("32-bit x86")));

        // 3. MSVC /GL LTCG anonymous object (Sig1=0, Sig2=0xFFFF, Version=1, Machine=AMD64).
        let mut ltcg = vec![0u8; 32];
        ltcg[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes());
        ltcg[4..6].copy_from_slice(&1u16.to_le_bytes());
        ltcg[6..8].copy_from_slice(&0x8664u16.to_le_bytes());
        let ltcg_arch = make_archive(&[("ltcg.obj/", &ltcg)]);
        let ltcg_info = inspect_link_input_bytes(&ltcg_arch);
        assert!(ltcg_info.is_msvc_ltcg);
        assert!(ltcg_info
            .compatibility_notes(Path::new("opt.lib"))
            .iter()
            .any(|n| n.contains("/GL")));

        // 4. Clean x64 DLL import library (Sig1=0, Sig2=0xFFFF, Version=0, Machine=AMD64).
        let mut imp = vec![0u8; 24];
        imp[2..4].copy_from_slice(&0xFFFFu16.to_le_bytes());
        imp[4..6].copy_from_slice(&0u16.to_le_bytes());
        imp[6..8].copy_from_slice(&0x8664u16.to_le_bytes());
        let imp_arch = make_archive(&[("vendor.dll/", &imp)]);
        let imp_info = inspect_link_input_bytes(&imp_arch);
        assert!(imp_info.has_import_members);
        assert!(!imp_info.has_static_objects);
        assert!(imp_info.compatibility_notes(Path::new("vendor.lib")).is_empty());
    }
}
