//! Coexistence with rustup.
//!
//! `ANVIL_HOME\bin` comes first on the user `PATH`, so Anvil's `cargo`/`rustc` shims
//! shadow rustup's proxies everywhere. Two rustup features would then silently break:
//! `cargo +nightly ...` and a project's `rust-toolchain(.toml)` pin. The shims route
//! both to rustup when it is installed ([`route`]), and say so when it is not.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use anvil_core::InstallLayout;

use crate::dispatch::{
    ToolEnv, CMAKE_POLICY_MIN, CMAKE_POLICY_MIN_VAR, GNULLVM_CXXSTDLIB, GNULLVM_CXXSTDLIB_VAR, GNULLVM_RUSTFLAGS,
    GNULLVM_RUSTFLAGS_VAR, GNU_RUSTFLAGS, GNU_RUSTFLAGS_VAR, TOOL_ENV_MARKER,
};

/// Tools rustup has proxies for (and that `+toolchain` / toolchain files apply to).
pub const RUSTUP_PROXIES: &[&str] = &[
    "cargo",
    "rustc",
    "rustdoc",
    "rustfmt",
    "rust-analyzer",
    "cargo-clippy",
    "clippy-driver",
];

/// `1` = always use Anvil's toolchain, even in a project with a `rust-toolchain` file.
pub const IGNORE_TOOLCHAIN_FILE_VAR: &str = "ANVIL_IGNORE_RUST_TOOLCHAIN";

/// How a shim invocation of a Rust tool is served.
#[derive(Debug)]
pub enum Route {
    /// Anvil's own toolchain.
    Anvil,
    /// Anvil's own toolchain, after printing a note.
    AnvilNote(String),
    /// Anvil's own toolchain without the leading `+toolchain` argument (it names Anvil's).
    AnvilStripped(String),
    /// rustup's proxy, with Anvil's variables removed from the environment.
    Rustup { cmd: Box<Command>, note: Option<String> },
    /// Cannot be served (`+toolchain` without rustup).
    Refuse(String),
}

/// Inputs of [`decide`] (separate from the process environment so they can be tested).
#[derive(Debug, Default, Clone)]
pub struct Context {
    /// rustup's proxy directory (`%USERPROFILE%\.cargo\bin`), if rustup is installed.
    pub rustup_bin: Option<PathBuf>,
    /// Started by another Anvil tool ([`TOOL_ENV_MARKER`]): a nested `rustc`/`cargo` must
    /// keep using the toolchain of the build that started it.
    pub nested: bool,
    /// [`IGNORE_TOOLCHAIN_FILE_VAR`] is set.
    pub ignore_file: bool,
    /// `RUSTUP_TOOLCHAIN` from the environment.
    pub rustup_toolchain: Option<String>,
    /// Nearest `rust-toolchain(.toml)` from the current directory up.
    pub toolchain_file: Option<PathBuf>,
}

/// What to do, without side effects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Anvil,
    AnvilNote(String),
    AnvilStripped(String),
    Rustup { proxy: PathBuf, note: Option<String> },
    Refuse(String),
}

