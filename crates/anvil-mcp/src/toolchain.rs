//! Structured toolchain runners for Cargo (Rust), Clang/CMake/Ninja/CTest (C/C++),
//! plain program runs and LLDB batch debugging.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anvil_core::InstallLayout;
use anvil_env::dispatch::ToolEnv;
use anvil_env::net::{cargo_offline_env, is_network_failure};
use anvil_env::process::{run_captured, Captured, RunOptions};
use anvil_env::tools::{find_real_tool, managed_tool};
use serde::Serialize;

use crate::diag::{
    absolutize, absolutize_diagnostics, describe_crash, first_error_line, is_output_locked_message,
    parse_cargo_json_diagnostics, parse_clang_diagnostics, parse_ctest, parse_libtest, parse_lldb, parse_rustfmt_check,
    sanitizer_summary, CompilerDiagnostic, LldbOutcome, TestSummary, STATUS_DLL_NOT_FOUND,
};
use crate::filelock;
use crate::pe::{detect_crt_mix, dll_search_dirs, inspect_link_input, locate_dll, missing_dlls};

/// Output kept with `verbose: true`.
const VERBOSE_OUTPUT_CHARS: usize = 12_000;
/// Output kept when a run failed and nothing structured explains why.
const FAIL_OUTPUT_CHARS: usize = 6_000;
/// Output kept when a run failed but diagnostics/test failures already explain it
/// (everything is in `diagnostics`/`tests`; `verbose: true` brings the raw text back).
const CONTEXT_OUTPUT_CHARS: usize = 0;
/// Output kept for `run_program` (the output *is* the result).
const PROGRAM_OUTPUT_CHARS: usize = 8_000;
/// LLDB transcript kept by default.
const DEBUG_TRANSCRIPT_CHARS: usize = 4_000;
/// Maximum warnings kept alongside errors when `!verbose` (errors always come first).
const MAX_WARNINGS_ON_ERROR: usize = 5;
/// Maximum cached crates returned by default (`verbose: true` returns all).
const MAX_CACHED_CRATES: usize = 100;

/// Flags seeded into fresh builds (single-file and new CMake build directories):
/// the warnings every reviewer expects, and machine-readable fix-its.
pub const DEFAULT_CC_FLAGS: &[&str] = &["-Wall", "-Wextra", "-fdiagnostics-parseable-fixits"];

/// Progress sink: receives short human-readable status lines while a tool runs.
pub type ProgressFn = dyn Fn(&str) + Send + Sync;

/// Per-call options shared by every runner: cancellation, progress and verbosity.
#[derive(Clone, Default)]
pub struct CallContext {
    /// Set to `true` to kill the running child process tree.
    pub cancel: Arc<AtomicBool>,
    pub progress: Option<Arc<ProgressFn>>,
    /// Keep full raw stdout/stderr (otherwise only what adds information).
    pub verbose: bool,
}

impl CallContext {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn report_progress(&self, message: &str) {
        if let Some(p) = &self.progress {
            p(message);
        }
    }

    fn run(&self, cmd: &mut Command, timeout: Duration, stage: &str, stdin: Option<&[u8]>) -> io::Result<Captured> {
        self.report_progress(stage);
        let progress = self.progress.clone();
        let stage_owned = stage.to_string();
        let tick = move |elapsed: Duration, line: &str| {
            if let Some(p) = &progress {
                let secs = elapsed.as_secs();
                let msg = if line.is_empty() {
                    format!("{stage_owned} ({secs}s)")
                } else {
                    format!("{stage_owned} ({secs}s): {}", clip_line(line, 160))
                };
                p(&msg);
            }
        };
        let mut opts = RunOptions::new(timeout);
        opts.cancel = Some(&self.cancel);
        opts.stdin = stdin;
        if self.progress.is_some() {
            opts.on_tick = Some(&tick);
        }
        run_captured(cmd, &opts)
    }
}

fn clip_line(line: &str, max: usize) -> String {
    if line.chars().count() <= max {
        return line.to_string();
    }
    let s: String = line.chars().take(max).collect();
    format!("{s}…")
}

/// Where the executed toolchain binary was resolved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolchainSource {
    Anvil,
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTool {
    pub path: PathBuf,
    pub source: ToolchainSource,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolchainRunReport {
    pub ok: bool,
    /// One-line outcome, e.g. "cargo check failed with 1 error. First error: ...".
    pub summary: String,
    pub tool: String,
    pub toolchain: ToolchainSource,
    #[serde(skip_serializing_if = "is_zero")]
    pub error_count: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub warning_count: usize,
    /// Warnings left out of `diagnostics` because errors were present (`verbose: true` includes all).
    #[serde(skip_serializing_if = "is_zero")]
    pub warnings_omitted: usize,
    /// Notes from Anvil itself (PATH fallbacks, ignored options).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Executed command (included with `verbose: true` or unexplained failures).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Working directory (included with `verbose: true` or unexplained failures).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "is_false")]
    pub timed_out: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub cancelled: bool,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<CompilerDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestSummary>,
    /// Windows crash description when a program died from an exception.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crash: Option<String>,
    /// DLLs the program imports that the Windows loader could not find.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub missing_dlls: Vec<String>,
    /// Single executable produced by a build (single-file C/C++, or 1-binary Cargo/CMake build).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<PathBuf>,
    /// Multiple executables produced by a Cargo/CMake build.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub executables: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compile_commands: Option<PathBuf>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    /// `stdout`/`stderr` were cut to their last part; pass `verbose: true` for more.
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// A failed run's raw output was left out because `diagnostics`/`tests` already
    /// explain the failure; pass `verbose: true` to get it. (On success raw output is
    /// always left out and nothing is flagged.)
    #[serde(skip_serializing_if = "is_false")]
    pub output_omitted: bool,
    /// Internal signal for the MCP dispatcher: `compile_commands.json` was generated or
    /// updated, so any cached `clangd` for this workspace should be invalidated.
    #[serde(skip)]
    pub refresh_clangd: bool,
}

/// Inputs to [`finish_report`].
struct RunParts {
    label: String,
    tool: String,
    toolchain: ToolchainSource,
    warnings: Vec<String>,
    command: Vec<String>,
    cwd: PathBuf,
    status: Option<std::process::ExitStatus>,
    timed_out: bool,
    cancelled: bool,
    duration: Duration,
    timeout: Duration,
    stdout: String,
    stderr: String,
    diagnostics: Vec<CompilerDiagnostic>,
    tests: Option<TestSummary>,
    output: Option<PathBuf>,
    executables: Vec<PathBuf>,
    compile_commands: Option<PathBuf>,
    /// `run_program`: output is the result and crashes are decoded.
    program: bool,
    refresh_clangd: bool,
}

impl RunParts {
    fn new(label: impl Into<String>, tool: impl Into<String>, toolchain: ToolchainSource, cwd: &Path) -> Self {
        Self {
            label: label.into(),
            tool: tool.into(),
            toolchain,
            warnings: Vec::new(),
            command: Vec::new(),
            cwd: cwd.to_path_buf(),
            status: None,
            timed_out: false,
            cancelled: false,
            duration: Duration::ZERO,
            timeout: Duration::ZERO,
            stdout: String::new(),
            stderr: String::new(),
            diagnostics: Vec::new(),
            tests: None,
            output: None,
            executables: Vec::new(),
            compile_commands: None,
            program: false,
            refresh_clangd: false,
        }
    }

    fn set_executables(&mut self, mut exes: Vec<PathBuf>) {
        match exes.len() {
            0 => {}
            1 => self.output = exes.pop(),
            _ => self.executables = exes,
        }
    }

    fn captured(mut self, out: &Captured, timeout: Duration) -> Self {
        self.status = out.status;
        self.timed_out = out.timed_out();
        self.cancelled = out.cancelled;
        self.duration += out.elapsed;
        self.timeout = timeout;
        self.stdout = out.stdout.clone();
        self.stderr = out.stderr.clone();
        self
    }
}

/// `\r\n` → `\n`, stray `\r` removed.
fn clean_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "")
}

/// Keep the last `max_chars` of `text`; `true` when something was cut.
/// `max_chars == 0` means "leave the output out" (see [`ToolchainRunReport::output_omitted`]).
fn truncate_tail(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), false);
    }
    if text.len() <= max_chars {
        return (text.to_string(), false);
    }
    // Keep the tail (compiler errors and test summaries are usually at the end).
    let mut start = text.len() - max_chars;
    while !text.is_char_boundary(start) && start < text.len() {
        start += 1;
    }
    (format!("...[truncated]...\n{}", &text[start..]), true)
}

fn summarize(p: &RunParts, ok: bool, errors: usize, warnings: usize, crash: Option<&str>) -> String {
    let label = &p.label;
    if p.cancelled {
        return format!("{label} cancelled");
    }
    if p.timed_out {
        return format!(
            "{label} timed out after {}s (pass a larger timeout_secs)",
            p.timeout.as_secs()
        );
    }
    let warn_suffix = |n: usize| match n {
        0 => String::new(),
        1 => ", 1 warning".to_string(),
        n => format!(", {n} warnings"),
    };
    let first = |level: &str| {
        p.diagnostics
            .iter()
            .find(|d| d.level == level)
            .map(|d| d.short_rel(Some(&p.cwd)))
    };
    if let Some(t) = &p.tests {
        if t.failed > 0 {
            let f = t.failures.first();
            let first_line = f
                .map(|f| f.message.lines().next().unwrap_or("").to_string())
                .unwrap_or_default();
            return format!(
                "{label}: {} of {} tests failed{}. First failure: {}{}",
                t.failed,
                t.passed + t.failed,
                warn_suffix(warnings),
                f.map(|f| f.name.as_str()).unwrap_or("?"),
                if first_line.is_empty() {
                    String::new()
                } else {
                    format!(": {first_line}")
                }
            );
        }
        if ok {
            let ignored = if t.ignored > 0 {
                format!(" ({} ignored)", t.ignored)
            } else {
                String::new()
            };
            return format!(
                "{label}: all {} tests passed{ignored}{}",
                t.passed,
                warn_suffix(warnings)
            );
        }
    }
    if p.program {
        let code = p.status.and_then(|s| s.code());
        let sanitizer = sanitizer_summary(&p.stderr)
            .map(|s| format!(": {s}"))
            .unwrap_or_default();
        return match (crash, code) {
            (Some(c), _) => format!("program crashed: {c}{sanitizer} (use debug_run for a backtrace)"),
            // UBSan (default mode) and ASan with `halt_on_error=0` report and keep going.
            (None, Some(0)) if !sanitizer.is_empty() => format!("program exited with code 0 but reported{sanitizer}"),
            (None, Some(0)) => "program exited with code 0".to_string(),
            (None, Some(c)) => format!("program exited with code {c}{sanitizer}"),
            (None, None) => format!("program terminated{sanitizer}"),
        };
    }
    if ok {
        return match first("warning") {
            Some(w) if warnings > 0 => format!("{label} succeeded{}. First warning: {w}", warn_suffix(warnings)),
            _ => format!("{label} succeeded"),
        };
    }
    if errors > 0 {
        let plural = if errors == 1 { "error" } else { "errors" };
        return format!(
            "{label} failed with {errors} {plural}{}. First error: {}",
            warn_suffix(warnings),
            first("error").unwrap_or_default()
        );
    }
    let code = p
        .status
        .and_then(|s| s.code())
        .map(|c| format!("exit code {c}"))
        .unwrap_or_else(|| "no exit code".into());
    match first_error_line(&[&p.stderr, &p.stdout]) {
        Some(line) => format!("{label} failed ({code}): {line}"),
        None => format!("{label} failed ({code}) without structured diagnostics; see stderr/stdout"),
    }
}

fn finish_report(ctx: &CallContext, mut p: RunParts) -> ToolchainRunReport {
    let ok = p.status.is_some_and(|s| s.success());
    let errors = p.diagnostics.iter().filter(|d| d.level == "error").count();
    let warnings = p.diagnostics.iter().filter(|d| d.level == "warning").count();
    let mut warnings_omitted = 0;
    if errors > 0 {
        // Put errors before warnings (stable order within each group) and cap noisy
        // secondary warnings unless `verbose: true`.
        let (mut errs, mut rest): (Vec<_>, Vec<_>) = p.diagnostics.into_iter().partition(|d| d.level == "error");
        if !ctx.verbose {
            let mut kept_warnings = 0;
            rest.retain(|d| {
                if d.level == "warning" {
                    if kept_warnings < MAX_WARNINGS_ON_ERROR {
                        kept_warnings += 1;
                        true
                    } else {
                        warnings_omitted += 1;
                        false
                    }
                } else {
                    true
                }
            });
        }
        errs.extend(rest);
        p.diagnostics = errs;
    }
    let exit_code = p.status.and_then(|s| s.code());
    let crash = if p.program {
        exit_code.and_then(describe_crash)
    } else {
        None
    };
    let summary = summarize(&p, ok, errors, warnings, crash.as_deref());

    let explained = errors > 0 || p.tests.as_ref().is_some_and(|t| t.failed > 0);
    let include_meta = ctx.verbose || (!ok && !explained && !p.program);
    let limit = if ctx.verbose {
        VERBOSE_OUTPUT_CHARS
    } else if p.program {
        PROGRAM_OUTPUT_CHARS
    } else if ok {
        0
    } else if explained {
        CONTEXT_OUTPUT_CHARS
    } else {
        FAIL_OUTPUT_CHARS
    };
    let raw_stdout = clean_text(&p.stdout);
    let raw_stderr = clean_text(&p.stderr);
    let has_raw = !raw_stdout.trim().is_empty() || !raw_stderr.trim().is_empty();
    let (stdout, t1) = truncate_tail(raw_stdout.trim_end(), limit);
    let (stderr, t2) = truncate_tail(raw_stderr.trim_end(), limit);

    ToolchainRunReport {
        ok,
        summary,
        tool: p.tool,
        toolchain: p.toolchain,
        error_count: errors,
        warning_count: warnings,
        warnings_omitted,
        warnings: p.warnings,
        command: if include_meta { p.command } else { Vec::new() },
        cwd: if include_meta { Some(p.cwd) } else { None },
        exit_code,
        timed_out: p.timed_out,
        cancelled: p.cancelled,
        duration_ms: p.duration.as_millis() as u64,
        diagnostics: p.diagnostics,
        tests: p.tests,
        crash,
        missing_dlls: Vec::new(),
        output: p.output,
        executables: p.executables,
        compile_commands: p.compile_commands,
        stdout,
        stderr,
        truncated: t1 || t2,
        output_omitted: !ok && limit == 0 && has_raw,
        refresh_clangd: p.refresh_clangd,
    }
}

fn apply_extra_env(cmd: &mut Command, env: &BTreeMap<String, String>) {
    for (k, v) in env {
        cmd.env(k, v);
    }
}

/// Resolve an Anvil-managed tool binary, falling back to `PATH` so MCP works in hybrid environments too.
pub fn resolve_tool(layout: &InstallLayout, name: &str) -> Option<ResolvedTool> {
    if let Some(tool) = managed_tool(name) {
        if let Some(path) = find_real_tool(layout, tool) {
            return Some(ResolvedTool {
                path,
                source: ToolchainSource::Anvil,
            });
        }
    }
    let exe_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&exe_name);
        if candidate.is_file() {
            return Some(ResolvedTool {
                path: candidate,
                source: ToolchainSource::Path,
            });
        }
    }
    None
}

fn path_fallback_warning(layout: &InstallLayout, tool_name: &str, resolved: &ResolvedTool) -> Option<String> {
    (resolved.source == ToolchainSource::Path).then(|| {
        format!(
            "{tool_name} not found in Anvil toolchains at {}; falling back to PATH ({})",
            layout.root().display(),
            resolved.path.display()
        )
    })
}

fn require_tool(layout: &InstallLayout, name: &str) -> Result<ResolvedTool, String> {
    resolve_tool(layout, name)
        .ok_or_else(|| format!("{name} not found in Anvil toolchains or PATH (run `anvil install`)"))
}

fn full_command(program: &Path, args: &[String]) -> Vec<String> {
    let mut full = vec![program.display().to_string()];
    full.extend(args.iter().cloned());
    full
}

// ---------------------------------------------------------------------------
// Cargo
// ---------------------------------------------------------------------------

