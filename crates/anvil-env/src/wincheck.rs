//! Windows host environment checks for `anvil doctor`:
//! long-path support, Developer Mode, free disk space, and competing tools on `PATH`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anvil_core::InstallLayout;
use serde::Serialize;

use crate::userenv::EnvMode;
use crate::winpath;

/// Warn when the volume holding `ANVIL_HOME` has less than 2 GiB free.
pub const LOW_DISK_WARNING_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Core Anvil shims whose shadowing on `PATH` breaks builds immediately.
const SHADOW_CHECK_TOOLS: &[&str] = &["clang", "clang++", "cmake", "ninja", "cargo", "rustc", "lldb", "clangd"];

#[derive(Debug, Clone, Default, Serialize)]
pub struct WindowsEnvCheck {
    /// `HKLM\SYSTEM\CurrentControlSet\Control\FileSystem\LongPathsEnabled == 1`.
    pub long_paths_enabled: Option<bool>,
    /// `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock\AllowDevelopmentWithoutDevLicense == 1`.
    pub developer_mode: Option<bool>,
    /// Free bytes available to the current user on the volume holding `ANVIL_HOME`.
    pub disk_free_bytes: Option<u64>,
    /// Competing toolchains or shadowed tools found on the process `PATH`.
    pub path_conflicts: Vec<PathConflict>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PathConflict {
    pub tool: String,
    pub path: PathBuf,
    /// `shadows_anvil`, `gnu_link_shadow`, or `competing_toolchain`.
    pub kind: String,
    pub detail: String,
}

/// Inspect the Windows host environment and append actionable warnings (never fails `doctor.ok`).
pub fn check_windows_env(layout: &InstallLayout, env_mode: &EnvMode, warnings: &mut Vec<String>) -> WindowsEnvCheck {
    let disk_free_bytes = free_disk_bytes(layout.root());
    if let Some(free) = disk_free_bytes {
        if free < LOW_DISK_WARNING_BYTES {
            let mib = free / (1024 * 1024);
            warnings.push(format!(
                "low disk space on the volume of {} ({mib} MiB free; Rust/C++ builds need room for target/ and build/ artifacts)",
                layout.root().display()
            ));
        }
    }

    if env_mode.is_sandbox() {
        return WindowsEnvCheck {
            long_paths_enabled: None,
            developer_mode: None,
            disk_free_bytes,
            path_conflicts: Vec::new(),
        };
    }

    let long_paths_enabled = read_hklm_dword_flag(r"SYSTEM\CurrentControlSet\Control\FileSystem", "LongPathsEnabled");
    if long_paths_enabled == Some(false) {
        warnings.push(
            "Windows LongPathsEnabled is off: paths over 260 characters can break CMake/Cargo builds \
             (enable in elevated PowerShell: Set-ItemProperty 'HKLM:\\SYSTEM\\CurrentControlSet\\Control\\FileSystem' -Name LongPathsEnabled -Value 1)"
                .into(),
        );
    }

    let developer_mode = read_hklm_dword_flag(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock",
        "AllowDevelopmentWithoutDevLicense",
    );
    if developer_mode == Some(false) {
        warnings.push(
            "Windows Developer Mode is off: creating symlinks requires admin rights and falls back to file copies \
             (enable under Settings > System > For developers)"
                .into(),
        );
    }

    let path_conflicts = detect_path_conflicts(layout, std::env::var_os("PATH").as_deref());
    for c in &path_conflicts {
        warnings.push(c.detail.clone());
    }

    WindowsEnvCheck {
        long_paths_enabled,
        developer_mode,
        disk_free_bytes,
        path_conflicts,
    }
}

/// Ready-to-run PowerShell command to exclude `dir` from Windows Defender real-time scanning.
pub fn defender_exclusion_hint(dir: &Path) -> String {
    let quoted = crate::shell::ps_quote(&dir.display().to_string());
    format!(
        "Windows Defender may be locking or slowing down compiled binaries; \
         if you have admin rights, add an exclusion in elevated PowerShell: \
         Add-MpPreference -ExclusionPath {quoted}"
    )
}

/// Read a 0/1 DWORD flag from `HKLM\<subkey>\<value>` (read-only; no admin rights needed).
fn read_hklm_dword_flag(subkey: &str, value: &str) -> Option<bool> {
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::RegKey;

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let key = match hklm.open_subkey_with_flags(subkey, KEY_READ) {
        Ok(k) => k,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
        Err(_) => return None,
    };
    match key.get_value::<u32, _>(value) {
        Ok(v) => Some(v != 0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Available bytes for the calling user on the volume containing `path` (walking up
/// to the first existing ancestor when `path` does not exist yet).
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let existing = path.ancestors().find(|p| p.exists())?;
    let wide: Vec<u16> = existing
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain([0])
        .collect();
    let mut free_to_caller: u64 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `free_to_caller` is a valid out pointer.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free_to_caller)
}

/// Executable extensions in `PATHEXT` order (`.COM;.EXE;.BAT;.CMD` when unset), lower-cased.
fn path_extensions() -> Vec<String> {
    let raw = std::env::var("PATHEXT").unwrap_or_default();
    let mut exts: Vec<String> = raw
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .collect();
    if exts.is_empty() {
        exts = [".com", ".exe", ".bat", ".cmd"].map(String::from).to_vec();
    }
    exts
}

/// Whether rustup's `.cargo\bin` comes before `ANVIL_HOME\bin` in `path_var`, so plain
/// `cargo`/`rustc` run rustup's proxies instead of Anvil's shims.
pub fn rustup_shadows_anvil(layout: &InstallLayout, rustup_bin: &Path, path_var: Option<&OsStr>) -> bool {
    let Some(raw) = path_var else {
        return false;
    };
    let bin = layout.bin_dir().to_string_lossy().into_owned();
    let rustup = rustup_bin.to_string_lossy().into_owned();
    for entry in std::env::split_paths(raw) {
        let entry = entry.to_string_lossy();
        if winpath::entries_equal(&entry, &bin) {
            return false;
        }
        if winpath::entries_equal(&entry, &rustup) {
            return true;
        }
    }
    false
}

/// Inspect `path_var` for tools that shadow `ANVIL_HOME\bin`, GNU coreutils `link.exe`,
/// or competing MinGW/MSYS2/Cygwin/Strawberry Perl `gcc.exe` installations.
pub fn detect_path_conflicts(layout: &InstallLayout, path_var: Option<&OsStr>) -> Vec<PathConflict> {
    let Some(raw) = path_var else {
        return Vec::new();
    };
    let entries: Vec<PathBuf> = std::env::split_paths(raw)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    let bin_dir = layout.bin_dir();
    let anvil_root_key = norm_key(layout.root());
    let rustup_bin = crate::rustup::find_rustup_bin(layout);

    let anvil_index = entries
        .iter()
        .position(|e| winpath::entries_equal(&e.to_string_lossy(), &bin_dir.to_string_lossy()));

    let mut conflicts = Vec::new();
    let mut seen_dirs: Vec<String> = Vec::new();

    for (idx, dir) in entries.iter().enumerate() {
        let key = norm_key(dir);
        if key.is_empty() || seen_dirs.contains(&key) {
            continue;
        }
        seen_dirs.push(key.clone());

        if is_under(&key, &anvil_root_key) {
            continue;
        }
        let before_anvil = anvil_index.is_some_and(|anvil_pos| idx < anvil_pos);
        // rustup's `.cargo\bin` after Anvil is expected (`cargo +toolchain` is routed to it);
        // before Anvil its proxies replace Anvil's cargo/rustc and it is checked like any other dir.
        if !before_anvil
            && rustup_bin
                .as_ref()
                .is_some_and(|r| winpath::entries_equal(&dir.to_string_lossy(), &r.to_string_lossy()))
        {
            continue;
        }
        if !dir.is_dir() {
            continue;
        }

        // 1. Tools on PATH *before* ANVIL_HOME\bin shadow Anvil's shims (`.cmd`/`.bat`
        //    wrappers too: PATHEXT resolves them the same way).
        let mut shadowed_here = false;
        if before_anvil {
            for &tool in SHADOW_CHECK_TOOLS {
                let candidate = path_extensions()
                    .iter()
                    .map(|ext| dir.join(format!("{tool}{ext}")))
                    .find(|c| c.is_file());
                if let Some(candidate) = candidate {
                    shadowed_here = true;
                    conflicts.push(PathConflict {
                        tool: tool.to_string(),
                        path: candidate.clone(),
                        kind: "shadows_anvil".into(),
                        detail: format!(
                            "PATH conflict: {} comes before {} and shadows Anvil's `{tool}` shim",
                            candidate.display(),
                            bin_dir.display()
                        ),
                    });
                }
            }
        }

        // 2. GNU coreutils `usr\bin\link.exe` (Git Bash / MSYS2 / Cygwin) on PATH.
        if key.ends_with(r"\usr\bin") {
            let link_exe = dir.join(format!("link{}", std::env::consts::EXE_SUFFIX));
            if link_exe.is_file() {
                conflicts.push(PathConflict {
                    tool: "link".into(),
                    path: link_exe.clone(),
                    kind: "gnu_link_shadow".into(),
                    detail: format!(
                        "PATH conflict: GNU coreutils {} is on PATH and can interfere with Windows build scripts expecting a linker",
                        link_exe.display()
                    ),
                });
            }
        }

        // 3. Competing `gcc.exe` (MSYS2 / MinGW / Strawberry Perl / Cygwin) outside Anvil.
        if !shadowed_here {
            let gcc_exe = dir.join(format!("gcc{}", std::env::consts::EXE_SUFFIX));
            if gcc_exe.is_file() {
                conflicts.push(PathConflict {
                    tool: "gcc".into(),
                    path: gcc_exe.clone(),
                    kind: "competing_toolchain".into(),
                    detail: format!(
                        "competing C toolchain on PATH: {} (may conflict with Anvil's llvm-mingw UCRT if a build script ignores CC)",
                        gcc_exe.display()
                    ),
                });
            }
        }
    }

    conflicts
}

fn norm_key(p: &Path) -> String {
    let s = p.display().to_string().replace('/', "\\").to_ascii_lowercase();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.trim_end_matches('\\').to_string()
}

fn is_under(child: &str, root: &str) -> bool {
    if root.is_empty() {
        return false;
    }
    child == root || child.starts_with(&format!("{root}\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_shadowing_gnu_link_and_competing_gcc() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        std::fs::create_dir_all(layout.bin_dir()).unwrap();

        let before = tmp.path().join("other_llvm");
        std::fs::create_dir_all(&before).unwrap();
        std::fs::write(before.join("clang.exe"), b"x").unwrap();

        let git_usr_bin = tmp.path().join("git").join("usr").join("bin");
        std::fs::create_dir_all(&git_usr_bin).unwrap();
        std::fs::write(git_usr_bin.join("link.exe"), b"x").unwrap();

        let msys = tmp.path().join("msys64").join("mingw64").join("bin");
        std::fs::create_dir_all(&msys).unwrap();
        std::fs::write(msys.join("gcc.exe"), b"x").unwrap();

        // Also put a clang *inside* Anvil's toolchain bin: must never be flagged.
        let own_llvm = layout.toolchain_dir("llvm").join("bin");
        std::fs::create_dir_all(&own_llvm).unwrap();
        std::fs::write(own_llvm.join("clang.exe"), b"x").unwrap();
        std::fs::write(own_llvm.join("gcc.exe"), b"x").unwrap();

        let joined = std::env::join_paths([
            before.as_path(),
            layout.bin_dir().as_path(),
            own_llvm.as_path(),
            git_usr_bin.as_path(),
            msys.as_path(),
        ])
        .unwrap();

        let conflicts = detect_path_conflicts(&layout, Some(joined.as_os_str()));
        assert_eq!(conflicts.len(), 3, "{conflicts:?}");
        assert_eq!(conflicts[0].kind, "shadows_anvil");
        assert_eq!(conflicts[0].tool, "clang");
        assert_eq!(conflicts[1].kind, "gnu_link_shadow");
        assert_eq!(conflicts[1].tool, "link");
        assert_eq!(conflicts[2].kind, "competing_toolchain");
        assert_eq!(conflicts[2].tool, "gcc");
    }

    #[test]
    fn tools_after_anvil_bin_do_not_shadow() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        std::fs::create_dir_all(layout.bin_dir()).unwrap();

        let after = tmp.path().join("other_cmake");
        std::fs::create_dir_all(&after).unwrap();
        std::fs::write(after.join("cmake.exe"), b"x").unwrap();

        let joined = std::env::join_paths([layout.bin_dir().as_path(), after.as_path()]).unwrap();
        let conflicts = detect_path_conflicts(&layout, Some(joined.as_os_str()));
        assert!(conflicts.is_empty(), "{conflicts:?}");
    }

    #[test]
    fn free_disk_bytes_reads_tempdir_volume_and_nonexistent_child() {
        let tmp = tempfile::tempdir().unwrap();
        let free = free_disk_bytes(&tmp.path().join("does-not-exist-yet").join("nested"));
        assert!(free.is_some_and(|b| b > 0), "{free:?}");
    }

    #[test]
    fn defender_hint_escapes_single_quotes() {
        let hint = defender_exclusion_hint(Path::new(r"C:\Users\O'Brien\anvil"));
        assert!(
            hint.contains(r"Add-MpPreference -ExclusionPath 'C:\Users\O''Brien\anvil'"),
            "{hint}"
        );
        let typo = defender_exclusion_hint(Path::new("C:\\Users\\O\u{2019}Brien\\anvil"));
        assert!(
            typo.contains("Add-MpPreference -ExclusionPath 'C:\\Users\\O\u{2019}\u{2019}Brien\\anvil'"),
            "{typo}"
        );
    }
}
