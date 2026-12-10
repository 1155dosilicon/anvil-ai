"""Tool-selection eval for Anvil tool sets.

Offline (no model needed):
    python run_eval.py --tokens

Against any OpenAI-compatible endpoint:
    python run_eval.py --base-url URL --model NAME --api-key-env VAR [--sets current,v2] [--repeat 3]

Each prompt must make the model call one tool. A hit needs the right tool
name AND the discriminating arguments in prompts.jsonl. An expectation can be
a list of acceptable alternatives (used for ambiguous "vague" prompts).
Network errors are retried once; a second failure counts as a miss (ERROR).
"""
import argparse
import json
import os
import sys
import urllib.request
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor

SYSTEM = ("You are a coding agent on Windows. The user's project is already open. "
          "Call the single most appropriate tool for the request. Do not answer in text.")

SETS = {  # label -> (tools file, key in prompts.jsonl)
    "current": ("tools_current.json", "old"),
    "proposed": ("tools_proposed.json", "new"),
    "v2": ("tools_v2.json", "v2"),
    "v3": ("tools_v3.json", "v2"),  # same tool names as v2
    "final": ("tools_final.json", "v2"),  # exported from the 0.6.0 build
}


def load(path):
    return json.load(open(path, encoding="utf-8"))


def to_openai(tools):
    return [{"type": "function", "function": {
        "name": t["name"], "description": t["description"], "parameters": t["inputSchema"]}}
        for t in tools]


def count_tokens(text):
    try:
        import tiktoken
        return len(tiktoken.get_encoding("cl100k_base").encode(text)), "cl100k_base"
    except Exception:
        return len(text) // 4, "approx chars/4"


def report_tokens():
    print(f"{'set':10} {'tools':>5} {'chars':>7} {'tokens':>7}  method")
    for label, (path, _) in SETS.items():
        if not os.path.exists(path):
            continue
        tools = load(path)
        text = json.dumps(to_openai(tools), separators=(",", ":"))
        n, how = count_tokens(text)
        print(f"{label:10} {len(tools):5} {len(text):7} {n:7}  {how}")


def chat(a, key, tools, prompt):
    body = {"model": a.model, "temperature": 0, "tool_choice": "required",
            "messages": [{"role": "system", "content": SYSTEM},
                         {"role": "user", "content": prompt}],
            "tools": to_openai(tools)}
    req = urllib.request.Request(a.base_url.rstrip("/") + "/chat/completions",
                                 data=json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json",
                                          **({"Authorization": "Bearer " + key} if key else {})})
    with urllib.request.urlopen(req, timeout=a.timeout) as r:
        msg = json.load(r)["choices"][0]["message"]
    calls = msg.get("tool_calls") or []
    if not calls:
        return "NO_TOOL_CALL", {}
    fn = calls[0]["function"]
    try:
        args = json.loads(fn.get("arguments") or "{}")
    except ValueError:
        args = {}
    return fn["name"], args


def hit_one(expected, name, args):
    if name != expected["name"]:
        return False
    for k, v in expected["args"].items():
        got = args.get(k)
        if isinstance(v, str):
            if not isinstance(got, str) or v.lower() not in got.lower():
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


def ask(a, key, tools, prompt):
    err = None
    for _ in range(2):
        try:
            return chat(a, key, tools, prompt)
        except Exception as e:
            err = e
    return f"ERROR {type(err).__name__}", {}


def run_set(label, which, tools, rows, a, key):
    jobs = [(rep, i) for rep in range(a.repeat) for i in range(len(rows))]
    with ThreadPoolExecutor(a.workers) as ex:
        results = list(ex.map(lambda j: ask(a, key, tools, rows[j[1]]["prompt"]), jobs))
    by_kind = defaultdict(lambda: [0, 0])
    misses = defaultdict(list)
    errors = 0
    for (rep, i), (name, args) in zip(jobs, results):
        row = rows[i]
        ok = hit(row[which], name, args)
        by_kind[row["kind"]][0] += ok
        by_kind[row["kind"]][1] += 1
        if name.startswith("ERROR"):
            errors += 1
        if not ok:
            misses[i].append(f"{name} {json.dumps(args)[:70]}")
    tot_ok = sum(v[0] for v in by_kind.values())
    tot = sum(v[1] for v in by_kind.values())
    parts = "  ".join(f"{k} {v[0]}/{v[1]}" for k, v in sorted(by_kind.items()))
    print(f"\n{label}: {tot_ok}/{tot} ({100 * tot_ok / tot:.1f}%)  [{parts}]  errors={errors}")
    for i, ms in sorted(misses.items()):
        print(f"  MISS x{len(ms)} expected={exp_names(rows[i][which])}  ({rows[i]['kind']}) {rows[i]['prompt']}")
        for m in sorted(set(ms)):
            print(f"       got {m}")
    return {"ok": tot_ok, "total": tot, "errors": errors,
            "by_kind": {k: list(v) for k, v in by_kind.items()}}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tokens", action="store_true", help="only report prompt size")
    ap.add_argument("--base-url")
    ap.add_argument("--model")
    ap.add_argument("--api-key-env", default="")
    ap.add_argument("--prompts", default="prompts.jsonl")
    ap.add_argument("--sets", default="current,v2")
    ap.add_argument("--repeat", type=int, default=1)
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--timeout", type=int, default=120)
    ap.add_argument("--json-out", help="write summary JSON here")
    a = ap.parse_args()

    report_tokens()
    if a.tokens:
        return
    if not (a.base_url and a.model):
        sys.exit("\n--base-url and --model are required (or use --tokens)")
    key = os.environ.get(a.api_key_env, "") if a.api_key_env else ""
    rows = [json.loads(l) for l in open(a.prompts, encoding="utf-8") if l.strip()]
    print(f"\nmodel={a.model} prompts={len(rows)} repeat={a.repeat}")
    summary = {"model": a.model, "repeat": a.repeat}
    for label in a.sets.split(","):
        path, which = SETS[label]
        summary[label] = run_set(label, which, load(path), rows, a, key)
    if a.json_out:
        json.dump(summary, open(a.json_out, "w"), indent=2)


if __name__ == "__main__":
    main()