pub struct CargoRequest {
    pub action: String,
    pub workspace: PathBuf,
    pub release: bool,
    pub package: Option<String>,
    pub test_filter: Option<String>,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

/// Fail fast, like `cc_build` does for a missing `CMakeLists.txt`, instead of returning the raw OS
/// error from spawning cargo in a missing directory (`os error 267` on Windows). Cargo itself
/// searches parent directories for `Cargo.toml`, so a crate subdirectory is accepted.
fn check_cargo_workspace(workspace: &Path, extra_args: &[String]) -> Result<(), String> {
    if !workspace.is_dir() {
        return Err(format!("workspace directory does not exist: {}", workspace.display()));
    }
    let manifest_path = extra_args
        .iter()
        .any(|a| a == "--manifest-path" || a.starts_with("--manifest-path="));
    if !manifest_path && !workspace.ancestors().any(|dir| dir.join("Cargo.toml").is_file()) {
        return Err(format!(
            "no Cargo.toml in {} or its parent directories (set `workspace` to the crate or Cargo workspace root)",
            workspace.display()
        ));
    }
    Ok(())
}

/// Run Cargo with isolated Anvil environment and structured diagnostic parsing.
pub fn run_cargo(layout: &InstallLayout, req: &CargoRequest, ctx: &CallContext) -> Result<ToolchainRunReport, String> {
    check_cargo_workspace(&req.workspace, &req.extra_args)?;
    let cargo = require_tool(layout, "cargo")?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "cargo", &cargo).into_iter().collect();

    let has_message_format = req
        .extra_args
        .iter()
        .any(|a| a == "--message-format" || a.starts_with("--message-format="));

    let has_target_selector = req.extra_args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--all-targets"
                | "--lib"
                | "--bins"
                | "--bin"
                | "--tests"
                | "--test"
                | "--examples"
                | "--example"
                | "--benches"
                | "--bench"
        ) || a.starts_with("--bin=")
            || a.starts_with("--test=")
            || a.starts_with("--example=")
            || a.starts_with("--bench=")
    });

    let mut args: Vec<String> = Vec::new();
    let json_diags = match req.action.as_str() {
        "check" | "build" | "test" => {
            args.push(req.action.clone());
            true
        }
        "clippy" => {
            args.push("clippy".into());
            if !has_target_selector {
                args.push("--all-targets".into());
            }
            true
        }
        "clippy_fix" => {
            args.push("clippy".into());
            if !has_target_selector {
                args.push("--all-targets".into());
            }
            for flag in ["--fix", "--allow-dirty", "--allow-staged", "--allow-no-vcs"] {
                if !req.extra_args.iter().any(|a| a == flag) {
                    args.push(flag.into());
                }
            }
            true
        }
        "doc" => {
            args.push("doc".into());
            if !req.extra_args.iter().any(|a| a == "--no-deps") {
                args.push("--no-deps".into());
            }
            true
        }
        "fmt_check" => {
            args.extend(["fmt".into(), "--check".into()]);
            false
        }
        "fmt" => {
            args.push("fmt".into());
            false
        }
        other => {
            return Err(format!(
                "unsupported cargo action '{other}' (expected: check, build, test, clippy, clippy_fix, doc, fmt_check, fmt, cached_crates)"
            ));
        }
    };
    if json_diags && !has_message_format {
        args.push("--message-format=json".into());
    }

    if req.release
        && matches!(
            req.action.as_str(),
            "check" | "build" | "test" | "clippy" | "clippy_fix" | "doc"
        )
        && !req.extra_args.iter().any(|a| a == "--release" || a == "-r")
    {
        args.push("--release".into());
    }
    if let Some(pkg) = &req.package {
        if !pkg.trim().is_empty() {
            args.extend(["-p".into(), pkg.clone()]);
        }
    }
    if let Some(filter) = &req.test_filter {
        if req.action == "test" && !filter.trim().is_empty() {
            args.push(filter.clone());
        }
    }
    args.extend(req.extra_args.iter().cloned());
    if req.action == "fmt_check" && !req.extra_args.iter().any(|a| a.starts_with("--color")) {
        // Plain diffs (no ANSI escapes) that `parse_rustfmt_check` turns into diagnostics.
        if !req.extra_args.iter().any(|a| a == "--") {
            args.push("--".into());
        }
        args.push("--color=never".into());
    }

    if cargo.source == ToolchainSource::Anvil {
        if let Some(file) = anvil_env::rustup::find_toolchain_file(&req.workspace) {
            warnings.push(format!(
                "{} pins a Rust toolchain, but rust_cargo always uses Anvil's (stable {}); run cargo in a shell to use rustup's",
                file.display(),
                anvil_env::dispatch::GNULLVM_TRIPLE
            ));
        }
    }

    let make_cmd = |offline: bool| {
        let mut cmd = Command::new(&cargo.path);
        cmd.args(&args).current_dir(&req.workspace);
        if cargo.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        if offline {
            cmd.env("CARGO_NET_OFFLINE", "true");
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };
    let os_args: Vec<std::ffi::OsString> = args.iter().map(std::ffi::OsString::from).collect();
    let offline = cargo.source == ToolchainSource::Anvil && cargo_offline_env(layout, &os_args).is_some();
    if offline {
        warnings.push("crates.io is unreachable: ran cargo offline with Anvil's offline crates cache".into());
    }

    let label = match req.action.as_str() {
        "fmt_check" => "cargo fmt --check".to_string(),
        "clippy_fix" => "cargo clippy --fix".to_string(),
        _ => format!("cargo {}", args[0]),
    };
    let mut out = ctx
        .run(&mut make_cmd(offline), req.timeout, &label, None)
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    // DNS worked but the download failed (proxy, captive portal...): retry offline once.
    let explicit_offline = os_args.iter().any(|a| a == "--offline" || a == "--frozen")
        || std::env::var_os("CARGO_NET_OFFLINE").is_some()
        || req.env.contains_key("CARGO_NET_OFFLINE");
    let mut used_offline = offline;
    if !out.success() && !offline && !explicit_offline && !ctx.cancelled() && is_network_failure(&out.stderr) {
        warnings.push(
            "network error while updating crates.io: retried cargo offline with Anvil's offline crates cache".into(),
        );
        used_offline = true;
        out = ctx
            .run(&mut make_cmd(true), req.timeout, &format!("{label} (offline)"), None)
            .map_err(|e| format!("failed to run cargo: {e}"))?;
    }
    let mut lock_notes = Vec::new();
    if !out.success() && matches!(req.action.as_str(), "build" | "test") {
        lock_notes = retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace],
            None,
            &req.workspace,
            &mut warnings,
            ctx,
            || {
                ctx.run(
                    &mut make_cmd(used_offline),
                    req.timeout,
                    &format!("{label} (retry)"),
                    None,
                )
                .map_err(|e| format!("failed to run cargo: {e}"))
            },
        )?;
    }

    let (mut diagnostics, clean_stdout) = if json_diags {
        parse_cargo_json_diagnostics(&out.stdout)
    } else if req.action == "fmt_check" {
        (parse_rustfmt_check(&out.stdout), out.stdout.clone())
    } else {
        (Vec::new(), out.stdout.clone())
    };
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    let built_exes = if out.success() && req.action == "build" && json_diags {
        let exes = cargo_built_executables(&out.stdout);
        warnings.extend(crt_mix_warnings(&exes));
        exes
    } else {
        Vec::new()
    };
    if !out.success() {
        let raw_link_text = format!("{}\n{}", out.stdout, out.stderr);
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &raw_link_text,
            &[&req.workspace],
        );
    }
    let mut tests = if req.action == "test" {
        parse_libtest(&clean_stdout)
    } else {
        None
    };
    if let Some(t) = &mut tests {
        for f in &mut t.failures {
            if let Some(file) = &f.file {
                f.file = Some(absolutize(file, &[&req.workspace]));
            }
        }
    }

    let mut parts = RunParts::new(label, "cargo", cargo.source, &req.workspace).captured(&out, req.timeout);
    parts.stdout = clean_stdout;
    parts.warnings = warnings;
    parts.command = full_command(&cargo.path, &args);
    parts.diagnostics = diagnostics;
    parts.tests = tests;
    parts.set_executables(built_exes);
    Ok(finish_report(ctx, parts))
}

// ---------------------------------------------------------------------------
// C / C++: CMake + Ninja or single files
// ---------------------------------------------------------------------------

pub struct CcBuildRequest {
    pub workspace: PathBuf,
    /// Source files for a direct Clang/NASM build (empty = CMake project in `workspace`).
    pub files: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub build_dir: String,
    /// True when the caller explicitly passed `build_dir` (so `sanitizers` won't reroute it).
    pub build_dir_explicit: bool,
    pub build_type: String,
    pub target: Option<String>,
    /// Sanitizers to enable (`address`, `undefined`; aliases `asan`, `ubsan`).
    /// Auto-routes default `build` dir to `build-san` and disables `-static`.
    pub sanitizers: Vec<String>,
    /// Link the C/C++ runtime statically (`-static`) for standalone Windows `.exe` binaries.
    /// `None` = automatic: on for single-file C++ and for fresh CMake build directories,
    /// off with sanitizers or shared libraries (see `cmake_static_args`).
    pub static_link: Option<bool>,
    /// Force running `cmake -S ... -B ...` even when `build.ninja` + `CMakeCache.txt` already match.
    pub reconfigure: bool,
    pub extra_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
}

fn is_nasm_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("asm" | "nasm")
    )
}

fn normalize_sanitizers(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        for part in item.split(',') {
            let trimmed = part.trim().to_ascii_lowercase();
            let norm = match trimmed.as_str() {
                "" => continue,
                "address" | "asan" => "address",
                "undefined" | "ubsan" => "undefined",
                "leak" | "lsan" | "thread" | "tsan" | "memory" | "msan" => {
                    return Err(format!(
                        "sanitizer `{trimmed}` is not supported by llvm-mingw on Windows x86_64 (use `address` and/or `undefined`)"
                    ));
                }
                other => {
                    return Err(format!(
                        "unsupported sanitizer `{other}` (use `address` and/or `undefined`)"
                    ));
                }
            };
            let s = norm.to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    Ok(out)
}

fn has_makefile(workspace: &Path) -> bool {
    ["GNUmakefile", "makefile", "Makefile"]
        .iter()
        .any(|name| workspace.join(name).is_file())
}

fn run_make_build(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let make = resolve_tool(layout, "mingw32-make")
        .or_else(|| resolve_tool(layout, "make"))
        .ok_or_else(|| "required tool `mingw32-make` not found in Anvil installation or PATH".to_string())?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "mingw32-make", &make)
        .into_iter()
        .collect();
    if !req.sanitizers.is_empty() {
        warnings.push(
            "`sanitizers` is not auto-injected for Makefile builds; pass sanitizer flags via `extra_args` (e.g. CFLAGS=...)"
                .into(),
        );
    }
    if req.static_link.is_some() {
        warnings
            .push("`static_link` is not auto-injected for Makefile builds; pass linker flags via `extra_args`".into());
    }
    let mut args = Vec::new();
    if let Some(target) = &req.target {
        if !target.trim().is_empty() {
            args.push(target.clone());
        }
    }
    args.extend(req.extra_args.iter().cloned());

    let env = ToolEnv::for_layout(layout);
    let make_cmd = || {
        let mut cmd = Command::new(&make.path);
        cmd.args(&args).current_dir(&req.workspace);
        if make.source == ToolchainSource::Anvil {
            env.apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };
    let mut out = ctx
        .run(&mut make_cmd(), req.timeout, "mingw32-make", None)
        .map_err(|e| format!("failed to run mingw32-make: {e}"))?;
    let lock_notes = if !out.success() {
        retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace],
            None,
            &req.workspace,
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_cmd(), req.timeout, "mingw32-make (retry)", None)
                    .map_err(|e| format!("failed to run mingw32-make: {e}"))
            },
        )?
    } else {
        Vec::new()
    };

    let combined = format!("{}\n{}", out.stdout, out.stderr);
    let mut diagnostics = parse_clang_diagnostics(&combined);
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    let built_exes = if out.success() {
        let exes = built_executables(&req.workspace);
        warnings.extend(standalone_warning(layout, &exes));
        warnings.extend(crt_mix_warnings(&exes));
        exes
    } else {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined,
            &[&req.workspace],
        );
        Vec::new()
    };
    let mut parts =
        RunParts::new("mingw32-make", "mingw32-make", make.source, &req.workspace).captured(&out, req.timeout);
    parts.warnings = warnings;
    parts.command = full_command(&make.path, &args);
    parts.diagnostics = diagnostics;
    parts.set_executables(built_exes);
    Ok(finish_report(ctx, parts))
}

