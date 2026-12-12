//! Declarative upstream toolchain recipes for `anvil bundle sync`.
//!
//! Recipes can be overridden at runtime with `--recipe <file.json>` so
//! upstream versions can be updated without recompiling `anvil`.

use std::path::Path;

use anvil_core::hash::is_sha256_hex;
use anvil_core::paths::{check_bundle_targets, check_target_subdir, is_safe_component};
use anvil_core::text::decode_text;
use anvil_core::Platform;
use serde::{Deserialize, Serialize};

use crate::error::{BundleError, Result};

/// How an upstream archive should be merged into the staging bundle root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpstreamLayout {
    /// Strip single top-level directory (`llvm-mingw-*/bin/...` -> `bin/...`).
    StripTopDir,
    /// Extract directly into `bin/` (e.g., `ninja.zip` containing just `ninja(.exe)`).
    IntoBin,
    /// Strip single top-level directory and extract into `bin/` (e.g., `nasm-3.02-win64.zip` -> `bin/nasm.exe`).
    StripTopDirIntoBin,
    /// Official Rust standalone tarball (`<pkg>-<ver>-<triple>/<component>/{bin,lib,...}` -> root).
    RustComponent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamArtifact {
    pub url: String,
    /// File name in the download cache (a single path component).
    pub filename: String,
    pub layout: UpstreamLayout,
    /// Expected SHA-256 of the download. Every built-in artifact is pinned to the
    /// checksum its upstream publishes; without one, integrity relies on HTTPS only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleRecipe {
    pub id: String,
    pub platform: Platform,
    pub version: String,
    pub target_subdir: String,
    pub archive_name: String,
    pub artifacts: Vec<UpstreamArtifact>,
}

/// A crate pre-fetched into the offline Cargo cache (latest version, resolved alone so
/// crates never conflict with each other through `links` or exact pins).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateSpec {
    pub name: String,
    /// Version requirement (default `*` = newest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Features enabled while resolving (optional dependencies are only fetched when enabled).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

/// Offline crates bundle: a pre-populated Cargo registry cache (index + `.crate` files)
/// produced with the Cargo of the `rust` bundle, merged into `CARGO_HOME` on install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CratesRecipe {
    pub id: String,
    pub platform: Platform,
    pub target_subdir: String,
    pub archive_name: String,
    /// Targets whose platform-specific dependencies are downloaded.
    pub targets: Vec<String>,
    pub crates: Vec<CrateSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeBook {
    pub schema_version: u32,
    pub bundles: Vec<BundleRecipe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crates: Option<CratesRecipe>,
}

