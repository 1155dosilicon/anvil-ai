"""Derive the proposed tool set (tools_proposed.json) from tools_current.json.

Only names, descriptions and schemas are generated: nothing here touches the
Rust server. Run export_tools.py first.
"""
import copy
import json

cur = {t["name"]: t for t in json.load(open("tools_current.json"))}


def props(tool, *keep):
    p = cur[tool]["inputSchema"]["properties"]
    return {k: copy.deepcopy(p[k]) for k in keep}


def tool(name, desc, properties, required=None):
    schema = {"type": "object", "properties": properties}
    if required:
        schema["required"] = required
    return {"name": name, "description": desc, "inputSchema": schema}


COMMON = ("workspace", "extra_args", "env", "timeout_secs", "verbose")
rc = lambda *k: props("rust_cargo", *k)

out = []

# --- Rust: one tool per action -------------------------------------------
out += [
    tool("rust_check", "Type-check a Rust crate (cargo check). Fastest way to see compile errors.",
         rc(*COMMON, "release", "package")),
    tool("rust_build", "Build a Rust crate (cargo build) and return the executables.",
         rc(*COMMON, "release", "package")),
    tool("rust_test", "Run Rust tests (cargo test). Returns failures.",
         rc(*COMMON, "release", "package", "test_filter")),
    tool("rust_clippy", "Lint Rust with clippy. Set fix=true to apply automatic fixes.",
         {**rc(*COMMON, "release", "package"),
          "fix": {"type": "boolean", "description": "Apply fixes (false)."}}),
    tool("rust_fmt", "Check Rust formatting (rustfmt). Set write=true to reformat files.",
         {**rc("workspace", "package", "timeout_secs", "verbose"),
          "write": {"type": "boolean", "description": "Rewrite files (false = check only)."}}),
    tool("rust_doc", "Build Rust docs without dependencies (cargo doc --no-deps).",
         rc(*COMMON, "package")),
    tool("rust_crates", "List crates in the offline cargo cache. Use package to filter.",
         rc("package")),
]

# --- Clang direct build, lint, format ------------------------------------
out += [
    tool("clang_build",
         "Compile C, C++ or NASM source files directly with Clang/NASM into an .exe. For CMake projects use cmake_build.",
         props("cc_build", "workspace", "files", "file", "output", "sanitizers", "static_link",
               "extra_args", "env", "timeout_secs", "verbose")),
    tool("clang_lint", "Run clang-tidy on C/C++ files. mode=fix applies fixes.",
         {**props("cc_lint_format", "mode", "files", "file", "workspace", "build_dir",
                  "timeout_secs", "verbose")}),
    tool("clang_format", "Check C/C++ formatting with clang-format. mode=fix rewrites files.",
         props("cc_lint_format", "mode", "files", "file", "workspace", "timeout_secs", "verbose")),
]

# --- CMake / Make ---------------------------------------------------------
out += [
    tool("cmake_build", "Configure and build a CMake project with Ninja. Writes compile_commands.json.",
         props("cc_build", "workspace", "sanitizers", "build_dir", "build_type", "target",
               "static_link", "reconfigure", "extra_args", "env", "timeout_secs", "verbose")),
    tool("cmake_test", "Build a CMake project and run CTest. Returns failing tests and diagnostics.",
         props("cc_test", "workspace", "sanitizers", "build_dir", "build_type", "filter", "build",
               "static_link", "reconfigure", "extra_args", "env", "timeout_secs", "verbose")),
    tool("make_build", "Build a project that has a Makefile (mingw32-make).",
         props("cc_build", "workspace", "target", "extra_args", "env", "timeout_secs", "verbose")),
]

# --- Run / debug ----------------------------------------------------------
run = copy.deepcopy(cur["run_program"])
run["name"] = "run_exe"
dbg = copy.deepcopy(cur["debug_run"])
dbg["name"] = "lldb_run"
dbg["description"] = "Run a program under LLDB to debug a crash or hit breakpoints. " + dbg["description"]
out += [run, dbg]

# --- LSP ------------------------------------------------------------------
sym = cur["lsp_symbols"]["inputSchema"]["properties"]
out += [
    tool("lsp_file_symbols", "List the symbols (functions, types, constants) defined in one source file.",
         {"file": sym["file"], "language": sym["language"]}, ["file"]),
    tool("lsp_find_symbol",
         "Find a symbol by name across the workspace. Exact matches first; set fuzzy=true for partial matches.",
         {"query": sym["query"], "workspace": sym["workspace"], "language": sym["language"],
          "include_external": sym["include_external"],
          "fuzzy": {"type": "boolean", "description": "Include partial matches (false)."}}, ["query"]),
]
lsp_desc = {
    "lsp_diagnostics": None,
    "lsp_hover": None,
    "lsp_definition": "Jump to where a symbol is defined, with source snippets.",
    "lsp_implementation": "Find implementations of a trait/interface/virtual method.",
    "lsp_type_definition": "Jump to the definition of the TYPE of a value or variable.",
    "lsp_references": "Find every place a symbol is used (not only calls).",
    "lsp_call_hierarchy": "Find which functions call a function (incoming) or which it calls (outgoing).",
    "lsp_rename": None,
    "lsp_code_actions": None,
}
for name, d in lsp_desc.items():
    t = copy.deepcopy(cur[name])
    if d:
        t["description"] = d
    out.append(t)

# --- Environment and guides ----------------------------------------------
env = copy.deepcopy(cur["anvil_doctor"])
env["name"] = "env_check"
env["description"] = "Check that the toolchains, Windows settings and PATH are healthy. " \
                     "Use smoke_test=true to compile and run test programs."
gl = copy.deepcopy(cur["skill_list"])
gl["name"] = "guide_list"
gr = copy.deepcopy(cur["skill_read"])
gr["name"] = "guide_read"
out += [env, gl, gr]

# Fix stale cross references in descriptions.
text = json.dumps(out)
text = text.replace("Same as cc_build", "Same as cmake_build")
out = json.loads(text)

json.dump(out, open("tools_proposed.json", "w"), indent=2)
names = [t["name"] for t in out]
assert len(names) == len(set(names)), "duplicate names"
print(len(names), "tools:", ", ".join(names))