fn effective_build_dir(req: &CcBuildRequest, sanitizers: &[String]) -> PathBuf {
    let dir_name = if !req.build_dir_explicit && !sanitizers.is_empty() && req.build_dir == "build" {
        "build-san"
    } else {
        req.build_dir.as_str()
    };
    let p = Path::new(dir_name);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        req.workspace.join(p)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CachedCrate {
    pub name: String,
    pub versions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CachedCratesReport {
    pub ok: bool,
    pub summary: String,
    pub cache_dir: PathBuf,
    pub total: usize,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    pub crates: Vec<CachedCrate>,
}

/// Split a Cargo cache stem such as `windows-sys-0.60.2` or `clap-4.5.32-rc.1`
/// into `(crate_name, semver_version)`.
fn split_crate_name_version(stem: &str) -> Option<(&str, &str)> {
    let bytes = stem.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'-' || idx == 0 {
            continue;
        }
        let ver = &stem[idx + 1..];
        if looks_like_semver(ver) {
            return Some((&stem[..idx], ver));
        }
    }
    None
}

fn semver_sort_key(v: &str) -> (u64, u64, u64, bool, &str) {
    let (core, rest) = match v.find(['-', '+']) {
        Some(i) => (&v[..i], &v[i..]),
        None => (v, ""),
    };
    let mut parts = core.split('.');
    let maj = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let min = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let pat = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    // Stable releases sort after pre-releases of the same major.minor.patch.
    let is_stable = !rest.starts_with('-');
    (maj, min, pat, is_stable, rest)
}

fn looks_like_semver(s: &str) -> bool {
    let core = s.split(['-', '+']).next().unwrap_or("");
    let mut parts = core.split('.');
    let Some(maj) = parts.next() else { return false };
    let Some(min) = parts.next() else { return false };
    let Some(pat) = parts.next() else { return false };
    parts.next().is_none()
        && !maj.is_empty()
        && !min.is_empty()
        && !pat.is_empty()
        && maj.bytes().all(|b| b.is_ascii_digit())
        && min.bytes().all(|b| b.is_ascii_digit())
        && pat.bytes().all(|b| b.is_ascii_digit())
}

/// List crates available in Anvil's offline Cargo cache (`ANVIL_HOME\cargo-home\registry`),
/// optionally filtered by case-insensitive crate name substring.
pub fn list_cached_crates(layout: &InstallLayout, filter: Option<&str>, verbose: bool) -> CachedCratesReport {
    let registry_dir = layout.cargo_home().join("registry");
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (subdir, expect_crate_file) in [("cache", true), ("src", false)] {
        let base = registry_dir.join(subdir);
        let Ok(index_dirs) = std::fs::read_dir(&base) else {
            continue;
        };
        for idx_entry in index_dirs.flatten() {
            if !idx_entry.path().is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(idx_entry.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let fname = entry.file_name();
                let Some(fname) = fname.to_str() else { continue };
                let stem = if expect_crate_file {
                    if !path.is_file() {
                        continue;
                    }
                    let Some(s) = fname.strip_suffix(".crate") else {
                        continue;
                    };
                    s
                } else {
                    if !path.is_dir() {
                        continue;
                    }
                    fname
                };
                if let Some((name, ver)) = split_crate_name_version(stem) {
                    let versions = by_name.entry(name.to_string()).or_default();
                    let ver = ver.to_string();
                    if !versions.contains(&ver) {
                        versions.push(ver);
                    }
                }
            }
        }
    }

    let query = filter.map(|f| f.trim().to_ascii_lowercase()).filter(|f| !f.is_empty());
    let mut matched: Vec<(u8, CachedCrate)> = by_name
        .into_iter()
        .filter_map(|(name, mut versions)| {
            versions.sort_by(|a, b| semver_sort_key(a).cmp(&semver_sort_key(b)).then_with(|| a.cmp(b)));
            let rank = match &query {
                None => 0,
                Some(q) => {
                    let low = name.to_ascii_lowercase();
                    if low == *q {
                        0
                    } else if low.starts_with(q) {
                        1
                    } else if low.contains(q) {
                        2
                    } else {
                        return None;
                    }
                }
            };
            Some((rank, CachedCrate { name, versions }))
        })
        .collect();
    matched.sort_by(|(ra, a), (rb, b)| ra.cmp(rb).then_with(|| a.name.cmp(&b.name)));

    let total = matched.len();
    let truncated = !verbose && total > MAX_CACHED_CRATES;
    let crates: Vec<CachedCrate> = matched
        .into_iter()
        .take(if verbose { usize::MAX } else { MAX_CACHED_CRATES })
        .map(|(_, c)| c)
        .collect();

    let summary = match (&query, total) {
        (Some(q), 0) => format!("no cached crates matching '{q}' in {}", registry_dir.display()),
        (Some(q), n) => format!("{n} cached crate(s) matching '{q}'"),
        (None, 0) => format!("offline crate cache is empty ({})", registry_dir.display()),
        (None, n) => format!("{n} cached crate(s) in Anvil offline cache"),
    };

    CachedCratesReport {
        ok: true,
        summary,
        cache_dir: registry_dir,
        total,
        truncated,
        crates,
    }
}

/// Build a C/C++/NASM project via CMake + Ninja (generating `compile_commands.json`),
/// `mingw32-make` (when a `Makefile` is present), or compile source files directly.
pub fn run_cc_build(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    if !req.files.is_empty() {
        return compile_cc_files(layout, req, ctx);
    }

    let cmake_lists = req.workspace.join("CMakeLists.txt");
    if !cmake_lists.is_file() {
        if has_makefile(&req.workspace) {
            return run_make_build(layout, req, ctx);
        }
        return Err(format!(
            "no CMakeLists.txt or Makefile in {} (pass `files` to compile C/C++/NASM source files directly)",
            req.workspace.display()
        ));
    }

    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let cmake = require_tool(layout, "cmake")?;
    let mut warnings = Vec::new();
    let mut toolchain = cmake.source;
    if let Some(w) = path_fallback_warning(layout, "cmake", &cmake) {
        warnings.push(w);
    }

    let build_path = effective_build_dir(req, &sanitizers);
    let env = ToolEnv::for_layout(layout);

    // Step 1: Configure with Ninja + compile_commands.json (skipped when already configured
    // with matching settings; Ninja itself re-runs CMake if CMakeLists.txt changed).
    let cached_linker_flags = read_cmake_cache_value(&build_path, "CMAKE_EXE_LINKER_FLAGS");
    let cached_shared_linker_flags = read_cmake_cache_value(&build_path, "CMAKE_SHARED_LINKER_FLAGS");
    let cached_c_flags = read_cmake_cache_value(&build_path, "CMAKE_C_FLAGS");
    let cached_cxx_flags = read_cmake_cache_value(&build_path, "CMAKE_CXX_FLAGS");
    let had_cached_sanitizer = [
        &cached_c_flags,
        &cached_cxx_flags,
        &cached_linker_flags,
        &cached_shared_linker_flags,
    ]
    .iter()
    .any(|v| v.as_deref().is_some_and(|s| s.contains("-fsanitize=")));
    let mut did_configure = false;
    let cfg_elapsed = if can_skip_cmake_configure(&build_path, req, &sanitizers, cached_linker_flags.as_deref()) {
        Duration::ZERO
    } else {
        did_configure = true;
        let mut cfg_args = vec![
            "-S".into(),
            req.workspace.display().to_string(),
            "-B".into(),
            build_path.display().to_string(),
            "-G".into(),
            "Ninja".into(),
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
            format!("-DCMAKE_BUILD_TYPE={}", req.build_type),
        ];
        if let Some(clang) = resolve_tool(layout, "clang") {
            if let Some(w) = path_fallback_warning(layout, "clang", &clang) {
                toolchain = ToolchainSource::Path;
                warnings.push(w);
            }
            cfg_args.push(format!("-DCMAKE_C_COMPILER={}", clang.path.display()));
        }
        if let Some(clangxx) = resolve_tool(layout, "clang++") {
            if let Some(w) = path_fallback_warning(layout, "clang++", &clangxx) {
                toolchain = ToolchainSource::Path;
                warnings.push(w);
            }
            cfg_args.push(format!("-DCMAKE_CXX_COMPILER={}", clangxx.path.display()));
        }
        cfg_args.extend(cmake_static_args(
            req.static_link,
            !sanitizers.is_empty(),
            &req.extra_args,
            cached_linker_flags.as_deref(),
            &mut warnings,
        ));
        cfg_args.extend(cmake_flag_init_args(
            &req.extra_args,
            &sanitizers,
            had_cached_sanitizer,
            &mut warnings,
        ));
        cfg_args.extend(req.extra_args.iter().cloned());

        let mut cfg_cmd = Command::new(&cmake.path);
        cfg_cmd.args(&cfg_args).current_dir(&req.workspace);
        if cmake.source == ToolchainSource::Anvil {
            env.apply(&mut cfg_cmd);
        }
        apply_extra_env(&mut cfg_cmd, &req.env);
        let cfg_out = ctx
            .run(&mut cfg_cmd, req.timeout, "cmake configure", None)
            .map_err(|e| format!("failed to run cmake configure: {e}"))?;
        if !cfg_out.success() {
            let mut diagnostics = parse_clang_diagnostics(&format!("{}\n{}", cfg_out.stdout, cfg_out.stderr));
            absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
            let mut parts =
                RunParts::new("cmake configure", "cmake", toolchain, &req.workspace).captured(&cfg_out, req.timeout);
            parts.warnings = warnings;
            parts.command = full_command(&cmake.path, &cfg_args);
            parts.diagnostics = diagnostics;
            return Ok(finish_report(ctx, parts));
        }
        cfg_out.elapsed
    };

    // Step 2: Build.
    let mut build_args = vec!["--build".into(), build_path.display().to_string()];
    if let Some(target) = &req.target {
        if !target.trim().is_empty() {
            build_args.extend(["--target".into(), target.clone()]);
        }
    }
    let make_build_cmd = || {
        let mut cmd = Command::new(&cmake.path);
        cmd.args(&build_args).current_dir(&req.workspace);
        if cmake.source == ToolchainSource::Anvil {
            env.apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };
    let mut build_out = ctx
        .run(&mut make_build_cmd(), req.timeout, "cmake build", None)
        .map_err(|e| format!("failed to run cmake build: {e}"))?;
    let lock_notes = if !build_out.success() {
        retry_or_diagnose_output_lock(
            &mut build_out,
            &[&build_path, &req.workspace],
            None,
            &build_path,
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_build_cmd(), req.timeout, "cmake build (retry)", None)
                    .map_err(|e| format!("failed to run cmake build: {e}"))
            },
        )?
    } else {
        Vec::new()
    };

    let cc_json = build_path.join("compile_commands.json");
    let compile_commands = cc_json.is_file().then_some(cc_json);

    let combined_build = format!("{}\n{}", build_out.stdout, build_out.stderr);
    let mut diagnostics = parse_clang_diagnostics(&combined_build);
    absolutize_diagnostics(&mut diagnostics, &[&build_path, &req.workspace]);

    let built_exes = if build_out.success() {
        let exes = built_executables(&build_path);
        warnings.extend(standalone_warning(layout, &exes));
        warnings.extend(crt_mix_warnings(&exes));
        exes
    } else {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined_build,
            &[&build_path, &req.workspace],
        );
        Vec::new()
    };
    let mut parts = RunParts::new("cmake build", "cmake", toolchain, &req.workspace).captured(&build_out, req.timeout);
    parts.duration += cfg_elapsed;
    parts.warnings = warnings;
    parts.command = full_command(&cmake.path, &build_args);
    parts.diagnostics = diagnostics;
    parts.refresh_clangd = did_configure && compile_commands.is_some();
    parts.compile_commands = compile_commands;
    parts.set_executables(built_exes);
    Ok(finish_report(ctx, parts))
}

fn is_cpp_source(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("cc" | "cpp" | "cxx" | "c++" | "mm")
    )
}

fn nasm_defines_entry(path: &Path, symbol: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let label = format!("{symbol}:");
    text.lines().any(|l| {
        let code = l.split(';').next().unwrap_or("").trim();
        if code == label || code.starts_with(&format!("{label} ")) || code.starts_with(&format!("{label}\t")) {
            return true;
        }
        let mut parts = code.split_whitespace();
        if parts.next().is_some_and(|kw| kw.eq_ignore_ascii_case("global")) {
            let rest = &code[6..];
            return rest
                .split(|c: char| c.is_whitespace() || c == ',')
                .any(|tok| tok == symbol);
        }
        false
    })
}

fn compile_nasm_files(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    abs_files: &[PathBuf],
    nasm_files: &[PathBuf],
    cc_files: &[PathBuf],
    sanitizers: &[String],
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let nasm = require_tool(layout, "nasm")?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, "nasm", &nasm).into_iter().collect();
    let extra_out = extra_args_output(&req.extra_args);
    if req.output.is_some() && extra_out.is_some() {
        return Err("cannot specify both `output` and `-o` in `extra_args`".into());
    }
    let compile_only = req.extra_args.iter().any(|a| matches!(a.as_str(), "-c" | "-S" | "-E"));
    if compile_only && !cc_files.is_empty() {
        return Err(
            "compile-only flags (-c/-S/-E) cannot be combined with mixed NASM and C/C++ files; compile them in separate cc_build calls".into(),
        );
    }
    let _obj_tmp = if compile_only {
        None
    } else {
        Some(tempfile::tempdir().map_err(|e| format!("failed to create temp dir for objects: {e}"))?)
    };

    let started = Instant::now();
    let mut obj_paths = Vec::with_capacity(nasm_files.len());
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut diagnostics = Vec::new();
    let mut last_cmd = Vec::new();
    let mut last_cap: Option<Captured> = None;

    for (idx, asm) in nasm_files.iter().enumerate() {
        let obj = if let Some(tmp) = &_obj_tmp {
            let stem = asm.file_stem().and_then(|s| s.to_str()).unwrap_or("asm");
            tmp.path().join(format!("{stem}_{idx}.obj"))
        } else if nasm_files.len() == 1 && cc_files.is_empty() {
            if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
                if p.is_absolute() {
                    p
                } else {
                    req.workspace.join(p)
                }
            } else {
                asm.with_extension("obj")
            }
        } else {
            asm.with_extension("obj")
        };

        let mut nasm_args = vec!["-f".into(), "win64".into()];
        if wants_default_debug_info(&req.extra_args) {
            nasm_args.push("-g".into());
        }
        // Forward preprocessor/include flags (`-I`, `-D`) to NASM so `%include` and macros work.
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                nasm_args.push(arg.clone());
                if let Some(val) = extra_it.next() {
                    nasm_args.push(val.clone());
                }
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                nasm_args.push(arg.clone());
            }
        }
        nasm_args.extend([asm.display().to_string(), "-o".into(), obj.display().to_string()]);
        last_cmd = full_command(&nasm.path, &nasm_args);
        let mut cmd = Command::new(&nasm.path);
        cmd.args(&nasm_args).current_dir(&req.workspace);
        if nasm.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        let cap = ctx
            .run(&mut cmd, req.timeout, "nasm", None)
            .map_err(|e| format!("failed to run nasm: {e}"))?;
        let out = clean_text(&cap.stdout);
        let err = clean_text(&cap.stderr);
        combined_stdout.push_str(&out);
        combined_stderr.push_str(&err);
        diagnostics.extend(parse_clang_diagnostics(&err));
        if !cap.success() {
            absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
            let mut parts =
                RunParts::new("nasm assemble", "nasm", nasm.source, &req.workspace).captured(&cap, req.timeout);
            parts.duration = started.elapsed();
            parts.stdout = combined_stdout;
            parts.stderr = combined_stderr;
            parts.warnings = warnings;
            parts.command = last_cmd;
            parts.diagnostics = diagnostics;
            return Ok(finish_report(ctx, parts));
        }
        last_cap = Some(cap);
        obj_paths.push(obj);
    }

    if compile_only && cc_files.is_empty() {
        let mut cap = last_cap.expect("nasm_files is non-empty");
        cap.elapsed = started.elapsed();
        absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
        let mut parts = RunParts::new("nasm assemble", "nasm", nasm.source, &req.workspace).captured(&cap, req.timeout);
        parts.stdout = combined_stdout;
        parts.stderr = combined_stderr;
        parts.warnings = warnings;
        parts.command = last_cmd;
        parts.diagnostics = diagnostics;
        parts.set_executables(obj_paths);
        return Ok(finish_report(ctx, parts));
    }

    let first = &abs_files[0];
    let source_dir = first
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&req.workspace);
    let out_path = if let Some(p) = req.output.clone().or_else(|| extra_out.clone()) {
        if p.is_absolute() {
            p
        } else {
            req.workspace.join(p)
        }
    } else {
        let stem = first
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "a".into());
        source_dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX))
    };

    let is_cpp = cc_files.iter().any(|f| is_cpp_source(f));
    let tool_name = if is_cpp { "clang++" } else { "clang" };
    let compiler = require_tool(layout, tool_name)?;
    if let Some(w) = path_fallback_warning(layout, tool_name, &compiler) {
        warnings.push(w);
    }

    let standalone_entry = if cc_files.is_empty() && !nasm_files.iter().any(|f| nasm_defines_entry(f, "main")) {
        if nasm_files.iter().any(|f| nasm_defines_entry(f, "_start")) {
            Some("_start")
        } else if nasm_files.iter().any(|f| nasm_defines_entry(f, "mainCRTStartup")) {
            Some("mainCRTStartup")
        } else {
            None
        }
    } else {
        None
    };

    let mut args = Vec::new();
    if !cc_files.is_empty() {
        for default_flag in DEFAULT_CC_FLAGS {
            if !req.extra_args.iter().any(|a| a == default_flag) {
                args.push((*default_flag).to_string());
            }
        }
    }
    if wants_default_debug_info(&req.extra_args) {
        args.push("-g".into());
    }
    if !sanitizers.is_empty() {
        args.push(format!("-fsanitize={}", sanitizers.join(",")));
        args.push("-fno-omit-frame-pointer".into());
    }
    if let Some(entry) = standalone_entry {
        if !req.extra_args.iter().any(|a| a == "-nostdlib") {
            args.push("-nostdlib".into());
        }
        if !req
            .extra_args
            .iter()
            .any(|a| a.starts_with("-Wl,-e,") || a.starts_with("-Wl,--entry"))
        {
            args.push(format!("-Wl,-e,{entry}"));
        }
    } else {
        match resolve_single_file_static_link(is_cpp, req.static_link, !sanitizers.is_empty(), &req.extra_args) {
            StaticLinkDecision::Add => args.push("-static".into()),
            StaticLinkDecision::SkipWithWarning(w) => warnings.push(w),
            StaticLinkDecision::Skip => {}
        }
        // Anvil's `clang++.cfg` links libc++/libunwind statically; `static_link: false`
        // asks for the DLLs, so skip it (keeping llvm-mingw's own configuration).
        let anvil_cxx_cfg = anvil_env::toolchain_config::clangxx_cfg_path(layout);
        if is_cpp
            && req.static_link == Some(false)
            && compiler.source == ToolchainSource::Anvil
            && anvil_cxx_cfg.is_file()
            && !req.extra_args.iter().any(|a| a.contains("-config"))
        {
            args.extend(
                anvil_env::toolchain_config::DYNAMIC_CXX_RUNTIME_ARGS
                    .iter()
                    .map(|a| a.to_string()),
            );
        }
    }
    for f in cc_files {
        args.push(f.display().to_string());
    }
    for obj in &obj_paths {
        args.push(obj.display().to_string());
    }
    if cc_files.is_empty() {
        // Do not forward NASM-only preprocessor flags when there are no C/C++ sources.
        let mut extra_it = req.extra_args.iter();
        while let Some(arg) = extra_it.next() {
            if matches!(arg.as_str(), "-I" | "-i" | "-D" | "-d") {
                let _ = extra_it.next();
            } else if arg.starts_with("-I") || arg.starts_with("-D") {
                continue;
            } else {
                args.push(arg.clone());
            }
        }
    } else {
        args.extend(req.extra_args.iter().cloned());
    }
    if standalone_entry.is_some() && !req.extra_args.iter().any(|a| a.eq_ignore_ascii_case("-lkernel32")) {
        args.push("-lkernel32".into());
    }
    if req.output.is_some() || extra_out.is_none() {
        args.push("-o".into());
        args.push(out_path.display().to_string());
    }

    let make_link_cmd = || {
        let mut cmd = Command::new(&compiler.path);
        cmd.args(&args).current_dir(&req.workspace);
        if compiler.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };

    let stage = format!("nasm+{tool_name}");
    let mut out = ctx
        .run(&mut make_link_cmd(), req.timeout, &stage, None)
        .map_err(|e| format!("failed to run {tool_name}: {e}"))?;
    let lock_notes = if !out.success() {
        retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace, source_dir],
            Some(&out_path),
            out_path.parent().unwrap_or(&req.workspace),
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_link_cmd(), req.timeout, &format!("{stage} (retry)"), None)
                    .map_err(|e| format!("failed to run {tool_name}: {e}"))
            },
        )?
    } else {
        Vec::new()
    };
    out.elapsed = started.elapsed();
    let link_out = clean_text(&out.stdout);
    let link_err = clean_text(&out.stderr);
    combined_stdout.push_str(&link_out);
    combined_stderr.push_str(&link_err);
    let combined_link = format!("{link_out}\n{link_err}");
    diagnostics.extend(parse_clang_diagnostics(&combined_link));
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);

    let ok = out.success();
    let output = (ok && out_path.is_file()).then_some(out_path);
    let is_exe = output.as_ref().is_some_and(|p| {
        p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(std::env::consts::EXE_EXTENSION))
    });
    if is_exe {
        warnings.extend(standalone_warning(layout, output.as_slice()));
        warnings.extend(crt_mix_warnings(output.as_slice()));
    } else if !ok {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined_link,
            &[&req.workspace, source_dir],
        );
    }

    let toolchain = if nasm.source == ToolchainSource::Path || compiler.source == ToolchainSource::Path {
        ToolchainSource::Path
    } else {
        ToolchainSource::Anvil
    };
    let mut parts = RunParts::new("nasm build", stage, toolchain, &req.workspace).captured(&out, req.timeout);
    parts.stdout = combined_stdout;
    parts.stderr = combined_stderr;
    parts.warnings = warnings;
    parts.command = full_command(&compiler.path, &args);
    parts.diagnostics = diagnostics;
    parts.output = output;
    Ok(finish_report(ctx, parts))
}

