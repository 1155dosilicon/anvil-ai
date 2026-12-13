# Anvil: guia para agentes que alteram este repositório

Fatos estáveis e invariantes do projeto. Estado que muda (branch atual, versão, tags) confira com `git`.

## O que é

`anvil.exe` é um binário Rust multicall, só para Windows x86_64 (`anvil-core` tem `compile_error!` fora disso). Ele instala toolchains offline a partir de um pendrive, cria shims em `ANVIL_HOME\bin`, configura agentes de IA e serve um MCP (`anvil mcp`) com ponte LSP.

Não confunda:
- Este arquivo (`AGENTS.md` na raiz) é o guia de desenvolvimento deste repositório para qualquer agente de IA. `CLAUDE.md` apenas importa este arquivo (`@AGENTS.md`) — mantenha as regras só aqui.
- `templates/AGENTS.md` vai para a raiz do **pendrive do usuário final** (deve ficar abaixo de 60 linhas; há teste em `anvil-agents`). Não é guia de desenvolvimento deste repositório.
- `skills/*.md` são embutidos no binário (`include_str!` em `crates/anvil-agents/src/skills.rs`). O MCP os expõe como tools `guide_list`/`guide_read`, prompts e resources (`anvil://skills/<nome>`). Editar um skill muda o binário; mantenha-os enxutos (vão para o prompt dos agentes). O CLI e as configs de agentes chamam de "skill"; as tools MCP chamam de "guide" desde a 0.6.0.
- `eval/tool-selection/` é um eval em Python para escolher nomes e descrições de tools. Não roda no CI. `tools_final.json` é o snapshot da 0.6.0 usado nos resultados: só regenere ao rodar um eval novo.

## Mapa do código

| Crate | Responsabilidade | Arquivos principais |
| :--- | :--- | :--- |
| `anvil-core` | Layout de instalação (`InstallLayout`, `ANVIL_HOME`), `manifest.json`/`state.json`, nomes reservados do Windows, extração `.tar.zst` com SHA-256, decodificação BOM/UTF-16, `EnvMode` (sandbox) | `paths.rs`, `manifest.rs`, `state.rs`, `archive.rs`, `envmode.rs`, `text.rs` |
| `anvil-env` | Catálogo de shims (`MANAGED_TOOLS`), dispatch multicall, Job Objects, roteamento `rustup`, defaults em `clang.cfg`/`clang++.cfg`/`_mingw.h`, PATH do usuário (`HKCU\Environment`), `anvil env`, doctor + smoke tests, checagens do Windows | `tools.rs`, `dispatch.rs`, `shim.rs`, `process.rs`, `rustup.rs`, `toolchain_config.rs`, `userenv.rs`, `doctor.rs`, `wincheck.rs` |
| `anvil-agents` | Adaptadores por agente (detecção, setup com backup, remoção), caminhos/env overrides, edição de configs JSON/TOML, I/O atômico preservando CRLF/BOM, skills, templates do USB | `agents.rs`, `paths.rs`, `config.rs`, `fsutil.rs`, `skills.rs`, `templates.rs` |
| `anvil-lsp` | Cliente LSP (writer thread dedicada) para rust-analyzer e clangd, pool com eviction, lexer de símbolos C/C++/Rust, edições transacionais em UTF-16 com rollback | `client.rs`, `pool.rs`, `edit.rs`, `types.rs`, `uri.rs` |
| `anvil-mcp` | Servidor MCP stdio | `protocol.rs` (JSON-RPC, `INSTRUCTIONS`, concorrência, roots), `tools.rs` (schemas em `list_tools`, dispatch em `call_tool_with`, validação em `check_params`), `toolchain/` (`mod.rs` com `CallContext`/`resolve_tool`, `report.rs`, runners `cargo.rs`, `cached_crates.rs`, `cc_build.rs` + `cmake.rs` + `cc_files.rs` + `make.rs`, `ctest.rs`, `program.rs`, `debug.rs`, `lint.rs`; pós-build em `artifacts.rs` e `link.rs`), `diag.rs` (diagnósticos), `filelock.rs` (Restart Manager), `pe.rs` (DLLs/CRT) |
| `anvil-bundle` | Receita upstream com SHA-256 pinados, `init-usb`/`pack`/`sync`/`verify`, repack, crates offline | `recipe.rs`, `usb.rs`, `repack.rs`, `crates.rs` |
| `anvil-cli` | Binário `anvil` (manifesto Windows embutido em `build.rs`/`anvil.manifest`); dispatch multicall roda antes do clap | `main.rs`, `cli.rs`, `commands/*`, `build.rs`, `anvil.manifest` |

## Convenções e invariantes

