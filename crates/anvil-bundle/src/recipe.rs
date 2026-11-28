//! Declarative upstream toolchain recipes for `anvil bundle sync`.
//!
//! Recipes can be overridden at runtime with `--recipe <file.json>` so
//! upstream versions can be updated without recompiling `anvil`.

use std::path::Path;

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
    /// Official Rust standalone tarball (`<pkg>-<ver>-<triple>/<component>/{bin,lib,...}` -> root).
    RustComponent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamArtifact {
    pub url: String,
    pub filename: String,
    pub layout: UpstreamLayout,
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
    /// Load a custom JSON recipe file.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| BundleError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let book: Self =
            serde_json::from_str(&text).map_err(|e| BundleError::InvalidRecipe(format!("{}: {e}", path.display())))?;
        if book.schema_version != 1 {
            return Err(BundleError::InvalidRecipe(format!(
                "unsupported recipe schema_version {}",
                book.schema_version
            )));
        }
        Ok(book)
    }

    /// Built-in default upstream recipe for Windows x86_64.
    pub fn builtin() -> Self {
        let rust_ver = "1.100.1";
        let llvm_mingw_tag = "20261117";
        let cmake_ver = "4.5.0";
        let ninja_ver = "1.13.2";

        let rust_dist = "https://static.rust-lang.org/dist";
        let rust_win_triple = "x86_64-pc-windows-gnu";

        let rust_artifacts: Vec<UpstreamArtifact> = [
            format!("rustc-{rust_ver}-{rust_win_triple}.tar.xz"),
            format!("cargo-{rust_ver}-{rust_win_triple}.tar.xz"),
            format!("rust-std-{rust_ver}-{rust_win_triple}.tar.xz"),
            format!("clippy-{rust_ver}-{rust_win_triple}.tar.xz"),
            format!("rustfmt-{rust_ver}-{rust_win_triple}.tar.xz"),
            format!("rust-analyzer-{rust_ver}-{rust_win_triple}.tar.xz"),
            format!("rust-src-{rust_ver}.tar.xz"),
            format!("rust-mingw-{rust_ver}-{rust_win_triple}.tar.xz"),
            format!("rust-std-{rust_ver}-x86_64-pc-windows-gnullvm.tar.xz"),
        ]
        .into_iter()
        .map(|filename| UpstreamArtifact {
            url: format!("{rust_dist}/{filename}"),
            filename,
            layout: UpstreamLayout::RustComponent,
            sha256: None,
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
                        sha256: None,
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
                    version: format!("cmake-{cmake_ver}-ninja-{ninja_ver}"),
                    target_subdir: "toolchains/build-tools".into(),
                    archive_name: "build-tools.tar.zst".into(),
                    artifacts: vec![
                        UpstreamArtifact {
                            url: format!(
                                "https://github.com/Kitware/CMake/releases/download/v{cmake_ver}/cmake-{cmake_ver}-windows-x86_64.zip"
                            ),
                            filename: format!("cmake-{cmake_ver}-windows-x86_64.zip"),
                            layout: UpstreamLayout::StripTopDir,
                            sha256: None,
                        },
                        UpstreamArtifact {
                            url: format!(
                                "https://github.com/ninja-build/ninja/releases/download/v{ninja_ver}/ninja-win.zip"
                            ),
                            filename: format!("ninja-{ninja_ver}-win.zip"),
                            layout: UpstreamLayout::IntoBin,
                            sha256: None,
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
        targets: vec!["x86_64-pc-windows-gnu".into(), "x86_64-pc-windows-gnullvm".into()],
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
}