fn compile_cc_files(
    layout: &InstallLayout,
    req: &CcBuildRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let sanitizers = normalize_sanitizers(&req.sanitizers)?;
    let abs_files: Vec<PathBuf> = req
        .files
        .iter()
        .map(|f| {
            if f.is_absolute() {
                f.clone()
            } else {
                req.workspace.join(f)
            }
        })
        .collect();
    for f in &abs_files {
        if !f.is_file() {
            return Err(format!("source file does not exist: {}", f.display()));
        }
    }
    let (nasm_files, cc_files): (Vec<PathBuf>, Vec<PathBuf>) =
        abs_files.iter().cloned().partition(|f| is_nasm_source(f));
    if !nasm_files.is_empty() {
        return compile_nasm_files(layout, req, &abs_files, &nasm_files, &cc_files, &sanitizers, ctx);
    }

    let first = &abs_files[0];
    let is_cpp = abs_files.iter().any(|f| is_cpp_source(f));
    let tool_name = if is_cpp { "clang++" } else { "clang" };
    let compiler = require_tool(layout, tool_name)?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, tool_name, &compiler)
        .into_iter()
        .collect();

    let compile_only = req.extra_args.iter().any(|a| matches!(a.as_str(), "-c" | "-S" | "-E"));
    let extra_out = extra_args_output(&req.extra_args);
    let source_dir = first
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(&req.workspace);
    let out_path = match (&req.output, &extra_out) {
        (Some(p), _) if p.is_absolute() => Some(p.clone()),
        (Some(p), _) => Some(req.workspace.join(p)),
        (None, Some(p)) if p.is_absolute() => Some(p.clone()),
        (None, Some(p)) => Some(req.workspace.join(p)),
        (None, None) if compile_only => None,
        (None, None) => {
            let stem = first
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "a".into());
            Some(source_dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX)))
        }
    };

    let mut args = Vec::new();
    for default_flag in DEFAULT_CC_FLAGS {
        if !req.extra_args.iter().any(|a| a == default_flag) {
            args.push((*default_flag).to_string());
        }
    }
    // Debug info by default (also with `-O2`, like CMake's RelWithDebInfo), so ASan
    // reports and `debug_run` show source lines; only an explicit `-g*` / `-s` wins.
    if wants_default_debug_info(&req.extra_args) {
        args.push("-g".into());
    }
    if !sanitizers.is_empty() {
        args.push(format!("-fsanitize={}", sanitizers.join(",")));
        args.push("-fno-omit-frame-pointer".into());
    }
    match resolve_single_file_static_link(is_cpp, req.static_link, !sanitizers.is_empty(), &req.extra_args) {
        StaticLinkDecision::Add => args.push("-static".into()),
        StaticLinkDecision::SkipWithWarning(w) => warnings.push(w),
        StaticLinkDecision::Skip => {}
    }
    // Anvil's `clang++.cfg` links libc++/libunwind statically; `static_link: false`
    // asks for the DLLs, so skip it (keeping llvm-mingw's own configuration).
    let anvil_cxx_cfg = anvil_env::toolchain_config::clangxx_cfg_path(layout);
    if is_cpp
        && req.static_link == Some(false)
        && compiler.source == ToolchainSource::Anvil
        && anvil_cxx_cfg.is_file()
        && !req.extra_args.iter().any(|a| a.contains("-config"))
    {
        args.extend(
            anvil_env::toolchain_config::DYNAMIC_CXX_RUNTIME_ARGS
                .iter()
                .map(|a| a.to_string()),
        );
    }
    args.extend(abs_files.iter().map(|f| f.display().to_string()));
    if req.output.is_some() || extra_out.is_none() {
        if let Some(out) = &out_path {
            args.push("-o".into());
            args.push(out.display().to_string());
        }
    }
    args.extend(req.extra_args.iter().cloned());

    let make_cc_cmd = || {
        let mut cmd = Command::new(&compiler.path);
        cmd.args(&args).current_dir(&req.workspace);
        if compiler.source == ToolchainSource::Anvil {
            ToolEnv::for_layout(layout).apply(&mut cmd);
        }
        apply_extra_env(&mut cmd, &req.env);
        cmd
    };

    let mut out = ctx
        .run(&mut make_cc_cmd(), req.timeout, tool_name, None)
        .map_err(|e| format!("failed to run {tool_name}: {e}"))?;
    let lock_notes = if !out.success() {
        retry_or_diagnose_output_lock(
            &mut out,
            &[&req.workspace, source_dir],
            out_path.as_deref(),
            out_path.as_deref().and_then(Path::parent).unwrap_or(&req.workspace),
            &mut warnings,
            ctx,
            || {
                ctx.run(&mut make_cc_cmd(), req.timeout, &format!("{tool_name} (retry)"), None)
                    .map_err(|e| format!("failed to run {tool_name}: {e}"))
            },
        )?
    } else {
        Vec::new()
    };
    let combined_out = format!("{}\n{}", out.stdout, out.stderr);
    let mut diagnostics = parse_clang_diagnostics(&combined_out);
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);

    let ok = out.success();
    let output = out_path.filter(|p| ok && p.is_file());
    let is_exe = output.as_ref().is_some_and(|p| {
        p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(std::env::consts::EXE_EXTENSION))
    });
    if is_exe {
        warnings.extend(standalone_warning(layout, output.as_slice()));
        warnings.extend(crt_mix_warnings(output.as_slice()));
    } else if !ok {
        attach_link_notes(
            layout,
            &mut diagnostics,
            &mut warnings,
            &lock_notes,
            &req.extra_args,
            &combined_out,
            &[&req.workspace, source_dir],
        );
    }
    let mut parts = RunParts::new(tool_name, tool_name, compiler.source, &req.workspace).captured(&out, req.timeout);
    parts.warnings = warnings;
    parts.command = full_command(&compiler.path, &args);
    parts.diagnostics = diagnostics;
    parts.output = output;
    Ok(finish_report(ctx, parts))
}

/// `-g` is added unless the caller chose the debug info level (`-g*`, `-gline-tables-only`,
/// `-g0`) or asked to strip symbols (`-s`, `-Wl,-s`, `-Wl,--strip-all`). Optimization
/// flags do not count: `-O2 -g` is a normal combination.
fn wants_default_debug_info(extra_args: &[String]) -> bool {
    !extra_args.iter().any(|a| {
        a.starts_with("-g") || a == "-s" || a == "-Wl,-s" || a.starts_with("-Wl,--strip") || a == "--strip-all"
    })
}

/// Extract the last `-o <path>` / `-o<path>` passed via `extra_args`.
fn extra_args_output(extra_args: &[String]) -> Option<PathBuf> {
    let mut out = None;
    let mut iter = extra_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-o" {
            if let Some(val) = iter.next().filter(|v| !v.is_empty()) {
                out = Some(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("-o") {
            if !val.is_empty() {
                out = Some(PathBuf::from(val));
            }
        }
    }
    out
}

const STATIC_SKIPPED_SANITIZERS: &str = "static_link=true skipped because sanitizers require the dynamic runtime DLLs";

/// `true` for CMake values that enable an option.
fn cmake_value_enabled(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_uppercase().as_str(),
        "" | "OFF" | "0" | "FALSE" | "NO" | "N" | "IGNORE" | "NOTFOUND"
    )
}

/// Split `-DNAME[:TYPE]=VALUE` into `(NAME, VALUE)`.
fn cmake_define(arg: &str) -> Option<(&str, &str)> {
    let (name, value) = arg.strip_prefix("-D")?.split_once('=')?;
    Some((name.split(':').next().unwrap_or(name), value))
}

/// Sanitizers or shared libraries make a static C++ runtime unsafe for CMake builds:
/// `-fsanitize=...` flags, `-D<...SANITIZ...>=<enabled>` project options, `BUILD_SHARED_LIBS=ON`.
fn cmake_static_incompatible(extra_args: &[String]) -> bool {
    has_sanitizer_flag(extra_args)
        || extra_args.iter().filter_map(|a| cmake_define(a)).any(|(name, value)| {
            let name = name.to_ascii_uppercase();
            (name.contains("SANITIZ") || name == "BUILD_SHARED_LIBS") && cmake_value_enabled(value)
        })
}

/// Read `NAME:TYPE=VALUE` from `<build>/CMakeCache.txt`.
fn read_cmake_cache_value(build_dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(build_dir.join("CMakeCache.txt")).ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.split(':').next() == Some(name)).then(|| value.to_string())
    })
}

fn norm_path_key(p: &Path) -> String {
    let s = p.display().to_string().replace('/', "\\").to_ascii_lowercase();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.trim_end_matches('\\').to_string()
}

fn has_static_flag(flags: Option<&str>) -> bool {
    flags.is_some_and(|f| f.split_whitespace().any(|t| t == "-static"))
}

/// Skip `cmake -S ... -B ...` when the Ninja build directory already exists and matches
/// the requested source dir, build type, `sanitizers`, and `static_link` mode (Ninja itself triggers a
/// reconfigure when `CMakeLists.txt` changes).
fn can_skip_cmake_configure(
    build_path: &Path,
    req: &CcBuildRequest,
    sanitizers: &[String],
    cached_linker_flags: Option<&str>,
) -> bool {
    if req.reconfigure || !req.extra_args.is_empty() {
        return false;
    }
    if !build_path.join("build.ninja").is_file() || !build_path.join("CMakeCache.txt").is_file() {
        return false;
    }
    if read_cmake_cache_value(build_path, "CMAKE_GENERATOR").as_deref() != Some("Ninja") {
        return false;
    }
    if read_cmake_cache_value(build_path, "CMAKE_BUILD_TYPE").as_deref() != Some(req.build_type.as_str()) {
        return false;
    }
    let Some(home) = read_cmake_cache_value(build_path, "CMAKE_HOME_DIRECTORY") else {
        return false;
    };
    let ws_match = norm_path_key(Path::new(&home)) == norm_path_key(&req.workspace)
        || std::fs::canonicalize(&home)
            .ok()
            .zip(std::fs::canonicalize(&req.workspace).ok())
            .is_some_and(|(a, b)| norm_path_key(&a) == norm_path_key(&b));
    if !ws_match {
        return false;
    }
    let cached_c = read_cmake_cache_value(build_path, "CMAKE_C_FLAGS").unwrap_or_default();
    let cached_cxx = read_cmake_cache_value(build_path, "CMAKE_CXX_FLAGS").unwrap_or_default();
    if !sanitizers.is_empty() {
        let needle = format!("-fsanitize={}", sanitizers.join(","));
        let has_exact = |s: &str| s.split_whitespace().any(|tok| tok == needle);
        if !has_exact(&cached_c) && !has_exact(&cached_cxx) {
            return false;
        }
    } else if cached_c.contains("-fsanitize=")
        || cached_cxx.contains("-fsanitize=")
        || cached_linker_flags.is_some_and(|f| f.contains("-fsanitize="))
    {
        return false;
    }
    match req.static_link {
        Some(true) if !has_static_flag(cached_linker_flags) => return false,
        Some(false) if has_static_flag(cached_linker_flags) => return false,
        _ => {}
    }
    for key in ["CMAKE_C_COMPILER", "CMAKE_CXX_COMPILER"] {
        if let Some(compiler) = read_cmake_cache_value(build_path, key).filter(|v| !v.is_empty()) {
            if !Path::new(&compiler).is_file() {
                return false;
            }
        }
    }
    true
}

/// `-DCMAKE_<LANG>_FLAGS_INIT=-Wall -Wextra -fdiagnostics-parseable-fixits`: like
/// `CMAKE_EXE_LINKER_FLAGS_INIT`, only seeds a *fresh* build directory, so the build,
/// `compile_commands.json` and clangd all report the usual warnings. When `sanitizers`
/// is non-empty, passes `-fsanitize=... -fno-omit-frame-pointer` explicitly on both
/// compiler and linker flags; when switching off sanitizers in a cached sanitizer build
/// dir (`had_cached_sanitizer`), actively clears those cached flags. Seeding is skipped
/// when the caller sets any C/C++ flags variable itself; the explicit sanitizer/clear
/// flags only yield to the exact `CMAKE_<LANG>_FLAGS` the caller sets (a warning is
/// added when that drops the sanitizer instrumentation).
fn cmake_flag_init_args(
    extra_args: &[String],
    sanitizers: &[String],
    had_cached_sanitizer: bool,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let defines: Vec<(String, &str)> = extra_args
        .iter()
        .filter_map(|a| cmake_define(a))
        .map(|(name, value)| (name.to_ascii_uppercase(), value))
        .collect();
    let user_flags = defines
        .iter()
        .any(|(n, _)| n.starts_with("CMAKE_C_FLAGS") || n.starts_with("CMAKE_CXX_FLAGS"));
    // Last `-D` wins in CMake, and `extra_args` are appended after these arguments.
    let user_lang_flags = |var: &str| defines.iter().rev().find(|(n, _)| n == var).map(|(_, v)| *v);
    if !sanitizers.is_empty() {
        let san = format!("-fsanitize={}", sanitizers.join(","));
        let flags = format!("{} {san} -fno-omit-frame-pointer", DEFAULT_CC_FLAGS.join(" "));
        let mut out = Vec::new();
        for var in ["CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"] {
            match user_lang_flags(var) {
                None => out.push(format!("-D{var}={flags}")),
                Some(v) if !v.contains("-fsanitize=") => warnings.push(format!(
                    "extra_args sets {var} without `{san}`: that code is not instrumented; add `{san} -fno-omit-frame-pointer` to it"
                )),
                Some(_) => {}
            }
        }
        if !extra_args.iter().any(|a| a.contains("CMAKE_EXE_LINKER_FLAGS")) {
            out.push(format!("-DCMAKE_EXE_LINKER_FLAGS={san}"));
        }
        if !extra_args.iter().any(|a| a.contains("CMAKE_SHARED_LINKER_FLAGS")) {
            out.push(format!("-DCMAKE_SHARED_LINKER_FLAGS={san}"));
        }
        return out;
    }
    if had_cached_sanitizer {
        let mut out = Vec::new();
        let flags = DEFAULT_CC_FLAGS.join(" ");
        for var in ["CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"] {
            if user_lang_flags(var).is_none() {
                out.push(format!("-D{var}={flags}"));
            }
        }
        if !extra_args.iter().any(|a| a.contains("CMAKE_SHARED_LINKER_FLAGS")) {
            out.push("-DCMAKE_SHARED_LINKER_FLAGS=".into());
        }
        return out;
    }
    if user_flags {
        return Vec::new();
    }
    let flags = DEFAULT_CC_FLAGS.join(" ");
    vec![
        format!("-DCMAKE_C_FLAGS_INIT={flags}"),
        format!("-DCMAKE_CXX_FLAGS_INIT={flags}"),
    ]
}

/// CMake configure arguments implementing `static_link` (standalone `.exe` without
/// `libc++.dll`/`libunwind.dll`):
///
/// * user-provided `CMAKE_EXE_LINKER_FLAGS` always wins (nothing added);
/// * `None` (default): `-DCMAKE_EXE_LINKER_FLAGS_INIT=-static`, which only seeds a
///   fresh build directory and never overrides flags cached by an earlier configure
///   (unless replacing a cached `-fsanitize=` left by an earlier sanitizer run);
/// * `Some(true)`: forces `-DCMAKE_EXE_LINKER_FLAGS=-static`;
/// * sanitizers / shared libs / `Some(false)`: no `-static`, and a cached `-static`
///   or `-fsanitize=` left by Anvil is reset.
fn cmake_static_args(
    explicit: Option<bool>,
    has_sanitizers: bool,
    extra_args: &[String],
    cached_linker_flags: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    if extra_args.iter().any(|a| a.contains("CMAKE_EXE_LINKER_FLAGS")) {
        return Vec::new();
    }
    let cached_trimmed = cached_linker_flags.map(str::trim);
    let cached_is_anvil_sanitizer = cached_trimmed.is_some_and(|f| f.starts_with("-fsanitize="));
    let reset = if (cached_trimmed == Some("-static") || cached_is_anvil_sanitizer) && !has_sanitizers {
        vec!["-DCMAKE_EXE_LINKER_FLAGS=".to_string()]
    } else {
        Vec::new()
    };
    if explicit == Some(false) {
        return reset;
    }
    if has_sanitizers || cmake_static_incompatible(extra_args) {
        if explicit == Some(true) {
            warnings.push(STATIC_SKIPPED_SANITIZERS.into());
        }
        return reset;
    }
    if explicit == Some(true) || cached_is_anvil_sanitizer {
        vec!["-DCMAKE_EXE_LINKER_FLAGS=-static".into()]
    } else {
        vec!["-DCMAKE_EXE_LINKER_FLAGS_INIT=-static".into()]
    }
}