- `rustfmt.toml`: `max_width = 120`. Clippy com `-D warnings`. Lints do workspace no `Cargo.toml` raiz (`unsafe_op_in_unsafe_fn = "deny"`, `dbg_macro = "warn"`).
- Idioma: código, comentários, `CHANGELOG.md`, `skills/*.md` e `templates/*` em inglês. `README.md` (e este `AGENTS.md`) em português. Entradas do CHANGELOG até a 0.3.3 ficaram em português (histórico).
- Commits no estilo Conventional Commits com a crate/área como escopo: `fix(mcp): ...`, `feat(lsp,mcp): ...`, `docs(readme): ...`, `chore(release): bump version to X.Y.Z and update CHANGELOG`.
- Versão única em `[workspace.package]` no `Cargo.toml` raiz; todas as crates herdam.
- **Alvos Windows (`gnu` vs `gnullvm`):** `cfg(target_env = "gnu")` é `true` para **ambos** (`gnu` e `gnullvm`). Para diferenciar o alvo legado `x86_64-pc-windows-gnu`, use `cfg(all(target_env = "gnu", not(target_abi = "llvm")))`.
- **MCP:** respostas são JSON compacto com `ok` e `summary`; erros saem por `ToolCallOutcome::err` (`ok: false`, `summary` igual a `error`); linhas/colunas são 1-based; campos verbosos só com `verbose: true`. Parâmetros fora do `inputSchema` e tipos/valores inválidos são recusados por `check_params` — declare qualquer parâmetro novo no schema. O `tools/list` tem limite `< 18_500` bytes (testado em `tools.rs`).
- **CLI & Agentes:** `--json` e `anvil env` emitem ASCII puro. Reescritas de configs de agentes preservam CRLF/LF e UTF-8 BOM, recusam arquivos fora de UTF-8 e **nunca** tocam em servidor `anvil` estrangeiro.
- **Testes isolados:** nunca tocam o Registry nem `%USERPROFILE%` real — usam `ANVIL_ENV_SANDBOX` (`EnvMode::Sandbox`).

