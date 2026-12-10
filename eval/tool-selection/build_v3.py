"""Build tools_v3.json from tools_v2.json (run build_v2.py first).

Changes from v2:
  * cc_lint / cc_format: `mode` is required and its description says what each value does.
  * cc_lint description mentions bugs and bad practices.
  * lsp_diagnostics and lsp_code_actions point at each other.
Prompts expectations for v3 are identical to v2 (same tool names).
"""
import copy
import json

tools = {t["name"]: t for t in json.load(open("tools_v2.json"))}
order = list(tools)

MODE = {"type": "string", "enum": ["check", "fix"],
        "description": "check = only report; fix = rewrite the files."}

lint = tools["cc_lint"]
lint["description"] = ("Find likely bugs, bad practices and modernization issues in C/C++ files with "
                       "clang-tidy; mode=fix applies its fixes. Uses default checks without .clang-tidy "
                       "and auto-finds compile_commands.json.")
lint["inputSchema"]["properties"]["mode"] = copy.deepcopy(MODE)
lint["inputSchema"]["required"] = ["mode"]

fmt = tools["cc_format"]
fmt["description"] = ("Fix or check C/C++ code formatting (indentation, spacing, line breaks) with "
                      "clang-format. Use mode=fix to reformat the files.")
fmt["inputSchema"]["properties"]["mode"] = copy.deepcopy(MODE)
fmt["inputSchema"]["required"] = ["mode"]

tools["lsp_diagnostics"]["description"] = (
    "Show current compiler errors/warnings for Rust/C/C++ files from the language server, without "
    "building. To get an automatic fix for one of them, use lsp_code_actions. To build, use "
    "rust_cargo/cc_build. Call again if `complete: false`.")
tools["lsp_code_actions"]["description"] = (
    "Get the automatic quick fixes/refactorings offered for an error, warning or code at 1-based "
    "(line, col or symbol) / range, and apply one with `apply` (index) or `title`.")

out = [tools[n] for n in order]
json.dump(out, open("tools_v3.json", "w"), indent=2)
print(len(out), "tools")
