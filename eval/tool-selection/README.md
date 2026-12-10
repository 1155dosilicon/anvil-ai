# Tool-selection eval

Measures whether a model picks the right Anvil MCP tool (and the arguments that
change its behaviour, like `rust_cargo.action` or `cc_format.mode`) for a
one-line request. It was used to choose the 0.6.0 tool names and descriptions.

## Files

| File | What it is |
| :--- | :--- |
| `export_tools.py` | Dumps `tools/list` from a running `anvil mcp` (`python export_tools.py <anvil.exe> > tools_x.json`). |
| `tools_current.json` | 0.5.4 tool set (19 tools). |
| `tools_proposed.json` | Rejected 29-tool split (`rust_check`, `clang_build`, ...), built by `build_proposed.py`. |
| `tools_v2.json`, `tools_v3.json` | Targeted fixes on top of 0.5.4, built by `build_v2.py` / `build_v3.py`. |
| `tools_final.json` | Exported from the 0.6.0 build. |
| `prompts.jsonl` | 51 prompts (35 explicit, 16 vague) with the expected call per tool set, built by `build_prompts.py`. Keys: `old` = current, `new` = proposed, `v2` = v2/v3/final. An expectation may be a list of accepted alternatives. |
| `run_eval.py` | Runs the prompts against any OpenAI-compatible `/chat/completions` endpoint (`tool_choice: required`, temperature 0). |
| `results/` | Raw output per round and model. `v1_*` used the first 35 prompts with one run. |

## Run

```powershell
python run_eval.py --tokens   # prompt size only, no model needed
$env:MY_KEY = "<key>"
python run_eval.py --base-url <url>/v1 --model <model> --api-key-env MY_KEY `
    --sets current,final --repeat 3 --json-out results/<round>_<model>.json
```

A hit needs the expected tool name and every expected argument (strings match
case-insensitively as substrings). Network errors are retried once and then
count as misses (`errors=` in the summary).

## Results (6 models, 51 prompts x 3 runs = 918 calls per set)

| Set | Tools | ~Tokens | Correct |
| :--- | ---: | ---: | ---: |
| current (0.5.4) | 19 | 3,770 | 845 (92.0%) |
| proposed (29-tool split) | 29 | 5,120 | 194/210 (92.4%); current got 199/210 (94.8%) in the same round of 35 prompts x 1 run |
| v2 | 20 | 4,010 | 876 (95.4%) |
| v3 | 20 | 4,090 | 905 (98.6%) |
| final (0.6.0 build) | 20 | 4,050 | 896 (97.6%) |

Models: qwen3.6-flash, qwen3.8-flash, qwen3.7-plus, qwen3.8-max,
deepseek-v4.1-flash, glm-5.2. Run-to-run variation is about 1 point, so v3
and final are equivalent.

Limits: one-shot selection only (no multi-step agent loop), English prompts,
token counts are chars/4 unless `tiktoken` is installed, and the
"automatic fix" prompt (`lsp_code_actions`) is arguably also served by
`lsp_diagnostics` first.