impl RecipeBook {
    /// Load a custom JSON recipe file: UTF-8 (with or without BOM) or UTF-16 with a BOM
    /// (what `>` writes in Windows PowerShell 5.1).
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|source| BundleError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let text = decode_text(bytes).map_err(|e| BundleError::InvalidRecipe(format!("{}: {e}", path.display())))?;
        let book: Self =
            serde_json::from_str(&text).map_err(|e| BundleError::InvalidRecipe(format!("{}: {e}", path.display())))?;
        if book.schema_version != 1 {
            return Err(BundleError::InvalidRecipe(format!(
                "unsupported recipe schema_version {}",
                book.schema_version
            )));
        }
        book.validate()
            .map_err(|msg| BundleError::InvalidRecipe(format!("{}: {msg}", path.display())))?;
        Ok(book)
    }

    /// Reject recipes that could write outside the download cache or the drive
    /// (`filename`, `archive_name`), install anywhere but their own `toolchains/<name>`
    /// directory or onto another bundle (`target_subdir`, ids compared ignoring case),
    /// or inject TOML into the crate-fetch manifests (crate names, features).
    pub fn validate(&self) -> std::result::Result<(), String> {
        for b in &self.bundles {
            let what = format!("bundle '{}'", b.id);
            check(is_safe_component(&b.id), || format!("invalid bundle id '{}'", b.id))?;
            check(is_safe_component(&b.archive_name), || {
                format!("{what}: archive_name '{}' must be a plain file name", b.archive_name)
            })?;
            check_target_subdir(&b.target_subdir).map_err(|e| format!("{what}: {e}"))?;
            for a in &b.artifacts {
                check(is_safe_component(&a.filename), || {
                    format!("{what}: artifact filename '{}' must be a plain file name", a.filename)
                })?;
                check(is_safe_http_url(&a.url), || {
                    format!("{what}: artifact url '{}' must be a valid http(s) URL", a.url)
                })?;
                if let Some(sha) = &a.sha256 {
                    check(is_sha256_hex(sha), || {
                        format!("{what}: sha256 of '{}' must be 64 hex characters", a.filename)
                    })?;
                }
            }
        }
        if let Some(c) = &self.crates {
            check(is_safe_component(&c.id), || {
                format!("invalid crates bundle id '{}'", c.id)
            })?;
            check(is_safe_component(&c.archive_name), || {
                format!("crates: archive_name '{}' must be a plain file name", c.archive_name)
            })?;
            check_target_subdir(&c.target_subdir).map_err(|e| format!("crates: {e}"))?;
            let token = |s: &str, extra: &str| {
                !s.is_empty()
                    && s.chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || "-_".contains(ch) || extra.contains(ch))
            };
            for t in &c.targets {
                check(token(t, "."), || format!("crates: invalid target '{t}'"))?;
            }
            for spec in &c.crates {
                check(token(&spec.name, ""), || {
                    format!("crates: invalid crate name '{}'", spec.name)
                })?;
                if let Some(v) = &spec.version {
                    check(token(v, ".*^~=<>, +"), || {
                        format!("crates: invalid version requirement '{v}' for '{}'", spec.name)
                    })?;
                }
                for f in &spec.features {
                    check(token(f, "/+."), || {
                        format!("crates: invalid feature '{f}' for '{}'", spec.name)
                    })?;
                }
            }
        }
        // Bundles of one platform are installed side by side into the same `ANVIL_HOME`.
        for platform in Platform::ALL {
            let crates = self.crates.iter().filter(|c| c.platform == platform);
            check_bundle_targets(
                self.bundles
                    .iter()
                    .filter(|b| b.platform == platform)
                    .map(|b| (b.id.as_str(), b.target_subdir.as_str()))
                    .chain(crates.map(|c| (c.id.as_str(), c.target_subdir.as_str()))),
            )?;
        }
        Ok(())
    }

    /// Ids accepted by `--only`: every bundle id, then the crates bundle id.
    pub fn ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = Vec::new();
        let all = self.bundles.iter().map(|b| b.id.as_str());
        for id in all.chain(self.crates.as_ref().map(|c| c.id.as_str())) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// Built-in default upstream recipe for Windows x86_64.
    pub fn builtin() -> Self {
        let rust_ver = "1.100.1";
        let llvm_mingw_tag = "20261117";
        let cmake_ver = "4.5.0";
        let ninja_ver = "1.13.2";
        let nasm_ver = "3.02";

        let rust_dist = "https://static.rust-lang.org/dist";
        // Host (and default target): linked by llvm-mingw against UCRT, the C runtime of
        // Anvil's Clang, so Rust and C/C++ built with `cc` share one CRT and one heap.
        let rust_host = "x86_64-pc-windows-gnullvm";
        // Legacy target, kept for `--target x86_64-pc-windows-gnu` (msvcrt, self-contained MinGW).
        let rust_legacy = "x86_64-pc-windows-gnu";

        let rust_artifacts: Vec<UpstreamArtifact> = [
            format!("rustc-{rust_ver}-{rust_host}.tar.xz"),
            format!("cargo-{rust_ver}-{rust_host}.tar.xz"),
            format!("rust-std-{rust_ver}-{rust_host}.tar.xz"),
            format!("clippy-{rust_ver}-{rust_host}.tar.xz"),
            format!("rustfmt-{rust_ver}-{rust_host}.tar.xz"),
            format!("rust-analyzer-{rust_ver}-{rust_host}.tar.xz"),
            format!("rust-src-{rust_ver}.tar.xz"),
            format!("rust-std-{rust_ver}-{rust_legacy}.tar.xz"),
            format!("rust-mingw-{rust_ver}-{rust_legacy}.tar.xz"),
        ]
        .into_iter()
        .map(|filename| UpstreamArtifact {
            url: format!("{rust_dist}/{filename}"),
            sha256: pinned(RUST_SHA256, &filename),
            filename,
            layout: UpstreamLayout::RustComponent,
        })
        .collect();

        Self {
            schema_version: 1,
            bundles: vec![
                BundleRecipe {
                    id: "llvm".into(),
                    platform: Platform::WindowsX86_64,
                    version: format!("llvm-mingw-{llvm_mingw_tag}"),
                    target_subdir: "toolchains/llvm".into(),
                    archive_name: "llvm-mingw.tar.zst".into(),
                    artifacts: vec![UpstreamArtifact {
                        url: format!(
                            "https://github.com/mstorsjo/llvm-mingw/releases/download/{llvm_mingw_tag}/llvm-mingw-{llvm_mingw_tag}-ucrt-x86_64.zip"
                        ),
                        filename: format!("llvm-mingw-{llvm_mingw_tag}-ucrt-x86_64.zip"),
                        layout: UpstreamLayout::StripTopDir,
                        sha256: Some(LLVM_MINGW_SHA256.into()),
                    }],
                },
                BundleRecipe {
                    id: "rust".into(),
                    platform: Platform::WindowsX86_64,
                    version: rust_ver.into(),
                    target_subdir: "toolchains/rust".into(),
                    archive_name: "rust.tar.zst".into(),
                    artifacts: rust_artifacts,
                },
                BundleRecipe {
                    id: "build-tools".into(),
                    platform: Platform::WindowsX86_64,
                    version: format!("cmake-{cmake_ver}-ninja-{ninja_ver}-nasm-{nasm_ver}"),
                    target_subdir: "toolchains/build-tools".into(),
                    archive_name: "build-tools.tar.zst".into(),
                    artifacts: vec![
                        UpstreamArtifact {
                            url: format!(
                                "https://github.com/Kitware/CMake/releases/download/v{cmake_ver}/cmake-{cmake_ver}-windows-x86_64.zip"
                            ),
                            filename: format!("cmake-{cmake_ver}-windows-x86_64.zip"),
                            layout: UpstreamLayout::StripTopDir,
                            sha256: Some(CMAKE_SHA256.into()),
                        },
                        UpstreamArtifact {
                            url: format!(
                                "https://github.com/ninja-build/ninja/releases/download/v{ninja_ver}/ninja-win.zip"
                            ),
                            filename: format!("ninja-{ninja_ver}-win.zip"),
                            layout: UpstreamLayout::IntoBin,
                            sha256: Some(NINJA_SHA256.into()),
                        },
                        UpstreamArtifact {
                            url: format!(
                                "https://www.nasm.us/pub/nasm/releasebuilds/{nasm_ver}/win64/nasm-{nasm_ver}-win64.zip"
                            ),
                            filename: format!("nasm-{nasm_ver}-win64.zip"),
                            layout: UpstreamLayout::StripTopDirIntoBin,
                            sha256: Some(NASM_SHA256.into()),
                        },
                    ],
                },
            ],
            crates: Some(builtin_crates()),
        }
    }

    pub fn select(&self, targets: &[Platform], only: &[String]) -> Vec<&BundleRecipe> {
        self.bundles
            .iter()
            .filter(|b| targets.is_empty() || targets.contains(&b.platform))
            .filter(|b| only.is_empty() || only.iter().any(|id| id == &b.id))
            .collect()
    }
}