#[derive(Debug, PartialEq, Eq)]
enum StaticLinkDecision {
    Add,
    Skip,
    SkipWithWarning(String),
}

fn has_sanitizer_flag(extra_args: &[String]) -> bool {
    extra_args.iter().any(|a| a.contains("-fsanitize="))
}

fn resolve_single_file_static_link(
    is_cpp: bool,
    explicit: Option<bool>,
    has_sanitizers: bool,
    extra_args: &[String],
) -> StaticLinkDecision {
    if explicit == Some(false) {
        return StaticLinkDecision::Skip;
    }
    let want_static = explicit.unwrap_or(is_cpp);
    if !want_static {
        return StaticLinkDecision::Skip;
    }
    // Already requested explicitly or compiling without linking / building a DLL.
    let already_or_incompatible = extra_args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-static" | "-shared" | "-c" | "-S" | "-E" | "-dynamic" | "-Wl,-Bdynamic"
        )
    });
    if already_or_incompatible {
        return StaticLinkDecision::Skip;
    }
    if has_sanitizers || has_sanitizer_flag(extra_args) {
        if explicit == Some(true) {
            return StaticLinkDecision::SkipWithWarning(STATIC_SKIPPED_SANITIZERS.into());
        }
        return StaticLinkDecision::Skip;
    }
    StaticLinkDecision::Add
}

// ---------------------------------------------------------------------------
// CTest
// ---------------------------------------------------------------------------

pub struct CcTestRequest {
    pub build: CcBuildRequest,
    /// Build (configure + compile) before testing, so stale binaries are never tested.
    pub build_first: bool,
    /// `ctest -R <regex>`.
    pub filter: Option<String>,
}

/// Build the CMake project, then run `ctest --output-on-failure` and return structured results.
pub fn run_cc_test(
    layout: &InstallLayout,
    req: &CcTestRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let sanitizers = normalize_sanitizers(&req.build.sanitizers)?;
    let mut build_report = None;
    if req.build_first {
        let mut report = run_cc_build(layout, &req.build, ctx)?;
        if !report.ok {
            report.summary = format!("build failed, tests not run: {}", report.summary);
            return Ok(report);
        }
        build_report = Some(report);
    }
    if ctx.cancelled() {
        return Err("cancelled".into());
    }
    let ctest = require_tool(layout, "ctest")?;
    let build_path = effective_build_dir(&req.build, &sanitizers);
    if !build_path.join("CTestTestfile.cmake").is_file() {
        return Err(format!(
            "no CTestTestfile.cmake in {} (add `enable_testing()` and `add_test(...)` to CMakeLists.txt)",
            build_path.display()
        ));
    }
    let mut args = vec![
        "--test-dir".to_string(),
        build_path.display().to_string(),
        "--output-on-failure".into(),
        "--no-tests=error".into(),
        "-C".into(),
        req.build.build_type.clone(),
    ];
    if let Some(f) = req.filter.as_deref().filter(|f| !f.trim().is_empty()) {
        args.extend(["-R".into(), f.to_string()]);
    }
    let mut cmd = Command::new(&ctest.path);
    cmd.args(&args).current_dir(&req.build.workspace);
    if ctest.source == ToolchainSource::Anvil {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    }
    apply_extra_env(&mut cmd, &req.build.env);
    let out = ctx
        .run(&mut cmd, req.build.timeout, "ctest", None)
        .map_err(|e| format!("failed to run ctest: {e}"))?;

    let mut parts =
        RunParts::new("ctest", "ctest", ctest.source, &req.build.workspace).captured(&out, req.build.timeout);
    parts.tests = parse_ctest(&out.stdout);
    parts.command = full_command(&ctest.path, &args);
    parts.warnings = path_fallback_warning(layout, "ctest", &ctest).into_iter().collect();
    if let Some(b) = build_report {
        // Build warnings stay visible next to the test results.
        parts.diagnostics = b.diagnostics;
        parts.warnings.extend(b.warnings);
        parts.duration += Duration::from_millis(b.duration_ms);
        parts.compile_commands = b.compile_commands;
        parts.refresh_clangd = b.refresh_clangd;
    }
    Ok(finish_report(ctx, parts))
}

// ---------------------------------------------------------------------------
// Running and debugging programs
// ---------------------------------------------------------------------------

pub struct ProgramRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Option<String>,
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    /// Run with the Anvil toolchain environment (toolchain DLLs on `PATH`).
    /// Off by default so missing-DLL problems show up exactly as on another PC.
    pub anvil_env: bool,
}

/// Resolve `program` against `cwd`, accepting a missing `.exe` suffix.
pub fn resolve_program(program: &Path, cwd: &Path) -> Result<PathBuf, String> {
    let base = if program.is_absolute() {
        program.to_path_buf()
    } else {
        cwd.join(program)
    };
    if base.is_file() {
        return Ok(base);
    }
    if base.extension().is_none() {
        let with_exe = base.with_extension("exe");
        if with_exe.is_file() {
            return Ok(with_exe);
        }
    }
    Err(format!(
        "program not found: {} (build it first with cc_build / rust_cargo)",
        base.display()
    ))
}

/// Run a built program with arguments/stdin and a timeout; decode Windows crash codes.
pub fn run_program(
    layout: &InstallLayout,
    req: &ProgramRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    let program = resolve_program(&req.program, &req.cwd)?;
    let mut cmd = Command::new(&program);
    cmd.args(&req.args).current_dir(&req.cwd);
    if req.anvil_env {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    } else if let Some(path) = child_path(layout, false) {
        cmd.env("PATH", path);
    }
    apply_extra_env(&mut cmd, &req.env);
    let name = program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "program".into());
    let out = ctx
        .run(&mut cmd, req.timeout, &name, req.stdin.as_deref().map(str::as_bytes))
        .map_err(|e| format!("failed to start {}: {e}", program.display()))?;
    let source = if req.anvil_env {
        ToolchainSource::Anvil
    } else {
        ToolchainSource::Path
    };
    let mut parts = RunParts::new(name, "program", source, &req.cwd).captured(&out, req.timeout);
    parts.program = true;
    parts.command = full_command(&program, &req.args);
    let mut report = finish_report(ctx, parts);
    if report.exit_code == Some(STATUS_DLL_NOT_FOUND) {
        let path = child_path(layout, req.anvil_env);
        let dirs = dll_search_dirs(&program, &req.cwd, path.as_deref());
        let missing = missing_dlls(&program, &dirs);
        if !missing.is_empty() {
            let what = describe_missing(layout, &missing, req.anvil_env);
            report.crash = Some(format!("DLL not found: {what} (0xC0000135)"));
            report.summary = format!("program could not start: DLL not found: {what}");
            report.missing_dlls = missing;
        }
    } else if !report.ok {
        let path = child_path(layout, req.anvil_env);
        let dirs = dll_search_dirs(&program, &req.cwd, path.as_deref());
        if let Some(mix) = detect_crt_mix(&program, &dirs) {
            report.warnings.push(format_crt_mix_warning(&program, &mix));
        }
    }
    Ok(report)
}

/// `PATH` a child process gets: the Anvil environment's, or the server's own with
/// Anvil's `toolchains/` directories stripped (so `anvil_env: false` catches missing
/// toolchain DLLs even when the server inherited an `anvil env` shell).
fn child_path(layout: &InstallLayout, anvil_env: bool) -> Option<std::ffi::OsString> {
    if anvil_env {
        ToolEnv::for_layout(layout).get("PATH").map(|p| p.to_os_string())
    } else {
        let raw = std::env::var_os("PATH")?;
        let norm = |p: &Path| {
            let s = p.display().to_string().replace('/', "\\").to_ascii_lowercase();
            s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
        };
        let tc = norm(&layout.toolchains_dir());
        let tc_prefix = if tc.ends_with('\\') {
            tc.clone()
        } else {
            format!("{tc}\\")
        };
        let filtered = std::env::split_paths(&raw).filter(|d| {
            let k = norm(d);
            k != tc && !k.starts_with(&tc_prefix)
        });
        std::env::join_paths(filtered).ok().or(Some(raw))
    }
}

/// Directory that holds `name` on the Anvil environment's `PATH` (toolchain `bin` dirs first).
fn anvil_dll_dir(layout: &InstallLayout, name: &str) -> Option<PathBuf> {
    let path = child_path(layout, true)?;
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    locate_dll(name, &dirs)
}

/// `libfoo.dll, libbar.dll (how to fix it)`.
fn describe_missing(layout: &InstallLayout, missing: &[String], anvil_env: bool) -> String {
    let list = missing.join(", ");
    let anvil_dirs: Vec<PathBuf> = missing.iter().filter_map(|m| anvil_dll_dir(layout, m)).collect();
    if !anvil_env && anvil_dirs.len() == missing.len() {
        format!(
            "{list} (in Anvil's toolchain at {}: pass anvil_env: true, or copy the DLL next to the .exe / link statically)",
            anvil_dirs[0].display()
        )
    } else {
        format!("{list} (put the DLL next to the .exe or on PATH, or link statically)")
    }
}

/// Warning for built executables that would not start on a clean `PATH` (sanitizer
/// runtimes, `libc++.dll`, shared libraries outside the build directory...).
fn standalone_warning(layout: &InstallLayout, exes: &[PathBuf]) -> Option<String> {
    let mut missing: Vec<String> = Vec::new();
    let mut needy: Vec<String> = Vec::new();
    for exe in exes {
        let dir = exe.parent().unwrap_or(Path::new("."));
        let m = missing_dlls(exe, &dll_search_dirs(exe, dir, None));
        if m.is_empty() {
            continue;
        }
        needy.push(
            exe.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        for name in m {
            if !missing.iter().any(|x| x.eq_ignore_ascii_case(&name)) {
                missing.push(name);
            }
        }
    }
    if missing.is_empty() {
        return None;
    }
    let how = if missing.iter().all(|m| anvil_dll_dir(layout, m).is_some()) {
        "Anvil's toolchain has them: run it with run_program anvil_env: true (debug_run already does); to run it on another PC copy the DLLs next to the .exe or link statically"
    } else {
        "put the DLLs next to the .exe or on PATH, or link statically"
    };
    Some(format!(
        "not standalone: {} {} {} at run time ({how})",
        needy.join(", "),
        if needy.len() == 1 { "needs" } else { "need" },
        missing.join(", ")
    ))
}

/// Executables in a CMake build tree (CMake's own probe binaries excluded).
fn built_executables(build_dir: &Path) -> Vec<PathBuf> {
    const MAX_EXES: usize = 32;
    let mut found = Vec::new();
    let mut stack = vec![(build_dir.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                let name = entry.file_name();
                if depth < 4 && name != "CMakeFiles" && name != ".git" && name != "target" && name != "node_modules" {
                    stack.push((path, depth + 1));
                }
            } else if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(std::env::consts::EXE_EXTENSION))
                && found.len() < MAX_EXES
            {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Format a warning when a binary (or a non-system DLL it loads) mixes `msvcrt.dll` and UCRT.
fn format_crt_mix_warning(exe: &Path, mix: &crate::pe::CrtMix) -> String {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| exe.display().to_string());
    format!(
        "CRT mismatch: {name} loads both msvcrt.dll ({}) and UCRT ({}); mixing C runtimes causes heap corruption and broken stdio/stat",
        mix.msvcrt_users.join(", "),
        mix.ucrt_users.join(", ")
    )
}

/// Check built executables for mixed `msvcrt.dll` + UCRT dependencies.
fn crt_mix_warnings(exes: &[PathBuf]) -> Vec<String> {
    let mut warnings = Vec::new();
    for exe in exes {
        let dir = exe.parent().unwrap_or(Path::new("."));
        if let Some(mix) = detect_crt_mix(exe, &dll_search_dirs(exe, dir, None)) {
            warnings.push(format_crt_mix_warning(exe, &mix));
        }
    }
    warnings
}

/// Extract built executable paths from Cargo `--message-format=json` lines.
fn cargo_built_executables(stdout: &str) -> Vec<PathBuf> {
    let mut exes = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        if val.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        if let Some(exe) = val.get("executable").and_then(serde_json::Value::as_str) {
            let p = PathBuf::from(exe);
            if p.is_file() && !exes.contains(&p) {
                exes.push(p);
            }
        }
    }
    exes
}

/// When a build fails with a linker output-lock error (`Permission denied` / `Access is denied`),
/// ask Windows Restart Manager who holds the file:
/// - If a user process holds it, return clear holder notes immediately (no retry).
/// - If no user process holds it (typical transient Windows Defender lock), sleep briefly and
///   retry once; if it still fails, add a Defender exclusion hint.
fn retry_or_diagnose_output_lock<F>(
    out: &mut Captured,
    bases: &[&Path],
    known_output: Option<&Path>,
    defender_dir: &Path,
    warnings: &mut Vec<String>,
    ctx: &CallContext,
    mut retry: F,
) -> Result<Vec<String>, String>
where
    F: FnMut() -> Result<Captured, String>,
{
    if ctx.cancelled() || out.timed_out() {
        return Ok(Vec::new());
    }
    let combined = format!("{}\n{}", out.stdout, out.stderr);
    if !is_output_locked_message(&combined.to_ascii_lowercase()) {
        return Ok(Vec::new());
    }
    let mut locked = filelock::extract_locked_paths(&combined, bases);
    if let Some(p) = known_output.filter(|p| p.is_file()) {
        if !locked.iter().any(|x| x == p) {
            locked.push(p.to_path_buf());
        }
    }
    let mut holder_notes = Vec::new();
    for p in &locked {
        let holders = filelock::locking_processes(p);
        if !holders.is_empty() {
            holder_notes.push(filelock::describe_holders(p, &holders));
        }
    }
    if !holder_notes.is_empty() {
        return Ok(holder_notes);
    }

    // No user-mode process reported: likely a transient Windows Defender / indexer handle.
    std::thread::sleep(Duration::from_millis(250));
    if ctx.cancelled() {
        return Ok(Vec::new());
    }
    let second = retry()?;
    let elapsed = out.elapsed + second.elapsed;
    *out = second;
    out.elapsed = elapsed;
    if out.success() {
        warnings.push("retried build after transient output file lock (possibly Windows Defender)".into());
    } else {
        warnings.push(anvil_env::wincheck::defender_exclusion_hint(defender_dir));
    }
    Ok(Vec::new())
}

/// Inspect `.lib`/`.a`/`.obj`/`.o` inputs mentioned in `extra_args` or linker output after a failed
/// link, and attach any COFF/archive compatibility notes + Restart Manager lock notes.
fn attach_link_notes(
    layout: &InstallLayout,
    diagnostics: &mut [CompilerDiagnostic],
    warnings: &mut Vec<String>,
    lock_notes: &[String],
    extra_args: &[String],
    raw_output: &str,
    bases: &[&Path],
) {
    let mut notes: Vec<String> = lock_notes.to_vec();

    let has_linker_err = diagnostics.iter().any(|d| {
        d.code.as_deref() == Some("linker")
            || (d.level == "error" && d.message.starts_with("linking with ") && d.message.contains(" failed"))
    });
    if has_linker_err {
        let tc_prefix = layout
            .toolchains_dir()
            .display()
            .to_string()
            .replace('/', "\\")
            .to_ascii_lowercase();
        for path in extract_link_input_paths(extra_args, raw_output, bases) {
            let key = path.display().to_string().replace('/', "\\").to_ascii_lowercase();
            if !tc_prefix.is_empty() && key.starts_with(&tc_prefix) {
                continue;
            }
            if let Some(info) = inspect_link_input(&path) {
                for note in info.compatibility_notes(&path) {
                    if !notes.contains(&note) {
                        notes.push(note);
                    }
                }
            }
        }
    }

    if notes.is_empty() {
        return;
    }
    if let Some(diag) = diagnostics.iter_mut().find(|d| {
        d.code.as_deref() == Some("linker")
            || (d.level == "error" && d.message.starts_with("linking with ") && d.message.contains(" failed"))
    }) {
        for n in &notes {
            diag.push_note(format!("hint: {n}"));
        }
    }
    for n in notes {
        if !warnings.contains(&n) {
            warnings.push(n);
        }
    }
}

/// Extract existing `.lib`, `.a`, `.obj`, `.o` file paths from build arguments and linker output.
fn extract_link_input_paths(extra_args: &[String], raw_output: &str, bases: &[&Path]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut consider = |raw: &str| {
        let trimmed =
            raw.trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']'));
        // Handle `vendor.lib(member.obj)` or `foo.o:(main)`.
        let candidate = trimmed.split('(').next().unwrap_or(trimmed).trim_end_matches(':');
        let lower = candidate.to_ascii_lowercase();
        if !(lower.ends_with(".lib") || lower.ends_with(".a") || lower.ends_with(".obj") || lower.ends_with(".o")) {
            return;
        }
        let p = Path::new(candidate);
        let resolved = if p.is_absolute() {
            p.is_file().then(|| p.to_path_buf())
        } else {
            bases.iter().map(|b| b.join(p)).find(|c| c.is_file())
        };
        if let Some(path) = resolved {
            if !found.contains(&path) && found.len() < 16 {
                found.push(path);
            }
        }
    };

    for arg in extra_args {
        if let Some(wl) = arg.strip_prefix("-Wl,") {
            for part in wl.split(',') {
                consider(part);
            }
        } else {
            consider(arg);
        }
    }
    for token in raw_output.split_whitespace() {
        consider(token);
    }
    found
}

