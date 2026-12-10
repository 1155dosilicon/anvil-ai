"""Rewrite prompts.jsonl: add the `v2` expectation to the original 35 prompts
and append vague prompts that avoid naming the tool.

An expectation is {"name", "args"} or a list of acceptable alternatives.
Each row also has "kind": "explicit" (original) or "vague".
"""
import json

rows = [json.loads(l) for l in open("prompts.jsonl", encoding="utf-8") if l.strip()]
rows = [r for r in rows if r.get("kind", "explicit") == "explicit"]


def v2_from_old(old):
    n, a = old["name"], dict(old["args"])
    if n == "skill_list":
        return {"name": "guide_list", "args": a}
    if n == "skill_read":
        return {"name": "guide_read", "args": a}
    if n == "cc_lint_format":
        tool = a.pop("tool")
        return {"name": "cc_lint" if tool == "clang-tidy" else "cc_format", "args": a}
    return {"name": n, "args": a}


for r in rows:
    r["kind"] = "explicit"
    r["v2"] = v2_from_old(r["old"])


def e(tool_name, **args):
    return {"name": tool_name, "args": args}


R = "rust_cargo"
# (prompt, old, new(29-tool set), v2) ; each may be a list of alternatives
vague = [
    ("This is a Rust project. Make sure nothing is broken before I commit.",
     [e(R, action="test"), e(R, action="check")], [e("rust_test"), e("rust_check")],
     [e(R, action="test"), e(R, action="check")]),
    ("The program build/app.exe segfaults somewhere. Find the line that crashes.",
     e("debug_run"), e("lldb_run"), e("debug_run")),
    ("Clean up the indentation and spacing in src/net.cpp.",
     e("cc_lint_format", tool="clang-format", mode="fix"), e("clang_format", mode="fix"),
     e("cc_format", mode="fix")),
    ("Look for likely bugs and bad practices in src/parser.c.",
     e("cc_lint_format", tool="clang-tidy"), e("clang_lint"), e("cc_lint")),
    ("Who uses the function `load_config` (src/config.rs line 10)?",
     [e("lsp_references"), e("lsp_call_hierarchy")], [e("lsp_references"), e("lsp_call_hierarchy")],
     [e("lsp_references"), e("lsp_call_hierarchy")]),
    ("There is a struct called `Frame` somewhere in the workspace. Where?",
     e("lsp_symbols", query="Frame"), e("lsp_find_symbol", query="Frame"), e("lsp_symbols", query="Frame")),
    ("I want to see what build/echo.exe prints when I feed it 'hello' as input.",
     e("run_program"), e("run_exe"), e("run_program")),
    ("Is this machine set up correctly to compile C++?",
     e("anvil_doctor"), e("env_check"), e("anvil_doctor")),
    ("Is there documentation on how to write C with this toolchain? Show it.",
     [e("skill_read", name="c-modern"), e("skill_list")], [e("guide_read", name="c-modern"), e("guide_list")],
     e("guide_read", name="c-modern")),
    ("Make the Rust code follow the standard style.",
     e(R, action="fmt"), e("rust_fmt", write=True), e(R, action="fmt")),
    ("The CMake project's unit tests are failing, show me which ones.",
     e("cc_test"), e("cmake_test"), e("cc_test")),
    ("Can I use a JSON parsing crate offline here?",
     e(R, action="cached_crates"), e("rust_crates"), e(R, action="cached_crates")),
    ("src/shape.rs line 5 declares a trait method `area`. Which structs provide it?",
     e("lsp_implementation"), e("lsp_implementation"), e("lsp_implementation")),
    ("Change the name of `parse` to `parse_input` across the codebase (src/lib.rs line 20).",
     e("lsp_rename"), e("lsp_rename"), e("lsp_rename")),
    ("Is there an automatic fix for the warning on src/a.rs line 9?",
     e("lsp_code_actions"), e("lsp_code_actions"), e("lsp_code_actions")),
    ("Produce the executable for this Rust project.",
     e(R, action="build"), e("rust_build"), e(R, action="build")),
]
for p, o, n, v in vague:
    rows.append({"prompt": p, "kind": "vague", "old": o, "new": n, "v2": v})

with open("prompts.jsonl", "w", encoding="utf-8") as f:
    for r in rows:
        f.write(json.dumps(r) + "\n")
print(len(rows), "prompts:", sum(r["kind"] == "vague" for r in rows), "vague")
