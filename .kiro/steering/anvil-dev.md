---
inclusion: always
---

# Anvil: guia para agentes que alteram este repositório

Fatos estáveis sobre o projeto. Estado que muda (branch atual, versão, tags) confira com `git`.

## O que é

`anvil.exe` é um binário Rust multicall, só para Windows x86_64 (`anvil-core` tem `compile_error!` fora disso). Ele instala toolchains offline a partir de um pendrive, cria shims em `ANVIL_HOME\bin`, configura agentes de IA e serve um MCP (`anvil mcp`) com ponte LSP.

Não confunda:
- `templates/AGENTS.md` vai para a raiz do **pendrive do usuário final**. Não é guia de desenvolvimento deste repositório.
- `AGENTS.md` (Codex e outros) e `CLAUDE.md` (Claude Code) na raiz só apontam para este arquivo. Atualize as regras aqui, não neles.
- `skills/*.md` são embutidos no binário (`include_str!` em `crates/anvil-agents/src/skills.rs`). O MCP os expõe como tools `guide_list`/`guide_read`, prompts e resources (`anvil://skills/<nome>`). Editar um skill muda o binário. O CLI e as configs de agentes chamam de "skill"; as tools MCP chamam de "guide" desde a 0.6.0.
- `eval/tool-selection/` é um eval em Python para escolher nomes e descrições de tools. Não roda no CI. `tools_final.json` é o snapshot da 0.6.0 usado nos resultados: só regenere ao rodar um eval novo.

## Mapa do código

| Crate | Responsabilidade | Arquivos principais |
| :--- | :--- | :--- |
| `anvil-core` | Layout de instalação (`InstallLayout`, `ANVIL_HOME`), `manifest.json`/`state.json`, extração `.tar.zst` com SHA-256, `EnvMode` (sandbox) | `paths.rs`, `archive.rs`, `envmode.rs` |
| `anvil-env` | Shims multicall, PATH do usuário (`HKCU\Environment`), `anvil env`, doctor e smoke tests, checagens do Windows | `dispatch.rs`, `shim.rs`, `userenv.rs`, `doctor.rs`, `wincheck.rs` |
| `anvil-agents` | Adaptadores por agente (detecção, setup com backup, remoção), edição de configs JSON/TOML, skills, templates do USB | `agents.rs`, `config.rs`, `skills.rs`, `templates.rs` |
| `anvil-lsp` | Cliente LSP para rust-analyzer e clangd, pool, edições em UTF-16 | `client.rs`, `pool.rs`, `edit.rs` |
| `anvil-mcp` | Servidor MCP stdio | `protocol.rs` (JSON-RPC, `INSTRUCTIONS`, concorrência, roots), `tools.rs` (schemas em `list_tools`, dispatch em `call_tool_with`, validação em `check_params`), `toolchain/` (roda cargo/clang/cmake/lldb: `mod.rs` tem `CallContext` e `resolve_tool`, `report.rs` monta a resposta, e há um arquivo por runner: `cargo.rs`, `cached_crates.rs`, `cc_build.rs` + `cmake.rs` + `cc_files.rs` + `make.rs`, `ctest.rs`, `program.rs`, `debug.rs`, `lint.rs`; `artifacts.rs` e `link.rs` são checagens pós-build), `diag.rs` (parse de diagnósticos), `filelock.rs` (quem trava um `.exe` de saída, via Restart Manager), `pe.rs` (DLLs/CRT) |
| `anvil-bundle` | Receita upstream, `init-usb`/`sync`/`verify`, repack, crates offline | `recipe.rs`, `usb.rs`, `repack.rs`, `crates.rs` |
| `anvil-cli` | Binário `anvil`; o dispatch multicall roda antes do clap | `main.rs`, `cli.rs`, `commands/*` |

## Convenções

