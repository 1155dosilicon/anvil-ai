//! `anvil doctor`: installation health checks and compile/run smoke tests.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anvil_agents::{AgentContext, AgentStatus};
use anvil_core::{InstallLayout, InstallState, InstalledBundle, Platform, ANVIL_VERSION};
use serde::Serialize;

use crate::dispatch::ToolEnv;
use crate::process::{run_with_timeout, Captured};
use crate::tools::{find_real_tool, managed_tool, ManagedTool};
use crate::userenv::{user_env_configured, EnvMode};
use crate::wincheck::{check_windows_env, defender_exclusion_hint, WindowsEnvCheck};
use crate::winpath;

#[derive(Debug, Clone)]
pub struct DoctorOptions {
    pub layout: InstallLayout,
    pub smoke_test: bool,
    pub env_mode: EnvMode,
    /// Inspect AI agent configurations (informational, never fails the report).
    pub check_agents: bool,
    /// Timeout for each `--version` probe.
    pub probe_timeout: Duration,
    /// Timeout for each compile / run step of the smoke tests.
    pub smoke_timeout: Duration,
}

impl DoctorOptions {
    pub fn new(layout: InstallLayout) -> Self {
        Self {
            layout,
            smoke_test: false,
            env_mode: EnvMode::Real,
            check_agents: true,
            probe_timeout: Duration::from_secs(20),
            smoke_timeout: Duration::from_secs(180),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Missing,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    /// `true` when the installation is usable (state valid, every tool working, no smoke test failed).
    pub ok: bool,
    pub anvil_version: String,
    pub platform: Option<Platform>,
    pub install_dir: PathBuf,
    pub state: StateCheck,
    pub path: PathCheck,
    pub windows: WindowsEnvCheck,
    pub tools: Vec<ToolCheck>,
    /// Empty unless smoke tests were requested.
    pub smoke_tests: Vec<SmokeTest>,
    /// AI agent integration (informational: problems are warnings, not errors).
    pub agents: Option<AgentsCheck>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentsCheck {
    /// Agents found on this machine.
    pub detected: Vec<String>,
    /// Agents whose MCP configuration registers this installation.
    pub configured: Vec<String>,
    /// Agents recorded in `state.json` by `anvil agents setup` / `anvil install`.
    pub recorded: Vec<String>,
    pub agents: Vec<AgentStatus>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StateCheck {
    pub status: Status,
    pub file: PathBuf,
    pub installed_at: Option<String>,
    pub anvil_version: Option<String>,
    pub env_configured: Option<bool>,
    pub bundles: Vec<BundleCheck>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BundleCheck {
    pub id: String,
    pub version: String,
    pub dir: PathBuf,
    pub status: Status,
}

#[derive(Debug, Clone, Serialize)]
pub struct PathCheck {
    pub bin_dir: PathBuf,
    /// `bin/` is on the PATH of the current process.
    pub in_process_path: bool,
    /// `bin/` is in the persistent user environment (registry / profile files).
    pub in_user_env: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCheck {
    pub name: String,
    pub toolchain: String,
    pub status: Status,
    pub shim: Option<PathBuf>,
    pub binary: Option<PathBuf>,
    pub version: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SmokeTest {
    /// `c`, `c++`, `rust`, `rust+c`, `rust-raw-dylib`, `rust-gnu` or `rust-gnullvm`.
    pub language: String,
    pub status: Status,
    pub compiler: Option<PathBuf>,
    pub duration_ms: u64,
    pub detail: Option<String>,
}

pub fn run_doctor(opts: &DoctorOptions) -> DoctorReport {
    let layout = &opts.layout;
    let mut warnings = Vec::new();
    let mut errors = Vec::new();

    let (state, loaded) = check_state(layout);
    if let Some(err) = &state.error {
        errors.push(err.clone());
    }
    for b in state.bundles.iter().filter(|b| b.status != Status::Ok) {
        errors.push(format!(
            "bundle '{}' is recorded in state.json but {} is missing",
            b.id,
            b.dir.display()
        ));
    }

    let path = check_path(opts, &mut warnings);
    let windows = check_windows_env(layout, &opts.env_mode, &mut warnings);
    warnings.extend(crate::toolchain_config::check(layout));
    if let Some(dir) = crate::rustup::find_rustup_bin(layout) {
        if crate::wincheck::rustup_shadows_anvil(layout, &dir, std::env::var_os("PATH").as_deref()) {
            warnings.push(format!(
                "rustup's {} comes before {} on PATH: `cargo`/`rustc` run rustup's toolchain, not Anvil's \
                 (move {} to the front of the user Path, or run `anvil env | Invoke-Expression` in this session)",
                dir.display(),
                layout.bin_dir().display(),
                layout.bin_dir().display()
            ));
        } else {
            warnings.push(format!(
                "rustup found in {}: Anvil's cargo/rustc come first on PATH; `cargo +<toolchain>` and \
                 projects with a rust-toolchain file are routed to rustup (set {}=1 to keep Anvil's)",
                dir.display(),
                crate::rustup::IGNORE_TOOLCHAIN_FILE_VAR
            ));
        }
    }

    let tools: Vec<ToolCheck> = loaded
        .as_ref()
        .map(|s| s.shims.iter().map(|name| check_tool(opts, name)).collect())
        .unwrap_or_default();
    for t in tools.iter().filter(|t| t.status != Status::Ok) {
        errors.push(format!(
            "tool '{}' is {:?}{}",
            t.name,
            t.status,
            t.detail.as_deref().map(|d| format!(": {d}")).unwrap_or_default()
        ));
    }

    let agents = opts
        .check_agents
        .then(|| check_agents(opts, loaded.as_ref(), &mut warnings));

    let smoke_tests = if opts.smoke_test {
        run_smoke_tests(opts)
    } else {
        Vec::new()
    };
    let mut defender_suspect = false;
    for s in &smoke_tests {
        if s.status == Status::Failed {
            let detail = s.detail.as_deref().unwrap_or("unknown error");
            errors.push(format!("{} smoke test failed: {detail}", s.language));
            let lower = detail.to_ascii_lowercase();
            if lower.contains("access is denied")
                || lower.contains("permission denied")
                || lower.contains("os error 5")
                || lower.contains("os error 32")
            {
                defender_suspect = true;
            }
        } else if s.language == "c" && s.status == Status::Ok && s.duration_ms >= 10_000 {
            defender_suspect = true;
        }
    }
    if defender_suspect {
        warnings.push(defender_exclusion_hint(layout.root()));
    }

    DoctorReport {
        ok: errors.is_empty(),
        anvil_version: ANVIL_VERSION.to_string(),
        platform: Platform::current(),
        install_dir: layout.root().to_path_buf(),
        state,
        path,
        windows,
        tools,
        smoke_tests,
        agents,
        warnings,
        errors,
    }
}

fn check_agents(opts: &DoctorOptions, state: Option<&InstallState>, warnings: &mut Vec<String>) -> AgentsCheck {
    let recorded = state.map(|s| s.configured_agents.clone()).unwrap_or_default();
    let mut check = AgentsCheck {
        detected: Vec::new(),
        configured: Vec::new(),
        recorded: recorded.clone(),
        agents: Vec::new(),
        error: None,
    };
    let ctx = match AgentContext::new(&opts.env_mode, opts.layout.clone()) {
        Ok(ctx) => ctx,
        Err(e) => {
            warnings.push(format!("could not inspect AI agents: {e}"));
            check.error = Some(e.to_string());
            return check;
        }
    };
    check.agents = anvil_agents::detect_all(&ctx);
    for status in &check.agents {
        let id = status.id.as_str().to_string();
        let is_recorded = recorded.contains(&id);
        if status.detected {
            check.detected.push(id.clone());
        }
        if status.configured {
            check.configured.push(id.clone());
        }
        if status.detected || is_recorded {
            let problems = status.problems();
            if status.detected && problems.is_empty() && is_recorded && !status.configured {
                warnings.push(format!(
                    "{id}: configured by anvil earlier but its MCP entry is missing (run `anvil agents setup --only {id}`)"
                ));
            }
            warnings.extend(problems);
        }
    }
    check
}

fn check_state(layout: &InstallLayout) -> (StateCheck, Option<InstallState>) {
    let file = layout.state_file();
    let mut check = StateCheck {
        status: Status::Missing,
        file: file.clone(),
        installed_at: None,
        anvil_version: None,
        env_configured: None,
        bundles: Vec::new(),
        error: None,
    };
    match InstallState::load(&file) {
        Ok(Some(state)) => {
            check.status = Status::Ok;
            check.installed_at = Some(state.installed_at.clone());
            check.anvil_version = Some(state.anvil_version.clone());
            check.env_configured = Some(state.env_configured);
            check.bundles = state.bundles.iter().map(|b| check_bundle(layout, b)).collect();
            (check, Some(state))
        }
        Ok(None) => {
            check.error = Some(format!(
                "no anvil installation at {} (state.json not found; run `anvil install`)",
                layout.root().display()
            ));
            (check, None)
        }
        Err(e) => {
            check.status = Status::Failed;
            check.error = Some(e.to_string());
            (check, None)
        }
    }
}

fn check_bundle(layout: &InstallLayout, b: &InstalledBundle) -> BundleCheck {
    let dir = layout.bundle_dir(&b.target_subdir);
    BundleCheck {
        id: b.id.clone(),
        version: b.version.clone(),
        status: if dir.is_dir() { Status::Ok } else { Status::Missing },
        dir,
    }
}

fn check_path(opts: &DoctorOptions, warnings: &mut Vec<String>) -> PathCheck {
    let bin_dir = opts.layout.bin_dir();
    let in_process_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|entry| same_dir(&entry, &bin_dir)))
        .unwrap_or(false);
    let in_user_env = match user_env_configured(&opts.env_mode, &opts.layout) {
        Ok(v) => Some(v),
        Err(e) => {
            warnings.push(format!("could not read the persistent user environment: {e}"));
            None
        }
    };
    if !in_process_path {
        warnings.push(format!(
            "{} is not on PATH of this process (open a new terminal or run `anvil env`)",
            bin_dir.display()
        ));
    }
    if in_user_env == Some(false) {
        warnings.push(
            "the persistent user environment does not include anvil (run `anvil install` without --skip-env)".into(),
        );
    }
    PathCheck {
        bin_dir,
        in_process_path,
        in_user_env,
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    winpath::entries_equal(&a.to_string_lossy(), &b.to_string_lossy())
}

/// Arguments that make a tool print its version/help and exit.
fn version_args(tool: &str) -> &'static [&'static str] {
    match tool {
        // `llvm-rc --version` fails ("Exactly one input file should be provided").
        // `gendef --version` treats `--version` as an input DLL filename.
        "llvm-rc" | "gendef" => &["-h"],
        // `llvm-lib` uses MSVC-style options; `-help` prints overview and exits 0.
        "llvm-lib" => &["-help"],
        // `llvm-dlltool` has no `--version`; `--help` prints overview (exits 1).
        "llvm-dlltool" => &["--help"],
        _ => &["--version"],
    }
}

fn probe_succeeded(tool: &str, out: &Captured) -> bool {
    out.success()
        || (tool == "llvm-dlltool"
            && (out.stdout.contains("OVERVIEW: llvm-dlltool") || out.stderr.contains("OVERVIEW: llvm-dlltool")))
}

fn check_tool(opts: &DoctorOptions, name: &str) -> ToolCheck {
    let layout = &opts.layout;
    let mut check = ToolCheck {
        name: name.to_string(),
        toolchain: String::new(),
        status: Status::Missing,
        shim: None,
        binary: None,
        version: None,
        detail: None,
    };
    let Some(tool) = managed_tool(name) else {
        check.status = Status::Failed;
        check.detail = Some("not a managed tool".into());
        return check;
    };
    check.toolchain = tool.toolchain.to_string();
    let shim = layout.shim_path(tool.name);
    check.shim = shim.exists().then(|| shim.clone());
    check.binary = find_real_tool(layout, tool);

    let Some(binary) = &check.binary else {
        check.detail = Some(format!("no binary in toolchains/{}/bin", tool.toolchain));
        return check;
    };
    if check.shim.is_none() {
        check.status = Status::Missing;
        check.detail = Some(format!("shim {} is missing (re-run `anvil install`)", shim.display()));
        return check;
    }

    // Probe through the shim: this validates the whole dispatch chain.
    let mut cmd = Command::new(&shim);
    cmd.args(version_args(tool.name));
    ToolEnv::for_layout(layout).apply(&mut cmd);
    match run_with_timeout(&mut cmd, opts.probe_timeout) {
        Ok(out) if probe_succeeded(tool.name, &out) => {
            check.status = Status::Ok;
            check.version = out.first_line();
        }
        Ok(out) => {
            check.status = Status::Failed;
            check.detail = Some(out.describe_failure());
        }
        Err(e) => {
            check.status = Status::Failed;
            check.detail = Some(format!("cannot run {} ({}): {e}", shim.display(), binary.display()));
        }
    }
    check
}

const MARKER: &str = "hello from anvil";

struct SmokeCase {
    language: &'static str,
    compiler: &'static str,
    file: &'static str,
    source: &'static str,
    extra_args: &'static [&'static str],
    /// Rust target whose `rust-std` must be installed (skipped otherwise).
    rust_target: Option<&'static str>,
    /// C source compiled by Anvil's `clang -c` and linked into the Rust program: C and
    /// Rust must agree on the C runtime (UCRT), or `stat` does not link and `strtod`
    /// silently parses hex floats as 0.
    c_helper: Option<&'static str>,
}

const CRT_HELPER_C: &str = r#"#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
int anvil_crt_probe(const char *path, char *out, int len) {
  struct stat st;
  int found = stat(path, &st) == 0;
  return snprintf(out, (size_t)len, "strtod=%g inf=%g stat=%d", strtod("0x1p-3", NULL), strtod("inf", NULL), found);
}
"#;

const CRT_HELPER_RS: &str = r#"use std::ffi::{c_char, c_int, CString};
extern "C" {
    fn anvil_crt_probe(path: *const c_char, out: *mut c_char, len: c_int) -> c_int;
}
fn main() {
    // The ASCII file name, relative to the working directory (the smoke directory): narrow
    // `stat` decodes its argument with the ANSI code page, so a full path under a non-ASCII
    // %TEMP% would not be found.
    let exe = std::env::current_exe().unwrap();
    let me = CString::new(exe.file_name().unwrap().to_str().unwrap()).unwrap();
    let mut buf = vec![0u8; 128];
    let n = unsafe { anvil_crt_probe(me.as_ptr(), buf.as_mut_ptr().cast(), buf.len() as c_int) };
    let text = String::from_utf8_lossy(&buf[..n.max(0) as usize]).into_owned();
    let expected = "strtod=0.125 inf=inf stat=1";
    if text == expected {
        println!("hello from anvil (rust+c) {text}");
    } else {
        println!("C runtime mismatch between Rust and C: got '{text}', expected '{expected}'");
    }
}
"#;

const SMOKE_CASES: &[SmokeCase] = &[
    SmokeCase {
        language: "c",
        compiler: "clang",
        file: "hello.c",
        source: "#include <stdio.h>\nint main(void) { printf(\"hello from anvil (c)\\n\"); return 0; }\n",
        extra_args: &[],
        rust_target: None,
        c_helper: None,
    },
    // No `-static`: Anvil's `clang++.cfg` must make plain C++ builds standalone.
    SmokeCase {
        language: "c++",
        compiler: "clang++",
        file: "hello.cpp",
        source: "#include <iostream>\n#include <stdexcept>\nint main() { try { throw std::runtime_error(\"x\"); } catch (const std::exception&) {} std::cout << \"hello from anvil (c++)\" << std::endl; return 0; }\n",
        extra_args: &[],
        rust_target: None,
        c_helper: None,
    },
    SmokeCase {
        language: "rust",
        compiler: "rustc",
        file: "hello.rs",
        source: "fn main() { println!(\"hello from anvil (rust)\"); }\n",
        extra_args: &["--edition", "2021"],
        rust_target: None,
        c_helper: None,
    },
    SmokeCase {
        language: "rust+c",
        compiler: "rustc",
        file: "hello_crt.rs",
        source: CRT_HELPER_RS,
        extra_args: &["--edition", "2021"],
        rust_target: None,
        c_helper: Some(CRT_HELPER_C),
    },
    // `raw-dylib` imports of kernel32 next to std's own (MinGW import library):
    // catches broken import libraries (see `tools::binutils_dlltool`).
    SmokeCase {
        language: "rust-raw-dylib",
        compiler: "rustc",
        file: "hello_raw_dylib.rs",
        source: "#[link(name = \"kernel32\", kind = \"raw-dylib\")]\nextern \"system\" {\n    fn TlsAlloc() -> u32;\n    fn TlsGetValue(index: u32) -> *mut core::ffi::c_void;\n    fn GetCurrentProcessId() -> u32;\n}\nfn main() {\n    let slot = unsafe { TlsAlloc() };\n    let empty = unsafe { TlsGetValue(slot) }.is_null();\n    let joined = std::thread::spawn(|| 7).join().unwrap();\n    let pid = unsafe { GetCurrentProcessId() };\n    println!(\"hello from anvil (rust-raw-dylib) tls_empty={empty} thread={joined} pid={pid}\");\n}\n",
        extra_args: &["--edition", "2021"],
        rust_target: None,
        c_helper: None,
    },
    SmokeCase {
        language: "rust-gnu",
        compiler: "rustc",
        file: "hello_gnu.rs",
        source: "fn main() { println!(\"hello from anvil (rust-gnu)\"); }\n",
        extra_args: &["--edition", "2021", "--target", crate::dispatch::GNU_TRIPLE],
        rust_target: Some(crate::dispatch::GNU_TRIPLE),
        c_helper: None,
    },
    SmokeCase {
        language: "rust-gnullvm",
        compiler: "rustc",
        file: "hello_gnullvm.rs",
        source: "fn main() { println!(\"hello from anvil (rust-gnullvm)\"); }
",
        extra_args: &[
            "--edition",
            "2021",
            "--target",
            crate::dispatch::GNULLVM_TRIPLE,
            "-C",
            "target-feature=+crt-static",
        ],
        rust_target: Some(crate::dispatch::GNULLVM_TRIPLE),
        c_helper: None,
    },
];

/// Whether the isolated Rust toolchain ships `rust-std` for `triple`.
fn has_rust_std(layout: &InstallLayout, triple: &str) -> bool {
    layout
        .toolchain_dir("rust")
        .join("lib")
        .join("rustlib")
        .join(triple)
        .join("lib")
        .is_dir()
}

fn run_smoke_tests(opts: &DoctorOptions) -> Vec<SmokeTest> {
    let workdir = match tempfile::Builder::new().prefix("anvil-smoke-").tempdir() {
        Ok(d) => d,
        Err(e) => {
            return SMOKE_CASES
                .iter()
                .map(|c| SmokeTest {
                    language: c.language.into(),
                    status: Status::Failed,
                    compiler: None,
                    duration_ms: 0,
                    detail: Some(format!("cannot create temporary directory: {e}")),
                })
                .collect()
        }
    };
    SMOKE_CASES
        .iter()
        .map(|case| run_smoke_case(opts, case, workdir.path()))
        .collect()
}

fn run_smoke_case(opts: &DoctorOptions, case: &SmokeCase, dir: &Path) -> SmokeTest {
    let mut result = SmokeTest {
        language: case.language.into(),
        status: Status::Skipped,
        compiler: None,
        duration_ms: 0,
        detail: None,
    };
    let tool: &ManagedTool = managed_tool(case.compiler).expect("smoke compilers are managed tools");
    let Some(compiler) = find_real_tool(&opts.layout, tool) else {
        result.detail = Some(format!(
            "{} is not installed (toolchains/{}/bin)",
            case.compiler, tool.toolchain
        ));
        return result;
    };
    if let Some(triple) = case.rust_target.filter(|t| !has_rust_std(&opts.layout, t)) {
        result.detail = Some(format!("rust-std for {triple} is not installed"));
        return result;
    }
    result.compiler = Some(compiler.clone());

    let src = dir.join(case.file);
    let exe = dir.join(format!(
        "hello-{}{}",
        case.language.replace('+', "p").replace('-', "_"),
        std::env::consts::EXE_SUFFIX
    ));
    if let Err(e) = std::fs::write(&src, case.source) {
        result.status = Status::Failed;
        result.detail = Some(format!("cannot write {}: {e}", src.display()));
        return result;
    }

    let mut env = ToolEnv::for_layout(&opts.layout);
    let mut compile = Command::new(&compiler);
    compile.current_dir(dir).args(case.extra_args);
    if case.compiler == "rustc" {
        // What the rustc shim adds (see `dispatch::prepare_command`).
        let mut args: Vec<std::ffi::OsString> = case.extra_args.iter().map(Into::into).collect();
        args.push(src.clone().into_os_string());
        compile.args(crate::dispatch::rustc_dlltool_args(&opts.layout, &args));
        compile.args(crate::dispatch::rustc_crt_static_args(&opts.layout, &args));
        compile.args(crate::dispatch::rustc_gnu_self_contained_args(&opts.layout, &args));
        if crate::dispatch::has_windows_gnu_self_contained(&opts.layout)
            && crate::dispatch::compiles_for_gnu(&opts.layout, &args)
        {
            env.strip_dir_from_path(&opts.layout.toolchain_dir("llvm").join("bin"));
            env.prepend_dir_to_path(&crate::dispatch::gnu_self_contained_bin(&opts.layout));
        }
    }
    if let Some(c_source) = case.c_helper {
        match compile_c_helper(opts, case, c_source, dir) {
            Ok(obj) => {
                let mut flag = std::ffi::OsString::from("link-arg=");
                flag.push(&obj);
                compile.arg("-C").arg(flag);
            }
            Err(detail) => {
                result.status = Status::Failed;
                result.detail = Some(detail);
                return result;
            }
        }
    }
    compile.arg(&src).arg("-o").arg(&exe);
    env.apply(&mut compile);

    let step = |cmd: &mut Command, what: &str| -> Result<Captured, String> {
        match run_with_timeout(cmd, opts.smoke_timeout) {
            Ok(out) if out.success() => Ok(out),
            Ok(out) => {
                // 0xC0000135 (-1073741515) is STATUS_DLL_NOT_FOUND on Windows.
                let dll_hint = if what == "execution" && out.status.and_then(|s| s.code()) == Some(-1073741515) {
                    " (STATUS_DLL_NOT_FOUND: compiled binary depends on a missing toolchain DLL such as libc++.dll or libunwind.dll)"
                } else {
                    ""
                };
                Err(format!("{what} failed ({}){dll_hint}", out.describe_failure()))
            }
            Err(e) => Err(format!("{what} could not start: {e}")),
        }
    };

    let outcome = step(&mut compile, "compilation").and_then(|c| {
        // Run the compiled executable with a clean Windows system PATH (no
        // `toolchains/*/bin` and no `ANVIL_HOME/bin`) so missing runtime DLL
        // regressions are caught immediately.
        let mut run = Command::new(&exe);
        run.current_dir(dir)
            .env_remove(anvil_core::ANVIL_HOME_ENV)
            .env("PATH", clean_windows_path());
        step(&mut run, "execution").map(|r| (c.elapsed + r.elapsed, r))
    });
    match outcome {
        Ok((elapsed, run)) if run.stdout.contains(MARKER) => {
            result.status = Status::Ok;
            result.duration_ms = elapsed.as_millis() as u64;
            result.detail = run.first_line();
        }
        Ok((elapsed, run)) => {
            result.status = Status::Failed;
            result.duration_ms = elapsed.as_millis() as u64;
            result.detail = Some(format!("unexpected program output: {:?}", run.stdout.trim()));
        }
        Err(detail) => {
            result.status = Status::Failed;
            result.detail = Some(detail);
        }
    }
    result
}

/// `clang -c` the C helper of a smoke case; returns the object file.
fn compile_c_helper(opts: &DoctorOptions, case: &SmokeCase, source: &str, dir: &Path) -> Result<PathBuf, String> {
    let clang = managed_tool("clang")
        .and_then(|t| find_real_tool(&opts.layout, t))
        .ok_or_else(|| "clang is not installed (needed for the C half)".to_string())?;
    let stem = case.language.replace('+', "p").replace('-', "_");
    let c_file = dir.join(format!("{stem}_helper.c"));
    let obj = dir.join(format!("{stem}_helper.o"));
    std::fs::write(&c_file, source).map_err(|e| format!("cannot write {}: {e}", c_file.display()))?;
    let mut cmd = Command::new(clang);
    cmd.current_dir(dir)
        .args(["-O1", "-c"])
        .arg(&c_file)
        .arg("-o")
        .arg(&obj);
    ToolEnv::for_layout(&opts.layout).apply(&mut cmd);
    match run_with_timeout(&mut cmd, opts.smoke_timeout) {
        Ok(out) if out.success() => Ok(obj),
        Ok(out) => Err(format!("C compilation failed ({})", out.describe_failure())),
        Err(e) => Err(format!("C compilation could not start: {e}")),
    }
}

/// Minimal Windows system `PATH` (`%SystemRoot%\System32;%SystemRoot%`) used to
/// verify compiled smoke-test binaries run standalone without Anvil on `PATH`.
pub fn clean_windows_path() -> std::ffi::OsString {
    let sysroot = std::env::var_os("SystemRoot")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    std::env::join_paths([sysroot.join("System32"), sysroot])
        .unwrap_or_else(|_| r"C:\Windows\System32;C:\Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(root: &Path, smoke: bool) -> DoctorOptions {
        let mut o = DoctorOptions::new(InstallLayout::new(root));
        o.smoke_test = smoke;
        o.env_mode = EnvMode::Sandbox(root.join("sandbox"));
        o
    }

    #[test]
    fn missing_installation_is_reported_not_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let report = run_doctor(&opts(dir.path(), true));
        assert!(!report.ok);
        assert_eq!(report.state.status, Status::Missing);
        assert!(report.tools.is_empty());
        assert_eq!(report.smoke_tests.len(), SMOKE_CASES.len());
        assert_eq!(SMOKE_CASES.len(), 7);
        assert!(report.smoke_tests.iter().all(|s| s.status == Status::Skipped));
        assert_eq!(report.path.in_user_env, Some(false));
        // Must serialize to JSON.
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["state"]["status"], "missing");
        assert_eq!(json["smoke_tests"][2]["language"], "rust");
    }

    #[test]
    fn healthy_empty_installation() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let mut state = InstallState::new(dir.path());
        state.upsert_bundle(InstalledBundle {
            id: "build-tools".into(),
            version: "1".into(),
            sha256: "a".repeat(64),
            target_subdir: "toolchains/build-tools".into(),
        });
        std::fs::create_dir_all(layout.toolchain_dir("build-tools")).unwrap();
        state.save(&layout.state_file()).unwrap();
        let report = run_doctor(&opts(dir.path(), false));
        assert!(report.ok, "{:?}", report.errors);
        assert_eq!(report.state.bundles[0].status, Status::Ok);
        assert!(report.smoke_tests.is_empty());

        std::fs::remove_dir(layout.toolchain_dir("build-tools")).unwrap();
        let report = run_doctor(&opts(dir.path(), false));
        assert!(!report.ok);
        assert_eq!(report.state.bundles[0].status, Status::Missing);
    }

    #[test]
    fn agents_block_is_informational() {
        let dir = tempfile::tempdir().unwrap();
        let layout = InstallLayout::new(dir.path());
        let mut state = InstallState::new(dir.path());
        // `claude` is detected on disk but missing its MCP entry -> warning;
        // `kiro-cli` is recorded in state.json but no longer installed/detected -> no false warning.
        state.configured_agents = vec!["claude".into(), "kiro-cli".into()];
        state.save(&layout.state_file()).unwrap();
        std::fs::create_dir_all(dir.path().join("sandbox/home/.claude")).unwrap();
        // Sandboxed Antigravity whose anvil entry points to a deleted installation.
        let config = dir.path().join("sandbox/home/.gemini/antigravity/mcp_config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            r#"{"mcpServers":{"anvil":{"command":"/gone/bin/anvil","args":["mcp"]}}}"#,
        )
        .unwrap();

        let report = run_doctor(&opts(dir.path(), false));
        assert!(report.ok, "agent problems never fail doctor: {:?}", report.errors);
        let agents = report.agents.as_ref().unwrap();
        assert_eq!(agents.detected, vec!["claude", "antigravity"]);
        assert!(agents.configured.is_empty());
        assert_eq!(agents.recorded, vec!["claude", "kiro-cli"]);
        assert!(
            report.warnings.iter().any(|w| w.contains("missing executable")),
            "{:?}",
            report.warnings
        );
        assert!(
            report.warnings.iter().any(|w| w.starts_with("claude:")),
            "{:?}",
            report.warnings
        );
        assert!(
            !report.warnings.iter().any(|w| w.starts_with("kiro-cli:")),
            "undetected recorded agent must not emit missing-entry warning: {:?}",
            report.warnings
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["agents"]["agents"].as_array().unwrap().len(),
            anvil_agents::AgentId::ALL.len()
        );
    }

    #[test]
    fn shim_without_binary_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let check = check_tool(&opts(dir.path(), false), "clang");
        assert_eq!(check.status, Status::Missing);
        assert_eq!(check.toolchain, "llvm");
    }

    #[test]
    fn clean_windows_path_contains_only_system_dirs() {
        let p = clean_windows_path();
        let dirs: Vec<PathBuf> = std::env::split_paths(&p).collect();
        assert_eq!(dirs.len(), 2);
        assert!(dirs[0].to_string_lossy().to_ascii_lowercase().ends_with("system32"));
    }
}
