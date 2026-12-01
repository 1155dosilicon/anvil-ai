//! MCP tool catalogue and execution dispatcher.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anvil_agents::skills as agent_skills;
use anvil_core::{EnvMode, InstallLayout};
use anvil_env::doctor::{run_doctor, DoctorOptions};
use anvil_lsp::{LanguageKind, LspPool};
use serde_json::{json, Value};

use crate::toolchain::{
    run_cargo, run_cc_build, run_cc_lint_format, run_cc_test, run_debug, run_program, CallContext, CargoRequest,
    CcBuildRequest, CcLintFormatRequest, CcTestRequest, DebugRequest, ProgramRequest,
};

const MAX_REFS: usize = 100;
/// Workspace symbol search results kept (ranked best first).
const MAX_WORKSPACE_SYMBOLS: usize = 50;

struct RankedSymbols {
    symbols: Vec<anvil_lsp::SymbolItem>,
    /// Matches outside the workspace that were left out.
    external_omitted: usize,
}

/// Lower-case, backslash-separated, no `\\?\` prefix: for prefix comparisons on Windows.
fn path_key(p: &Path) -> String {
    let s = p.display().to_string().replace('/', "\\").to_ascii_lowercase();
    s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
}

/// Order workspace symbol matches: symbols defined inside `workspace` first, then by
/// how well the name matches (`exact` > prefix > substring > fuzzy). Matches outside
/// the workspace (libc++ headers, dependencies) are dropped when the workspace has
/// matches of its own, unless `include_external`.
fn rank_workspace_symbols(
    symbols: Vec<anvil_lsp::SymbolItem>,
    query: &str,
    workspace: &Path,
    include_external: bool,
) -> RankedSymbols {
    let mut ws = path_key(workspace);
    if !ws.ends_with('\\') {
        ws.push('\\');
    }
    let q = query.to_lowercase();
    let in_ws = |s: &anvil_lsp::SymbolItem| s.file.as_deref().is_some_and(|f| path_key(f).starts_with(&ws));
    let name_rank = |s: &anvil_lsp::SymbolItem| {
        let n = s.name.to_lowercase();
        if q.is_empty() || n == q {
            0
        } else if n.starts_with(&q) {
            1
        } else if n.contains(&q) {
            2
        } else {
            3
        }
    };
    let mut keyed: Vec<(bool, u8, anvil_lsp::SymbolItem)> =
        symbols.into_iter().map(|s| (!in_ws(&s), name_rank(&s), s)).collect();
    keyed.sort_by_key(|(external, rank, _)| (*external, *rank));
    let has_internal = keyed.iter().any(|(external, _, _)| !external);
    let mut external_omitted = 0;
    if has_internal && !include_external {
        let before = keyed.len();
        keyed.retain(|(external, _, _)| !external);
        external_omitted = before - keyed.len();
    }
    RankedSymbols {
        symbols: keyed.into_iter().map(|(_, _, s)| s).collect(),
        external_omitted,
    }
}

pub struct ToolCallOutcome {
    pub payload: Value,
    pub is_error: bool,
}

impl ToolCallOutcome {
    fn ok(payload: Value) -> Self {
        Self {
            payload,
            is_error: false,
        }
    }

    pub(crate) fn err(message: impl Into<String>) -> Self {
        Self {
            payload: json!({ "ok": false, "error": message.into() }),
            is_error: true,
        }
    }

    fn report<T: serde::Serialize>(ok: bool, report: &T) -> Self {
        Self {
            is_error: !ok,
            payload: serde_json::to_value(report).expect("report serializes"),
        }
    }
}

/// Holds Anvil layout, workspace default, and the live LSP pool shared across MCP calls.
pub struct ToolRegistry {
    layout: InstallLayout,
    default_workspace: PathBuf,
    env_mode: EnvMode,
    lsp: LspPool,
}

/// MCP tool annotations (spec 2025-03-26+): hints for clients deciding what needs confirmation.
fn annotations(title: &str, read_only: bool, destructive: bool, idempotent: bool) -> Value {
    json!({
        "title": title,
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent,
        "openWorldHint": false
    })
}

const VERBOSE_PROP: &str = "Return full raw stdout/stderr (default false: raw output is left out on success, and on failures that `diagnostics`/`tests` already explain - then `output_omitted: true`; `truncated: true` means it was cut).";

fn position_props() -> Value {
    json!({
        "file": { "type": "string", "description": "Path to the source file." },
        "line": { "type": "integer", "minimum": 1, "description": "1-based line number." },
        "col": { "type": "integer", "minimum": 1, "description": "1-based column number." }
    })
}

