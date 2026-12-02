---
name: c-modern
title: Modern C (C11/C17/C23) with Clang on Windows
description: Write, build and debug modern C11/C17/C23 on Windows x86_64 with Clang (llvm-mingw UCRT) - strict warnings, sanitizers, compile_commands.json, clang-tidy, clangd and Win32 APIs.
---

## Compile (single file)

```powershell
clang -std=c17 -Wall -Wextra -Wpedantic -Werror -g -O0 main.c -o main.exe
clang -std=c17 -O2 -DNDEBUG main.c -o main.exe            # release
clang -std=c23 -Wall -Wextra -Wpedantic main.c -o main.exe # C23 (Clang 23)
```

Plain C binaries compiled with Anvil (`llvm-mingw` UCRT) link against the
standard Windows UCRT and run standalone on Windows 10/11 without extra DLLs.
If you link `pthreads` (`-pthread`), add `-static` to avoid needing
`libwinpthread-1.dll` at runtime. OpenMP (`-fopenmp`) always needs `libomp.dll`
(no static libomp in llvm-mingw): ship it next to the `.exe`. Use CMake
(`cmake-ninja-debug` skill) as soon as there is more than one file.

Anvil's headers default `_WIN32_WINNT` to `0x0A00` (Windows 10), so APIs such as
`CreatePseudoConsole` or `GetSystemCpuSetInformation` are declared; define it
yourself (`-D_WIN32_WINNT=0x0601` or before `<windows.h>`) to target older APIs.

`long double` is 80-bit in Clang/MinGW but UCRT's `printf` has no 80-bit
support: `printf("%Lf", 1.5L)` prints `0.000000` without any warning. Convert to
`double` (`%f`), or compile with `-D__USE_MINGW_ANSI_STDIO=1` (MinGW's own
`printf`, which also handles `%Lf`).

## Sanitizers (use them for tests)

```powershell
clang -std=c17 -g -O1 -fno-omit-frame-pointer `
      -fsanitize=address,undefined main.c -o main.exe
```

- ASan reports heap/stack overflow, use-after-free and double free.
- UBSan reports signed overflow, misaligned access, bad shifts and null deref.
- Do **not** combine `-static` with `-fsanitize=address`: ASan on `llvm-mingw`
  uses `libclang_rt.asan_dynamic-x86_64.dll` (run under `lldb` or with
  `$env:ANVIL_HOME\toolchains\llvm\bin` on `PATH` while testing).
- If ASan linking is not suitable for a specific target, keep
  `-fsanitize=undefined -fsanitize-trap=undefined`.
- Read the FIRST report: it shows the faulting line and the allocation site.

## Safe C rules

- Every `malloc` checked for `NULL`; every allocation has one clear owner and one `free`.
- Sizes are `size_t`; check `a > SIZE_MAX / b` before `a * b`.
- No `gets`, `strcpy`, `strcat`, `sprintf`: use `snprintf`, `memcpy` with explicit lengths.
- Initialize all variables; `struct foo x = {0};`.
- Return error codes (`0` ok, negative error codes) and check every one.
- `static` for file-local functions; headers have include guards or `#pragma once`.
- Fixed-width types from `<stdint.h>`, `bool` from `<stdbool.h>` (keyword in C23).

## Tooling

```powershell
clang-format -i src\*.c include\*.h               # format (style in .clang-format)
clang-tidy src\main.c -- -std=c17 -Iinclude       # lint one file without a build system
clang-tidy -p build src\main.c                    # lint using build\compile_commands.json
```

Minimal `.clang-tidy`:

```yaml
Checks: 'clang-analyzer-*,bugprone-*,cert-*,misc-*,-misc-unused-parameters'
WarningsAsErrors: 'clang-analyzer-*,bugprone-*'
```

**clangd** needs `compile_commands.json` at the project root (or in `build\`):
generate it with CMake (`-DCMAKE_EXPORT_COMPILE_COMMANDS=ON`) and copy it to
the root (or add `CompileFlags: { CompilationDatabase: build }` to `.clangd`).
Without CMake, write `compile_flags.txt` with one flag per line:

```text
-std=c17
-Iinclude
-Wall
```

## Windows specifics (`llvm-mingw` UCRT)

- Prefer standard C (`<stdio.h>`, `<stdlib.h>`, `<string.h>`, `<time.h>`) over raw Win32 when possible.
- For Win32 APIs, include `<windows.h>` (define `WIN32_LEAN_AND_MEAN` and `NOMINMAX` before it) and link required import libraries (e.g. `-luser32`, `-lws2_32`).
- For `.rc` resources/icons, compile with `windres` or `llvm-windres` (both shimmed by Anvil).
- Open binary files with `"rb"` / `"wb"` to avoid `\r\n` text translation.
- `long` is 32-bit on Windows x64 (LLP64): always use `int64_t` / `size_t` for 64-bit integers and sizes.
- Git Bash rewrites arguments that look like paths: `/Fo` or `/DEF:x` become
  `C:/Program Files/Git/Fo`. Use `-` flags, or `MSYS2_ARG_CONV_EXCL='*'` for the command.
- Paths longer than 260 characters need `LongPathsEnabled=1` in the registry and
  a manifest with `longPathAware` (`windres`-compiled `.rc` with an
  `RT_MANIFEST`); prefer short build directories.
- MSVC interop: DLLs built by MSVC link fine (`clang main.c vendor.lib`, the
  import library; if you only have `vendor.dll`, generate an import lib with
  `gendef vendor.dll` followed by `llvm-lib /def:vendor.def /machine:x64 /out:vendor.lib`
  or `llvm-dlltool -d vendor.def -l libvendor.a -m i386:x86-64`). MSVC **static**
  libraries do not: `/MD` objects want `OLDNAMES` and the `/GS` support
  (`__security_cookie`, `__GSHandlerCheck`), `/MT` ones `LIBCMT`, `/GL` ones are
  LTCG bitcode. Ask for a DLL, or for a `/GS- /Zl` build without LTCG.

## Kernel-mode drivers (WDM, build and inspect only)

```powershell
clang -isystem "$env:ANVIL_HOME\toolchains\llvm\include\ddk" -O2 -ffreestanding `
      -fno-stack-protector -mno-stack-arg-probe -nostdlib -shared `
      -Wl,--subsystem,native -Wl,--entry,DriverEntry -Wl,--image-base,0x140000000 `
      -Wl,-Xlink=-release drv.c -lntoskrnl -lhal -o drv.sys
```

- `-isystem ...\include\ddk` makes `<ntddk.h>`/`<wdm.h>` resolve (WDM only;
  KMDF's `<wdf.h>` is not shipped).
- `-Wl,-Xlink=-release` writes the PE checksum (Anvil's `clang.cfg` already adds
  it to every link; lld alone leaves 0, and Windows refuses such a driver).
- `-mno-stack-arg-probe`: no `___chkstk_ms` (undefined in kernel mode); keep
  stack frames small anyway.
- Never `-march=native` / AVX in a driver: the kernel does not save vector state
  for you.
- `ExAllocatePool2` is missing from the headers and from `libntoskrnl.a`: use
  `ExAllocatePoolWithTag`, or `MmGetSystemRoutineAddress` at run time.
- Test drivers only in a VM with test signing; never load them on the host.

## Debug

`lldb .\main.exe` -> `b main`, `r`, `n`, `s`, `bt`, `p var`, `fr v` (frame variables).
