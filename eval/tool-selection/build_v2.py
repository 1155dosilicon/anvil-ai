"""Build tools_v2.json: the current tool set plus targeted fixes.

Changes from tools_current.json:
  * skill_list/skill_read -> guide_list/guide_read; guide_read.name gets an enum.
  * cc_lint_format -> cc_lint (clang-tidy) + cc_format (clang-format).
  * Descriptions say when to use the tool instead of its neighbour:
    lsp_diagnostics, lsp_hover, lsp_type_definition, run_program, debug_run.
Everything else (rust_cargo action enum, cc_build, cc_test...) is unchanged.
"""
import copy
import json

GUIDES = ["anvil-toolkit", "rust-systems", "c-modern", "cpp-modern", "cmake-ninja-debug"]

cur = json.load(open("tools_current.json"))
out = []
for t in cur:
    t = copy.deepcopy(t)
    n = t["name"]
    p = t["inputSchema"].get("properties", {})
    if n == "skill_list":
        t["name"] = "guide_list"
        t["description"] = "List the built-in Anvil coding guides (" + ", ".join(GUIDES) + ")."
    elif n == "skill_read":
        t["name"] = "guide_read"
        t["description"] = ("Read a built-in Anvil coding guide: anvil-toolkit (setup/MCP workflow), "
                            "rust-systems (Rust), c-modern (C), cpp-modern (C++), "
                            "cmake-ninja-debug (CMake, Ninja, LLDB).")
        p["name"] = {"type": "string", "enum": GUIDES, "description": "Guide name."}
    elif n == "lsp_diagnostics":
        t["description"] = ("Show current compiler errors/warnings for Rust/C/C++ files from the language "
                            "server, without building. Use rust_cargo/cc_build to actually build. "
                            "Call again if `complete: false`.")
    elif n == "lsp_hover":
        t["description"] = ("Show the type, signature and docs of the symbol at 1-based (line, col or symbol). "
                            "Use this to learn what type something has. Set `expand_macro: true` on a Rust "
                            "macro/derive to expand it.")
    elif n == "lsp_type_definition":
        t["description"] = ("Jump to the source where the type of a variable/expression is defined, at 1-based "
                            "(line, col or symbol). To just see the type, use lsp_hover.")
    elif n == "run_program":
        t["description"] = ("Run a built .exe normally and return exit_code and stdout/stderr (plus sanitizer "
                            "summary and crash decode). To find where a crash happens or stop at "
                            "breakpoints, use debug_run.")
    elif n == "debug_run":
        t["description"] = ("Debug an .exe under LLDB: find where it crashes or stop at breakpoints. Returns "
                            "stop_reason, backtrace and frame-0 variables. Supports stdin/env/breakpoints.")
    elif n == "cc_lint_format":
        base = {k: v for k, v in p.items() if k != "tool"}
        lint = {"name": "cc_lint",
                "description": ("Lint C/C++ files with clang-tidy (mode=fix applies fixes). Uses default checks "
                                "without .clang-tidy and auto-finds compile_commands.json."),
                "inputSchema": {"type": "object", "properties": copy.deepcopy(base)}}
        fmt_props = {k: v for k, v in copy.deepcopy(base).items() if k != "build_dir"}
        fmt = {"name": "cc_format",
               "description": "Check C/C++ formatting with clang-format, or reformat files with mode=fix.",
               "inputSchema": {"type": "object", "properties": fmt_props}}
        out += [lint, fmt]
        continue
    out.append(t)

json.dump(out, open("tools_v2.json", "w"), indent=2)
names = [t["name"] for t in out]
assert len(names) == len(set(names))
print(len(names), "tools:", ", ".join(names))
