"""Export `tools/list` from a running `anvil mcp` server to JSON.

Usage: python export_tools.py [anvil.exe] > tools_current.json
"""
import json
import subprocess
import sys

exe = sys.argv[1] if len(sys.argv) > 1 else "anvil"
msgs = [
    {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2024-11-05", "capabilities": {},
        "clientInfo": {"name": "eval-export", "version": "0"}}},
    {"jsonrpc": "2.0", "method": "notifications/initialized"},
    {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
]
p = subprocess.run([exe, "mcp"], input="\n".join(json.dumps(m) for m in msgs) + "\n",
                   capture_output=True, text=True, timeout=60)
for line in p.stdout.splitlines():
    try:
        r = json.loads(line)
    except ValueError:
        continue
    if r.get("id") == 2:
        json.dump(r["result"]["tools"], sys.stdout, indent=2)
        sys.exit(0)
sys.exit("no tools/list response; stderr: " + p.stderr[:500])