fn check(ok: bool, msg: impl FnOnce() -> String) -> std::result::Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(msg())
    }
}

fn is_safe_http_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else {
        return false;
    };
    !rest.is_empty() && !rest.starts_with('/') && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Upstream SHA-256 of the built-in Rust components (`<url>.sha256` on static.rust-lang.org).
const RUST_SHA256: &[(&str, &str)] = &[
    (
        "rustc-1.100.1-x86_64-pc-windows-gnullvm.tar.xz",
        "e50918a280ca25e47a72db6c696b9f84af2c70343b764d59deca9d5847d051ac",
    ),
    (
        "cargo-1.100.1-x86_64-pc-windows-gnullvm.tar.xz",
        "69416f0b99f31caab3b0456a220bb53b1375aef2cfb98f4f21c8bda5260e70cf",
    ),
    (
        "clippy-1.100.1-x86_64-pc-windows-gnullvm.tar.xz",
        "f1ea3cedaba3db53d08e0d4f876ffd28f9559d6b63a1d1937615576b65de3cbb",
    ),
    (
        "rustfmt-1.100.1-x86_64-pc-windows-gnullvm.tar.xz",
        "dbd28aa677cdfecd327e6bc5a19655d6f68ba27e9ada0692c8cbf128d5d6a26c",
    ),
    (
        "rust-analyzer-1.100.1-x86_64-pc-windows-gnullvm.tar.xz",
        "84131bd6819860a1a085988897d07c646b52f0c72fdf9549c81afb5fcd23f334",
    ),
    (
        "rust-std-1.100.1-x86_64-pc-windows-gnu.tar.xz",
        "3a0f58898d137dd68c8cfc3533989914420d7f4135cde62fbefec2d9a83058d6",
    ),
    (
        "rust-src-1.100.1.tar.xz",
        "7fa2b6310c255785f6567c5745b38a7c75070703f777d0c8c53a867019b31128",
    ),
    (
        "rust-mingw-1.100.1-x86_64-pc-windows-gnu.tar.xz",
        "57952de9d26e918229a67875aac81729e18932592af6c21a2de1224594da63a6",
    ),
    (
        "rust-std-1.100.1-x86_64-pc-windows-gnullvm.tar.xz",
        "3bb7db0c0ccd10dd6f4c4f15929d0a0f7552e6972a3957121c3252d69369d3d7",
    ),
];
/// GitHub release asset digest of `llvm-mingw-20261117-ucrt-x86_64.zip`.
const LLVM_MINGW_SHA256: &str = "4d002e330a0f703625aa5ccbc37e96f8f824413e163bfc7336774aabd2c3a412";
/// `cmake-4.5.0-SHA-256.txt` entry of `cmake-4.5.0-windows-x86_64.zip` (equal to its GitHub digest).
const CMAKE_SHA256: &str = "301b1728317ccd84e984b02e366a8293735bc5ac618757d3d8f58b578f062411";
/// GitHub release asset digest of ninja v1.13.2 `ninja-win.zip`.
const NINJA_SHA256: &str = "07fc8261b42b20e71d1720b39068c2e14ffcee6396b76fb7a795fb460b78dc65";
/// SHA-256 of official NASM 3.02 `nasm-3.02-win64.zip` from nasm.us.
const NASM_SHA256: &str = "161d0bfaff53c2f9e9f3e69fd0672323ebabafd1268976a5cec11be92a19aee7";

