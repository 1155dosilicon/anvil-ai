//! Install directory / source root resolution and the on-disk install layout.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

use crate::error::{CoreError, IoContext, Result};
use crate::manifest::MANIFEST_FILE;
use crate::state::STATE_FILE;

/// Environment variable that overrides the install directory.
pub const ANVIL_HOME_ENV: &str = "ANVIL_HOME";

/// Default install directory:
/// `ANVIL_HOME` if set, otherwise `%LOCALAPPDATA%\anvil` (falling back to
/// `%USERPROFILE%\AppData\Local\anvil`).
pub fn default_install_dir() -> Result<PathBuf> {
    default_install_dir_with(|key| std::env::var_os(key))
}

/// Testable variant of [`default_install_dir`] with an injectable environment lookup.
pub fn default_install_dir_with(get: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    let non_empty = |key: &str| get(key).filter(|v| !v.is_empty());

    if let Some(home) = non_empty(ANVIL_HOME_ENV) {
        return Ok(PathBuf::from(home));
    }

    if let Some(local) = non_empty("LOCALAPPDATA") {
        return Ok(PathBuf::from(local).join("anvil"));
    }
    if let Some(profile) = non_empty("USERPROFILE") {
        return Ok(PathBuf::from(profile).join("AppData").join("Local").join("anvil"));
    }
    Err(CoreError::Environment(
        "the install directory (%LOCALAPPDATA% is not set; use --dest or ANVIL_HOME)".into(),
    ))
}

/// `--dest` if given (made absolute), otherwise [`default_install_dir`].
pub fn resolve_install_dir(dest: Option<&Path>) -> Result<PathBuf> {
    match dest {
        Some(dest) => absolutize_dir(dest),
        None => default_install_dir().and_then(|p| absolutize(&p)),
    }
}

/// Resolve the directory of an existing Anvil installation:
/// 1. `--dest` if explicitly provided;
/// 2. `ANVIL_HOME` if set and non-empty;
/// 3. `<current_exe>/../..` if it contains `state.json` (running from `<ANVIL_HOME>\bin\anvil.exe`);
/// 4. the default (`%LOCALAPPDATA%\anvil`).
pub fn resolve_existing_install_dir(dest: Option<&Path>) -> Result<PathBuf> {
    let exe = std::env::current_exe().ok();
    resolve_existing_install_dir_with(dest, exe.as_deref(), |key| std::env::var_os(key))
}

/// Testable variant of [`resolve_existing_install_dir`].
pub fn resolve_existing_install_dir_with(
    dest: Option<&Path>,
    current_exe: Option<&Path>,
    get: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    if let Some(dest) = dest {
        return absolutize_dir(dest);
    }
    if let Some(home) = get(ANVIL_HOME_ENV).filter(|v| !v.is_empty()) {
        return absolutize(&PathBuf::from(home));
    }
    if let Some(candidate) = current_exe.and_then(|exe| exe.parent()).and_then(Path::parent) {
        if candidate.join(STATE_FILE).is_file() {
            return absolutize(candidate);
        }
    }
    default_install_dir_with(get).and_then(|p| absolutize(&p))
}

/// Directory holding `manifest.json` and `bundles/`:
/// `--from` if given, otherwise the directory of the running executable
/// (or its parent, if the executable lives in a `bin/`-style subfolder of the USB drive).
pub fn detect_source_root(from: Option<&Path>) -> Result<PathBuf> {
    if let Some(from) = from {
        return absolutize_dir(from);
    }
    let exe = std::env::current_exe().at("current executable")?;
    let exe_dir = exe
        .parent()
        .ok_or_else(|| CoreError::Environment("the directory of the running executable".into()))?;
    if !exe_dir.join(MANIFEST_FILE).is_file() {
        if let Some(parent) = exe_dir.parent() {
            if parent.join(MANIFEST_FILE).is_file() {
                return Ok(parent.to_path_buf());
            }
        }
    }
    Ok(exe_dir.to_path_buf())
}

/// Make a path absolute without touching the filesystem (no symlink resolution).
pub fn absolutize(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path).at(path)
}

/// [`absolutize`] for directory arguments (`--usb`, `--from`, `--dest`): a bare drive
/// (`E:`) means the root of that drive (`E:\`), not the drive's current directory.
pub fn absolutize_dir(path: &Path) -> Result<PathBuf> {
    let mut components = path.components();
    match (components.next(), components.next()) {
        (Some(Component::Prefix(prefix)), None) if matches!(prefix.kind(), Prefix::Disk(_)) => {
            let mut root = path.as_os_str().to_os_string();
            root.push(std::path::MAIN_SEPARATOR_STR);
            absolutize(Path::new(&root))
        }
        _ => absolutize(path),
    }
}