pub struct DebugRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub stdin: Option<String>,
    pub env: BTreeMap<String, String>,
    /// `file:line` or a function name.
    pub breakpoints: Vec<String>,
    /// Extra LLDB commands run where the program stopped (`p x`, `frame select 1`, ...).
    pub commands: Vec<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct DebugReport {
    pub ok: bool,
    pub summary: String,
    pub program: PathBuf,
    #[serde(flatten)]
    pub outcome: LldbOutcome,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    pub timed_out: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub cancelled: bool,
    pub duration_ms: u64,
    /// LLDB transcript (program output included), omitted when structured backtrace/variables
    /// already cover the stop and no custom `commands` were requested (`verbose: true` includes it).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub transcript: String,
    #[serde(skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub transcript_omitted: bool,
}

/// Escape a value for an LLDB double-quoted command argument and strip line breaks/NULs.
fn escape_lldb_arg(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\r' | '\n' | '\0' => {}
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Parse a breakpoint specification into an LLDB `breakpoint set` command.
///
/// Supported forms:
/// * `file:line` (paths preserved so `a/mod.rs:10` disambiguates from `b/mod.rs:10`)
/// * `function_name`
/// * Optional trailing modifiers: `ignore <N>` and/or `if <condition>`
///   (e.g. `src/main.cpp:42 ignore 10 if i == 50`, `process if ptr == 0`).
fn breakpoint_command(spec: &str) -> String {
    let spec = spec.trim();

    // First try matching `<file>:<line>[ <modifiers>]` by finding `:<digits>` followed by
    // end-of-string or whitespace. This keeps spaces/keywords inside file paths intact.
    let (base_cmd, modifiers) = if let Some((file, line, rest)) = split_file_line_and_rest(spec) {
        (
            format!("breakpoint set --file \"{}\" --line {line}", escape_lldb_arg(file)),
            rest,
        )
    } else {
        let (loc, rest) = split_name_and_modifiers(spec);
        (format!("breakpoint set --name \"{}\"", escape_lldb_arg(loc)), rest)
    };

    let (ignore_count, condition) = parse_breakpoint_modifiers(modifiers);
    let mut cmd = base_cmd;
    if let Some(n) = ignore_count {
        cmd.push_str(&format!(" --ignore-count {n}"));
    }
    if let Some(cond) = condition {
        cmd.push_str(&format!(" --condition \"{}\"", escape_lldb_arg(cond)));
    }
    cmd
}

/// Split `<file>:<line>[ <rest>]` where `<line>` is a positive integer followed by end or whitespace.
fn split_file_line_and_rest(spec: &str) -> Option<(&str, u32, &str)> {
    // Search colons left-to-right so `:<digits>` inside a trailing `if` ternary expression
    // (e.g. `main.cpp:42 if ok ? 1 :2`) never hijacks the real `:line`.
    for (colon, _) in spec.match_indices(':') {
        let raw_file = &spec[..colon];
        let file = raw_file.trim();
        if file.is_empty() || raw_file.ends_with(char::is_whitespace) || raw_file.ends_with(':') {
            continue;
        }
        // Ignore a Windows drive letter like `C:\...`.
        if colon == 1 && file.as_bytes()[0].is_ascii_alphabetic() {
            continue;
        }
        // Reject colons that appear inside an `if` condition expression (e.g. ternary `? ... :`,
        // string literal `"a/b:2"`, or bare function name `fn if a?1:2`), while still allowing
        // paths whose directory name contains `if` (e.g. `C:\foo if bar\main.cpp:17`).
        if let Some((_, after_if)) = file.split_once(" if ") {
            if after_if.contains(['?', '"', '<', '>', '*', '|', '=']) || !after_if.contains(['/', '\\']) {
                continue;
            }
        }
        let after = &spec[colon + 1..];
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            continue;
        }
        let rest = &after[digits_len..];
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest_trimmed = rest.trim();
        let valid_rest = rest_trimmed.is_empty()
            || rest_trimmed.starts_with("if ")
            || rest_trimmed.strip_prefix("ignore ").is_some_and(|s| {
                s.split_whitespace()
                    .next()
                    .is_some_and(|tok| tok.parse::<u32>().is_ok())
            });
        if !valid_rest {
            continue;
        }
        if let Ok(line) = after[..digits_len].parse::<u32>() {
            if line >= 1 {
                return Some((file, line, rest_trimmed));
            }
        }
    }
    None
}

fn split_name_and_modifiers(spec: &str) -> (&str, &str) {
    let if_pos = spec.find(" if ");
    let ign_pos = spec.find(" ignore ").filter(|&pos| {
        let after = spec[pos + " ignore ".len()..].trim_start();
        after
            .split_whitespace()
            .next()
            .is_some_and(|tok| tok.parse::<u32>().is_ok())
    });
    let split_at = match (if_pos, ign_pos) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    match split_at {
        Some(pos) if !spec[..pos].trim().is_empty() => (spec[..pos].trim(), spec[pos..].trim()),
        _ => (spec, ""),
    }
}

fn parse_breakpoint_modifiers(raw: &str) -> (Option<u32>, Option<&str>) {
    let mut s = raw.trim();
    if s.is_empty() {
        return (None, None);
    }
    let mut ignore_count: Option<u32> = None;
    let mut condition: Option<&str> = None;
    if let Some(after) = s.strip_prefix("ignore ") {
        let after = after.trim_start();
        let digits_len = after.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 {
            if let Ok(n) = after[..digits_len].parse::<u32>() {
                let tail = after[digits_len..].trim_start();
                if tail.is_empty() || tail.starts_with("if ") {
                    ignore_count = Some(n);
                    s = tail;
                }
            }
        }
    }
    if let Some(cond) = s.strip_prefix("if ") {
        let cond = cond.trim();
        if !cond.is_empty() {
            condition = Some(cond);
        }
    }
    (ignore_count, condition)
}

/// Strip line breaks and NULs for raw LLDB settings arguments (`target.input-path`).
fn sanitize_lldb_raw(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\r' | '\n' | '\0')).collect()
}

/// LLDB batch arguments: optional stdin/env, breakpoints, `run`, then backtrace + locals wherever the
/// program stopped (breakpoint via `-o`, crash via `-k`).
fn lldb_args(req: &DebugRequest, program: &Path, stdin_file: Option<&Path>) -> Vec<String> {
    let mut args = vec!["-b".to_string(), "--no-lldbinit".to_string()];
    let mut one = |flag: &str, cmd: String| {
        args.push(flag.to_string());
        args.push(cmd);
    };
    if let Some(path) = stdin_file {
        one(
            "-o",
            format!(
                "settings set target.input-path {}",
                sanitize_lldb_raw(&path.display().to_string())
            ),
        );
    }
    for (k, v) in &req.env {
        one(
            "-o",
            format!(
                "settings append target.env-vars \"{}\"",
                escape_lldb_arg(&format!("{k}={v}"))
            ),
        );
    }
    for bp in &req.breakpoints {
        one("-o", breakpoint_command(bp));
    }
    one("-o", "run".into());
    let inspect: Vec<String> = ["thread backtrace".to_string(), "frame variable".to_string()]
        .into_iter()
        .chain(req.commands.iter().cloned())
        .collect();
    if !req.breakpoints.is_empty() {
        for c in &inspect {
            one("-o", c.clone());
        }
    }
    for c in &inspect {
        one("-k", c.clone());
    }
    one("-k", "quit".into());
    args.push("--".into());
    args.push(program.display().to_string());
    args.extend(req.args.iter().cloned());
    args
}

fn debug_summary(o: &LldbOutcome, timed_out: bool, cancelled: bool, timeout: Duration) -> String {
    if cancelled {
        return "debug session cancelled".into();
    }
    if timed_out {
        return format!(
            "debug session timed out after {}s (program still running? pass a larger timeout_secs)",
            timeout.as_secs()
        );
    }
    if !o.launched {
        return "lldb could not launch the program; see transcript".into();
    }
    let bp_warn = if o.unresolved_breakpoints.is_empty() {
        String::new()
    } else {
        let joined = o
            .unresolved_breakpoints
            .iter()
            .map(|s| s.trim_end_matches('.'))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" (warning: unresolved breakpoint(s): {joined})")
    };
    let top = o.backtrace.iter().find(|f| f.file.is_some()).or(o.backtrace.first());
    let at = top
        .map(|f| match (&f.file, f.line) {
            (Some(file), Some(line)) => format!(" in {} ({file}:{line})", f.function),
            _ => format!(" in {}", f.function),
        })
        .unwrap_or_default();
    match (&o.stop_reason, o.exit_status) {
        (Some(r), _) if r.starts_with("breakpoint") => format!("stopped at {r}{at}{bp_warn}"),
        (Some(r), _) => format!("crashed: {r}{at}{bp_warn}"),
        (None, Some(code)) => format!("program exited with status {code} (no crash){bp_warn}"),
        (None, None) => format!("program finished; see transcript{bp_warn}"),
    }
}

/// Run a program under `lldb -b`: stops at breakpoints or crashes and returns the stop
/// reason, a parsed backtrace and frame-0 locals.
pub fn run_debug(layout: &InstallLayout, req: &DebugRequest, ctx: &CallContext) -> Result<DebugReport, String> {
    let program = resolve_program(&req.program, &req.cwd)?;
    let lldb = require_tool(layout, "lldb")?;
    let warnings: Vec<String> = path_fallback_warning(layout, "lldb", &lldb).into_iter().collect();
    // Use a TempDir + closed file so Windows never hits a sharing violation when LLDB opens stdin.
    let _stdin_dir = match &req.stdin {
        Some(text) => {
            let dir = tempfile::tempdir().map_err(|e| format!("failed to create stdin temp dir for lldb: {e}"))?;
            let path = dir.path().join("stdin.txt");
            std::fs::write(&path, text.as_bytes()).map_err(|e| format!("failed to write stdin temp file: {e}"))?;
            Some((dir, path))
        }
        None => None,
    };
    let stdin_path = _stdin_dir.as_ref().map(|(_, p)| p.as_path());
    let args = lldb_args(req, &program, stdin_path);
    let mut cmd = Command::new(&lldb.path);
    cmd.args(&args).current_dir(&req.cwd);
    if lldb.source == ToolchainSource::Anvil {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    }
    let out = ctx
        .run(&mut cmd, req.timeout, "lldb", None)
        .map_err(|e| format!("failed to run lldb: {e}"))?;
    let raw_transcript = clean_text(&format!("{}\n{}", out.stdout, out.stderr));
    let outcome = parse_lldb(&raw_transcript);
    let summary = debug_summary(&outcome, out.timed_out(), out.cancelled, req.timeout);
    let omit_transcript = !ctx.verbose
        && outcome.launched
        && !outcome.backtrace.is_empty()
        && req.commands.is_empty()
        && !out.timed_out()
        && !out.cancelled;
    let (transcript, truncated, transcript_omitted) = if omit_transcript {
        (String::new(), false, !raw_transcript.trim().is_empty())
    } else {
        let limit = if ctx.verbose {
            VERBOSE_OUTPUT_CHARS
        } else {
            DEBUG_TRANSCRIPT_CHARS
        };
        let (t, trunc) = truncate_tail(raw_transcript.trim(), limit);
        (t, trunc, false)
    };
    Ok(DebugReport {
        ok: outcome.launched && !out.timed_out() && !out.cancelled,
        summary,
        program,
        outcome,
        warnings,
        timed_out: out.timed_out(),
        cancelled: out.cancelled,
        duration_ms: out.elapsed.as_millis() as u64,
        transcript,
        truncated,
        transcript_omitted,
    })
}

// ---------------------------------------------------------------------------
// clang-format / clang-tidy
// ---------------------------------------------------------------------------

pub struct CcLintFormatRequest {
    pub workspace: PathBuf,
    pub tool: String,
    pub mode: String,
    pub files: Vec<String>,
    pub build_dir: Option<String>,
    pub timeout: Duration,
}

/// Run `clang-format` or `clang-tidy` on one or more C/C++ files.
pub fn run_cc_lint_format(
    layout: &InstallLayout,
    req: &CcLintFormatRequest,
    ctx: &CallContext,
) -> Result<ToolchainRunReport, String> {
    if req.files.is_empty() {
        return Err("at least one file path must be passed in `files`".into());
    }
    let tool_name = match req.tool.as_str() {
        "clang-format" | "format" => "clang-format",
        "clang-tidy" | "tidy" => "clang-tidy",
        other => {
            return Err(format!(
                "unsupported tool '{other}' (expected: clang-format, clang-tidy)"
            ))
        }
    };
    let bin = require_tool(layout, tool_name)?;
    let mut warnings: Vec<String> = path_fallback_warning(layout, tool_name, &bin).into_iter().collect();
    let abs_files: Vec<PathBuf> = req
        .files
        .iter()
        .map(|f| {
            let p = Path::new(f);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                req.workspace.join(p)
            }
        })
        .collect();

    let mut args: Vec<String> = Vec::new();
    match (tool_name, req.mode.as_str()) {
        ("clang-format", "fix") => args.push("-i".into()),
        ("clang-format", "check") => args.extend(["--dry-run".into(), "--Werror".into()]),
        ("clang-tidy", mode @ ("fix" | "check")) => {
            match &req.build_dir {
                Some(bd) => args.extend(["-p".into(), bd.clone()]),
                None => {
                    if let Some(bd) = abs_files.first().and_then(|f| find_build_dir(f)) {
                        args.extend(["-p".into(), bd.display().to_string()]);
                    }
                }
            }
            if !has_clang_tidy_config(&abs_files) {
                // Without a `.clang-tidy`, clang-tidy enables only `clang-diagnostic-*`
                // and stops with "no checks enabled".
                args.push(format!("--checks={DEFAULT_TIDY_CHECKS}"));
                warnings.push(format!(
                    "no .clang-tidy found: used Anvil's default checks ({DEFAULT_TIDY_CHECKS}); add a .clang-tidy file to choose your own"
                ));
            }
            args.push("--quiet".into());
            if mode == "fix" {
                args.push("--fix".into());
            }
        }
        (_, mode) => return Err(format!("unsupported mode '{mode}' (expected: check, fix)")),
    }
    args.extend(req.files.iter().cloned());

    let mut cmd = Command::new(&bin.path);
    cmd.args(&args).current_dir(&req.workspace);
    if bin.source == ToolchainSource::Anvil {
        ToolEnv::for_layout(layout).apply(&mut cmd);
    }

    let out = ctx
        .run(&mut cmd, req.timeout, tool_name, None)
        .map_err(|e| format!("failed to run {tool_name}: {e}"))?;
    let mut diagnostics = parse_clang_diagnostics(&format!("{}\n{}", out.stdout, out.stderr));
    absolutize_diagnostics(&mut diagnostics, &[&req.workspace]);
    let label = format!("{tool_name} {}", req.mode);
    let mut parts = RunParts::new(label, tool_name, bin.source, &req.workspace).captured(&out, req.timeout);
    if parts.stdout.contains("USAGE: clang-tidy") {
        // clang-tidy prints its whole --help after a usage error; the error is on stderr.
        parts.stdout.clear();
    }
    parts.warnings = warnings;
    parts.command = full_command(&bin.path, &args);
    parts.diagnostics = diagnostics;
    Ok(finish_report(ctx, parts))
}

