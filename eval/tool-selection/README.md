# Tool-selection eval

Measures whether a model picks the right Anvil MCP tool (and the arguments that
change its behaviour, like `rust_cargo.action` or `cc_format.mode`) for a
one-line request. It was used to choose the 0.6.0 tool names and descriptions
and can be re-run whenever `tools/list` changes.

## Files

| File | What it is |
| :--- | :--- |
| `export_tools.py` | Dumps `tools/list` from a running `anvil mcp` (`python export_tools.py anvil --out tools_live.json`). |
| `tools_final.json` | Reference 0.6.0 snapshot (20 tools) matching the baseline results below. |
| `prompts.jsonl` | 51 prompts (35 explicit, 16 vague) with `expected` tool + discriminating arguments (may be a list of accepted alternatives). |
| `run_eval.py` | Runs the prompts against any OpenAI-compatible `/chat/completions` endpoint (`tool_choice: required`, temperature 0) or reports token sizes with `--tokens`. |

## Run

```powershell
# Export tools/list from a freshly built or installed anvil.exe
python eval/tool-selection/export_tools.py anvil --out eval/tool-selection/tools_live.json

# Compare token counts offline (no model needed)
python eval/tool-selection/run_eval.py --tokens --tools tools_final.json --tools live=tools_live.json

# Run against an OpenAI-compatible model endpoint
$env:MY_KEY = "<key>"
python eval/tool-selection/run_eval.py --base-url <url>/v1 --model <model> --api-key-env MY_KEY `
    --tools tools_final.json --tools live=tools_live.json --repeat 3 --json-out summary.json
```

A hit needs the expected tool name and every expected argument: enum/action/mode/name
strings match case-insensitively **exactly** (so `fmt` never matches `fmt_check`),
while `file` and `query` match as case-insensitive substrings with path separators
normalized. Transient errors (network, HTTP 429/5xx) are retried once after 1 s and
then count as misses (`errors=` in the summary).

## Baseline results (0.6.0, 6 models, 51 prompts x 3 runs = 918 calls per set)

| Set | Tools | ~Tokens | Correct |
| :--- | ---: | ---: | ---: |
| 0.5.4 (19 tools) | 19 | 3,770 | 845 (92.0%) |
| 29-tool split (rejected) | 29 | 5,120 | 194/210 (92.4%); 0.5.4 got 199/210 (94.8%) in the same 35-prompt x 1 round |
| v2 | 20 | 4,010 | 876 (95.4%) |
| v3 | 20 | 4,090 | 905 (98.6%) |
| `tools_final.json` (0.6.0) | 20 | 4,050 | 896 (97.6%) |

Models: qwen3.6-flash, qwen3.8-flash, qwen3.7-plus, qwen3.8-max,
deepseek-v4.1-flash, glm-5.2. Run-to-run variation is about 1 point, so v3
and `tools_final.json` are equivalent.

Limits: one-shot selection only (no multi-step agent loop), English prompts,
token counts are chars/4 unless `tiktoken` is installed, and the
"automatic fix" prompt (`lsp_code_actions`) is arguably also served by
`lsp_diagnostics` first.