fn pinned(table: &[(&str, &str)], filename: &str) -> Option<String> {
    table.iter().find(|(f, _)| *f == filename).map(|(_, h)| h.to_string())
}

/// The offline crate set: what native Windows tools, CLIs, services, GUIs and tests
/// usually need. Each entry is resolved on its own at its newest version.
pub fn builtin_crates() -> CratesRecipe {
    let c = |name: &str, features: &[&str]| CrateSpec {
        name: name.into(),
        version: None,
        features: features.iter().map(|f| f.to_string()).collect(),
    };
    CratesRecipe {
        id: "crates".into(),
        platform: Platform::WindowsX86_64,
        target_subdir: "toolchains/crates".into(),
        archive_name: "crates.tar.zst".into(),
        targets: vec!["x86_64-pc-windows-gnullvm".into(), "x86_64-pc-windows-gnu".into()],
        crates: vec![
            // Base: serialization, errors, CLI, logging.
            c("serde", &["derive"]),
            c("serde_json", &[]),
            c("toml", &[]),
            c("anyhow", &[]),
            c("thiserror", &[]),
            c("clap", &["derive", "env"]),
            c("log", &[]),
            c("env_logger", &[]),
            c("tracing", &[]),
            c("tracing-subscriber", &["env-filter"]),
            // Windows.
            c("windows-sys", &[]),
            c("windows", &[]),
            c("winreg", &[]),
            c("winresource", &[]),
            // Concurrency and async.
            c("rayon", &[]),
            c("crossbeam-channel", &[]),
            c("parking_lot", &[]),
            c("tokio", &["full"]),
            // Utilities.
            c("regex", &[]),
            c("itertools", &[]),
            c("bitflags", &[]),
            c("rand", &[]),
            c("chrono", &["serde"]),
            c("uuid", &["v4", "serde"]),
            c("walkdir", &[]),
            c("glob", &[]),
            c("tempfile", &[]),
            c("dirs", &[]),
            c("indexmap", &["serde"]),
            c("smallvec", &[]),
            c("memchr", &[]),
            // Data, compression, hashing.
            c("base64", &[]),
            c("hex", &[]),
            c("sha2", &[]),
            c("flate2", &[]),
            c("zip", &[]),
            c("csv", &[]),
            c("rusqlite", &["bundled"]),
            // Networking (rustls: no OpenSSL needed).
            c("ureq", &["json"]),
            c("reqwest", &["json", "blocking", "rustls-tls"]),
            c("axum", &[]),
            // FFI and build scripts.
            c("libc", &[]),
            c("cc", &[]),
            c("cmake", &[]),
            // GUI, graphics, images.
            c("eframe", &["wgpu"]),
            c("egui", &[]),
            c("winit", &[]),
            c("image", &[]),
            c("resvg", &[]),
            c("rfd", &[]),
            // Terminal UI.
            c("ratatui", &[]),
            c("crossterm", &[]),
            // Testing and benchmarks.
            c("proptest", &[]),
            c("insta", &[]),
            c("pretty_assertions", &[]),
            c("assert_cmd", &[]),
            c("criterion", &[]),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_recipe_covers_windows_bundles() {
        let book = RecipeBook::builtin();
        assert_eq!(book.schema_version, 1);
        assert_eq!(book.select(&[Platform::WindowsX86_64], &[]).len(), 3);
        assert_eq!(book.select(&[], &["rust".into()]).len(), 1);
        // The host toolchain (rustc, cargo...) is gnullvm; gnu only adds its std + MinGW.
        let rust = book.select(&[], &["rust".into()])[0];
        let names: Vec<&str> = rust.artifacts.iter().map(|a| a.filename.as_str()).collect();
        assert!(
            names.contains(&"rustc-1.100.1-x86_64-pc-windows-gnullvm.tar.xz"),
            "{names:?}"
        );
        assert!(
            names.contains(&"rust-mingw-1.100.1-x86_64-pc-windows-gnu.tar.xz"),
            "{names:?}"
        );
        assert!(!names
            .iter()
            .any(|n| n.starts_with("rustc-") && n.ends_with("-gnu.tar.xz")));
        let crates = book.crates.as_ref().unwrap();
        assert!(crates
            .crates
            .iter()
            .any(|c| c.name == "tokio" && c.features == ["full"]));
        assert!(crates.crates.len() >= 50);
        // Older recipe files without `crates` still load.
        let legacy: RecipeBook = serde_json::from_str(r#"{"schema_version":1,"bundles":[]}"#).unwrap();
        assert!(legacy.crates.is_none());
        // Round-trip JSON serialization.
        let json = serde_json::to_string_pretty(&book).unwrap();
        let parsed: RecipeBook = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, book);
    }

    /// A version bump without updating the pinned checksums fails here, not at sync time.
    #[test]
    fn builtin_recipe_is_valid_and_every_download_is_pinned() {
        let book = RecipeBook::builtin();
        book.validate().unwrap();
        for b in &book.bundles {
            for a in &b.artifacts {
                assert!(
                    a.sha256.as_deref().is_some_and(is_sha256_hex),
                    "{}: no pinned sha256 for {}",
                    b.id,
                    a.filename
                );
            }
        }
    }

    #[test]
    fn custom_recipes_cannot_escape_their_directories() {
        let base = RecipeBook::builtin();
        let variants: Vec<fn(&mut RecipeBook)> = vec![
            |b| b.bundles[0].artifacts[0].filename = r"..\..\Startup\evil.exe".into(),
            |b| b.bundles[0].artifacts[0].filename = "C:evil.exe".into(),
            |b| b.bundles[0].archive_name = "../../evil.tar.zst".into(),
            |b| b.bundles[0].target_subdir = r"..\outside".into(),
            |b| b.bundles[0].artifacts[0].url = "file:///C:/Windows/win.ini".into(),
            |b| b.bundles[0].artifacts[0].url = "https://".into(),
            |b| b.bundles[0].artifacts[0].url = "https://example.com/a\nb".into(),
            |b| b.bundles[0].artifacts[0].url = "https://example.com/a b".into(),
            |b| b.bundles[0].artifacts[0].sha256 = Some("abc".into()),
            |b| b.crates.as_mut().unwrap().crates[0].name = "serde = \"1\"\n[build-dependencies]\nx".into(),
            |b| b.crates.as_mut().unwrap().crates[0].features = vec!["derive\"]".into()],
            |b| b.crates.as_mut().unwrap().archive_name = r"..\crates.tar.zst".into(),
            // Installing into a layout directory or another bundle's directory deletes it.
            |b| b.bundles[0].target_subdir = "toolchains".into(),
            |b| b.bundles[0].target_subdir = "backups".into(),
            |b| b.bundles[0].target_subdir = "cargo-home".into(),
            |b| b.bundles[0].target_subdir = "toolchains/llvm/nested".into(),
            |b| b.bundles[1].target_subdir = r"Toolchains\LLVM".into(),
            |b| b.bundles[1].id = "LLVM".into(),
            |b| b.crates.as_mut().unwrap().target_subdir = "toolchains/rust".into(),
            |b| b.crates.as_mut().unwrap().target_subdir = "cargo-home".into(),
            |b| b.crates.as_mut().unwrap().id = "Rust".into(),
        ];
        for (i, mutate) in variants.iter().enumerate() {
            let mut book = base.clone();
            mutate(&mut book);
            assert!(book.validate().is_err(), "case {i} should be rejected");
        }

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("recipe.json");
        let mut evil = base.clone();
        variants[0](&mut evil);
        std::fs::write(&file, serde_json::to_string(&evil).unwrap()).unwrap();
        assert!(matches!(RecipeBook::load(&file), Err(BundleError::InvalidRecipe(_))));
        std::fs::write(&file, serde_json::to_string(&base).unwrap()).unwrap();
        assert_eq!(RecipeBook::load(&file).unwrap(), base);
        let mut shared = base.clone();
        variants[16](&mut shared);
        std::fs::write(&file, serde_json::to_string(&shared).unwrap()).unwrap();
        let err = RecipeBook::load(&file).unwrap_err().to_string();
        assert!(err.contains("same directory"), "{err}");

        // Version requirements and feature syntax Cargo accepts stay valid.
        let mut ok = base.clone();
        let c = &mut ok.crates.as_mut().unwrap().crates[0];
        c.version = Some(">=1.0, <2".into());
        c.features = vec!["serde/derive".into(), "std".into()];
        ok.validate().unwrap();
    }

    /// Windows PowerShell 5.1 writes UTF-8 with a BOM (`Set-Content -Encoding UTF8`)
    /// or UTF-16 LE with a BOM (`>`, `Out-File`).
    #[test]
    fn recipe_files_with_a_bom_load() {
        let book = RecipeBook::builtin();
        let json = serde_json::to_string_pretty(&book).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("recipe.json");

        let mut utf8 = vec![0xEF, 0xBB, 0xBF];
        utf8.extend_from_slice(json.as_bytes());
        std::fs::write(&file, utf8).unwrap();
        assert_eq!(RecipeBook::load(&file).unwrap(), book);

        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(json.encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&file, utf16).unwrap();
        assert_eq!(RecipeBook::load(&file).unwrap(), book);

        std::fs::write(&file, [0xFF, 0xFE, b'{']).unwrap();
        assert!(matches!(RecipeBook::load(&file), Err(BundleError::InvalidRecipe(_))));
    }

    #[test]
    fn ids_lists_bundles_then_crates() {
        assert_eq!(RecipeBook::builtin().ids(), ["llvm", "rust", "build-tools", "crates"]);
    }
}