/// `true` if one path contains the other (or both are the same directory).
///
/// The deepest existing ancestor of each path is canonicalized (resolving `subst`
/// drives, junctions, symlinks and 8.3 names), and components are compared
/// case-insensitively, as NTFS does.
pub fn paths_overlap(a: &Path, b: &Path) -> bool {
    let (a, b) = (comparison_key(a), comparison_key(b));
    a.starts_with(&b) || b.starts_with(&a)
}

fn comparison_key(path: &Path) -> Vec<String> {
    let mut existing = path;
    let mut missing = Vec::new();
    let mut full = loop {
        if let Ok(canonical) = fs::canonicalize(existing) {
            break canonical;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_os_string());
                existing = parent;
            }
            _ => break existing.to_path_buf(),
        }
    };
    full.extend(missing.iter().rev());
    full.components()
        .filter_map(|c| match c {
            // `\\?\C:` (canonical) and `C:` (lexical) name the same drive.
            Component::Prefix(p) => Some(match p.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => format!("{}:", char::from(d).to_ascii_lowercase()),
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(
                    r"\\{}\{}",
                    server.to_string_lossy().to_lowercase(),
                    share.to_string_lossy().to_lowercase()
                ),
                _ => p.as_os_str().to_string_lossy().to_lowercase(),
            }),
            Component::RootDir | Component::CurDir => None,
            other => Some(other.as_os_str().to_string_lossy().to_lowercase()),
        })
        .collect()
}

/// `true` if `path` is a non-empty relative path made only of normal components
/// (no root, drive prefix, `..`). Both `/` and `\` are treated as separators.
pub fn is_safe_relative_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with(['/', '\\']) {
        return false;
    }
    let mut normal = 0usize;
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return false,
            p if p.contains(':') => return false,
            _ => normal += 1,
        }
    }
    normal > 0
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// `true` if `name` can safely be used as a single path component (bundle ids, tool names).
pub fn is_safe_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0'])
}

/// Directory of `ANVIL_HOME` that holds every bundle (`toolchains/<name>`).
pub const TOOLCHAINS_DIR: &str = "toolchains";

/// Check a bundle `target_subdir` and return its directory name.
///
/// It must be exactly `toolchains/<name>` (either separator): any other target
/// could replace one of the layout's own directories (`toolchains`, `backups`,
/// `cargo-home`, ...) or another bundle when the bundle is installed. `<name>`
/// must be a plain component that does not start with `.` (reserved for the
/// extractor's `.tmp-<id>` / `.old-<id>` directories) and does not end with a dot
/// or a space (Windows would strip them and alias another name).
pub fn check_target_subdir(target_subdir: &str) -> std::result::Result<&str, String> {
    let parts: Vec<&str> = target_subdir
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let invalid = |why: &str| Err(format!("target_subdir '{target_subdir}' {why}"));
    match parts.as_slice() {
        [dir, name] if dir.eq_ignore_ascii_case(TOOLCHAINS_DIR) => {
            let bad_char = name.chars().any(|c| c.is_control() || "<>\"|?*".contains(c));
            if !is_safe_component(name) || bad_char || name.starts_with('.') || name.ends_with(['.', ' ']) {
                return invalid("must name a plain directory under toolchains/");
            }
            if target_subdir.starts_with(['/', '\\']) {
                return invalid("must be relative");
            }
            Ok(name)
        }
        _ => invalid("must be toolchains/<name>"),
    }
}

/// Check the `(id, target_subdir)` pairs of bundles that are installed together:
/// every target is valid ([`check_target_subdir`]), and no two bundles share an id
/// or a target directory. Both comparisons ignore case, like NTFS.
pub fn check_bundle_targets<'a>(
    bundles: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> std::result::Result<(), String> {
    let mut ids: HashMap<String, &str> = HashMap::new();
    let mut targets: HashMap<String, &str> = HashMap::new();
    for (id, target) in bundles {
        let name = check_target_subdir(target).map_err(|e| format!("bundle '{id}': {e}"))?;
        if let Some(other) = ids.insert(id.to_lowercase(), id) {
            return Err(format!(
                "bundle ids '{other}' and '{id}' name the same directory (ids are case-insensitive)"
            ));
        }
        if let Some(other) = targets.insert(name.to_lowercase(), id) {
            return Err(format!(
                "bundles '{other}' and '{id}' would be installed into the same directory ('{target}')"
            ));
        }
    }
    Ok(())
}

