"""Tool-selection eval for Anvil MCP tool sets.

Offline (token count only, no model needed):
    python run_eval.py --tokens
    python run_eval.py --tokens --tools tools_final.json --tools live=tools_live.json

Against any OpenAI-compatible endpoint:
    python run_eval.py --base-url URL --model NAME --api-key-env VAR [--tools FILE ...] [--repeat 3]

Each prompt must make the model call one tool. A hit needs the right tool
name AND every expected argument in prompts.jsonl (exact case-insensitive
match for enum/action/mode/name strings; substring match for `file` and
`query`, with path separators normalized). An expectation may be a list of
acceptable alternatives.
"""
import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_TOOLS = HERE / "tools_final.json"
DEFAULT_PROMPTS = HERE / "prompts.jsonl"

SYSTEM = (
    "You are a coding agent on Windows. The user's project is already open. "
    "Call the single most appropriate tool for the request. Do not answer in text."
)

# String arguments where substring matching is intentional (paths/queries);
# all other string arguments (action, mode, name, ...) require an exact match
# so e.g. `fmt` does not match `fmt_check` and `clippy` does not match `clippy_fix`.
SUBSTRING_ARGS = frozenset({"file", "query"})


def load_json(path: Path):
    with path.open(encoding="utf-8-sig") as f:
        return json.load(f)


def load_prompts(path: Path):
    rows = []
    with path.open(encoding="utf-8-sig") as f:
        for line in f:
            line = line.strip()
            if line:
                rows.append(json.loads(line))
    return rows


def to_openai(tools):
    return [
        {
            "type": "function",
            "function": {
                "name": t["name"],
                "description": t["description"],
                "parameters": t["inputSchema"],
            },
        }
        for t in tools
    ]


def count_tokens(text: str):
    try:
        import tiktoken

        return len(tiktoken.get_encoding("cl100k_base").encode(text)), "cl100k_base"
    except Exception:
        return len(text) // 4, "approx chars/4"


def resolve_tool_specs(raw_specs):
    specs = []
    for raw in raw_specs or [str(DEFAULT_TOOLS)]:
        for item in raw.split(","):
            item = item.strip()
            if not item:
                continue
            if "=" in item and not Path(item).exists():
                label, p = item.split("=", 1)
                path = Path(p.strip())
            else:
                path = Path(item)
                label = path.stem
            if not path.is_absolute() and not path.exists() and (HERE / path).exists():
                path = HERE / path
            if not path.is_file():
                sys.exit(f"tools file not found: {path}")
            specs.append((label.strip(), path))
    if not specs:
        sys.exit("no tools files specified")
    return specs


def report_tokens(specs):
    print(f"{'set':16} {'tools':>5} {'chars':>7} {'tokens':>7}  method")
    for label, path in specs:
        tools = load_json(path)
        text = json.dumps(to_openai(tools), separators=(",", ":"))
        n, how = count_tokens(text)
        print(f"{label:16} {len(tools):5} {len(text):7} {n:7}  {how}")


def chat(a, key, tools, prompt):
    body = {
        "model": a.model,
        "temperature": 0,
        "tool_choice": "required",
        "messages": [
            {"role": "system", "content": SYSTEM},
            {"role": "user", "content": prompt},
        ],
        "tools": to_openai(tools),
    }
    headers = {"Content-Type": "application/json"}
    if key:
        headers["Authorization"] = f"Bearer {key}"
    req = urllib.request.Request(
        a.base_url.rstrip("/") + "/chat/completions",
        data=json.dumps(body).encode("utf-8"),
        headers=headers,
    )
    with urllib.request.urlopen(req, timeout=a.timeout) as r:
        data = json.load(r)
    choices = data.get("choices") or []
    if not choices or not isinstance(choices[0], dict):
        raise ValueError("empty choices in response")
    msg = choices[0].get("message") or {}
    calls = msg.get("tool_calls") or []
    if not calls:
        return "NO_TOOL_CALL", {}
    fn = calls[0].get("function") or {}
    name = fn.get("name") or "NO_TOOL_CALL"
    raw_args = fn.get("arguments")
    if isinstance(raw_args, dict):
        args = raw_args
    elif isinstance(raw_args, str) and raw_args.strip():
        try:
            parsed = json.loads(raw_args)
            args = parsed if isinstance(parsed, dict) else {}
        except ValueError:
            args = {}
    else:
        args = {}
    return name, args


def norm_value(key: str, value: str) -> str:
    s = value.strip().lower()
    if key == "file":
        s = s.replace("\\", "/")
    return s


def hit_one(expected, name, args):
    if name != expected["name"]:
        return False
    if not isinstance(args, dict):
        return False
    for k, v in expected.get("args", {}).items():
        got = args.get(k)
        if isinstance(v, str):
            if not isinstance(got, str):
                return False
            ev, gv = norm_value(k, v), norm_value(k, got)
            if k in SUBSTRING_ARGS:
                if ev not in gv:
                    return False
            elif gv != ev:
                return False
        elif got != v:
            return False
    return True


def hit(expected, name, args):
    alts = expected if isinstance(expected, list) else [expected]
    return any(hit_one(x, name, args) for x in alts)