/// Pick the toolchain for `tool args`.
pub fn decide(tool: &str, args: &[OsString], ctx: &Context) -> Decision {
    if !RUSTUP_PROXIES.contains(&tool) {
        return Decision::Anvil;
    }
    let proxy = ctx
        .rustup_bin
        .as_ref()
        .map(|dir| dir.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX)))
        .filter(|p| p.is_file());
    let plus = args
        .first()
        .and_then(|a| a.to_str())
        .and_then(|a| a.strip_prefix('+'))
        .filter(|t| !t.is_empty());
    if let Some(name) = plus {
        return match proxy {
            Some(proxy) => Decision::Rustup { proxy, note: None },
            None if name == "stable" => Decision::AnvilStripped(format!(
                "rustup is not installed: `+{name}` runs Anvil's own (stable) Rust toolchain"
            )),
            None => Decision::Refuse(format!(
                "`{tool} +{name}` selects a rustup toolchain, but rustup is not installed; Anvil ships a \
                 single stable Rust toolchain: run the command without `+{name}` (or install rustup)"
            )),
        };
    }
    // rust-analyzer is not in rustup's default profile: a pinned toolchain often lacks
    // it, and an editor is better served by Anvil's than by rustup's "not installed".
    if ctx.nested || ctx.ignore_file || tool == "rust-analyzer" {
        return Decision::Anvil;
    }
    let reason = match (&ctx.rustup_toolchain, &ctx.toolchain_file) {
        (Some(t), _) if !t.trim().is_empty() => format!("RUSTUP_TOOLCHAIN={t}"),
        (_, Some(file)) => file.display().to_string(),
        _ => return Decision::Anvil,
    };
    // Only the commands people type get a note; `rustfmt` & co. are run by editors.
    let chatty = matches!(tool, "cargo" | "rustc");
    match proxy {
        Some(proxy) => Decision::Rustup {
            proxy,
            note: chatty.then(|| {
                format!(
                    "{reason} pins a Rust toolchain: running rustup's {tool} \
                     (set {IGNORE_TOOLCHAIN_FILE_VAR}=1 to use Anvil's toolchain)"
                )
            }),
        },
        None if chatty => Decision::AnvilNote(format!(
            "{reason} is ignored: rustup is not installed, using Anvil's Rust toolchain"
        )),
        None => Decision::Anvil,
    }
}

/// [`decide`] for the running shim, turned into a ready-to-run command.
pub fn route(layout: &InstallLayout, tool: &str, args: &[OsString]) -> Route {
    if !RUSTUP_PROXIES.contains(&tool) {
        return Route::Anvil;
    }
    // Inside a build (`cargo` -> `rustc` for every crate) only `+toolchain` can change
    // anything: skip the file-system probing.
    let nested = std::env::var_os(TOOL_ENV_MARKER).is_some();
    let plus = args
        .first()
        .and_then(|a| a.to_str())
        .is_some_and(|a| a.starts_with('+'));
    if nested && !plus {
        return Route::Anvil;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let ctx = Context {
        rustup_bin: find_rustup_bin(layout),
        nested,
        ignore_file: std::env::var_os(IGNORE_TOOLCHAIN_FILE_VAR).is_some_and(|v| !v.is_empty() && v != "0"),
        rustup_toolchain: std::env::var("RUSTUP_TOOLCHAIN").ok(),
        toolchain_file: find_toolchain_file(&cwd),
    };
    match decide(tool, args, &ctx) {
        Decision::Anvil => Route::Anvil,
        Decision::AnvilNote(n) => Route::AnvilNote(n),
        Decision::AnvilStripped(n) => Route::AnvilStripped(n),
        Decision::Refuse(m) => Route::Refuse(m),
        Decision::Rustup { proxy, note } => {
            let mut cmd = Command::new(proxy);
            cmd.args(args);
            strip_anvil_env(&mut cmd, layout);
            Route::Rustup {
                cmd: Box::new(cmd),
                note,
            }
        }
    }
}

/// Nearest `rust-toolchain` / `rust-toolchain.toml` in `dir` or its ancestors (rustup's
/// own lookup starts from the current directory too).
pub fn find_toolchain_file(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find_map(|d| {
        ["rust-toolchain", "rust-toolchain.toml"]
            .iter()
            .map(|name| d.join(name))
            .find(|p| p.is_file())
    })
}

/// Case- and separator-insensitive containment check on Windows (`/` == `\`, case-folded).
fn path_is_under(path: &Path, root: &Path) -> bool {
    let p = crate::winpath::normalize_entry(&path.to_string_lossy());
    let r = crate::winpath::normalize_entry(&root.to_string_lossy());
    if r.is_empty() {
        return false;
    }
    p == r || p.starts_with(&format!("{}\\", r.trim_end_matches('\\')))
}

/// rustup's proxy directory: the one holding `rustup.exe`, from (in order) the user's
/// own `CARGO_HOME`, `%USERPROFILE%\.cargo\bin` and `PATH`. Anvil's directories never
/// count.
pub fn find_rustup_bin(layout: &InstallLayout) -> Option<PathBuf> {
    let rustup = format!("rustup{}", std::env::consts::EXE_SUFFIX);
    let ours = |dir: &Path| path_is_under(dir, layout.root());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("CARGO_HOME").filter(|h| !h.is_empty()) {
        candidates.push(PathBuf::from(home).join("bin"));
    }
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()) {
        candidates.push(PathBuf::from(profile).join(".cargo").join("bin"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path));
    }
    candidates
        .into_iter()
        .find(|dir| !ours(dir) && dir.join(&rustup).is_file())
}

