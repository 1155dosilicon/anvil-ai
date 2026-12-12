# Anvil installer for Windows x86_64.
# Usage: powershell -ExecutionPolicy Bypass -File .\install.ps1 [extra `anvil install` flags]
# No `$ErrorActionPreference = 'Stop'`: with redirected streams (`2>&1`, `*>`, ISE) Windows
# PowerShell 5.1 would turn anvil's progress lines on stderr into a terminating error and kill
# the install halfway. The exit code of anvil.exe is the result.
$anvil = Join-Path $PSScriptRoot 'anvil.exe'
if (-not (Test-Path -LiteralPath $anvil -PathType Leaf)) {
    [Console]::Error.WriteLine("anvil.exe not found next to $PSCommandPath")
    exit 1
}
& $anvil install --from $PSScriptRoot --yes @args
exit $LASTEXITCODE