- `rustfmt.toml`: `max_width = 120`. Clippy com `-D warnings`. Lints do workspace no `Cargo.toml` raiz.
- Idioma: código, comentários, CHANGELOG, skills e templates em inglês. README em português. As entradas do CHANGELOG até a 0.3.3 ficaram em português (histórico).
- Commits no estilo Conventional Commits com o crate como escopo: `fix(mcp): ...`, `feat(lsp,mcp): ...`, `docs(readme): ...`, `chore(release): bump version to X.Y.Z and update CHANGELOG`.
- Versão única em `[workspace.package]` no `Cargo.toml` raiz; todas as crates herdam.
- Respostas das tools MCP: JSON compacto com `ok` e `summary`. Erros saem por `ToolCallOutcome::err` (`ok: false`, `summary` igual a `error`). Linhas e colunas são 1-based. Campos verbosos só com `verbose: true`.
- Parâmetros fora do `inputSchema` são recusados por `check_params`. Para aceitar um parâmetro novo, declare-o no schema.
- Testes nunca tocam o registro nem o `%USERPROFILE%` real: usam `ANVIL_ENV_SANDBOX` (`EnvMode::Sandbox`).

## Validação (mesmos passos do CI)

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
$env:RUSTDOCFLAGS='-D warnings'; cargo doc --workspace --no-deps; Remove-Item Env:RUSTDOCFLAGS   # links do rustdoc
```

- Rode `cargo fmt` depois de editar Rust. O CI começa por `fmt --check`.
- Os testes `real_*` de `crates/anvil-mcp/tests/server.rs` usam os toolchains em `ANVIL_HOME` (ou `%LOCALAPPDATA%\anvil`, a mesma regra do `anvil install`) e são pulados quando eles não existem (o mesmo vale para os `real_*` de `crates/anvil-lsp/tests/bridge.rs` e para `cc_build_supports_makefile_via_mingw32_make`). Para exigir que rodem, defina `ANVIL_REQUIRE_REAL=1`: aí o teste falha em vez de pular. Exemplo: `$env:ANVIL_REQUIRE_REAL='1'; cargo test -p anvil-mcp --test server real_; Remove-Item Env:ANVIL_REQUIRE_REAL`.
- Não deixe `RUSTDOCFLAGS` nem `RUSTFLAGS` definidos no shell antes de `cargo test`. Os testes de `rust_cargo` herdam essas variáveis e falham (por exemplo, `RUSTDOCFLAGS=-D warnings` derruba o teste de `cargo doc`). Use `$env:RUSTDOCFLAGS='-D warnings'; cargo doc ...; Remove-Item Env:RUSTDOCFLAGS`.
- Não exporte `CARGO_TARGET_DIR`: o rust-analyzer dos testes herda e fica esperando o lock do `cargo test`. Use `--target-dir`.

## Como agentes devem trabalhar (contexto e escopo)

O repositório inteiro tem ~462 mil tokens (medição de dez/2026 com `o200k_base`, sem `.git` e `target/`); só `crates/` são ~363 mil. Não cabe em uma janela de contexto: não varra o repo nem leia arquivos inteiros "para entender". Localize com `git grep -n`/glob, leia só o trecho relevante e declare o escopo antes de editar.

Ordem de grandeza por crate:

| Crate | Tokens aprox. | Observação |
| :--- | ---: | :--- |
| `anvil-mcp` | 120k | grande demais inteira: ataque por arquivo (`tools.rs` 24k, `tests/server.rs` 19k, `diag.rs` 18k) |
| `anvil-lsp` | 62k | ok em uma sessão; `client.rs` sozinho tem 20k |
| `anvil-env` | 57k | ok em uma sessão |
| `anvil-cli` | 37k | quase tudo em `commands/*` |
| `anvil-agents` | 34k | ok |
| `anvil-bundle` | 27k | ok |
| `anvil-core` | 25k | ok |
| `eval/` | 56k | só quando a tarefa for o eval; nunca como contexto de código |

Fluxo para cada tarefa:

1. **Localizar**: `git grep -n`/glob; devolver `arquivo:linha` e um resumo curto. Não ler arquivos inteiros ainda.
2. **Planejar**: ler só os símbolos relevantes e listar arquivos, funções e testes que serão tocados (máx. 10 linhas). Não editar antes do plano ser aprovado.
3. **Implementar**: uma crate por sessão. Se a mudança atravessa crates, acerte a interface antes e trate cada crate como sessão separada.
4. **Validar**: escopado primeiro (`cargo fmt`, `cargo clippy -p <crate> --all-targets -- -D warnings`, `cargo test -p <crate>`); `--workspace` completo só no fim.
5. **Revisar**: `git diff --stat` + diff; commit Conventional Commits com o escopo da crate.

Template de pedido:

```text
Repo: E:\anvil-ai (workspace Rust). Leia .kiro/steering/anvil-dev.md.
Tarefa: <comportamento esperado e o que não pode mudar>
Escopo: <crate/arquivos>. Não leia outras crates, eval/ ou Cargo.lock; se precisar, pare e pergunte.
1. Localize com git grep/glob (arquivo:linha). Não edite.
2. Plano curto (arquivos, funções, testes). Aguarde OK.
3. Implemente. Edition 2021, max_width=120, código/comentários em inglês.
4. cargo fmt; cargo clippy -p <crate> --all-targets -- -D warnings; cargo test -p <crate>
5. git diff --stat + resumo. Não altere CHANGELOG nem versão.
```

Regras:

- Sessão nova por tarefa: contexto acumulado de outra tarefa é o maior ladrão de janela.
- Exploração ampla ("onde X é tratado?") vai para um subagente; ele devolve só o resumo.
- Tarefas independentes em paralelo: uma worktree por tarefa, nunca dois agentes no mesmo arquivo.
- Não use `CHANGELOG.md`, `Cargo.lock`, `eval/*.json` ou `target/` como contexto de código.
- Não peça "revise tudo" nem "refatore o projeto": sem escopo, a resposta vira varredura cara e genérica.

## Checklist: adicionar, renomear ou remover uma tool MCP

1. `crates/anvil-mcp/src/tools.rs`: schema em `list_tools`, braço em `call_tool_with` e, se for só leitura, `is_concurrent_read_only`.
2. Contagem de tools: atualize `TOOL_COUNT` em `tools.rs`. Os testes de `tools.rs`, `crates/anvil-mcp/tests/server.rs` e `crates/anvil-cli/tests/mcp_and_bundle.rs` comparam com ela. O limite de bytes do `tools/list` fica em `tools.rs` (procure `tools/list grew too large`).
3. `INSTRUCTIONS` em `crates/anvil-mcp/src/protocol.rs`.
4. Docs: a tabela de tools e a frase "expõe N tools" no `README.md`, a lista de tools em `templates/AGENTS.md` e os skills que citam a tool. Antes de terminar, `git grep` o nome antigo.
5. `CHANGELOG.md`. Nome removido é breaking: o projeto não mantém aliases.

## Checklist: adicionar ou remover um skill

1. `skills/<nome>.md` e a entrada em `SOURCES` em `crates/anvil-agents/src/skills.rs`.
2. `GUIDE_READ_DESC` em `crates/anvil-mcp/src/tools.rs`: um teste exige um tópico `<nome> (...)` por skill.
3. Os testes contam skills com `anvil_agents::skills::embedded().len()`, então não há número para atualizar no código. Só o README tem a contagem escrita ("5 skills canônicas", "Lista os 5 guias").

## Release

1. Suba a versão em `[workspace.package]` e rode `cargo build` para atualizar o `Cargo.lock`.
2. Escreva a seção `## X.Y.Z` no topo do `CHANGELOG.md`: uma linha de resumo e depois bullets. Se houver `## Unreleased`, renomeie-a para `## X.Y.Z`. O CI copia essa seção para as notas do release no GitHub; o regex dele só acha `## X.Y.Z` e, sem ela, publica o release sem notas e sem erro.
3. Commit `chore(release): bump version to X.Y.Z and update CHANGELOG` e tag anotada `vX.Y.Z` com a mensagem `Release vX.Y.Z`. O CI recusa a tag se ela não bater com a versão do `Cargo.toml`.
4. Push, merge na `main` e tags só com autorização do usuário.

## Ambiente (Windows + PowerShell)

- No PowerShell, `\"` não escapa aspas. Use aspas simples ou `""`.
- O aviso do Git "LF will be replaced by CRLF" é esperado (`core.autocrlf=true`, sem `.gitattributes`) e não indica mudança.
- Arquivos em UTF-8 sem BOM. `Get-Content` sem `-Encoding UTF8` mostra acentos quebrados, mas isso é só na exibição. Ao gravar pelo PowerShell, use `[IO.File]::WriteAllBytes` com `New-Object Text.UTF8Encoding($false)`.
- `anvil`, `cargo` e `clang++` no PATH vêm de `%LOCALAPPDATA%\anvil\bin`. O MCP `anvil` (`rust_cargo`, `cc_build`, `lsp_*`) também está disponível nesta máquina.