/// Layout of an Anvil installation (`ANVIL_HOME`).
///
/// ```text
/// ANVIL_HOME/
/// ├── bin/            anvil(.exe) + multicall shims
/// ├── toolchains/     extracted bundles (llvm, rust, build-tools, ...)
/// ├── cargo-home/     CARGO_HOME used by the shims
/// ├── skills/         canonical agent skills (`<name>.md`)
/// ├── backups/        copies of agent config files taken before every change
/// ├── cache/          small runtime caches (e.g. `net-status`)
/// └── state.json
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallLayout {
    root: PathBuf,
}

impl InstallLayout {
    /// Top-level entries Anvil creates in `ANVIL_HOME` (including the temp file
    /// written by [`crate::InstallState::save`]). Anything else belongs to the user.
    pub const MANAGED_ENTRIES: &'static [&'static str] = &[
        "bin",
        TOOLCHAINS_DIR,
        "cargo-home",
        "skills",
        "backups",
        "cache",
        STATE_FILE,
        "state.json.tmp",
    ];

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// [`Self::MANAGED_ENTRIES`] joined to the root.
    pub fn managed_entries(&self) -> Vec<PathBuf> {
        Self::MANAGED_ENTRIES.iter().map(|name| self.root.join(name)).collect()
    }

    /// Names of the root's entries that are not part of the layout (compared
    /// case-insensitively, like NTFS), sorted. A missing root has none.
    pub fn foreign_entries(&self) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut foreign = Vec::new();
        for entry in entries {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !Self::MANAGED_ENTRIES.iter().any(|m| m.eq_ignore_ascii_case(&name)) {
                foreign.push(name);
            }
        }
        foreign.sort();
        Ok(foreign)
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.root.join("bin")
    }

    pub fn toolchains_dir(&self) -> PathBuf {
        self.root.join(TOOLCHAINS_DIR)
    }

    /// `toolchains/<name>`.
    pub fn toolchain_dir(&self, name: &str) -> PathBuf {
        self.toolchains_dir().join(name)
    }

    /// Directory a bundle with the given `target_subdir` is extracted to.
    pub fn bundle_dir(&self, target_subdir: &str) -> PathBuf {
        let mut dir = self.root.clone();
        for part in target_subdir.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".") {
            dir.push(part);
        }
        dir
    }

    pub fn cargo_home(&self) -> PathBuf {
        self.root.join("cargo-home")
    }

    /// `skills/` – canonical copies of the embedded agent skills.
    pub fn skills_dir(&self) -> PathBuf {
        self.root.join("skills")
    }

    /// `backups/` – agent configuration files saved before anvil modified them.
    pub fn backups_dir(&self) -> PathBuf {
        self.root.join("backups")
    }

    pub fn state_file(&self) -> PathBuf {
        self.root.join(STATE_FILE)
    }

    /// `bin/anvil(.exe)` – the multicall binary all shims point to.
    pub fn anvil_exe(&self) -> PathBuf {
        self.shim_path("anvil")
    }

    /// `bin/<tool>(.exe)`.
    pub fn shim_path(&self, tool: &str) -> PathBuf {
        self.bin_dir().join(format!("{tool}{}", std::env::consts::EXE_SUFFIX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn anvil_home_overrides_everything() {
        let dir = default_install_dir_with(env(&[
            ("ANVIL_HOME", r"D:\anvil-custom"),
            ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
        ]))
        .unwrap();
        assert_eq!(dir, PathBuf::from(r"D:\anvil-custom"));
    }

    #[test]
    fn empty_anvil_home_is_ignored() {
        let dir = default_install_dir_with(env(&[("ANVIL_HOME", ""), ("LOCALAPPDATA", r"C:\la")])).unwrap();
        assert_eq!(dir, PathBuf::from(r"C:\la").join("anvil"));
    }

    #[test]
    fn platform_default_dir() {
        let dir = default_install_dir_with(env(&[("LOCALAPPDATA", r"C:\Users\u\AppData\Local")])).unwrap();
        assert_eq!(dir, PathBuf::from(r"C:\Users\u\AppData\Local\anvil"));
        let dir = default_install_dir_with(env(&[("USERPROFILE", r"C:\Users\u")])).unwrap();
        assert_eq!(dir, PathBuf::from(r"C:\Users\u\AppData\Local\anvil"));
        assert!(default_install_dir_with(env(&[])).is_err());
    }

    #[test]
    fn safe_relative_paths() {
        assert!(is_safe_relative_path("bundles/windows-x86_64/llvm-mingw.tar.zst"));
        assert!(is_safe_relative_path("toolchains/llvm"));
        assert!(is_safe_relative_path(r"toolchains\llvm"));
        assert!(is_safe_relative_path("./toolchains/llvm"));
        assert!(!is_safe_relative_path(""));
        assert!(!is_safe_relative_path("."));
        assert!(!is_safe_relative_path("/etc/passwd"));
        assert!(!is_safe_relative_path(r"\\server\share"));
        assert!(!is_safe_relative_path("C:/Windows"));
        assert!(!is_safe_relative_path("toolchains/../../etc"));
        assert!(!is_safe_relative_path(r"toolchains\..\x"));
    }

    #[test]
    fn safe_components() {
        assert!(is_safe_component("llvm"));
        assert!(is_safe_component("build-tools"));
        assert!(!is_safe_component(""));
        assert!(!is_safe_component(".."));
        assert!(!is_safe_component("a/b"));
        assert!(!is_safe_component(r"a\b"));
    }

    #[test]
    fn target_subdir_must_be_a_single_toolchains_entry() {
        // Every layout shipped today.
        for ok in [
            "toolchains/llvm",
            "toolchains/rust",
            "toolchains/build-tools",
            "toolchains/crates",
            r"toolchains\llvm",
            "./toolchains/llvm",
            "toolchains/llvm/",
            "Toolchains/llvm",
        ] {
            assert!(check_target_subdir(ok).is_ok(), "{ok}");
        }
        assert_eq!(check_target_subdir("toolchains/build-tools"), Ok("build-tools"));
        for bad in [
            "",
            "toolchains",
            "backups",
            "cargo-home",
            "bin",
            "skills",
            "state.json",
            "llvm",
            "cargo-home/registry",
            "toolchains/a/b",
            "toolchains/..",
            "toolchains/...",
            "toolchains/x.",
            "toolchains/x ",
            "toolchains/.tmp-llvm",
            "toolchains/.old-llvm",
            "toolchains/a:b",
            "toolchains/a*b",
            "/toolchains/llvm",
            r"\toolchains\llvm",
            "C:toolchains/llvm",
            "../toolchains/llvm",
        ] {
            assert!(check_target_subdir(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn bundle_targets_cannot_collide() {
        let builtin = [
            ("llvm", "toolchains/llvm"),
            ("rust", "toolchains/rust"),
            ("build-tools", "toolchains/build-tools"),
            ("crates", "toolchains/crates"),
        ];
        check_bundle_targets(builtin).unwrap();

        let err = check_bundle_targets([("a", "toolchains/x"), ("b", "toolchains/x")]).unwrap_err();
        assert!(err.contains("same directory"), "{err}");
        let err = check_bundle_targets([("a", "toolchains/x"), ("b", r"Toolchains\X")]).unwrap_err();
        assert!(err.contains("same directory"), "{err}");
        let err = check_bundle_targets([("llvm", "toolchains/llvm"), ("LLVM", "toolchains/llvm2")]).unwrap_err();
        assert!(err.contains("case-insensitive"), "{err}");
        let err = check_bundle_targets([("a", "toolchains/a"), ("b", "toolchains")]).unwrap_err();
        assert!(err.contains("bundle 'b'"), "{err}");
    }

    #[test]
    fn bare_drive_means_drive_root() {
        assert_eq!(absolutize_dir(Path::new("C:")).unwrap(), PathBuf::from(r"C:\"));
        assert_eq!(absolutize_dir(Path::new("e:")).unwrap(), PathBuf::from(r"e:\"));
        assert_eq!(absolutize_dir(Path::new(r"C:\x")).unwrap(), PathBuf::from(r"C:\x"));
        // Anything else behaves like `absolutize`.
        assert_eq!(
            absolutize_dir(Path::new("rel")).unwrap(),
            absolutize(Path::new("rel")).unwrap()
        );
        let from_dest = resolve_existing_install_dir_with(Some(Path::new("D:")), None, env(&[])).unwrap();
        assert_eq!(from_dest, PathBuf::from(r"D:\"));
    }

    #[test]
    fn overlap_ignores_case_and_follows_existing_ancestors() {
        let tmp = tempfile::tempdir().unwrap();
        let usb = tmp.path().join("Overlap").join("usb");
        std::fs::create_dir_all(&usb).unwrap();
        let upper = PathBuf::from(usb.display().to_string().to_uppercase());
        assert!(paths_overlap(&usb, &upper.join("INNER")));
        assert!(paths_overlap(&upper.join("inner").join("deeper"), &usb));
        assert!(paths_overlap(&usb, &usb));
        assert!(!paths_overlap(&usb, &tmp.path().join("overlap").join("usb2")));
        assert!(!paths_overlap(&usb, &tmp.path().join("other")));
    }

    #[test]
    fn foreign_entries_ignore_the_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("home"));
        assert!(layout.foreign_entries().unwrap().is_empty(), "missing root");
        for dir in ["toolchains", "Cargo-Home", "cache"] {
            std::fs::create_dir_all(layout.root().join(dir)).unwrap();
        }
        std::fs::write(layout.state_file(), "{}").unwrap();
        assert!(layout.foreign_entries().unwrap().is_empty());
        std::fs::write(layout.root().join("notes.txt"), "mine").unwrap();
        std::fs::create_dir_all(layout.root().join("Projects")).unwrap();
        assert_eq!(layout.foreign_entries().unwrap(), vec!["Projects", "notes.txt"]);
        assert_eq!(layout.managed_entries().len(), InstallLayout::MANAGED_ENTRIES.len());
        assert!(layout.managed_entries().contains(&layout.state_file()));
        assert!(layout.managed_entries().contains(&layout.backups_dir()));
    }

    #[test]
    fn layout_paths() {
        let l = InstallLayout::new(PathBuf::from("root"));
        assert_eq!(l.bin_dir(), Path::new("root").join("bin"));
        assert_eq!(l.state_file(), Path::new("root").join("state.json"));
        assert_eq!(
            l.bundle_dir("toolchains/llvm"),
            Path::new("root").join("toolchains").join("llvm")
        );
        assert_eq!(l.toolchain_dir("rust"), l.bundle_dir("toolchains/rust"));
        assert_eq!(
            l.shim_path("cmake"),
            Path::new("root")
                .join("bin")
                .join(format!("cmake{}", std::env::consts::EXE_SUFFIX))
        );
    }

    #[test]
    fn existing_install_dir_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let installed = tmp.path().join("custom-anvil");
        let exe = installed
            .join("bin")
            .join(format!("anvil{}", std::env::consts::EXE_SUFFIX));
        let explicit = tmp.path().join("explicit-dest");
        let env_home = tmp.path().join("env-home");
        let local_app = tmp.path().join("local-app");

        let default_env = || env(&[("LOCALAPPDATA", local_app.to_str().unwrap())]);

        // Without state.json next to exe/../.., fall back to %LOCALAPPDATA%\anvil.
        let dir = resolve_existing_install_dir_with(None, Some(&exe), default_env()).unwrap();
        assert_eq!(dir, absolutize(&local_app.join("anvil")).unwrap());

        // Once state.json exists in exe/../.., exe location wins over default.
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(installed.join(STATE_FILE), "{}").unwrap();
        let dir = resolve_existing_install_dir_with(None, Some(&exe), default_env()).unwrap();
        assert_eq!(dir, absolutize(&installed).unwrap());

        // Empty ANVIL_HOME is ignored so exe/../.. still wins.
        let dir = resolve_existing_install_dir_with(
            None,
            Some(&exe),
            env(&[("ANVIL_HOME", ""), ("LOCALAPPDATA", local_app.to_str().unwrap())]),
        )
        .unwrap();
        assert_eq!(dir, absolutize(&installed).unwrap());

        // Non-empty ANVIL_HOME overrides exe/../..
        let dir = resolve_existing_install_dir_with(
            None,
            Some(&exe),
            env(&[
                ("ANVIL_HOME", env_home.to_str().unwrap()),
                ("LOCALAPPDATA", local_app.to_str().unwrap()),
            ]),
        )
        .unwrap();
        assert_eq!(dir, absolutize(&env_home).unwrap());

        // Explicit --dest overrides both ANVIL_HOME and exe/../..
        let dir = resolve_existing_install_dir_with(
            Some(&explicit),
            Some(&exe),
            env(&[
                ("ANVIL_HOME", env_home.to_str().unwrap()),
                ("LOCALAPPDATA", local_app.to_str().unwrap()),
            ]),
        )
        .unwrap();
        assert_eq!(dir, absolutize(&explicit).unwrap());
    }
}