fn with_props(mut base: Value, extra: Value) -> Value {
    if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

impl ToolRegistry {
    pub fn new(layout: InstallLayout, default_workspace: PathBuf, env_mode: EnvMode) -> Self {
        let lsp = LspPool::new(layout.clone(), Some(default_workspace.clone()));
        Self {
            layout,
            default_workspace,
            env_mode,
            lsp,
        }
    }

    pub fn shutdown(&self) {
        self.lsp.shutdown_all();
    }

    /// MCP `tools/list` schema definitions — concise and explicit so even small models pick accurately.
    pub fn list_tools(&self) -> Vec<Value> {
        vec![
            json!({
                "name": "anvil_doctor",
                "description": "Check installed Anvil toolchains (Clang, Rust, CMake, Ninja, LSPs) and agent setup; optionally compile+run C/C++/Rust smoke tests. Returns a compact summary (problems only) unless verbose.",
                "annotations": annotations("Anvil doctor", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "smoke_test": { "type": "boolean", "description": "Compile smoke-test programs in C, C++ (standalone), Rust, Rust + C (UCRT), Rust raw-dylib and Rust gnu/gnullvm and run them with a clean system PATH to catch missing DLLs and CRT mismatches (default false)." },
                        "verbose": { "type": "boolean", "description": "Full report: every tool with version and path, every agent config file (default false)." }
                    }
                }
            }),
            json!({
                "name": "rust_cargo",
                "description": "Run Cargo with the offline Anvil Rust toolchain (host and default target x86_64-pc-windows-gnullvm: same UCRT as Anvil's C/C++, so `cc`-built C/C++ links cleanly; output in target\\debug|release; a rust-toolchain file is ignored, with a warning). Returns `summary`, structured `diagnostics` (file, line, col, code, message, label, help/note `notes`, machine-applicable `fixes`; `fmt_check` returns one diagnostic per unformatted hunk with its diff in `notes`) and, for action=test, structured `tests` (passed/failed/failures with panic message and location).",
                "annotations": annotations("Cargo", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["check", "build", "test", "clippy", "fmt_check", "fmt"],
                            "description": "Cargo operation to run (`fmt` rewrites files)."
                        },
                        "workspace": { "type": "string", "description": "Project directory containing Cargo.toml (defaults to server workspace)." },
                        "release": { "type": "boolean", "description": "Pass --release." },
                        "package": { "type": "string", "description": "Optional -p <package> name." },
                        "test_filter": { "type": "string", "description": "Optional test name filter when action='test'." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Additional arguments passed to cargo." },
                        "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["action"]
                }
            }),
            json!({
                "name": "cc_build",
                "description": "Build C/C++: a CMake+Ninja project in `workspace` (writes compile_commands.json for clangd), or source `files` compiled directly with Clang (writes `<first-file-stem>.exe` alongside the source file unless `output` is set). Fresh builds get -Wall -Wextra and Clang fix-its; C++ is standalone by default (Anvil's clang++ links libc++/libunwind statically, plus `-static` unless sanitizers or shared libraries are used); warns in `warnings` if a built .exe is not standalone (ASan, OpenMP). Direct mode adds -g even with -O flags. Returns `summary`, structured `diagnostics` (compiler, linker and CMake errors, with notes and `fixes`) and `output`.",
                "annotations": annotations("Build C/C++", false, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": { "type": "string", "description": "Project root directory (defaults to the directory of the first file, else the server workspace)." },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "C/C++ source files to compile and link together directly with clang/clang++ (no CMake)." },
                        "file": { "type": "string", "description": "Single source file (same as files=[file])." },
                        "output": { "type": "string", "description": "Optional output executable path for direct compilation (defaults to `<stem>.exe` alongside the source file)." },
                        "build_dir": { "type": "string", "description": "CMake build directory relative to workspace (default 'build')." },
                        "build_type": { "type": "string", "description": "CMAKE_BUILD_TYPE (default 'Debug')." },
                        "target": { "type": "string", "description": "Optional CMake target name." },
                        "static_link": { "type": "boolean", "description": "Add -static (also links MinGW's own libraries statically; libc++/libunwind are static anyway). Default (omitted): on for single-file C++ and for fresh CMake build directories (seeds CMAKE_EXE_LINKER_FLAGS_INIT=-static, never overriding flags already cached); off with sanitizers (-fsanitize=, -D...SANITIZ...=ON) or BUILD_SHARED_LIBS=ON. true forces CMAKE_EXE_LINKER_FLAGS=-static; false disables it and, for single-file C++, links libc++.dll/libunwind.dll dynamically." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra CMake configure or compiler flags (direct mode adds -Wall -Wextra -fdiagnostics-parseable-fixits and -g unless already provided)." },
                        "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    }
                }
            }),
            json!({
                "name": "cc_test",
                "description": "Build a CMake project (same options as cc_build) and run its CTest tests with --output-on-failure. Returns structured `tests` (passed/failed/failures with output) plus build `diagnostics`.",
                "annotations": annotations("Test C/C++ (CTest)", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "workspace": { "type": "string", "description": "Project root with CMakeLists.txt (defaults to server workspace)." },
                        "build_dir": { "type": "string", "description": "CMake build directory relative to workspace (default 'build')." },
                        "build_type": { "type": "string", "description": "CMAKE_BUILD_TYPE (default 'Debug')." },
                        "filter": { "type": "string", "description": "Only run tests matching this regex (ctest -R)." },
                        "build": { "type": "boolean", "description": "Configure and build before testing (default true)." },
                        "static_link": { "type": "boolean", "description": "Same as cc_build." },
                        "extra_args": { "type": "array", "items": { "type": "string" }, "description": "Extra CMake configure flags." },
                        "timeout_secs": { "type": "integer", "description": "Timeout in seconds for build and for the test run (default 180)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    }
                }
            }),
            json!({
                "name": "cc_lint_format",
                "description": "Run clang-format or clang-tidy on C/C++ files in check or fix mode (fix rewrites the files). Without a `.clang-tidy` file, clang-tidy uses Anvil's default checks (clang-analyzer, bugprone, performance, portability) and auto-detects `build/compile_commands.json`.",
                "annotations": annotations("clang-format / clang-tidy", false, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tool": { "type": "string", "enum": ["clang-format", "clang-tidy"], "description": "Tool to run." },
                        "mode": { "type": "string", "enum": ["check", "fix"], "description": "Check only or apply fixes in place (default 'check')." },
                        "files": { "type": "array", "items": { "type": "string" }, "description": "Source files to check or format." },
                        "workspace": { "type": "string", "description": "Working directory (defaults to server workspace)." },
                        "build_dir": { "type": "string", "description": "Build directory with compile_commands.json (for clang-tidy -p; auto-detected when omitted)." },
                        "verbose": { "type": "boolean", "description": VERBOSE_PROP }
                    },
                    "required": ["tool", "files"]
                }
            }),
            json!({
                "name": "run_program",
                "description": "Run a built executable (e.g. build\\app.exe or target\\debug\\app.exe) with arguments and optional stdin, under a timeout. Returns exit_code, stdout, stderr, ASan/UBSan `SUMMARY:` in `summary`, and decoded Windows `crash` reasons (including `missing_dlls` and an `anvil_env: true` hint when the DLL is in Anvil's toolchain).",
                "annotations": annotations("Run program", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Executable path (absolute or relative to workspace; `.exe` optional)." },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Command-line arguments." },
                        "workspace": { "type": "string", "description": "Working directory (defaults to the program's directory when `program` is absolute, else server workspace)." },
                        "stdin": { "type": "string", "description": "Text written to the program's standard input." },
                        "timeout_secs": { "type": "integer", "description": "Kill the program after this many seconds (default 30)." },
                        "anvil_env": { "type": "boolean", "description": "Put the Anvil toolchain DLLs on PATH (default false, so missing-DLL problems show up as they would on another PC)." }
                    },
                    "required": ["program"]
                }
            }),
            json!({
                "name": "debug_run",
                "description": "Run an executable under LLDB (batch mode). Stops at `breakpoints` or at a crash and returns `stop_reason`, a parsed `backtrace` (function, file, line) and frame-0 `variables`. Build with debug info first (cc_build/rust_cargo default to it).",
                "annotations": annotations("Debug with LLDB", false, true, false),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Executable path (absolute or relative to workspace; `.exe` optional)." },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Command-line arguments." },
                        "workspace": { "type": "string", "description": "Working directory (defaults to the program's directory when `program` is absolute)." },
                        "breakpoints": { "type": "array", "items": { "type": "string" }, "description": "Breakpoints as `file:line` (e.g. `main.cpp:12`) or function names. Without breakpoints the program runs until it crashes or exits." },
                        "commands": { "type": "array", "items": { "type": "string" }, "description": "Extra LLDB commands run where the program stopped (e.g. `p total`, `frame select 1`, `frame variable`)." },
                        "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 60)." },
                        "verbose": { "type": "boolean", "description": "Return the full LLDB transcript (default: last 4000 characters)." }
                    },
                    "required": ["program"]
                }
            }),
            json!({
                "name": "lsp_diagnostics",
                "description": "Get live compiler/LSP diagnostics (errors and warnings, 1-based line/col) for a Rust, C or C++ file via rust-analyzer or clangd. `complete: false` means the server was still analysing: call again.",
                "annotations": annotations("LSP diagnostics", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the .rs, .c, .cpp or header file." },
                        "wait_ms": { "type": "integer", "description": "Milliseconds to wait for fresh diagnostics after syncing the file (default 15000 for Rust, 8000 for C/C++; returns as soon as the server publishes)." }
                    },
                    "required": ["file"]
                }
            }),
            json!({
                "name": "lsp_hover",
                "description": "Get type signature and documentation at a 1-based (line, col) position in a Rust, C or C++ file.",
                "annotations": annotations("LSP hover", true, false, true),
                "inputSchema": { "type": "object", "properties": position_props(), "required": ["file", "line", "col"] }
            }),
            json!({
                "name": "lsp_definition",
                "description": "Go to symbol definition at a 1-based (line, col) position in a Rust, C or C++ file.",
                "annotations": annotations("LSP go to definition", true, false, true),
                "inputSchema": { "type": "object", "properties": position_props(), "required": ["file", "line", "col"] }
            }),
            json!({
                "name": "lsp_references",
                "description": "Find all references to the symbol at a 1-based (line, col) position in a Rust, C or C++ file.",
                "annotations": annotations("LSP references", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "include_declaration": { "type": "boolean", "description": "Include the declaration itself (default true)." }
                    })),
                    "required": ["file", "line", "col"]
                }
            }),
            json!({
                "name": "lsp_symbols",
                "description": "List symbols in a file (when `file` is given) or search symbols across the workspace (when `query` is given; project matches are ranked first and external headers/dependencies are omitted unless `include_external: true`).",
                "annotations": annotations("LSP symbols", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "File path to list document symbols." },
                        "query": { "type": "string", "description": "Search string for workspace-wide symbol lookup." },
                        "workspace": { "type": "string", "description": "Workspace directory for workspace symbol search." },
                        "language": { "type": "string", "enum": ["rust", "c", "cpp"], "description": "Optional language hint for workspace search." },
                        "include_external": { "type": "boolean", "description": "Workspace search: also list matches outside the workspace (system/library headers, dependencies) when the workspace has matches of its own (default false). Results are ranked: workspace first, exact names first." }
                    }
                }
            }),
            json!({
                "name": "lsp_rename",
                "description": "Rename the symbol at a 1-based (line, col) position everywhere it is used (semantic rename via rust-analyzer/clangd) and write the edits to disk. Use apply=false to preview the edits. Waits for clangd's background index; if the server is still indexing, returns `complete: false` with the planned edits and writes nothing (call again). Edits outside the project (its Git work tree) and the workspace are refused.",
                "annotations": annotations("LSP rename", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "new_name": { "type": "string", "description": "New identifier." },
                        "apply": { "type": "boolean", "description": "Write the edits to disk (default true); false only returns the planned edits." }
                    })),
                    "required": ["file", "line", "col", "new_name"]
                }
            }),
            json!({
                "name": "lsp_code_actions",
                "description": "List quick fixes and refactorings (rust-analyzer assists, clangd fix-its/tweaks) for a 1-based position or range; pass `apply` (index from the list) or `title` to apply one and write it to disk.",
                "annotations": annotations("LSP code actions", false, false, false),
                "inputSchema": {
                    "type": "object",
                    "properties": with_props(position_props(), json!({
                        "end_line": { "type": "integer", "minimum": 1, "description": "1-based end line of the range (default: line)." },
                        "end_col": { "type": "integer", "minimum": 1, "description": "1-based end column, exclusive (default: col)." },
                        "apply": { "type": "integer", "minimum": 0, "description": "Index of the action to apply (from a previous listing)." },
                        "title": { "type": "string", "description": "Apply the action with this title (exact, else case-insensitive substring)." }
                    })),
                    "required": ["file", "line", "col"]
                }
            }),
            json!({
                "name": "skill_list",
                "description": "List built-in Anvil coding skills (Rust, Modern C, Modern C++, CMake/Ninja/Debug, Anvil Toolkit).",
                "annotations": annotations("List skills", true, false, true),
                "inputSchema": { "type": "object", "properties": {} }
            }),
            json!({
                "name": "skill_read",
                "description": "Read the full Markdown instructions of a named Anvil skill.",
                "annotations": annotations("Read skill", true, false, true),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Skill name from skill_list (e.g. 'rust-systems', 'c-modern')." }
                    },
                    "required": ["name"]
                }
            }),
        ]
    }

    /// Execute a tool without cancellation or progress reporting.
    pub fn call_tool(&self, name: &str, args: &Value) -> ToolCallOutcome {
        self.call_tool_with(name, args, &CallContext::default())
    }

    /// Execute a tool; `ctx` carries cancellation and progress from the MCP request.
    pub fn call_tool_with(&self, name: &str, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let mut ctx = ctx.clone();
        ctx.verbose = bool_arg(args, "verbose").unwrap_or(false);
        let ctx = &ctx;
        match name {
            "anvil_doctor" => self.call_doctor(args, ctx),
            "rust_cargo" => self.call_rust_cargo(args, ctx),
            "cc_build" => self.call_cc_build(args, ctx),
            "cc_test" => self.call_cc_test(args, ctx),
            "cc_lint_format" => self.call_cc_lint_format(args, ctx),
            "run_program" => self.call_run_program(args, ctx),
            "debug_run" => self.call_debug_run(args, ctx),
            "lsp_diagnostics" => self.call_lsp_diagnostics(args),
            "lsp_hover" => self.call_lsp_hover(args),
            "lsp_definition" => self.call_lsp_definition(args),
            "lsp_references" => self.call_lsp_references(args),
            "lsp_symbols" => self.call_lsp_symbols(args),
            "lsp_rename" => self.call_lsp_rename(args),
            "lsp_code_actions" => self.call_lsp_code_actions(args),
            "skill_list" => self.call_skill_list(),
            "skill_read" => self.call_skill_read(args),
            other => ToolCallOutcome::err(format!("unknown tool '{other}' (call tools/list to see valid tools)")),
        }
    }

    fn absolute(&self, p: &str) -> PathBuf {
        let p = PathBuf::from(p);
        if p.is_absolute() {
            p
        } else {
            self.default_workspace.join(p)
        }
    }

    fn resolve_workspace(&self, args: &Value) -> PathBuf {
        match str_arg(args, "workspace") {
            Some(w) => self.absolute(w),
            None => self.default_workspace.clone(),
        }
    }

    /// Explicit `workspace`, else the directory of an absolute `anchor` path, else the default.
    fn workspace_near(&self, args: &Value, anchor: Option<&Path>) -> PathBuf {
        if str_arg(args, "workspace").is_some() {
            return self.resolve_workspace(args);
        }
        anchor
            .filter(|p| p.is_absolute())
            .and_then(Path::parent)
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.default_workspace.clone())
    }

    fn call_doctor(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let mut opts = DoctorOptions::new(self.layout.clone());
        opts.smoke_test = bool_arg(args, "smoke_test").unwrap_or(false);
        opts.env_mode = self.env_mode.clone();
        let report = serde_json::to_value(run_doctor(&opts)).expect("doctor report serializes");
        ToolCallOutcome::ok(if ctx.verbose { report } else { compact_doctor(&report) })
    }

    fn call_rust_cargo(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(action) = str_arg(args, "action") else {
            return ToolCallOutcome::err("missing required parameter `action`");
        };
        let req = CargoRequest {
            action: action.to_string(),
            workspace: self.resolve_workspace(args),
            release: bool_arg(args, "release").unwrap_or(false),
            package: str_arg(args, "package").map(str::to_string),
            test_filter: str_arg(args, "test_filter").map(str::to_string),
            extra_args: string_vec(args, "extra_args"),
            timeout: timeout_arg(args, 180),
        };
        match run_cargo(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn cc_build_request(&self, args: &Value, files: Vec<PathBuf>) -> CcBuildRequest {
        CcBuildRequest {
            workspace: self.workspace_near(args, files.first().map(PathBuf::as_path)),
            files,
            output: str_arg(args, "output").map(PathBuf::from),
            build_dir: str_arg(args, "build_dir").unwrap_or("build").to_string(),
            build_type: str_arg(args, "build_type").unwrap_or("Debug").to_string(),
            target: str_arg(args, "target").map(str::to_string),
            static_link: bool_arg(args, "static_link"),
            extra_args: string_vec(args, "extra_args"),
            timeout: timeout_arg(args, 180),
        }
    }

    fn call_cc_build(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let mut files: Vec<PathBuf> = string_vec(args, "files")
            .iter()
            .map(|f| self.absolute_if(f, args))
            .collect();
        if let Some(f) = str_arg(args, "file") {
            let f = self.absolute_if(f, args);
            if !files.contains(&f) {
                files.insert(0, f);
            }
        }
        let req = self.cc_build_request(args, files);
        match run_cc_build(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Relative source paths are relative to `workspace` when given, else to the server workspace.
    fn absolute_if(&self, f: &str, args: &Value) -> PathBuf {
        let p = PathBuf::from(f);
        if p.is_absolute() {
            p
        } else {
            self.resolve_workspace(args).join(p)
        }
    }

    fn call_cc_test(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let req = CcTestRequest {
            build: self.cc_build_request(args, Vec::new()),
            build_first: bool_arg(args, "build").unwrap_or(true),
            filter: str_arg(args, "filter").map(str::to_string),
        };
        match run_cc_test(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_cc_lint_format(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let Some(tool) = str_arg(args, "tool") else {
            return ToolCallOutcome::err("missing required parameter `tool`");
        };
        let req = CcLintFormatRequest {
            workspace: self.resolve_workspace(args),
            tool: tool.to_string(),
            mode: str_arg(args, "mode").unwrap_or("check").to_string(),
            files: string_vec(args, "files"),
            build_dir: str_arg(args, "build_dir").map(str::to_string),
            timeout: Duration::from_secs(120),
        };
        match run_cc_lint_format(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn program_and_cwd(&self, args: &Value) -> Result<(PathBuf, PathBuf), String> {
        let program = str_arg(args, "program").ok_or("missing required parameter `program`")?;
        let program = PathBuf::from(program);
        let cwd = self.workspace_near(args, Some(&program));
        Ok((program, cwd))
    }

    fn call_run_program(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = ProgramRequest {
            program,
            args: string_vec(args, "args"),
            cwd,
            stdin: args.get("stdin").and_then(Value::as_str).map(str::to_string),
            timeout: timeout_arg(args, 30),
            anvil_env: bool_arg(args, "anvil_env").unwrap_or(false),
        };
        match run_program(&self.layout, &req, ctx) {
            // A non-zero exit is a result, not a tool failure; crashes and timeouts are errors.
            Ok(report) => ToolCallOutcome::report(!report.timed_out && report.crash.is_none(), &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    fn call_debug_run(&self, args: &Value, ctx: &CallContext) -> ToolCallOutcome {
        let (program, cwd) = match self.program_and_cwd(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let req = DebugRequest {
            program,
            args: string_vec(args, "args"),
            cwd,
            breakpoints: string_vec(args, "breakpoints"),
            commands: string_vec(args, "commands"),
            timeout: timeout_arg(args, 60),
        };
        match run_debug(&self.layout, &req, ctx) {
            Ok(report) => ToolCallOutcome::report(report.ok, &report),
            Err(e) => ToolCallOutcome::err(e),
        }
    }

    /// Add `indexing` + `note` to an LSP payload while the server is still loading.
    fn annotate_busy(&self, mut payload: Value, busy: Option<String>, empty: bool) -> Value {
        if let Some(reason) = busy {
            payload["indexing"] = json!(reason);
            if empty {
                payload["note"] = json!("the language server has not finished loading; this empty result may be wrong, call again in a few seconds");
            }
        }
        payload
    }

    fn call_lsp_diagnostics(&self, args: &Value) -> ToolCallOutcome {
        let Some(file) = str_arg(args, "file") else {
            return ToolCallOutcome::err("missing required parameter `file`");
        };
        let wait = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .map(|ms| Duration::from_millis(ms.clamp(50, 120_000)));
        match self.lsp.diagnostics(Path::new(file), wait) {
            Ok(res) => {
                let errors = res.items.iter().filter(|d| d.severity == "error").count();
                let warnings = res.items.iter().filter(|d| d.severity == "warning").count();
                let mut payload = json!({
                    "ok": true,
                    "file": file,
                    "complete": res.complete,
                    "count": res.items.len(),
                    "error_count": errors,
                    "warning_count": warnings,
                    "diagnostics": res.items
                });
                if !res.complete {
                    payload["note"] = json!("the language server was still analysing when the wait ended; the list may be incomplete, call again (or pass a larger wait_ms)");
                }
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(Path::new(file)), false))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_hover(&self, args: &Value) -> ToolCallOutcome {
        let (file, line, col) = match extract_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match self.lsp.hover(Path::new(file), line, col) {
            Ok(hover) => {
                let empty = hover.is_none();
                let payload = json!({ "ok": true, "file": file, "line": line, "col": col, "hover": hover });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(Path::new(file)), empty))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_definition(&self, args: &Value) -> ToolCallOutcome {
        let (file, line, col) = match extract_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        match self.lsp.definition(Path::new(file), line, col) {
            Ok(locations) => {
                let empty = locations.is_empty();
                let payload = json!({ "ok": true, "count": locations.len(), "locations": locations });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(Path::new(file)), empty))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_references(&self, args: &Value) -> ToolCallOutcome {
        let (file, line, col) = match extract_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let include_decl = bool_arg(args, "include_declaration").unwrap_or(true);
        match self.lsp.references(Path::new(file), line, col, include_decl) {
            Ok(mut locations) => {
                let total = locations.len();
                let truncated = total > MAX_REFS;
                locations.truncate(MAX_REFS);
                let payload = json!({ "ok": true, "total": total, "truncated": truncated, "locations": locations });
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(Path::new(file)), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_symbols(&self, args: &Value) -> ToolCallOutcome {
        if let Some(file) = str_arg(args, "file") {
            return match self.lsp.document_symbols(Path::new(file)) {
                Ok(symbols) => {
                    let empty = symbols.is_empty();
                    let payload = json!({
                        "ok": true,
                        "scope": "document",
                        "file": file,
                        "count": symbols.len(),
                        "symbols": symbols
                    });
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(Path::new(file)), empty))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let ws = self.resolve_workspace(args);
        let hint = str_arg(args, "language").and_then(LanguageKind::parse_hint);
        let include_external = bool_arg(args, "include_external").unwrap_or(false);
        match self.lsp.workspace_symbols(query, Some(&ws), hint) {
            Ok(symbols) => {
                let ranked = rank_workspace_symbols(symbols, query, &ws, include_external);
                let total = ranked.symbols.len();
                let mut symbols = ranked.symbols;
                let truncated = total > MAX_WORKSPACE_SYMBOLS;
                symbols.truncate(MAX_WORKSPACE_SYMBOLS);
                let mut payload = json!({
                    "ok": true,
                    "scope": "workspace",
                    "query": query,
                    "total": total,
                    "truncated": truncated,
                    "symbols": symbols
                });
                if ranked.external_omitted > 0 {
                    payload["external_omitted"] = json!(ranked.external_omitted);
                    payload["note"] = json!(format!(
                        "{} match(es) outside the workspace (system/library headers, dependencies) left out; pass include_external: true to list them",
                        ranked.external_omitted
                    ));
                }
                ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy_workspace(Some(&ws), hint), total == 0))
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_rename(&self, args: &Value) -> ToolCallOutcome {
        let (file, line, col) = match extract_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let Some(new_name) = str_arg(args, "new_name") else {
            return ToolCallOutcome::err("missing required parameter `new_name`");
        };
        let apply = bool_arg(args, "apply").unwrap_or(true);
        match self.lsp.rename(Path::new(file), line, col, new_name, apply) {
            Ok(outcome) => {
                let files = outcome.changes.len();
                let mut payload = serde_json::to_value(&outcome).expect("rename outcome serializes");
                payload["ok"] = json!(true);
                payload["summary"] = json!(format!(
                    "{} {} edit(s) in {files} file(s){}",
                    if outcome.applied { "applied" } else { "planned" },
                    outcome.total_edits,
                    if outcome.complete {
                        ""
                    } else {
                        " (incomplete: the language server is still indexing, not written)"
                    }
                ));
                ToolCallOutcome::ok(payload)
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_lsp_code_actions(&self, args: &Value) -> ToolCallOutcome {
        let (file, line, col) = match extract_position(args) {
            Ok(v) => v,
            Err(e) => return ToolCallOutcome::err(e),
        };
        let end_line = u32_arg(args, "end_line").unwrap_or(line).max(line);
        let end_col = u32_arg(args, "end_col").unwrap_or(col);
        let index = args.get("apply").and_then(Value::as_u64).map(|i| i as usize);
        let title = str_arg(args, "title");
        let path = Path::new(file);
        if index.is_none() && title.is_none() {
            return match self.lsp.code_actions(path, (line, col), (end_line, end_col)) {
                Ok(actions) => {
                    let empty = actions.is_empty();
                    let payload = json!({
                        "ok": true,
                        "count": actions.len(),
                        "actions": actions,
                        "hint": "call again with `apply: <index>` to apply one"
                    });
                    ToolCallOutcome::ok(self.annotate_busy(payload, self.lsp.busy(path), empty))
                }
                Err(e) => ToolCallOutcome::err(e.to_string()),
            };
        }
        match self
            .lsp
            .apply_code_action(path, (line, col), (end_line, end_col), index, title)
        {
            Ok(outcome) => {
                let mut payload = serde_json::to_value(&outcome).expect("code action outcome serializes");
                payload["ok"] = json!(true);
                ToolCallOutcome::ok(payload)
            }
            Err(e) => ToolCallOutcome::err(e.to_string()),
        }
    }

    fn call_skill_list(&self) -> ToolCallOutcome {
        let items: Vec<Value> = agent_skills::embedded()
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "title": s.title,
                    "description": s.description,
                })
            })
            .collect();
        ToolCallOutcome::ok(json!({
            "ok": true,
            "count": items.len(),
            "skills": items
        }))
    }

    fn call_skill_read(&self, args: &Value) -> ToolCallOutcome {
        let Some(name) = str_arg(args, "name") else {
            return ToolCallOutcome::err("missing required parameter `name`");
        };
        match self.read_skill(name) {
            Some((title, description, content)) => ToolCallOutcome::ok(json!({
                "ok": true,
                "name": name,
                "title": title,
                "description": description,
                "content": content,
            })),
            None => ToolCallOutcome::err(format!(
                "unknown skill '{name}' (available: {})",
                agent_skills::managed_names().join(", ")
            )),
        }
    }

    /// Embedded skill, else `ANVIL_HOME/skills/<name>.md`: `(title, description, body)`.
    pub fn read_skill(&self, name: &str) -> Option<(String, String, String)> {
        if let Some(skill) = agent_skills::embedded_skill(name) {
            return Some((
                skill.title.to_string(),
                skill.description.to_string(),
                skill.body.to_string(),
            ));
        }
        if agent_skills::is_valid_skill_name(name) {
            let local = self.layout.skills_dir().join(format!("{name}.md"));
            if let Ok(text) = std::fs::read_to_string(&local) {
                return Some((name.to_string(), String::new(), text));
            }
        }
        None
    }

    /// `(name, title, description)` of the embedded skills (MCP resources/prompts).
    pub fn skill_catalog(&self) -> Vec<(String, String, String)> {
        agent_skills::embedded()
            .iter()
            .map(|s| (s.name.to_string(), s.title.to_string(), s.description.to_string()))
            .collect()
    }
}

/// Doctor report reduced to what an agent acts on: problems, versions of the
/// toolchains, smoke tests and agent status.
fn compact_doctor(r: &Value) -> Value {
    let tools = r["tools"].as_array().cloned().unwrap_or_default();
    let problems: Vec<Value> = tools
        .iter()
        .filter(|t| t["status"] != "ok")
        .map(|t| json!({ "name": t["name"], "status": t["status"], "detail": t["detail"] }))
        .collect();
    let toolchains: Vec<Value> = r["state"]["bundles"]
        .as_array()
        .map(|b| {
            b.iter()
                .map(|x| json!({ "id": x["id"], "version": x["version"], "status": x["status"] }))
                .collect()
        })
        .unwrap_or_default();
    let mut out = json!({
        "ok": r["ok"],
        "anvil_version": r["anvil_version"],
        "install_dir": r["install_dir"],
        "state": r["state"]["status"],
        "toolchains": toolchains,
        "tools": { "ok": tools.len() - problems.len(), "total": tools.len(), "problems": problems },
        "path": r["path"],
        "agents": { "detected": r["agents"]["detected"], "configured": r["agents"]["configured"] },
        "warnings": r["warnings"],
        "errors": r["errors"],
        "hint": "pass verbose: true for every tool version/path and each agent's config files"
    });
    if let Some(smoke) = r["smoke_tests"].as_array().filter(|s| !s.is_empty()) {
        out["smoke_tests"] = json!(smoke);
    }
    out
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn u32_arg(args: &Value, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(Value::as_u64)
        .filter(|&n| n >= 1)
        .map(|n| n as u32)
}

fn timeout_arg(args: &Value, default_secs: u64) -> Duration {
    Duration::from_secs(
        args.get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(default_secs)
            .clamp(1, 1800),
    )
}

fn extract_position(args: &Value) -> Result<(&str, u32, u32), String> {
    let file = str_arg(args, "file").ok_or_else(|| "missing required parameter `file`".to_string())?;
    let line = u32_arg(args, "line").ok_or_else(|| "missing or invalid 1-based parameter `line`".to_string())?;
    let col = u32_arg(args, "col").ok_or_else(|| "missing or invalid 1-based parameter `col`".to_string())?;
    Ok((file, line, col))
}

fn string_vec(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anvil_lsp::SymbolItem;

    fn sym(name: &str, file: &str) -> SymbolItem {
        SymbolItem {
            name: name.into(),
            kind: "function".into(),
            detail: None,
            container: None,
            file: Some(PathBuf::from(file)),
            line: 1,
            col: 1,
        }
    }

    #[test]
    fn workspace_symbols_rank_project_matches_first() {
        let ws = Path::new("C:/Work/Proj");
        let symbols = vec![
            sym("multimap", r"D:\anvil\llvm\include\c++\v1\map"),
            sym("multiply_all", r"c:\work\proj\src\b.cpp"),
            sym("mul", r"C:\Work\Proj\src\a.cpp"),
            sym("mul", r"C:\Work\Project2\x.cpp"),
        ];
        let r = rank_workspace_symbols(symbols.clone(), "mul", ws, false);
        let names: Vec<&str> = r.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["mul", "multiply_all"], "sibling dir `Project2` is external");
        assert_eq!(r.external_omitted, 2);

        let all = rank_workspace_symbols(symbols.clone(), "mul", ws, true);
        assert_eq!(all.symbols.len(), 4);
        assert_eq!(all.symbols[2].name, "mul", "exact external match before fuzzy ones");
        assert_eq!(all.external_omitted, 0);

        // No project matches: library matches are kept (e.g. looking up `std::vector`).
        let libs = rank_workspace_symbols(symbols[..1].to_vec(), "mul", ws, false);
        assert_eq!((libs.symbols.len(), libs.external_omitted), (1, 0));
    }
}
