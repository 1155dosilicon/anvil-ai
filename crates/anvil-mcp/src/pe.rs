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
    }
}
