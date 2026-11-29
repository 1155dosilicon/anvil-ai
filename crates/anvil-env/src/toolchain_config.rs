//! Anvil's defaults, written into the installed llvm-mingw toolchain by `anvil install`.
//!
//! Both apply to every way the compilers are reached (shims, CMake, the `cc` crate,
//! the MCP tools, clangd), which flags injected by the shims could not do:
//!
//! * `bin/clang.cfg` and `bin/clang++.cfg`: every link writes the PE checksum
//!   (`-Wl,-Xlink=-release`, like MSVC's `/RELEASE`). lld leaves it 0 by default,
//!   and Windows validates it when loading drivers and boot-time DLLs.
//! * `bin/clang++.cfg`: libc++ and libunwind are linked statically. Without it every
//!   C++ `.exe`/`.dll` built outside the MCP tools needs `libc++.dll` + `libunwind.dll`
//!   and fails with 0xC0000135 on any other PC (CTest still passes inside Anvil,
//!   because the shims put `llvm\bin` on `PATH`). Clang loads `<driver>.cfg` next to the
//!   binary together with llvm-mingw's `<triple>.cfg`, and options from configuration
//!   files never trigger "argument unused" warnings on compile-only steps.
//! * `include/_mingw.h`: `_WIN32_WINNT` defaults to `0x0A00` (Windows 10) instead of
//!   llvm-mingw's `0x601` (Windows 7), so Windows 10 APIs (`CreatePseudoConsole`,
//!   `GetSystemCpuSetInformation`...) are declared. Anvil only supports Windows 10+.
//!   It stays a default: a `-D_WIN32_WINNT=...` or `#define` before `<windows.h>` wins.

use std::path::PathBuf;

use anvil_core::InstallLayout;
use serde::Serialize;

/// `clang.cfg` written into `toolchains\llvm\bin` (C driver).
pub const CLANG_CFG_NAME: &str = "clang.cfg";

pub const CLANG_CFG: &str = "\
# Written by Anvil (`anvil install`); rewritten on every install.
# Write the PE checksum on every link (lld leaves it 0; drivers need it).
# Opt out for one command: --no-default-config --config=x86_64-w64-windows-gnu.cfg
-Wl,-Xlink=-release
";

/// `clang++.cfg` written into `toolchains\llvm\bin`.
pub const CLANGXX_CFG_NAME: &str = "clang++.cfg";

pub const CLANGXX_CFG: &str = "\
# Written by Anvil (`anvil install`); rewritten on every install.
# Link libc++ and libunwind statically so C++ programs and DLLs run without
# libc++.dll / libunwind.dll (sanitizer and OpenMP runtimes stay DLLs), and
# write the PE checksum on every link.
# Opt out for one command: --no-default-config --config=x86_64-w64-windows-gnu.cfg
-static-libstdc++
-static-libgcc
-Wl,-Xlink=-release
";

/// Flags that make one `clang++` command skip [`CLANGXX_CFG`] but keep llvm-mingw's own
/// defaults (target, compiler-rt, libc++, lld): dynamic `libc++.dll`/`libunwind.dll`.
pub const DYNAMIC_CXX_RUNTIME_ARGS: [&str; 2] = ["--no-default-config", "--config=x86_64-w64-windows-gnu.cfg"];

/// Default `_WIN32_WINNT` (Windows 10).
pub const WIN32_WINNT_DEFAULT: &str = "0xa00";
const UPSTREAM_WINNT_LINE: &str = "#define _WIN32_WINNT 0x601";
const ANVIL_WINNT_LINE: &str = "#define _WIN32_WINNT 0xa00 /* Anvil: Windows 10 (llvm-mingw default: 0x601) */";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigReport {
    /// Files created or changed.
    pub written: Vec<PathBuf>,
    /// Files already in Anvil's state.
    pub unchanged: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

pub fn clangxx_cfg_path(layout: &InstallLayout) -> PathBuf {
    layout.toolchain_dir("llvm").join("bin").join(CLANGXX_CFG_NAME)
}

pub fn clang_cfg_path(layout: &InstallLayout) -> PathBuf {
    layout.toolchain_dir("llvm").join("bin").join(CLANG_CFG_NAME)
}

/// Anvil's configuration files and their content.
fn config_files(layout: &InstallLayout) -> [(PathBuf, &'static str); 2] {
    [
        (clang_cfg_path(layout), CLANG_CFG),
        (clangxx_cfg_path(layout), CLANGXX_CFG),
    ]
}

pub fn mingw_header_path(layout: &InstallLayout) -> PathBuf {
    layout.toolchain_dir("llvm").join("include").join("_mingw.h")
}

/// Write Anvil's defaults into the installed toolchain (idempotent). Does nothing
/// when llvm-mingw is not installed.
pub fn apply(layout: &InstallLayout) -> ConfigReport {
    let mut report = ConfigReport::default();
    let bin = layout.toolchain_dir("llvm").join("bin");
    if !bin.is_dir() {
        return report;
    }
    for (cfg, content) in config_files(layout) {
        if std::fs::read_to_string(&cfg).is_ok_and(|t| t == content) {
            report.unchanged.push(cfg);
        } else {
            match std::fs::write(&cfg, content) {
                Ok(()) => report.written.push(cfg),
                Err(e) => report.warnings.push(format!("cannot write {}: {e}", cfg.display())),
            }
        }
    }

    let header = mingw_header_path(layout);
    match std::fs::read(&header) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            match patch_winnt(&text) {
                Patch::Done => report.unchanged.push(header),
                Patch::Changed(new) => match std::fs::write(&header, new) {
                    Ok(()) => report.written.push(header),
                    Err(e) => report.warnings.push(format!("cannot write {}: {e}", header.display())),
                },
                Patch::Unknown => report.warnings.push(format!(
                    "{}: default _WIN32_WINNT line not found; it stays llvm-mingw's (pass -D_WIN32_WINNT=0x0A00 for Windows 10 APIs)",
                    header.display()
                )),
            }
        }
        Err(e) => report.warnings.push(format!("cannot read {}: {e}", header.display())),
    }
    report
}

