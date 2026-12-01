---
name: rust-systems
title: Rust Systems Programming on Windows
description: Idiomatic Rust on Windows x86_64 with Cargo, clippy, rustfmt and rust-analyzer - project setup, error handling, tests, C interop and standalone Windows builds using the offline Anvil toolchain.
---

## Workflow (run in this order, fix every failure before moving on)

```powershell
cargo new --lib mycrate          # or: cargo new myapp
cargo build                      # debug build
cargo fmt --all                  # format (use `cargo fmt --all --check` in CI)
cargo clippy --all-targets -- -D warnings
cargo test                       # unit + integration + doc tests
cargo build --release
```

- Offline machine: Anvil ships an offline crates cache (serde, tokio, clap,
  windows-sys, egui/eframe, reqwest, rusqlite, ... plus the exact `Cargo.lock`
  versions of registered projects). When crates.io is unreachable, the `cargo`
  shim and the MCP `rust_cargo` tool switch to offline mode automatically; you
  can also pass `--offline`. A crate missing from the cache fails with
  "no matching package" - choose a cached crate or a version already in use.
- Read the FIRST compiler error only, fix it, rebuild. Later errors are often
  consequences of the first.
- `rust-analyzer` works offline: Anvil sets `RUST_SRC_PATH`, so `std`/`core`
  resolve without `rustup`.
- rustup next to Anvil: Anvil's `cargo`/`rustc` come first on `PATH`, but
  `cargo +nightly ...` and projects with a `rust-toolchain(.toml)` are handed to
  rustup's proxies when rustup is installed (rust-analyzer only for `+toolchain`) (set `ANVIL_IGNORE_RUST_TOOLCHAIN=1`
  to keep Anvil's toolchain). Without rustup, `+stable` runs Anvil's toolchain and
  other `+toolchain` names fail with a clear message. The MCP `rust_cargo` tool
  always uses Anvil's toolchain and warns when a toolchain file is present.
- `cargo install` puts binaries in `ANVIL_HOME\cargo-home\bin`, which the
  installer appends to the user `Path`.

## Project layout

```text
Cargo.toml        # [package] edition = "2021", rust-version = "..."
src/lib.rs        # logic (testable)
src/main.rs       # thin CLI calling the library
tests/*.rs        # integration tests (public API only)
```

Workspaces: root `Cargo.toml` with `[workspace] members = ["crates/*"]` and
shared `[workspace.dependencies]`.

## Error handling

- Libraries: one error enum per crate with `thiserror`; never `panic!` on bad input.
- Binaries: `anyhow::Result` + `.context("what failed")` at each I/O boundary.
- Use `?` to propagate. `unwrap()`/`expect()` only for real invariants
  (with a message that says why it cannot fail) and in tests.
- Return `Option` for "not found", `Result` for "failed".

```rust
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Io { path: std::path::PathBuf, #[source] source: std::io::Error },
    #[error("invalid value for {0}")]
    Invalid(String),
}
```

## Idioms that avoid common bugs

- Borrow instead of clone: take `&str`, `&[T]`, `&Path`; return owned values.
- Prefer iterators (`iter().map().filter().collect()`) over index loops.
- Shared state across threads: `Arc<Mutex<T>>` or channels; never `static mut`.
- `unsafe` only with a `// SAFETY:` comment explaining the invariant.
- Exhaustive `match` on enums; avoid `_ =>` when new variants must be handled.

## Tests

```rust
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_valid_input() { assert_eq!(parse("42").unwrap(), 42); }
}
```

Use `tempfile::tempdir()` for filesystem tests; never write to the real user
profile or Windows Registry. Run one test:
`cargo test parses_valid_input -- --nocapture`.

## Windows x86_64 targets and linking in Anvil

- **Host and default target: `x86_64-pc-windows-gnullvm`** (since Anvil 0.4):
  - `rustc`, `cargo`, clippy, rustfmt and rust-analyzer are the official
    `gnullvm` builds; Rust links with `llvm-mingw`'s `clang`/`ld.lld` against
    **UCRT**, the same C runtime as Anvil's `clang`. C and C++ compiled by build
    scripts (`cc`, `cxx`, `cmake` crates: `rusqlite`, `zstd`, `ring`...) therefore
    share Rust's CRT and heap: `stat`, `mbrtowc`, `strtod("0x1p-3")`, `%a` and
    freeing memory across a DLL boundary all behave as in C.
  - `cargo build` output stays in `target\debug` / `target\release` (no triple
    in the path, since it is the host).
  - Standalone `.exe`: Anvil adds `-C target-feature=+crt-static` (Cargo via
    `CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_RUSTFLAGS`, direct `rustc` via the
    shim), so `libunwind` is linked in. If you override `RUSTFLAGS`, keep
    `+crt-static` or the `.exe` will need `libunwind.dll`.
  - C++ through the `cc` crate links libc++ statically (Anvil sets
    `CXXSTDLIB_x86_64_pc_windows_gnullvm=static:-bundle=c++`): no `libc++.dll`.
    Set `CXXSTDLIB` yourself to change it.
- **Legacy target: `x86_64-pc-windows-gnu`** (`--target x86_64-pc-windows-gnu`):
  - Still installed (self-contained MinGW: `-C link-self-contained=yes` is
    injected automatically by both the `rustc` shim and Cargo, including for
    direct `rustc` calls and builds with custom `RUSTFLAGS`), but it
    links **msvcrt.dll** while C compiled by Anvil's `clang` uses UCRT. Mixing
    them breaks: `stat`/`fstat`/`mbrtowc`/`_dupenv_s` do not link, `strtod` of
    hex floats and `inf` returns 0 silently, memory from an MSVC `/MD` DLL
    crashes in `free`, and C++ fails with `cannot find -lc++`. Use it only for
    pure Rust, or C that avoids those functions.
  - Note: `cfg(target_env = "gnu")` is true on both `gnu` and `gnullvm`; use
    `cfg(all(target_env = "gnu", not(target_abi = "llvm")))` to match only
    legacy `windows-gnu`, and do not pass `-C link-self-contained=yes` on
    `gnullvm` (its bundled `crt2.o` mismatches `llvm-mingw`'s `libmingw32.a`).
- Interop with MSVC: a Rust `cdylib` built by Anvil loads in MSVC programs and
  Python `ctypes`; MSVC DLLs are usable from Rust. MSVC **static** libraries
  (`.lib` built with `/MD`/`/MT`) need MSVC's own CRT pieces (`OLDNAMES`,
  `/GS` cookie support, `LIBCMT`): ask the vendor for a DLL instead.
- Build paths with `Path::join`, never string concatenation; handle `\r\n` with
  `str::lines()`.

## Debugging

`cargo build` then `lldb target\debug\myapp.exe` (`b main`, `r`, `bt`, `p var`).
Set `$env:RUST_BACKTRACE = "1"` to get a backtrace on panic.
