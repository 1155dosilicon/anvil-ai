# Changelog

## 0.3.6

- **LSP: files saved with a UTF-8 BOM** (Notepad, PowerShell 5.1 `Set-Content -Encoding utf8`) no longer get a bogus `Syntax Error: expected an item` at 1:1 from rust-analyzer: documents are synced without the BOM, as editors do, and workspace edits (`lsp_rename`, `lsp_code_actions`) are applied relative to the text after it while keeping the BOM on disk. Found while verifying 0.3.5 end to end through the installed MCP server.

## 0.3.5

Security audit and hardening release.

- **Verified upstream downloads (`anvil bundle sync`):** every artifact of the built-in recipe is now pinned to the SHA-256 its upstream publishes (static.rust-lang.org `.sha256` files, CMake's `SHA-256.txt`, GitHub release asset digests for llvm-mingw and Ninja). Before, all of them had `sha256: None`, so a tampered or corrupted download was packed onto the drive (and later installed) unnoticed. A recipe artifact without `sha256` now prints a warning, and a test fails if a version bump leaves a built-in artifact unpinned.
- **Custom recipes (`--recipe`) are validated:** an artifact `filename` or `archive_name` such as `..\..\AppData\...\Startup\x.exe` could write a download outside the cache directory or the drive. Recipes are now rejected unless `id`, `filename` and `archive_name` are plain file names, `target_subdir` stays inside `ANVIL_HOME`, URLs are http(s), `sha256` values are 64 hex characters and crate names, versions, features and targets cannot inject TOML into the crate-fetch manifests.
- **Bounded process output:** stdout/stderr of builds, tests and `run_program` were buffered without limit, so a program printing in a loop until its timeout could exhaust the MCP server's memory. Each stream now keeps its first and last 16 MiB (the middle is replaced by an `...[anvil: N bytes of output omitted]...` marker); progress ticks read only the tail instead of copying the whole buffer every 2 s.
- **LSP bridge hardening:** messages larger than 256 MiB are skipped (framing kept) instead of being allocated up front, which aborted the process on a bogus `Content-Length`; workspace-edit `delete` operations honour `options.recursive` (a non-recursive delete of a non-empty directory is refused before any file is touched, and links are removed without following them); past-the-end positions clamp before the `\r` of CRLF lines.
- **MCP stdio:** a line that is not valid UTF-8 gets a JSON-RPC parse error (`-32700`) instead of ending the whole session.
- **Shell quoting:** `anvil env` (PowerShell) also doubles the typographic single quotes `‘ ’ ‚ ‛`, which PowerShell treats as string delimiters (a path like `C:\Users\O’Brien` could break out of the literal). The delayed clean-up of `anvil uninstall` passes the directory to `cmd.exe` (from `System32`, not `%ComSpec%`) through an environment variable, with delayed expansion off, so a name containing `%VAR%` or `!x!` can no longer expand into a different directory to delete.
- **`bundle init-usb --win-exe`** updates `anvil_version` in an existing `manifest.json` to the version of the copied `anvil.exe` (it used to keep the old one).
- **Tests:** the `real_*` LSP tests call again while a cold rust-analyzer is still loading (as agents are told to), so `cargo test --workspace` no longer fails on a busy machine.

## 0.3.4

Reliability, dispatch, bundle-packing, and documentation fixes.

- **Bundle tool detection for `dlltool`:** `anvil bundle sync` and `anvil bundle pack` now detect `dlltool` exclusively from the `rust` bundle's self-contained MinGW binutils path (`lib/rustlib/x86_64-pc-windows-gnu/bin/self-contained/dlltool.exe`) instead of `llvm`'s `bin/dlltool.exe` (`llvm-dlltool`), preventing missing-shim warnings on `install --only llvm` and accurately recording `dlltool` on `rust` bundles.
- **Safer `rustc` and `dlltool` shim dispatch:**
  - `rustc` now checks `--target` specifically for `gnullvm` instead of matching any argument containing `"gnullvm"`, avoiding false positives when source paths or crate names include `"gnullvm"`, and skips injecting binutils `-C dlltool=` when targeting `gnullvm`.
  - `dlltool` shim now leaves arguments untouched when the caller specifies `-S`/`--as` (or when `llvm-mingw`'s assembler is absent) and supports `--as-flags=<flags>`.
  - `ToolEnv` now preserves user-supplied `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS` while keeping `-C link-self-contained=yes` active unless explicitly overridden.
- **Dual-stack offline detection:** `probe_crates_io` now tries IPv4 addresses before IPv6 across multiple resolved addresses within the probe timeout instead of failing on a single unreachable IPv6 record.
- **Live-upgrade shim rollback and cleanup:** `install_binary` restores the previous binary and removes staging files if replacement fails, and shim upgrades now clean up stale `.old` / `.old-<pid>` files from previous live upgrades.
- **Hardened archive extraction & state persistence:** `check_symlink_target` rejects `:` (Windows ADS / drive-relative paths) in symlink target components; `InstallState::save` retries transient `PermissionDenied` renames and cleans up temporary files on failure.
- **LSP & MCP fixes:**
  - `anvil-lsp` orders zero-length insertions before non-empty replacements at the same start position regardless of server order.
  - `anvil-mcp` PE import parsing validates file-backed raw section bounds (`raw_ptr != 0` and `raw_size`), `cc_build` avoids duplicating `-o` when supplied via `extra_args` (and reports the right `output` path), and `cc_lint_format` (`clang-tidy`) auto-detects `out/build/` and `cmake-build-debug/` alongside `build/`.
- **CLI, hygiene & docs:** aligned the `rust-raw-dylib` column in `anvil doctor --smoke-test`, removed dead `winpath::dedup_path`, moved `tempfile` in `anvil-bundle` to `[dev-dependencies]`, synced `skills/anvil-toolkit.md`, `templates/AGENTS.md`, and `README.md`, and updated CI GitHub Release notes to clear English sourced from `CHANGELOG.md`.

## 0.3.3

Correções do teste ponta a ponta do MCP.

- **`cc_lint_format` com clang-tidy funciona sem `.clang-tidy`.** Antes parava com `Error: no checks enabled.` e devolvia o `--help` inteiro. Agora usa checks padrão (`clang-analyzer-*`, `bugprone-*`, `performance-*`, `portability-*`, sem os que reclamam de código idiomático) e avisa em `warnings`; com um `.clang-tidy` no projeto, ele vale. Sem `build_dir`, acha sozinho `build/compile_commands.json`; roda com `--quiet`.
- **Falhas sem diagnóstico estruturado trazem a linha de erro no `summary`** (por exemplo `clang-tidy check failed (exit code 1): Error: ...`).
- **`lsp_symbols` (busca no workspace):** resultados do projeto primeiro e nomes exatos antes; os de fora do workspace (headers da libc++, dependências) ficam de fora quando o projeto tem resultados (`external_omitted` + `note`; `include_external: true` lista tudo). Máximo de 50. Com o clangd recém-iniciado a busca vinha vazia, porque ele só carrega o `compile_commands.json` e indexa quando um arquivo é aberto: agora o Anvil abre o primeiro fonte do banco de compilação e espera a indexação.
- **`rust_cargo action=fmt_check`:** um diagnóstico por trecho mal formatado (arquivo, linha e diff em `notes`), sem códigos de cor ANSI (`--color=never`) e sem o prefixo `\\?\` nos caminhos.
- **`run_program` diz qual DLL faltou** (`missing_dlls`, lido da tabela de imports do PE, incluindo dependências de DLLs) e, quando a DLL está nos toolchains do Anvil, sugere `anvil_env: true`. Com sanitizers, o `summary` traz a linha `SUMMARY:` do ASan/UBSan.
- **`cc_build` avisa quando o `.exe` não é standalone** (ASan, `libc++.dll`, DLLs fora do diretório), tanto em arquivos soltos quanto em projetos CMake.

## 0.3.2

- MCP: `truncated: true` não aparece mais em builds com sucesso, onde a saída bruta fica de fora por padrão e a marcação confundia agentes. Agora `truncated` significa só "saída cortada", e o campo novo `output_omitted: true` indica uma falha cuja saída bruta ficou de fora porque `diagnostics`/`tests` já a explicam (`verbose: true` traz de volta).

## 0.3.1

Documentação completa da 0.3.0 e limpeza de código.

- README: arquitetura com o bundle `crates` e o `cargo-home`, estrutura do workspace atualizada, `bundle sync --crates-project` na referência da CLI, licenças do MinGW/binutils e dos crates, nota sobre `--target-dir` nos testes `real_*`.
- `START_HERE.md`, `AGENTS.md` e skill `cmake-ninja-debug`: crates offline, CMake 4 (`CMAKE_POLICY_VERSION_MINIMUM`), `-Wall -Wextra` semeado pelo `cc_build` e `cc_test`.
- Código morto removido: `HashingReader::bytes_read`, `Platform::is_windows` (resto do suporte Linux), `ToolRegistry::with_lsp_pool`, `LspPool::with_ready_wait`, parâmetro sem uso de `LspClient::diagnostics`, reexportações redundantes de `anvil_mcp::toolchain` e helpers duplicados.

## 0.3.0

MCP pensado para agentes: respostas que dizem o que corrigir, ciclo completo (build → teste → execução → depuração) e nada de "0 erros" falso.

- **Diagnósticos completos.** Rust: `label` do span principal, `notes` (help/note) e `fixes` com a substituição exata sugerida pelo rustc. C/C++: notas, fix-its do Clang (`-fdiagnostics-parseable-fixits`) como `fixes`, flag do warning em `code` (`-Wunused-variable`), erros do **linker** (`ld.lld: undefined symbol`), do driver e do **CMake** como diagnósticos. Caminhos sempre absolutos no formato do Windows.
- **`summary` em toda resposta de build/teste**, `error_count`/`warning_count`, e saída bruta omitida quando os diagnósticos já explicam (`verbose: true` mostra tudo). JSON compacto (antes era pretty-print). `anvil_doctor` resumido (~600 bytes em vez de ~15 KB; `verbose: true` para o relatório completo).
- **Testes estruturados.** `rust_cargo test` devolve `tests` (passed/failed/ignored e falhas com mensagem do panic, arquivo, linha e saída impressa). Nova tool **`cc_test`** (compila + CTest).
- **Novas tools `run_program`** (args, stdin, timeout, crash do Windows decodificado) **e `debug_run`** (LLDB batch: breakpoints, `stop_reason`, backtrace parseado, variáveis).
- **`cc_build`**: `files: [...]` compila e linka vários arquivos sem CMake; o diretório de trabalho padrão passa a ser o do arquivo; `-g` por padrão; builds CMake novos recebem `-Wall -Wextra` (via `CMAKE_<LANG>_FLAGS_INIT`, sem sobrescrever flags já em cache ou passadas pelo usuário); `output` aponta o `.exe` gerado.
- **LSP sem falso negativo.** O rust-analyzer agora informa prontidão (`experimental/serverStatus`); hover/definition/references esperam o servidor carregar (até 15 s) e as respostas marcam `indexing` enquanto isso. `lsp_diagnostics` devolve `complete: false` quando a espera acabou antes da análise; a espera padrão de C/C++ subiu para 8 s (retorna assim que o clangd publica). Diagnósticos trazem `related` e os títulos das correções do clangd em `fixes`.
- **Novas tools `lsp_rename`** (rename semântico em todos os arquivos, com prévia) **e `lsp_code_actions`** (lista e aplica quick fixes/assists, incluindo `codeAction/resolve`, `workspace/executeCommand` e `workspace/applyEdit`). Edições aplicadas em coordenadas UTF-16 corretas.
- **Protocolo MCP**: `annotations` em todas as tools, cancelamento (`notifications/cancelled` mata a árvore de processos), progresso (`notifications/progress`), skills expostas como `prompts` e `resources`, e `instructions` com o fluxo recomendado.
- **Toolchains atualizados:** Rust 1.85.1 → **1.100.1**, llvm-mingw 20250305 (LLVM 20.1) → **20261117 (LLVM 23.1.6)**, CMake 3.31.6 → **4.5.0**, Ninja 1.12.1 → **1.13.2**. Projetos que exigem Rust ≥ 1.87/1.89 (eframe 0.37, `rust-version = "1.89"`) passam a compilar. Atenção em C++: a libc++ 22+ não inclui mais headers transitivamente (inclua `<vector>`, `<string>`... explicitamente; paliativo: `-D_LIBCPP_KEEP_TRANSITIVE_INCLUDES_LLVM23`).
- **Crates offline (novo bundle `crates`):** cache do Cargo pré-populado com ~60 crates populares e as versões exatas do `Cargo.lock` dos projetos registrados (`anvil bundle sync --crates-project <dir>`, lista salva em `crates-projects.json` no pendrive). Gerado com o próprio Cargo do pendrive; o `install` mescla no `ANVIL_HOME\cargo-home` sem sobrescrever o que já existe.
- **Modo offline automático:** sem acesso a crates.io (sondagem DNS+TCP com cache de 60 s), o shim `cargo` e o MCP `rust_cargo` rodam com `CARGO_NET_OFFLINE=true`; o `rust_cargo` também repete offline quando o download falha por erro de rede. `ANVIL_OFFLINE=1/0` força ou desliga; `--offline`/`CARGO_NET_OFFLINE` explícitos sempre vencem.
- **CMake 4 e projetos antigos:** `CMAKE_POLICY_VERSION_MINIMUM=3.5` por padrão (se não definido), para `cmake_minimum_required(VERSION <3.5)` continuar configurando.
- **Correção: crates com `raw-dylib` não compilavam** (`windows-sys` >= 0.60, puxado por boa parte do ecossistema): `error: Error calling dlltool 'dlltool.exe': program not found`. O shim do `rustc` agora passa `-C dlltool=ANVIL_HOME\bin\dlltool.exe`, um shim novo que roda o `dlltool` do binutils do `rust-mingw` com o assembler do llvm-mingw (`-S`, `-f -c`). O `llvm-dlltool` **não** serve: suas import libraries fazem o GNU ld montar uma tabela de imports quebrada quando dois crates importam o mesmo DLL (ex.: `tokio` → `parking_lot_core` + `windows-sys`), e o programa crasha antes do `main` (violação de DEP na inicialização da std). `doctor --smoke-test` ganhou o caso `rust-raw-dylib`.

## 0.2.1

Documentação e textos de ajuda alinhados com a 0.2.0.

- `doctor --smoke-test` (CLI e MCP `anvil_doctor`) descreve os 4 casos: C, C++ (`-static`), Rust e Rust `gnullvm`; coluna da saída alinhada.
- `AGENTS.md`: smoke tests `"skipped"` (toolchain não instalado) não contam como falha; reinstalar é o caminho de atualização.
- `START_HERE.md`, skill `anvil-toolkit` e README: como atualizar pendrive e PC, `cc_build` standalone por padrão (inclusive CMake) e `+crt-static` no `gnullvm`.

## 0.2.0

**Só Windows x86_64.** Mudança incompatível com a 0.1.

- Removidos: plataforma `linux-x86_64`, `install.sh`, `bundle init-usb --linux-bin`, shells bash/zsh/fish no `anvil env`, integração com perfil Linux e receitas Linux.
- Shims removidos: `lld`, `pkg-config`, `pkgconf`, `gdb` (apagados no `install`/`uninstall`). Shims novos: `llvm-ar`, `llvm-ranlib`, `llvm-windres`, `windres`, `llvm-objdump`, `llvm-nm`, `llvm-strip`, `rustdoc`, `ctest`.
- Pendrives da 0.1 continuam funcionando: bundles de plataformas não suportadas no `manifest.json` são ignorados com aviso; `bundle init-usb` remove os restos de Linux e `bundle verify` avisa sobre eles.
- `cc_build`: C++ standalone por padrão (`-static` no arquivo único; `CMAKE_EXE_LINKER_FLAGS_INIT=-static` em builds CMake novos), desligado com sanitizers ou `BUILD_SHARED_LIBS=ON`.
- Rust `gnullvm`: `CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_RUSTFLAGS=-C target-feature=+crt-static` por padrão (sem `libunwind.dll`).
- `RUSTC` aponta para o shim do `rustc`, para build scripts do host não verem o `llvm\bin`.
- `doctor --smoke-test` roda cada binário com `PATH` limpo e ganhou o caso Rust `gnullvm`.
- Extração: um loop de symlink (`a/b -> ..`) é recusado no fallback por cópia (antes recursava até estourar o tamanho do caminho).
- Erro de compilação claro fora do Windows.

## 0.1.0

Primeira versão: toolchain offline (llvm-mingw, Rust, CMake/Ninja) para Windows e Linux, shims multicall, servidor MCP com ponte LSP, configuração automática de agentes e construtor de pendrive.
