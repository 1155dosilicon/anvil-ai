"""Export `tools/list` from a running `anvil mcp` server to JSON.

Usage:
    python export_tools.py [anvil.exe] [--out tools.json]
"""
import argparse
import json
import subprocess
import sys
from pathlib import Path


def main() -> None:
    ap = argparse.ArgumentParser(description="Export MCP tools/list from `anvil mcp`.")
    ap.add_argument("exe", nargs="?", default="anvil", help="Path to anvil executable (default: anvil).")
    ap.add_argument("--out", help="Write UTF-8 JSON to this file instead of stdout (avoids PowerShell UTF-16 `>`).")
    ap.add_argument("--timeout", type=int, default=60, help="Subprocess timeout in seconds (default: 60).")
    a = ap.parse_args()

    msgs = [
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "eval-export", "version": "0"},
            },
        },
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
    ]
    payload = "\n".join(json.dumps(m) for m in msgs) + "\n"
    try:
        p = subprocess.run(
            [a.exe, "mcp"],
            input=payload,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=a.timeout,
        )
    except FileNotFoundError:
        sys.exit(f"executable not found: {a.exe}")
    except subprocess.TimeoutExpired:
        sys.exit(f"`{a.exe} mcp` timed out after {a.timeout}s")

    tools = None
    for line in p.stdout.splitlines():
        try:
            r = json.loads(line)
        except ValueError:
            continue
        if isinstance(r, dict) and r.get("id") == 2 and isinstance(r.get("result"), dict):
            tools = r["result"].get("tools")
            break

    if not isinstance(tools, list):
        detail = (p.stderr or p.stdout).strip()[:500]
        sys.exit(f"no tools/list response (exit={p.returncode}): {detail}")

    rendered = json.dumps(tools, indent=2, ensure_ascii=False) + "\n"
    if a.out:
        out_path = Path(a.out)
        if out_path.parent != Path("."):
            out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(rendered, encoding="utf-8")
    else:
        if hasattr(sys.stdout, "reconfigure"):
            sys.stdout.reconfigure(encoding="utf-8")
        sys.stdout.write(rendered)


if __name__ == "__main__":
    main()