/// Problems with an installed toolchain's Anvil defaults (for `anvil doctor`).
pub fn check(layout: &InstallLayout) -> Vec<String> {
    let mut problems = Vec::new();
    if !layout.toolchain_dir("llvm").join("bin").is_dir() {
        return problems;
    }
    for (cfg, content) in config_files(layout) {
        if !std::fs::read_to_string(&cfg).is_ok_and(|t| t == content) {
            problems.push(format!(
                "{} is missing or outdated: C++ programs need libc++.dll at run time and PE checksums stay 0 (run `anvil install` again)",
                cfg.display()
            ));
        }
    }
    let header = mingw_header_path(layout);
    if let Ok(bytes) = std::fs::read(&header) {
        if matches!(patch_winnt(&String::from_utf8_lossy(&bytes)), Patch::Changed(_)) {
            problems.push(format!(
                "{} still defaults _WIN32_WINNT to Windows 7 (run `anvil install` again)",
                header.display()
            ));
        }
    }
    problems
}

#[derive(Debug, PartialEq, Eq)]
enum Patch {
    Done,
    Changed(String),
    Unknown,
}

/// Swap the first upstream default `#define _WIN32_WINNT 0x601` (inside its
/// `#ifndef _WIN32_WINNT` guard) for Anvil's; line endings are kept.
fn patch_winnt(text: &str) -> Patch {
    if text.contains(ANVIL_WINNT_LINE) {
        return Patch::Done;
    }
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    for i in 1..lines.len() {
        let line = lines[i].trim_end_matches(['\r', '\n']);
        let guarded = lines[i - 1].trim() == "#ifndef _WIN32_WINNT";
        if guarded && line.trim() == UPSTREAM_WINNT_LINE {
            let ending = &lines[i][line.len()..];
            let replacement = format!("{ANVIL_WINNT_LINE}{ending}");
            let mut out = String::with_capacity(text.len() + 64);
            for (j, l) in lines.iter_mut().enumerate() {
                if j == i {
                    out.push_str(&replacement);
                } else {
                    out.push_str(l);
                }
            }
            return Patch::Changed(out);
        }
    }
    Patch::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str =
        "#ifdef _UCRT\r\n#endif\r\n\r\n#ifndef _WIN32_WINNT\r\n#define _WIN32_WINNT 0x601\r\n#endif\r\n";

    #[test]
    fn winnt_default_is_patched_once_keeping_crlf() {
        let Patch::Changed(out) = patch_winnt(HEADER) else {
            panic!("not patched")
        };
        assert!(out.contains(&format!("{ANVIL_WINNT_LINE}\r\n#endif")), "{out}");
        assert!(!out.contains("0x601\r\n"));
        assert_eq!(
            out.len(),
            HEADER.len() + ANVIL_WINNT_LINE.len() - UPSTREAM_WINNT_LINE.len()
        );
        assert_eq!(patch_winnt(&out), Patch::Done);
        // An unguarded or unknown define is left alone.
        assert_eq!(patch_winnt("#define _WIN32_WINNT 0x601\n"), Patch::Unknown);
        assert_eq!(patch_winnt("nothing\n"), Patch::Unknown);
    }

    #[test]
    fn apply_writes_cfg_and_header_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        assert_eq!(apply(&layout), ConfigReport::default(), "no llvm: nothing to do");

        std::fs::create_dir_all(layout.toolchain_dir("llvm").join("bin")).unwrap();
        std::fs::create_dir_all(layout.toolchain_dir("llvm").join("include")).unwrap();
        std::fs::write(mingw_header_path(&layout), HEADER).unwrap();
        assert_eq!(check(&layout).len(), 3);

        let first = apply(&layout);
        assert_eq!(first.written.len(), 3, "{first:?}");
        assert!(first.warnings.is_empty());
        assert_eq!(std::fs::read_to_string(clangxx_cfg_path(&layout)).unwrap(), CLANGXX_CFG);
        assert_eq!(std::fs::read_to_string(clang_cfg_path(&layout)).unwrap(), CLANG_CFG);
        assert!(check(&layout).is_empty());

        let second = apply(&layout);
        assert!(second.written.is_empty() && second.unchanged.len() == 3, "{second:?}");
    }
}