def exp_names(expected):
    alts = expected if isinstance(expected, list) else [expected]
    return "|".join(x["name"] for x in alts)


def row_expected(row):
    if "expected" in row:
        return row["expected"]
    if "v2" in row:
        return row["v2"]
    raise KeyError("prompt row missing `expected` (or `v2`)")


def is_transient(err: Exception) -> bool:
    if isinstance(err, urllib.error.HTTPError):
        return err.code == 429 or err.code >= 500
    return True


def format_error(err: Exception) -> str:
    if isinstance(err, urllib.error.HTTPError):
        return f"ERROR HTTPError({err.code})"
    return f"ERROR {type(err).__name__}"


def ask(a, key, tools, prompt):
    err = None
    for attempt in range(2):
        try:
            return chat(a, key, tools, prompt)
        except Exception as e:
            err = e
            if attempt == 0 and is_transient(e):
                time.sleep(1.0)
                continue
            break
    return format_error(err), {}


def run_set(label, tools, rows, a, key):
    jobs = [(rep, i) for rep in range(a.repeat) for i in range(len(rows))]
    with ThreadPoolExecutor(max_workers=a.workers) as ex:
        results = list(ex.map(lambda j: ask(a, key, tools, rows[j[1]]["prompt"]), jobs))
    by_kind = defaultdict(lambda: [0, 0])
    misses = defaultdict(list)
    errors = 0
    for (_, i), (name, args) in zip(jobs, results):
        row = rows[i]
        expected = row_expected(row)
        ok = hit(expected, name, args)
        kind = row.get("kind", "default")
        by_kind[kind][0] += int(ok)
        by_kind[kind][1] += 1
        if name.startswith("ERROR"):
            errors += 1
        if not ok:
            misses[i].append(f"{name} {json.dumps(args)[:70]}")
    tot_ok = sum(v[0] for v in by_kind.values())
    tot = sum(v[1] for v in by_kind.values())
    pct = (100.0 * tot_ok / tot) if tot else 0.0
    parts = "  ".join(f"{k} {v[0]}/{v[1]}" for k, v in sorted(by_kind.items()))
    print(f"\n{label}: {tot_ok}/{tot} ({pct:.1f}%)  [{parts}]  errors={errors}")
    for i, ms in sorted(misses.items()):
        expected = row_expected(rows[i])
        print(f"  MISS x{len(ms)} expected={exp_names(expected)}  ({rows[i].get('kind', 'default')}) {rows[i]['prompt']}")
        for m in sorted(set(ms)):
            print(f"       got {m}")
    return {
        "ok": tot_ok,
        "total": tot,
        "errors": errors,
        "by_kind": {k: list(v) for k, v in by_kind.items()},
    }


def main():
    ap = argparse.ArgumentParser(description="Evaluate LLM MCP tool selection for Anvil.")
    ap.add_argument("--tokens", action="store_true", help="Only report tools/list token size (offline).")
    ap.add_argument(
        "--tools",
        action="append",
        help="Tool JSON file(s) (`file.json` or `label=file.json`; repeatable; default: tools_final.json).",
    )
    ap.add_argument("--prompts", default=str(DEFAULT_PROMPTS), help="Prompts JSONL path (default: prompts.jsonl).")
    ap.add_argument("--base-url", help="OpenAI-compatible API base URL (ending in /v1).")
    ap.add_argument("--model", help="Model name.")
    ap.add_argument("--api-key-env", default="", help="Env var holding the API key.")
    ap.add_argument("--repeat", type=int, default=1, help="Repetitions per prompt (default: 1).")
    ap.add_argument("--workers", type=int, default=4, help="Concurrent requests (default: 4).")
    ap.add_argument("--timeout", type=int, default=120, help="HTTP timeout in seconds (default: 120).")
    ap.add_argument("--json-out", help="Write JSON summary to this path.")
    a = ap.parse_args()

    if a.repeat < 1 or a.workers < 1 or a.timeout < 1:
        sys.exit("--repeat, --workers and --timeout must be >= 1")

    specs = resolve_tool_specs(a.tools)
    report_tokens(specs)
    if a.tokens:
        return
    if not (a.base_url and a.model):
        sys.exit("\n--base-url and --model are required (or use --tokens)")

    prompts_path = Path(a.prompts)
    if not prompts_path.is_absolute() and not prompts_path.exists() and (HERE / prompts_path).exists():
        prompts_path = HERE / prompts_path
    if not prompts_path.is_file():
        sys.exit(f"prompts file not found: {prompts_path}")

    rows = load_prompts(prompts_path)
    if not rows:
        sys.exit(f"no prompts found in {prompts_path}")

    key = os.environ.get(a.api_key_env, "") if a.api_key_env else ""
    print(f"\nmodel={a.model} prompts={len(rows)} repeat={a.repeat}")
    summary = {"model": a.model, "repeat": a.repeat}
    for label, path in specs:
        summary[label] = run_set(label, load_json(path), rows, a, key)
    if a.json_out:
        out_path = Path(a.json_out)
        if out_path.parent != Path("."):
            out_path.parent.mkdir(parents=True, exist_ok=True)
        with out_path.open("w", encoding="utf-8") as f:
            json.dump(summary, f, indent=2)
            f.write("\n")


if __name__ == "__main__":
    main()
