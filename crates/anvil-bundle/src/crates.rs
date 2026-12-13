//! Offline crates bundle: a pre-populated Cargo registry cache.
//!
//! `cargo fetch` is run (online) with the Cargo of the drive's `rust` bundle and an
//! empty `CARGO_HOME`, once per curated crate and once per registered project
//! (`--locked`, so their exact `Cargo.lock` versions are kept). The resulting
//! `registry/index` (sparse index cache) and `registry/cache` (`.crate` files) are
//! packed as the `crates` bundle; `anvil install` merges them into
//! `ANVIL_HOME\cargo-home`, so `cargo build --offline` works without internet while
//! online builds keep using crates.io normally.
//!
//! The cache layout (`index.crates.io-<hash>` directory, index cache format) belongs
//! to the Cargo version that wrote it, which is why the bundle is always produced
//! with the Cargo that ships on the same drive.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anvil_core::archive::rename_with_retry;
use anvil_core::text::decode_text;
use anvil_core::{extract_bundle_streaming, ExtractRequest, Manifest, Platform, StderrProgress, MANIFEST_FILE};
use serde::{Deserialize, Serialize};

use crate::error::{BundleError, Result};
use crate::recipe::{CrateSpec, CratesRecipe};
use crate::usb::{pack_bundle, write_file_atomic, PackReport, PackRequest};