## Validação (mesmos passos do CI)

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
$env:RUSTDOCFLAGS='-D warnings'; cargo doc --workspace --no-deps; Remove-Item Env:RUSTDOCFLAGS
```

- Rode `cargo fmt` depois de editar Rust. O CI começa por `fmt --check`.
- Os testes `real_*` (`anvil-mcp/tests/server.rs`, `anvil-lsp/tests/bridge.rs` e `cc_build_supports_makefile_via_mingw32_make`) usam os toolchains em `ANVIL_HOME` (ou `%LOCALAPPDATA%\anvil`) e são pulados quando ausentes. Com `ANVIL_REQUIRE_REAL=1`, falham em vez de pular.
- Não deixe `RUSTDOCFLAGS` nem `RUSTFLAGS` definidos no shell antes de `cargo test` (os testes de `rust_cargo` herdam essas variáveis e falham).
- Não exporte `CARGO_TARGET_DIR`: o `rust-analyzer` dos testes herda e trava esperando o lock do `cargo test`. Use `--target-dir`.

## Contexto e escopo

O repositório inteiro passa de ~470 mil tokens (sem `.git` e `target/`); só `crates/` soma ~387 mil. Não varra o repo nem leia arquivos grandes inteiros sem necessidade — localize com `git grep -n`/glob, leia só os trechos relevantes e mantenha cada alteração escopada.

Ordem de grandeza por crate (linhas / ~tokens):

| Crate | Tamanho aprox. | Arquivos maiores / observação |
| :--- | ---: | :--- |
| `anvil-mcp` | ~12,3k linhas (~126k tok) | `tools.rs` (~28k), `tests/server.rs` (~19k), `diag.rs` (~18k), `protocol.rs` (~11k) |
| `anvil-lsp` | ~7,5k linhas (~75k tok) | `client.rs` (~23k), `tests/bridge.rs` (~14k), `types.rs` (~12k), `pool.rs` (~11k) |
| `anvil-env` | ~5,8k linhas (~57k tok) | moderada |
| `anvil-cli` | ~4,1k linhas (~38k tok) | concentrada em `commands/*` |
| `anvil-agents` | ~3,9k linhas (~37k tok) | compacta |
| `anvil-bundle` | ~2,9k linhas (~28k tok) | compacta |
| `anvil-core` | ~2,9k linhas (~27k tok) | compacta |
| `eval/` | ~6,7k linhas (~54k tok) | só quando a tarefa for o eval; nunca como contexto de código |

Boas práticas para alterações:

1. **Localizar**: use `git grep -n`/glob para achar `arquivo:linha` antes de abrir arquivos grandes.
2. **Escopar**: trate uma crate/módulo por vez; se a mudança atravessar crates, alinhe a interface pública primeiro.
3. **Evitar ruído**: não carregue `CHANGELOG.md`, `Cargo.lock`, `eval/*.json` ou `target/` como contexto de código.
4. **Validar**: rode primeiro no escopo da crate (`cargo fmt`, `cargo clippy -p <crate> --all-targets -- -D warnings`, `cargo test -p <crate>`) e depois rode a suíte completa do `--workspace`.
5. **Revisar**: confira `git diff --stat` e o diff completo antes de finalizar.

## Checklists

### Adicionar, renomear ou remover uma tool MCP

1. `crates/anvil-mcp/src/tools.rs`: schema em `list_tools`, braço em `call_tool_with`, `is_concurrent_read_only` (se for só leitura) e `TOOL_COUNT` (testes em `tools.rs`, `anvil-mcp/tests/server.rs` e `anvil-cli/tests/mcp_and_bundle.rs` comparam com ele). Confira o teto `< 18_500` bytes em `tools.rs`.
2. `INSTRUCTIONS` em `crates/anvil-mcp/src/protocol.rs`.
3. Docs: tabela de tools e "expõe N tools" no `README.md`, lista em `templates/AGENTS.md` e skills que citam a tool. Rode `git grep` pelo nome antigo.
4. `CHANGELOG.md`. Nome removido é breaking: o projeto não mantém aliases.

### Adicionar ou remover um skill

1. `skills/<nome>.md` e entrada em `SOURCES` em `crates/anvil-agents/src/skills.rs`.
2. `GUIDE_READ_DESC` em `crates/anvil-mcp/src/tools.rs`: um teste exige um tópico `<nome> (...)` por skill.
3. Os testes usam `anvil_agents::skills::embedded().len()` (sem número fixo no código); atualize apenas a contagem escrita no `README.md` ("5 skills canônicas", "Lista os 5 guias").

### Adicionar ou alterar um adaptador de agente

1. `crates/anvil-agents/src/agents.rs` (`AgentId`, `AgentId::ALL`, `spec()`), `paths.rs` (caminhos e env overrides) e `config.rs` (se usar novo `JsonLayout` ou formato).
2. `crates/anvil-cli/src/cli.rs` (listas `--only` no help e `ConfigFormatArg` se adicionar formato em `print-config`).
3. Testes em `crates/anvil-agents/tests/agents.rs` e `crates/anvil-cli/tests/agents_flow.rs` (usando `EnvMode::Sandbox`).
4. Docs: tabela de agentes no `README.md`, `templates/AGENTS.md`, `templates/START_HERE.md` e `skills/anvil-toolkit.md`.

### Atualizar versões de toolchains upstream

1. `crates/anvil-bundle/src/recipe.rs`: atualizar versões e todos os SHA-256 pinados (`builtin_recipe_is_valid_and_every_download_is_pinned` falha se faltar hash).
2. Docs: badge e seção Escopo do `README.md`, mais `skills/cpp-modern.md` se mudar a major do LLVM/`libc++` (ex.: macro `_LIBCPP_KEEP_TRANSITIVE_INCLUDES_LLVM*`).

### Release

1. Suba a versão em `[workspace.package]` no `Cargo.toml` e rode `cargo build` para atualizar o `Cargo.lock`.
2. Escreva a seção `## X.Y.Z` no topo do `CHANGELOG.md`: uma linha de resumo e depois bullets (se houver `## Unreleased`, renomeie para `## X.Y.Z`). O CI extrai essa seção com regex para as notas do release no GitHub; sem ela, publica sem notas e sem erro.
3. Commit `chore(release): bump version to X.Y.Z and update CHANGELOG` e tag anotada `vX.Y.Z` com a mensagem `Release vX.Y.Z`. O CI recusa a tag se não bater com a versão do `Cargo.toml`.
4. Push, merge na `main` e tags só com autorização do usuário.

## Ambiente (Windows + PowerShell)

- No Windows PowerShell 5.1, `&&` e `||` não existem (use `;` e confira `$LASTEXITCODE`) e `\"` não escapa aspas (use aspas simples ou `""`).
- O aviso do Git "LF will be replaced by CRLF" é esperado (`core.autocrlf=true`, sem `.gitattributes`) e não indica mudança.
- Arquivos em UTF-8 sem BOM. `Get-Content` sem `-Encoding UTF8` mostra acentos quebrados apenas na exibição; ao gravar via PowerShell, use `[IO.File]::WriteAllBytes` com `New-Object Text.UTF8Encoding($false)`.
- Se o Anvil estiver instalado na máquina, `anvil`, `cargo` e `clang++` no `PATH` vêm de `%LOCALAPPDATA%\anvil\bin` (ou `$env:ANVIL_HOME\bin`), e o servidor MCP `anvil` (`rust_cargo`, `cc_build`, `lsp_*`) pode ser usado diretamente.