/// Checks run when the project has no `.clang-tidy`: compiler warnings, the static
/// analyzer and the bug-prone/performance/portability groups, minus checks that flag
/// idiomatic code (`#pragma once`, any `main` that builds a `std::vector`, `f(int, int)`).
const DEFAULT_TIDY_CHECKS: &str = "clang-diagnostic-*,clang-analyzer-*,bugprone-*,performance-*,portability-*,\
-bugprone-easily-swappable-parameters,-bugprone-exception-escape,-portability-avoid-pragma-once";

/// A `.clang-tidy` file in a parent directory of any of `files`.
fn has_clang_tidy_config(files: &[PathBuf]) -> bool {
    files
        .iter()
        .any(|f| f.ancestors().skip(1).any(|d| d.join(".clang-tidy").is_file()))
}

/// `<ancestor>/<build>` holding `compile_commands.json` for `file` (clang-tidy only looks
/// in the file's own parent directories; `None` also when it will find one there).
fn find_build_dir(file: &Path) -> Option<PathBuf> {
    for dir in file.ancestors().skip(1) {
        if dir.join("compile_commands.json").is_file() {
            return None;
        }
        for rel in [
            "build",
            "build-san",
            "out/build",
            "build-debug",
            "build-release",
            "cmake-build-debug",
            "cmake-build-release",
        ] {
            let build = dir.join(rel);
            if build.join("compile_commands.json").is_file() {
                return Some(build);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::TestFailure;

    #[test]
    fn resolve_tool_distinguishes_anvil_and_path_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path());

        // Empty layout falls back to PATH (cargo is on PATH during `cargo test`).
        let from_path = resolve_tool(&layout, "cargo").expect("cargo available on PATH");
        assert_eq!(from_path.source, ToolchainSource::Path);
        assert!(path_fallback_warning(&layout, "cargo", &from_path).is_some());

        // Once present in Anvil's toolchains/rust/bin, source is Anvil with no warning.
        let anvil_cargo = layout
            .toolchain_dir("rust")
            .join("bin")
            .join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        std::fs::create_dir_all(anvil_cargo.parent().unwrap()).unwrap();
        std::fs::write(&anvil_cargo, b"stub").unwrap();
        let from_anvil = resolve_tool(&layout, "cargo").unwrap();
        assert_eq!(from_anvil.source, ToolchainSource::Anvil);
        assert_eq!(from_anvil.path, anvil_cargo);
        assert!(path_fallback_warning(&layout, "cargo", &from_anvil).is_none());
    }

    #[test]
    fn cargo_workspace_is_validated_before_spawning_cargo() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nao_existe");
        let err = check_cargo_workspace(&missing, &[]).unwrap_err();
        assert!(err.contains("does not exist") && err.contains("nao_existe"), "{err}");

        let no_manifest = tmp.path().join("empty");
        std::fs::create_dir_all(&no_manifest).unwrap();
        let err = check_cargo_workspace(&no_manifest, &[]).unwrap_err();
        assert!(err.contains("no Cargo.toml"), "{err}");
        // `--manifest-path` points cargo elsewhere, so the working directory needs no manifest.
        for args in [
            vec!["--manifest-path".to_string(), "x/Cargo.toml".into()],
            vec!["--manifest-path=x/Cargo.toml".into()],
        ] {
            assert!(check_cargo_workspace(&no_manifest, &args).is_ok());
        }

        // Cargo searches upward, so a crate subdirectory is a valid workspace.
        let krate = tmp.path().join("krate");
        std::fs::create_dir_all(krate.join("src")).unwrap();
        std::fs::write(krate.join("Cargo.toml"), "[package]\nname = \"krate\"\n").unwrap();
        assert!(check_cargo_workspace(&krate, &[]).is_ok());
        assert!(check_cargo_workspace(&krate.join("src"), &[]).is_ok());
    }

    #[test]
    fn cmake_static_link_defaults_safely() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let run = |explicit, args: &[&str], cached: Option<&str>| {
            let mut w = Vec::new();
            let out = cmake_static_args(explicit, false, &s(args), cached, &mut w);
            (out, w)
        };
        // Default: only seeds a fresh build dir.
        assert_eq!(run(None, &[], None).0, s(&["-DCMAKE_EXE_LINKER_FLAGS_INIT=-static"]));
        assert_eq!(run(Some(true), &[], None).0, s(&["-DCMAKE_EXE_LINKER_FLAGS=-static"]));
        assert!(run(Some(false), &[], None).0.is_empty());
        // Sanitizers (flags or project options) and shared libs disable it.
        for args in [
            &["-DCMAKE_CXX_FLAGS=-fsanitize=address"][..],
            &["-DENABLE_SANITIZERS=ON"],
            &["-DUSE_SANITIZER:STRING=address"],
            &["-DBUILD_SHARED_LIBS=ON"],
        ] {
            assert!(run(None, args, None).0.is_empty(), "{args:?}");
        }
        assert_eq!(run(None, &["-DENABLE_SANITIZERS=OFF"], None).0.len(), 1);
        let (out, w) = run(Some(true), &["-DENABLE_SANITIZERS=ON"], None);
        assert!(out.is_empty() && w.len() == 1);
        // A cached `-static` from Anvil is reset when it no longer applies.
        assert_eq!(
            run(Some(false), &[], Some("-static")).0,
            s(&["-DCMAKE_EXE_LINKER_FLAGS="])
        );
        assert_eq!(
            run(None, &["-DENABLE_SANITIZERS=ON"], Some("-static")).0,
            s(&["-DCMAKE_EXE_LINKER_FLAGS="])
        );
        assert!(
            run(Some(false), &[], Some("-Wl,--foo")).0.is_empty(),
            "user flags untouched"
        );
        // User-provided linker flags always win.
        assert!(run(Some(true), &["-DCMAKE_EXE_LINKER_FLAGS=-s"], None).0.is_empty());
    }

    #[test]
    fn cmake_seeds_warning_flags_unless_user_sets_flags() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let mut w = Vec::new();
        let seeded = cmake_flag_init_args(&[], &[], false, &mut w);
        assert_eq!(seeded.len(), 2);
        assert!(
            seeded[1].starts_with("-DCMAKE_CXX_FLAGS_INIT=-Wall -Wextra"),
            "{seeded:?}"
        );
        assert!(cmake_flag_init_args(&s(&["-DCMAKE_CXX_FLAGS=-O2"]), &[], false, &mut w).is_empty());
        assert!(cmake_flag_init_args(&s(&["-DCMAKE_C_FLAGS_DEBUG:STRING=-g3"]), &[], false, &mut w).is_empty());
        assert_eq!(
            cmake_flag_init_args(&s(&["-DBUILD_TESTING=ON"]), &[], false, &mut w).len(),
            2
        );
        let san_flags = cmake_flag_init_args(&[], &s(&["address", "undefined"]), false, &mut w);
        assert!(san_flags.iter().any(|a| a.contains("-fsanitize=address,undefined")));
        assert!(san_flags
            .iter()
            .any(|a| a == "-DCMAKE_EXE_LINKER_FLAGS=-fsanitize=address,undefined"));
        assert!(w.is_empty(), "{w:?}");
        // Per-config flags (`CMAKE_CXX_FLAGS_DEBUG`) must not drop the sanitizer instrumentation.
        let san_debug = cmake_flag_init_args(&s(&["-DCMAKE_CXX_FLAGS_DEBUG=-g3"]), &s(&["address"]), false, &mut w);
        assert!(san_debug
            .iter()
            .any(|a| a.starts_with("-DCMAKE_C_FLAGS=") && a.contains("-fsanitize=address")));
        assert!(san_debug
            .iter()
            .any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=") && a.contains("-fsanitize=address")));
        assert!(w.is_empty(), "{w:?}");
        // An explicit `CMAKE_CXX_FLAGS` without `-fsanitize=` wins, but is reported.
        let san_user = cmake_flag_init_args(&s(&["-DCMAKE_CXX_FLAGS=-O2"]), &s(&["address"]), false, &mut w);
        assert!(san_user.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=")));
        assert!(!san_user.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=")));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("CMAKE_CXX_FLAGS"), "{w:?}");
        w.clear();
        // Clearing cached sanitizers resets C/CXX/SHARED flags explicitly (not just `_INIT`).
        let cleared = cmake_flag_init_args(&[], &[], true, &mut w);
        assert!(cleared.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=-Wall")));
        assert!(cleared.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=-Wall")));
        assert!(cleared.iter().any(|a| a == "-DCMAKE_SHARED_LINKER_FLAGS="));
        let cleared_debug = cmake_flag_init_args(&s(&["-DCMAKE_C_FLAGS_DEBUG=-g3"]), &[], true, &mut w);
        assert!(cleared_debug.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=-Wall")));
        // And `cmake_static_args` replaces a cached `-fsanitize=` linker flag when switching off sanitizers.
        assert_eq!(
            cmake_static_args(None, false, &[], Some("-fsanitize=address"), &mut w),
            s(&["-DCMAKE_EXE_LINKER_FLAGS=-static"])
        );
        assert_eq!(
            cmake_static_args(Some(false), false, &[], Some("-fsanitize=address"), &mut w),
            s(&["-DCMAKE_EXE_LINKER_FLAGS="])
        );
    }

    #[test]
    fn single_file_static_link_defaults_safely() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        // C++ defaults to -static so standalone Windows .exe runs without libc++.dll/libunwind.dll.
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &[]),
            StaticLinkDecision::Add
        );
        // C defaults to UCRT only (no -static needed unless explicitly requested).
        assert_eq!(
            resolve_single_file_static_link(false, None, false, &[]),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(false, Some(true), false, &[]),
            StaticLinkDecision::Add
        );
        // Opting out explicitly works.
        assert_eq!(
            resolve_single_file_static_link(true, Some(false), false, &[]),
            StaticLinkDecision::Skip
        );
        // Sanitizers, -shared, -c, and existing -static disable automatic injection.
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-fsanitize=address,undefined"])),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(true, None, true, &[]),
            StaticLinkDecision::Skip
        );
        assert!(matches!(
            resolve_single_file_static_link(true, Some(true), false, &s(&["-fsanitize=address"])),
            StaticLinkDecision::SkipWithWarning(_)
        ));
        assert!(matches!(
            resolve_single_file_static_link(true, Some(true), true, &[]),
            StaticLinkDecision::SkipWithWarning(_)
        ));
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-shared"])),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-c"])),
            StaticLinkDecision::Skip
        );
        assert_eq!(
            resolve_single_file_static_link(true, None, false, &s(&["-static"])),
            StaticLinkDecision::Skip
        );
    }

    fn diag(level: &str, msg: &str) -> CompilerDiagnostic {
        let (mut d, _) = parse_cargo_json_diagnostics(&format!(
            "{{\"reason\":\"compiler-message\",\"message\":{{\"level\":\"{level}\",\"message\":\"{msg}\",\"spans\":[{{\"file_name\":\"src/a.rs\",\"line_start\":3,\"column_start\":5,\"is_primary\":true}}],\"children\":[]}}}}"
        ));
        d.remove(0)
    }

    #[test]
    fn report_summarizes_and_drops_redundant_output() {
        let ok_status = Command::new("cmd").args(["/C", "exit 0"]).status().unwrap();
        let fail_status = Command::new("cmd").args(["/C", "exit 1"]).status().unwrap();
        let ctx = CallContext::default();
        let base = |status| {
            let mut p = RunParts::new("cargo check", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
            p.status = Some(status);
            p.stdout = "line1\r\nline2\r\n".into();
            p.stderr = "Compiling x\r\n".into();
            p
        };

        let mut p = base(ok_status);
        p.diagnostics = vec![diag("warning", "unused variable: `x`")];
        let r = finish_report(&ctx, p);
        assert!(r.ok);
        assert_eq!((r.error_count, r.warning_count), (0, 1));
        assert!(
            r.summary
                .starts_with("cargo check succeeded, 1 warning. First warning: src/a.rs:3:5"),
            "{}",
            r.summary
        );
        assert!(
            r.stdout.is_empty() && r.stderr.is_empty() && !r.truncated && !r.output_omitted,
            "success drops raw output"
        );

        let mut p = base(fail_status);
        p.diagnostics = vec![diag("error", "mismatched types")];
        let r = finish_report(&ctx, p);
        assert!(!r.ok);
        assert!(
            r.summary
                .contains("failed with 1 error. First error: src/a.rs:3:5: mismatched types"),
            "{}",
            r.summary
        );
        assert!(
            r.stdout.is_empty() && r.output_omitted && !r.truncated,
            "diagnostics explain the failure"
        );

        let r = finish_report(&ctx, base(fail_status));
        assert!(r.summary.contains("without structured diagnostics"), "{}", r.summary);
        assert_eq!(
            r.stdout, "line1\nline2",
            "unexplained failure keeps output, CRs stripped"
        );

        let verbose = CallContext {
            verbose: true,
            ..CallContext::default()
        };
        let r = finish_report(&verbose, base(ok_status));
        assert_eq!(r.stderr, "Compiling x", "verbose keeps output");

        let mut p = base(fail_status);
        p.tests = Some(TestSummary {
            passed: 2,
            failed: 1,
            ignored: 0,
            failures: vec![TestFailure {
                name: "tests::t".into(),
                message: "assertion failed\nleft: 1".into(),
                file: None,
                line: None,
                col: None,
                output: None,
            }],
        });
        let r = finish_report(&ctx, p);
        assert_eq!(
            r.summary,
            "cargo check: 1 of 3 tests failed. First failure: tests::t: assertion failed"
        );
    }

    #[test]
    fn program_reports_decode_crashes() {
        let crash = Command::new("cmd").args(["/C", "exit -1073741819"]).status().unwrap();
        let mut p = RunParts::new("crash.exe", "program", ToolchainSource::Path, Path::new("C:\\w"));
        p.program = true;
        p.status = Some(crash);
        p.stdout = "before\r\n".into();
        let r = finish_report(&CallContext::default(), p);
        assert!(r.crash.as_deref().unwrap().contains("access violation"), "{r:?}");
        assert!(
            r.summary.starts_with("program crashed: access violation"),
            "{}",
            r.summary
        );
        assert_eq!(r.stdout, "before", "program output is always kept");
    }

    #[test]
    fn lldb_arguments_cover_breakpoints_and_crashes() {
        let mut env = BTreeMap::new();
        env.insert("FOO".into(), "hello world".into());
        let req = DebugRequest {
            program: PathBuf::from("app.exe"),
            args: vec!["--x".into()],
            cwd: PathBuf::from("C:\\w"),
            stdin: Some("input\n".into()),
            env,
            breakpoints: vec!["C:\\w\\src\\main.cpp:7".into(), "compute".into()],
            commands: vec!["p total".into()],
            timeout: Duration::from_secs(5),
        };
        let args = lldb_args(&req, Path::new("C:\\w\\app.exe"), Some(Path::new("C:\\tmp\\in.txt")));
        let joined = args.join(" | ");
        assert!(
            joined.starts_with(
                "-b | --no-lldbinit | -o | settings set target.input-path C:\\tmp\\in.txt | -o | settings append target.env-vars \"FOO=hello world\" | -o | breakpoint set --file \"C:\\\\w\\\\src\\\\main.cpp\" --line 7 | -o | breakpoint set --name \"compute\" | -o | run"
            ),
            "{joined}"
        );
        assert_eq!(
            breakpoint_command("src/sub/main.cpp:42"),
            "breakpoint set --file \"src/sub/main.cpp\" --line 42"
        );
        assert!(
            joined.contains("-o | p total") && joined.contains("-k | p total"),
            "{joined}"
        );
        assert!(joined.ends_with("-k | quit | -- | C:\\w\\app.exe | --x"), "{joined}");

        let no_bp = DebugRequest {
            stdin: None,
            env: BTreeMap::new(),
            breakpoints: vec![],
            commands: vec![],
            ..req
        };
        let args = lldb_args(&no_bp, Path::new("app.exe"), None);
        assert_eq!(args.iter().filter(|a| *a == "-o").count(), 1, "only `run`: {args:?}");

        // Quotes, backslashes, and newlines in breakpoints stay safely escaped inside LLDB strings.
        assert_eq!(
            breakpoint_command("foo\"\nplatform shell calc"),
            "breakpoint set --name \"foo\\\"platform shell calc\""
        );
        assert_eq!(
            breakpoint_command(r#"weird"file.cpp:12"#),
            r#"breakpoint set --file "weird\"file.cpp" --line 12"#
        );
    }

    #[test]
    fn sanitizers_normalize_and_reject_linux_only_ones() {
        assert_eq!(
            normalize_sanitizers(&["asan".into(), "ubsan".into()]).unwrap(),
            vec!["address", "undefined"]
        );
        assert_eq!(
            normalize_sanitizers(&["address,undefined".into(), "address".into()]).unwrap(),
            vec!["address", "undefined"]
        );
        let err = normalize_sanitizers(&["thread".into()]).unwrap_err();
        assert!(err.contains("not supported by llvm-mingw"), "{err}");
        let err2 = normalize_sanitizers(&["bogus".into()]).unwrap_err();
        assert!(err2.contains("unsupported sanitizer"), "{err2}");
    }

    #[test]
    fn summaries_surface_error_lines_and_sanitizer_reports() {
        let fail = Command::new("cmd").args(["/C", "exit 1"]).status().unwrap();
        let mut p = RunParts::new(
            "clang-tidy check",
            "clang-tidy",
            ToolchainSource::Anvil,
            Path::new("C:\\w"),
        );
        p.status = Some(fail);
        p.stdout = "USAGE: clang-tidy [options]\n".into();
        p.stderr = "Error: no checks enabled.\n".into();
        let r = finish_report(&CallContext::default(), p);
        assert_eq!(
            r.summary,
            "clang-tidy check failed (exit code 1): Error: no checks enabled."
        );

        let mut p = RunParts::new("oob.exe", "program", ToolchainSource::Anvil, Path::new("C:\\w"));
        p.program = true;
        p.status = Some(fail);
        p.stderr = "==1==ERROR: AddressSanitizer: heap-buffer-overflow\nSUMMARY: AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main\n".into();
        let r = finish_report(&CallContext::default(), p);
        assert_eq!(
            r.summary,
            "program exited with code 1: AddressSanitizer: heap-buffer-overflow C:\\w\\oob.cpp:4:39 in main"
        );

        // UBSan keeps running: exit code 0, but the finding must reach the summary.
        let ok = Command::new("cmd").args(["/C", "exit 0"]).status().unwrap();
        let mut p = RunParts::new("ub.exe", "program", ToolchainSource::Anvil, Path::new("C:\\w"));
        p.program = true;
        p.status = Some(ok);
        p.stderr = "ub.c:6:5: runtime error: signed integer overflow\nSUMMARY: UndefinedBehaviorSanitizer: undefined-behavior ub.c:6:5 \n".into();
        let r = finish_report(&CallContext::default(), p);
        assert_eq!(
            r.summary,
            "program exited with code 0 but reported: UndefinedBehaviorSanitizer: ub.c:6:5: runtime error: signed integer overflow"
        );
    }

    #[test]
    fn debug_info_is_kept_with_optimization_flags() {
        let s = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(wants_default_debug_info(&s(&[])));
        assert!(wants_default_debug_info(&s(&["-O2"])));
        assert!(wants_default_debug_info(&s(&["-O3", "-fsanitize=address"])));
        assert!(!wants_default_debug_info(&s(&["-O2", "-g0"])));
        assert!(!wants_default_debug_info(&s(&["-gline-tables-only"])));
        assert!(!wants_default_debug_info(&s(&["-s"])));
        assert!(!wants_default_debug_info(&s(&["-Wl,--strip-all"])));
    }

    #[test]
    fn clang_tidy_finds_config_and_build_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("proj").join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("main.cpp");
        std::fs::write(&file, "int main() {}").unwrap();
        assert!(!has_clang_tidy_config(std::slice::from_ref(&file)));
        assert_eq!(find_build_dir(&file), None);

        let build = tmp.path().join("proj").join("build");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("compile_commands.json"), "[]").unwrap();
        assert_eq!(find_build_dir(&file), Some(build.clone()));
        // Also detects `out/build` and `cmake-build-debug` when `build/` is absent.
        std::fs::remove_dir_all(&build).unwrap();
        let out_build = tmp.path().join("proj").join("out").join("build");
        std::fs::create_dir_all(&out_build).unwrap();
        std::fs::write(out_build.join("compile_commands.json"), "[]").unwrap();
        assert_eq!(find_build_dir(&file), Some(out_build));
        // A database next to the sources is found by clang-tidy itself.
        std::fs::write(src.join("compile_commands.json"), "[]").unwrap();
        assert_eq!(find_build_dir(&file), None);

        std::fs::write(tmp.path().join("proj").join(".clang-tidy"), "Checks: '-*,bugprone-*'").unwrap();
        assert!(has_clang_tidy_config(&[file]));
    }

    #[test]
    fn extra_args_output_parses_separate_and_joined_o_flags() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        assert_eq!(extra_args_output(&s(&["-O2", "-Wall"])), None);
        assert_eq!(extra_args_output(&s(&["-o", "a.exe"])), Some(PathBuf::from("a.exe")));
        assert_eq!(
            extra_args_output(&s(&["-ocustom.exe"])),
            Some(PathBuf::from("custom.exe"))
        );
        assert_eq!(
            extra_args_output(&s(&["-o", "first.exe", "-o", "second.exe"])),
            Some(PathBuf::from("second.exe"))
        );
    }

    #[test]
    fn standalone_check_lists_built_exes_and_passes_system_only_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        let build = tmp.path().join("build");
        std::fs::create_dir_all(build.join("CMakeFiles").join("probe")).unwrap();
        std::fs::create_dir_all(build.join("tests")).unwrap();
        let sys = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap()
            .join("System32")
            .join("cmd.exe");
        std::fs::copy(&sys, build.join("app.exe")).unwrap();
        std::fs::copy(&sys, build.join("tests").join("t.exe")).unwrap();
        std::fs::copy(&sys, build.join("CMakeFiles").join("probe").join("id.exe")).unwrap();
        let exes = built_executables(&build);
        assert_eq!(exes, vec![build.join("app.exe"), build.join("tests").join("t.exe")]);
        assert_eq!(
            standalone_warning(&layout, &exes),
            None,
            "cmd.exe only needs system DLLs"
        );
    }

    #[test]
    fn resolve_program_accepts_missing_exe_suffix() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("app.exe"), b"x").unwrap();
        assert_eq!(
            resolve_program(Path::new("app"), tmp.path()).unwrap(),
            tmp.path().join("app.exe")
        );
        assert!(resolve_program(Path::new("nope"), tmp.path())
            .unwrap_err()
            .contains("program not found"));
    }

    #[test]
    fn extracts_link_input_paths_from_args_and_linker_output() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("vendor.lib");
        let obj = tmp.path().join("helper.obj");
        std::fs::write(&lib, b"x").unwrap();
        std::fs::write(&obj, b"x").unwrap();

        let output = format!(
            "ld.lld: error: undefined symbol: __security_cookie\n>>> referenced by {}(a.obj)\n",
            lib.display()
        );
        let found = extract_link_input_paths(&["helper.obj".into()], &output, &[tmp.path()]);
        assert_eq!(found, vec![obj, lib]);
    }

    #[test]
    fn cargo_built_executables_extracts_existing_artifact_exes() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("demo.exe");
        std::fs::write(&exe, b"MZ").unwrap();
        let json_line = serde_json::json!({
            "reason": "compiler-artifact",
            "executable": exe.display().to_string(),
        })
        .to_string();
        let raw = format!("{json_line}\n{{\"reason\":\"build-finished\",\"success\":true}}\n");
        assert_eq!(cargo_built_executables(&raw), vec![exe]);
    }

    #[test]
    fn report_prioritizes_errors_caps_warnings_and_drops_verbose_fields() {
        let ok = Command::new("cmd").args(["/C", "exit 0"]).status().unwrap();
        let fail = Command::new("cmd").args(["/C", "exit 1"]).status().unwrap();

        // Clean success omits empty/zero/verbose fields (`command`, `cwd`, `diagnostics`, `error_count`, `warning_count`).
        let mut p = RunParts::new("cargo check", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
        p.status = Some(ok);
        p.command = vec!["cargo".into(), "check".into()];
        let clean = finish_report(&CallContext::default(), p);
        let v = serde_json::to_value(&clean).unwrap();
        assert!(v.get("command").is_none(), "{v}");
        assert!(v.get("cwd").is_none(), "{v}");
        assert!(v.get("diagnostics").is_none(), "{v}");
        assert!(v.get("error_count").is_none(), "{v}");
        assert!(v.get("warning_count").is_none(), "{v}");

        // Errors come before warnings, and > MAX_WARNINGS_ON_ERROR warnings are capped unless verbose.
        let make_fail = || {
            let mut p = RunParts::new("cargo check", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
            p.status = Some(fail);
            p.command = vec!["cargo".into(), "check".into()];
            for i in 0..8 {
                p.diagnostics.push(diag("warning", &format!("warn {i}")));
            }
            p.diagnostics.push(diag("error", "real error"));
            p
        };
        let compact = finish_report(&CallContext::default(), make_fail());
        assert_eq!(compact.error_count, 1);
        assert_eq!(compact.warning_count, 8);
        assert_eq!(compact.warnings_omitted, 8 - MAX_WARNINGS_ON_ERROR);
        assert_eq!(compact.diagnostics.len(), 1 + MAX_WARNINGS_ON_ERROR);
        assert_eq!(compact.diagnostics[0].level, "error");
        assert_eq!(compact.diagnostics[0].message, "real error");
        assert!(compact.command.is_empty(), "explained error drops command");

        let verbose = finish_report(
            &CallContext {
                verbose: true,
                ..CallContext::default()
            },
            make_fail(),
        );
        assert_eq!(verbose.warnings_omitted, 0);
        assert_eq!(verbose.diagnostics.len(), 9);
        assert_eq!(verbose.diagnostics[0].level, "error");
        assert!(!verbose.command.is_empty());
        assert!(verbose.cwd.is_some());

        // Single vs multiple executables populate `output` vs `executables`.
        let mut p1 = RunParts::new("cargo build", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
        p1.set_executables(vec![PathBuf::from("C:\\w\\app.exe")]);
        assert_eq!(p1.output, Some(PathBuf::from("C:\\w\\app.exe")));
        assert!(p1.executables.is_empty());

        let mut p2 = RunParts::new("cargo build", "cargo", ToolchainSource::Anvil, Path::new("C:\\w"));
        p2.set_executables(vec![PathBuf::from("C:\\w\\a.exe"), PathBuf::from("C:\\w\\b.exe")]);
        assert!(p2.output.is_none());
        assert_eq!(p2.executables.len(), 2);
    }

    #[test]
    fn cmake_configure_skip_respects_cache_and_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("proj");
        let build = ws.join("build");
        let fake_cc = tmp.path().join("clang.exe");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(&fake_cc, b"x").unwrap();
        std::fs::write(build.join("build.ninja"), "# ninja\n").unwrap();
        let home_cmake = ws.display().to_string().replace('\\', "/");
        let cc_cmake = fake_cc.display().to_string().replace('\\', "/");
        std::fs::write(
            build.join("CMakeCache.txt"),
            format!(
                "CMAKE_GENERATOR:INTERNAL=Ninja\n\
                 CMAKE_BUILD_TYPE:STRING=Debug\n\
                 CMAKE_HOME_DIRECTORY:INTERNAL={home_cmake}\n\
                 CMAKE_CXX_COMPILER:FILEPATH={cc_cmake}\n\
                 CMAKE_EXE_LINKER_FLAGS:STRING=-static\n"
            ),
        )
        .unwrap();

        let base = || CcBuildRequest {
            workspace: ws.clone(),
            files: Vec::new(),
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Debug".into(),
            target: None,
            sanitizers: Vec::new(),
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(10),
        };
        let cached = read_cmake_cache_value(&build, "CMAKE_EXE_LINKER_FLAGS");
        assert!(can_skip_cmake_configure(&build, &base(), &[], cached.as_deref()));
        assert!(can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                static_link: Some(true),
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                static_link: Some(false),
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                build_type: "Release".into(),
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                reconfigure: true,
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                extra_args: vec!["-DFOO=ON".into()],
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &base(),
            &["address".to_string()],
            cached.as_deref()
        ));

        // Exact sanitizer token matching: cached `-fsanitize=address,undefined` must NOT match `["address"]`.
        std::fs::write(
            build.join("CMakeCache.txt"),
            format!(
                "CMAKE_GENERATOR:INTERNAL=Ninja\n\
                 CMAKE_BUILD_TYPE:STRING=Debug\n\
                 CMAKE_HOME_DIRECTORY:INTERNAL={home_cmake}\n\
                 CMAKE_CXX_COMPILER:FILEPATH={cc_cmake}\n\
                 CMAKE_CXX_FLAGS:STRING=-Wall -fsanitize=address,undefined -fno-omit-frame-pointer\n\
                 CMAKE_EXE_LINKER_FLAGS:STRING=-fsanitize=address,undefined\n"
            ),
        )
        .unwrap();
        let cached_san = read_cmake_cache_value(&build, "CMAKE_EXE_LINKER_FLAGS");
        assert!(can_skip_cmake_configure(
            &build,
            &base(),
            &["address".to_string(), "undefined".to_string()],
            cached_san.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &base(),
            &["address".to_string()],
            cached_san.as_deref()
        ));
        assert!(!can_skip_cmake_configure(&build, &base(), &[], cached_san.as_deref()));
    }

    #[test]
    fn nasm_defines_entry_handles_uppercase_tabs_and_comma_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let f1 = tmp.path().join("upper.asm");
        std::fs::write(&f1, "GLOBAL\tfoo, _start ; entry\n_start:\n    ret\n").unwrap();
        assert!(nasm_defines_entry(&f1, "_start"));
        assert!(nasm_defines_entry(&f1, "foo"));
        assert!(!nasm_defines_entry(&f1, "main"));
    }

    #[test]
    fn breakpoint_command_supports_conditions_ignore_counts_and_paths_with_spaces() {
        assert_eq!(
            breakpoint_command("src/main.cpp:42"),
            r#"breakpoint set --file "src/main.cpp" --line 42"#
        );
        assert_eq!(
            breakpoint_command("src/main.cpp:42 if i == 50"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --condition "i == 50""#
        );
        assert_eq!(
            breakpoint_command("src/main.cpp:42 ignore 10"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --ignore-count 10"#
        );
        assert_eq!(
            breakpoint_command("src/main.cpp:42 ignore 10 if ptr == 0"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --ignore-count 10 --condition "ptr == 0""#
        );
        // Folder containing `if` / `ignore` words must not split before `:line`.
        assert_eq!(
            breakpoint_command(r"C:\what if\ignore 2\main.cpp:17 if n > 3"),
            r#"breakpoint set --file "C:\\what if\\ignore 2\\main.cpp" --line 17 --condition "n > 3""#
        );
        assert_eq!(
            breakpoint_command("process_item ignore 5 if count > 0"),
            r#"breakpoint set --name "process_item" --ignore-count 5 --condition "count > 0""#
        );
        assert_eq!(
            breakpoint_command("my_ns::run if x == \"hi\"\nquit"),
            r#"breakpoint set --name "my_ns::run" --condition "x == \"hi\"quit""#
        );
        // Ternary colons inside `if` conditions must not be misparsed as `file:line`.
        assert_eq!(
            breakpoint_command("src/main.cpp:42 if ok ? 1 :2"),
            r#"breakpoint set --file "src/main.cpp" --line 42 --condition "ok ? 1 :2""#
        );
        assert_eq!(
            breakpoint_command("process_item if x == (ok?1:2)"),
            r#"breakpoint set --name "process_item" --condition "x == (ok?1:2)""#
        );
        assert_eq!(
            breakpoint_command("process_item if s.flag?1:2"),
            r#"breakpoint set --name "process_item" --condition "s.flag?1:2""#
        );
        assert_eq!(
            breakpoint_command(r#"process_item if s.path == "a/b:2""#),
            r#"breakpoint set --name "process_item" --condition "s.path == \"a/b:2\"""#
        );
    }

    #[test]
    fn list_cached_crates_parses_semver_ranks_matches_and_dedups() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(tmp.path().join("anvil"));
        let cache = layout
            .cargo_home()
            .join("registry")
            .join("cache")
            .join("index.crates.io-abc");
        let src = layout
            .cargo_home()
            .join("registry")
            .join("src")
            .join("index.crates.io-abc");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        for f in [
            "serde-1.0.219.crate",
            "serde_json-1.0.140.crate",
            "my-serde-helper-0.2.0-rc.1.crate",
            "windows-sys-0.59.0.crate",
            "windows-sys-0.60.2.crate",
            "windows-sys-0.9.0.crate",
        ] {
            std::fs::write(cache.join(f), b"").unwrap();
        }
        // Duplicate version in src/ must be deduplicated.
        std::fs::create_dir_all(src.join("serde-1.0.219")).unwrap();
        std::fs::create_dir_all(src.join("tokio-1.44.0")).unwrap();

        let all = list_cached_crates(&layout, None, false);
        assert!(all.ok);
        assert_eq!(all.total, 5, "{all:?}");
        let win = all.crates.iter().find(|c| c.name == "windows-sys").unwrap();
        assert_eq!(win.versions, vec!["0.9.0", "0.59.0", "0.60.2"]);

        let filtered = list_cached_crates(&layout, Some("serde"), false);
        let names: Vec<&str> = filtered.crates.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["serde", "serde_json", "my-serde-helper"]);
        assert_eq!(filtered.crates[2].versions, vec!["0.2.0-rc.1"]);
    }
}