/// Projects whose `Cargo.lock` is fetched on every crates sync (paths on the build PC).
pub const CRATES_PROJECTS_FILE: &str = "crates-projects.json";

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> BundleError + '_ {
    move |source| BundleError::Io {
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CratesProjects {
    pub projects: Vec<PathBuf>,
}

impl CratesProjects {
    /// Load [`CRATES_PROJECTS_FILE`] from the drive (empty if the file does not exist).
    /// UTF-8 (with or without BOM) and UTF-16 LE/BE with BOM are accepted. Any other
    /// read or parse failure is an error, so a hand-edited file is never silently
    /// replaced by the next `--crates-project`.
    pub fn load(usb_dir: &Path) -> Result<Self> {
        let path = usb_dir.join(CRATES_PROJECTS_FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(io_err(&path)(e)),
        };
        let text = decode_text(bytes).map_err(io_err(&path))?;
        serde_json::from_str(&text).map_err(|source| BundleError::Json { path, source })
    }

    /// Write [`CRATES_PROJECTS_FILE`] through a temp file (a pulled drive keeps the old list).
    pub fn save(&self, usb_dir: &Path) -> Result<()> {
        let path = usb_dir.join(CRATES_PROJECTS_FILE);
        let mut text = serde_json::to_string_pretty(self).expect("projects serialize");
        text.push('\n');
        write_file_atomic(&path, text.as_bytes())
    }

    /// Add `dirs` (deduplicated, case-insensitively as on Windows).
    pub fn add(&mut self, dirs: &[PathBuf]) {
        for d in dirs {
            let key = d.display().to_string().to_ascii_lowercase();
            if !self
                .projects
                .iter()
                .any(|p| p.display().to_string().to_ascii_lowercase() == key)
            {
                self.projects.push(d.clone());
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CratesSyncOptions {
    pub usb_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub level: i32,
    /// Extra projects for this run (also persisted in [`CRATES_PROJECTS_FILE`]).
    pub add_projects: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FetchResult {
    pub name: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CratesSyncReport {
    pub pack: PackReport,
    pub cargo_version: String,
    pub crate_files: usize,
    pub curated: Vec<FetchResult>,
    pub projects: Vec<FetchResult>,
}

/// `cargo`/`rustc` of the drive's `rust` bundle, extracted once into the cache.
fn drive_cargo(usb_dir: &Path, cache_dir: &Path) -> Result<(PathBuf, PathBuf, String)> {
    let manifest = Manifest::load(&usb_dir.join(MANIFEST_FILE))?;
    let rust = manifest
        .bundles
        .iter()
        .find(|b| b.id == "rust" && b.platform == Platform::WindowsX86_64)
        .ok_or_else(|| {
            BundleError::InvalidRecipe(
                "the crates bundle needs the `rust` bundle on the drive first (sync it before `crates`)".into(),
            )
        })?;
    let dest = cache_dir.join(format!("rust-{}", rust.sha256.get(..16).unwrap_or(&rust.sha256)));
    let cargo = dest.join("bin").join("cargo.exe");
    let rustc = dest.join("bin").join("rustc.exe");
    if !cargo.is_file() || !rustc.is_file() {
        eprintln!("==> [crates] extracting rust {} to run its cargo...", rust.version);
        extract_bundle_streaming(
            &ExtractRequest {
                id: "rust-for-crates",
                archive: &rust.archive_path(usb_dir),
                expected_sha256: &rust.sha256,
                expected_size: Some(rust.size_bytes),
                dest: &dest,
            },
            &mut StderrProgress::new(),
        )?;
    }
    Ok((cargo, rustc, rust.version.clone()))
}

fn meta_manifest(spec: &CrateSpec) -> String {
    let version = spec.version.as_deref().unwrap_or("*");
    let features = spec
        .features
        .iter()
        .map(|f| format!("\"{f}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[package]\nname = \"anvil-fetch\"\nversion = \"0.0.0\"\nedition = \"2021\"\npublish = false\n\n\
         [dependencies]\n{} = {{ version = \"{version}\", features = [{features}] }}\n\n[workspace]\n",
        spec.name
    )
}

/// Last meaningful line of a failed cargo run (for the report).
fn failure_detail(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines
        .iter()
        .find(|l| l.starts_with("error"))
        .or(lines.last())
        .map(|l| l.chars().take(400).collect())
        .unwrap_or_else(|| "cargo fetch failed".into())
}

/// `cargo fetch` for `manifest`. Cargo reads `.cargo/config.toml` from its working
/// directory (not from `--manifest-path`), so it runs in the manifest's directory:
/// a mirror or `replace-with` of whatever directory `anvil` was started in never applies.
fn cargo_fetch(
    cargo: &Path,
    rustc: &Path,
    cargo_home: &Path,
    manifest: &Path,
    targets: &[String],
    locked: bool,
) -> std::result::Result<(), String> {
    let mut cmd = Command::new(cargo);
    if let Some(dir) = manifest.parent() {
        cmd.current_dir(dir);
    }
    cmd.arg("fetch").arg("--manifest-path").arg(manifest);
    if locked {
        cmd.arg("--locked");
    }
    for t in targets {
        cmd.args(["--target", t]);
    }
    cmd.env("CARGO_HOME", cargo_home)
        .env("RUSTC", rustc)
        .env_remove("CARGO_NET_OFFLINE")
        .env_remove("RUSTC_WRAPPER");
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run {}: {e}", cargo.display()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(failure_detail(&String::from_utf8_lossy(&out.stderr)))
    }
}

fn count_crate_files(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| {
            let p = e.path();
            if p.is_dir() {
                count_crate_files(&p)
            } else {
                usize::from(p.extension().is_some_and(|x| x == "crate"))
            }
        })
        .sum()
}

/// Build the `crates` bundle on `opts.usb_dir` (needs internet and the `rust` bundle).
pub fn sync_crates(recipe: &CratesRecipe, opts: &CratesSyncOptions) -> Result<CratesSyncReport> {
    let (cargo, rustc, rust_version) = drive_cargo(&opts.usb_dir, &opts.cache_dir)?;

    let mut registered = CratesProjects::load(&opts.usb_dir)?;
    if !opts.add_projects.is_empty() {
        registered.add(&opts.add_projects);
        registered.save(&opts.usb_dir)?;
    }

    let stage = opts.cache_dir.join("crates-stage");
    if stage.exists() {
        fs::remove_dir_all(&stage).map_err(io_err(&stage))?;
    }
    let cargo_home = stage.join("cargo-home");
    fs::create_dir_all(&cargo_home).map_err(io_err(&cargo_home))?;

    let mut curated = Vec::new();
    for (i, spec) in recipe.crates.iter().enumerate() {
        eprintln!("==> [crates {}/{}] {}", i + 1, recipe.crates.len(), spec.name);
        let dir = stage.join("meta").join(&spec.name);
        fs::create_dir_all(dir.join("src")).map_err(io_err(&dir))?;
        fs::write(dir.join("src").join("lib.rs"), "").map_err(io_err(&dir))?;
        let manifest = dir.join("Cargo.toml");
        fs::write(&manifest, meta_manifest(spec)).map_err(io_err(&manifest))?;
        let res = cargo_fetch(&cargo, &rustc, &cargo_home, &manifest, &recipe.targets, false);
        curated.push(FetchResult {
            name: spec.name.clone(),
            ok: res.is_ok(),
            error: res.err(),
        });
    }

    let mut projects = Vec::new();
    for dir in &registered.projects {
        let manifest = dir.join("Cargo.toml");
        eprintln!("==> [crates] project {}", dir.display());
        let res = if !manifest.is_file() {
            Err(format!("{} not found (skipped)", manifest.display()))
        } else if !dir.join("Cargo.lock").is_file() {
            Err(format!(
                "{} has no Cargo.lock (run `cargo generate-lockfile` there)",
                dir.display()
            ))
        } else {
            cargo_fetch(&cargo, &rustc, &cargo_home, &manifest, &recipe.targets, true)
        };
        projects.push(FetchResult {
            name: dir.display().to_string(),
            ok: res.is_ok(),
            error: res.err(),
        });
    }

    // Keep only the shareable part of the cache: the sparse index cache and the
    // `.crate` files (no lock files, no global-cache tracking database, no sources).
    let pack_root = stage.join("pack");
    let registry_out = pack_root.join("registry");
    fs::create_dir_all(&registry_out).map_err(io_err(&registry_out))?;
    for sub in ["index", "cache"] {
        let from = cargo_home.join("registry").join(sub);
        if from.is_dir() {
            let to = registry_out.join(sub);
            fs::rename(&from, &to).map_err(io_err(&to))?;
        }
    }
    let crate_files = count_crate_files(&registry_out.join("cache"));
    if crate_files == 0 {
        return Err(BundleError::ExternalCommand {
            command: "cargo fetch".into(),
            detail: format!(
                "no crates were downloaded (offline?): {}",
                curated
                    .iter()
                    .find_map(|c| c.error.clone())
                    .unwrap_or_else(|| "unknown error".into())
            ),
        });
    }

    let version = format!("cargo-{rust_version}-{crate_files}-crates");
    eprintln!("==> [crates] packing {crate_files} crates...");
    let pack = pack_bundle(&PackRequest {
        usb_dir: &opts.usb_dir,
        platform: recipe.platform,
        id: &recipe.id,
        version: &version,
        source_dir: &pack_root,
        target_subdir: Some(&recipe.target_subdir),
        archive_name: Some(&recipe.archive_name),
        level: opts.level,
    })?;
    let _ = fs::remove_dir_all(&stage);
    Ok(CratesSyncReport {
        pack,
        cargo_version: rust_version,
        crate_files,
        curated,
        projects,
    })
}

/// Result of [`merge_registry`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct MergeReport {
    /// Files Cargo did not have.
    pub copied: u64,
    /// Existing files replaced by the bundle's copy (see [`merge_registry`]).
    pub replaced: u64,
    pub skipped_existing: u64,
}

/// What [`merge_registry`] does with a file that already exists in `CARGO_HOME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Existing {
    Keep,
    /// `.crate` files: same name and size means same content (a truncated copy differs).
    ReplaceIfSizeDiffers,
    /// Sparse index cache files (`registry/index/**`): one file per crate at a fixed
    /// path, so a newer drive's file lists more versions and is larger.
    ReplaceIfLarger,
}

/// Merge an installed crates bundle (`<bundle>/registry`) into `cargo_home/registry`.
///
/// Files Cargo does not have are copied. Existing files are kept, except a `.crate`
/// file whose size differs from the bundle's (a truncated or different copy) and an
/// index cache file under `registry/index` that is smaller than the bundle's (it lists
/// fewer versions; online Cargo revalidates the index cache anyway). Every file is
/// written to a temp file and renamed into place, so an interrupted merge never
/// leaves a truncated file behind.
pub fn merge_registry(bundle_dir: &Path, cargo_home: &Path) -> Result<MergeReport> {
    let mut report = MergeReport::default();
    let src = bundle_dir.join("registry");
    if src.is_dir() {
        merge_dir(&src, &cargo_home.join("registry"), None, &mut report)?;
    }
    Ok(report)
}

fn merge_dir(src: &Path, dst: &Path, top: Option<&str>, report: &mut MergeReport) -> Result<()> {
    fs::create_dir_all(dst).map_err(io_err(dst))?;
    for entry in fs::read_dir(src).map_err(io_err(src))? {
        let entry = entry.map_err(io_err(src))?;
        let from = entry.path();
        let name = entry.file_name();
        let to = dst.join(&name);
        if from.is_dir() {
            let top = top.or(name.to_str()).map(str::to_string);
            merge_dir(&from, &to, top.as_deref(), report)?;
            continue;
        }
        let policy = if top == Some("index") {
            Existing::ReplaceIfLarger
        } else if from.extension().is_some_and(|x| x == "crate") {
            Existing::ReplaceIfSizeDiffers
        } else {
            Existing::Keep
        };
        let existing = match fs::metadata(&to) {
            Ok(meta) => Some(meta.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_err(&to)(e)),
        };
        let replace = match (existing, policy) {
            (None, _) => false,
            (Some(_), Existing::Keep) => {
                report.skipped_existing += 1;
                continue;
            }
            (Some(len), Existing::ReplaceIfSizeDiffers | Existing::ReplaceIfLarger) => {
                let bundled = entry.metadata().map_err(io_err(&from))?.len();
                let wanted = if policy == Existing::ReplaceIfLarger {
                    bundled > len
                } else {
                    bundled != len
                };
                if !wanted {
                    report.skipped_existing += 1;
                    continue;
                }
                true
            }
        };
        copy_via_temp(&from, &to)?;
        if replace {
            report.replaced += 1;
        } else {
            report.copied += 1;
        }
    }
    Ok(())
}

/// Copy `from` to `<to>.anvil-tmp`, then rename it over `to`.
fn copy_via_temp(from: &Path, to: &Path) -> Result<()> {
    let mut tmp_name = to.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".anvil-tmp");
    let tmp = to.with_file_name(tmp_name);
    if let Err(e) = fs::copy(from, &tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(&tmp)(e));
    }
    rename_with_retry(&tmp, to).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        io_err(to)(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_manifest_requests_latest_with_features() {
        let spec = CrateSpec {
            name: "tokio".into(),
            version: None,
            features: vec!["full".into()],
        };
        let m = meta_manifest(&spec);
        assert!(m.contains("tokio = { version = \"*\", features = [\"full\"] }"), "{m}");
        assert!(m.contains("[workspace]"), "never joins a parent workspace: {m}");
    }

    #[test]
    fn projects_list_dedupes_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = CratesProjects::default();
        p.add(&[PathBuf::from(r"D:\a"), PathBuf::from(r"d:\A"), PathBuf::from(r"D:\b")]);
        assert_eq!(p.projects.len(), 2);
        p.save(tmp.path()).unwrap();
        assert_eq!(CratesProjects::load(tmp.path()).unwrap().projects, p.projects);
        assert!(!tmp.path().join("crates-projects.json.tmp").exists());
        assert!(CratesProjects::load(&tmp.path().join("none"))
            .unwrap()
            .projects
            .is_empty());
    }

    /// Windows PowerShell 5.1 `Set-Content -Encoding UTF8` adds a BOM; a broken file
    /// must be reported, not read as an empty list (the next save would drop every project).
    #[test]
    fn projects_list_accepts_a_bom_and_reports_broken_json() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join(CRATES_PROJECTS_FILE);
        fs::write(&file, "\u{feff}{\"projects\":[\"D:\\\\p1\",\"D:\\\\p2\"]}").unwrap();
        let loaded = CratesProjects::load(tmp.path()).unwrap();
        assert_eq!(loaded.projects, [PathBuf::from(r"D:\p1"), PathBuf::from(r"D:\p2")]);

        fs::write(&file, r#"{"projects":["D:\p1"]}"#).unwrap();
        let err = CratesProjects::load(tmp.path()).unwrap_err();
        assert!(matches!(err, BundleError::Json { .. }), "{err:?}");
        assert!(err.to_string().contains(CRATES_PROJECTS_FILE), "{err}");

        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        assert!(matches!(CratesProjects::load(tmp.path()), Err(BundleError::Io { .. })));
    }

    #[test]
    fn merge_keeps_existing_cargo_files() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        let home = tmp.path().join("home");
        let cache = bundle.join("registry/cache/index.crates.io-x");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("a-1.0.0.crate"), "bundle-a").unwrap();
        fs::write(cache.join("b-1.0.0.crate"), "bundle-b").unwrap();
        fs::write(cache.join("notes.txt"), "bundle-notes").unwrap();
        let home_cache = home.join("registry/cache/index.crates.io-x");
        fs::create_dir_all(&home_cache).unwrap();
        fs::write(home_cache.join("a-1.0.0.crate"), "cargo-a!").unwrap();
        fs::write(home_cache.join("notes.txt"), "mine").unwrap();

        let r = merge_registry(&bundle, &home).unwrap();
        assert_eq!((r.copied, r.replaced, r.skipped_existing), (1, 0, 2));
        assert_eq!(
            fs::read_to_string(home_cache.join("a-1.0.0.crate")).unwrap(),
            "cargo-a!"
        );
        assert_eq!(fs::read_to_string(home_cache.join("notes.txt")).unwrap(), "mine");
        assert_eq!(
            fs::read_to_string(home_cache.join("b-1.0.0.crate")).unwrap(),
            "bundle-b"
        );
        assert_eq!(count_crate_files(&home.join("registry/cache")), 2);
        let leftovers: Vec<_> = fs::read_dir(&home_cache)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".anvil-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// A truncated `.crate` copy is repaired, and a newer drive's index cache files
    /// (more versions, larger) replace the installed ones; smaller ones never do.
    #[test]
    fn merge_repairs_truncated_crates_and_refreshes_the_index() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        let home = tmp.path().join("home");
        let cache = bundle.join("registry/cache/index.crates.io-x");
        let index = bundle.join("registry/index/index.crates.io-x/.cache/se/rd");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&index).unwrap();
        fs::write(cache.join("serde-1.0.1.crate"), "full crate contents").unwrap();
        fs::write(index.join("serde"), "serde 1.0.0\nserde 1.0.1\n").unwrap();
        fs::write(index.join("serde_json"), "serde_json 1\n").unwrap();

        let home_cache = home.join("registry/cache/index.crates.io-x");
        let home_index = home.join("registry/index/index.crates.io-x/.cache/se/rd");
        fs::create_dir_all(&home_cache).unwrap();
        fs::create_dir_all(&home_index).unwrap();
        fs::write(home_cache.join("serde-1.0.1.crate"), "full cr").unwrap();
        fs::write(home_index.join("serde"), "serde 1.0.0\n").unwrap();
        fs::write(home_index.join("serde_json"), "serde_json 1\nserde_json 2\n").unwrap();

        let r = merge_registry(&bundle, &home).unwrap();
        assert_eq!((r.copied, r.replaced, r.skipped_existing), (0, 2, 1));
        assert_eq!(
            fs::read_to_string(home_cache.join("serde-1.0.1.crate")).unwrap(),
            "full crate contents"
        );
        assert_eq!(
            fs::read_to_string(home_index.join("serde")).unwrap(),
            "serde 1.0.0\nserde 1.0.1\n"
        );
        assert_eq!(
            fs::read_to_string(home_index.join("serde_json")).unwrap(),
            "serde_json 1\nserde_json 2\n"
        );

        // Same sizes: nothing to do.
        let again = merge_registry(&bundle, &home).unwrap();
        assert_eq!((again.copied, again.replaced, again.skipped_existing), (0, 0, 3));
    }

    #[test]
    fn failure_detail_prefers_error_lines() {
        let s = "    Updating crates.io index\nerror: failed to select a version for `x`\n  caused by ...\n";
        assert_eq!(failure_detail(s), "error: failed to select a version for `x`");
    }
}