/// Remove what Anvil added to this process' environment (`anvil env`, or a parent
/// Anvil tool): its variables when they still hold Anvil's values, compiler variables
/// pointing into `ANVIL_HOME`, and `toolchains\*\bin` on `PATH`.
fn strip_anvil_env(cmd: &mut Command, layout: &InstallLayout) {
    let anvil = ToolEnv::with_base_path(layout, None);
    for (key, value) in &anvil.vars {
        if key == "PATH" {
            continue;
        }
        if let Some(cur) = std::env::var_os(key) {
            if cur == *value || crate::winpath::entries_equal(&cur.to_string_lossy(), &value.to_string_lossy()) {
                cmd.env_remove(key);
            }
        }
    }
    // `ToolEnv` leaves these out when they are already set, which they are inside an Anvil
    // tool (set by the parent): compare with Anvil's own values instead.
    for (key, anvil_value) in [
        (CMAKE_POLICY_MIN_VAR, CMAKE_POLICY_MIN),
        (GNULLVM_RUSTFLAGS_VAR, GNULLVM_RUSTFLAGS),
        (GNULLVM_CXXSTDLIB_VAR, GNULLVM_CXXSTDLIB),
        (GNU_RUSTFLAGS_VAR, GNU_RUSTFLAGS),
    ] {
        if std::env::var_os(key).is_some_and(|v| v == anvil_value) {
            cmd.env_remove(key);
        }
    }
    for key in [
        "CC",
        "CXX",
        "RUSTC",
        "RUSTDOC",
        "RUST_SRC_PATH",
        "CARGO_HOME",
        "CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER",
        "CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER",
        TOOL_ENV_MARKER,
    ] {
        if std::env::var_os(key).is_some_and(|v| path_is_under(Path::new(&v), layout.root()) || key == TOOL_ENV_MARKER)
        {
            cmd.env_remove(key);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        let toolchains = layout.toolchains_dir();
        let kept: Vec<PathBuf> = std::env::split_paths(&path)
            .filter(|d| !path_is_under(d, &toolchains))
            .collect();
        if let Ok(joined) = std::env::join_paths(kept) {
            cmd.env("PATH", joined);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(xs: &[&str]) -> Vec<OsString> {
        xs.iter().map(OsString::from).collect()
    }

    fn rustup_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for t in ["rustup", "cargo", "rustc"] {
            std::fs::write(dir.path().join(format!("{t}{}", std::env::consts::EXE_SUFFIX)), b"x").unwrap();
        }
        dir
    }

    #[test]
    fn plus_toolchain_goes_to_rustup_or_is_refused() {
        let dir = rustup_dir();
        let with = Context {
            rustup_bin: Some(dir.path().to_path_buf()),
            ..Context::default()
        };
        match decide("cargo", &os(&["+nightly", "build"]), &with) {
            Decision::Rustup { proxy, note } => {
                assert!(proxy.ends_with(format!("cargo{}", std::env::consts::EXE_SUFFIX)));
                assert_eq!(note, None);
            }
            other => panic!("{other:?}"),
        }
        // Even from inside an Anvil build: `+toolchain` is an explicit request.
        let nested = Context { nested: true, ..with };
        assert!(matches!(
            decide("cargo", &os(&["+nightly"]), &nested),
            Decision::Rustup { .. }
        ));

        let without = Context::default();
        assert!(matches!(
            decide("cargo", &os(&["+nightly", "build"]), &without),
            Decision::Refuse(m) if m.contains("rustup is not installed")
        ));
        assert!(matches!(
            decide("cargo", &os(&["+stable", "build"]), &without),
            Decision::AnvilStripped(_)
        ));
        // Not a rustup proxy: never routed.
        assert_eq!(decide("clang", &os(&["+nightly"]), &with_none()), Decision::Anvil);
    }

    fn with_none() -> Context {
        Context::default()
    }

    #[test]
    fn toolchain_files_are_honoured_at_top_level_only() {
        let dir = rustup_dir();
        let project = tempfile::tempdir().unwrap();
        let sub = project.path().join("crates").join("a");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(
            project.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"stable\"\n",
        )
        .unwrap();
        let file = find_toolchain_file(&sub).expect("found from a subdirectory");
        assert!(file.ends_with("rust-toolchain.toml"));

        let ctx = Context {
            rustup_bin: Some(dir.path().to_path_buf()),
            toolchain_file: Some(file.clone()),
            ..Context::default()
        };
        match decide("cargo", &os(&["build"]), &ctx) {
            Decision::Rustup { note: Some(n), .. } => assert!(n.contains(IGNORE_TOOLCHAIN_FILE_VAR), "{n}"),
            other => panic!("{other:?}"),
        }
        // rustfmt is delegated quietly (editors run it).
        let dir_has_rustfmt = dir.path().join(format!("rustfmt{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&dir_has_rustfmt, b"x").unwrap();
        assert!(matches!(
            decide("rustfmt", &os(&["a.rs"]), &ctx),
            Decision::Rustup { note: None, .. }
        ));
        // rust-analyzer keeps Anvil's (rustup's default profile does not include it).
        std::fs::write(
            dir.path()
                .join(format!("rust-analyzer{}", std::env::consts::EXE_SUFFIX)),
            b"x",
        )
        .unwrap();
        assert_eq!(decide("rust-analyzer", &[], &ctx), Decision::Anvil);
        assert!(matches!(
            decide("rust-analyzer", &os(&["+nightly"]), &ctx),
            Decision::Rustup { .. }
        ));
        // Nested in an Anvil build, or opted out: Anvil's toolchain.
        let nested = Context {
            nested: true,
            ..ctx.clone()
        };
        assert_eq!(decide("rustc", &os(&["a.rs"]), &nested), Decision::Anvil);
        let ignored = Context {
            ignore_file: true,
            ..ctx.clone()
        };
        assert_eq!(decide("cargo", &os(&["build"]), &ignored), Decision::Anvil);
        // No rustup: a note, Anvil's toolchain.
        let no_rustup = Context {
            rustup_bin: None,
            ..ctx
        };
        assert!(matches!(
            decide("cargo", &os(&["build"]), &no_rustup),
            Decision::AnvilNote(n) if n.contains("ignored")
        ));
        assert_eq!(decide("rustfmt", &os(&["a.rs"]), &no_rustup), Decision::Anvil);
        // Nothing pinned.
        assert_eq!(decide("cargo", &os(&["build"]), &Context::default()), Decision::Anvil);
    }

    #[test]
    fn rustup_toolchain_variable_counts_as_a_pin() {
        let dir = rustup_dir();
        let ctx = Context {
            rustup_bin: Some(dir.path().to_path_buf()),
            rustup_toolchain: Some("nightly".into()),
            ..Context::default()
        };
        assert!(matches!(decide("rustc", &os(&["-V"]), &ctx), Decision::Rustup { .. }));
    }

    #[test]
    fn path_is_under_handles_windows_case_and_separators() {
        let root = Path::new(r"C:\Users\Eli\AppData\Local\anvil");
        assert!(path_is_under(
            Path::new("c:/users/eli/appdata/local/ANVIL/toolchains/llvm/bin"),
            root
        ));
        assert!(path_is_under(Path::new(r"C:\Users\Eli\AppData\Local\anvil\"), root));
        assert!(!path_is_under(
            Path::new(r"C:\Users\Eli\AppData\Local\anvil2\bin"),
            root
        ));
    }
}
