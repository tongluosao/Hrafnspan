# Repository-wide lint gate: formatting, clippy (all targets), naming policy.
# Each check has its own working directory, environment assumptions and exit-code semantics.
# ASCII only: this file must parse under Windows PowerShell 5.1 without a BOM.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargoCmd) { Write-Host "cargo not found on PATH (install Rust or add it to PATH)" -ForegroundColor Red; exit 1 }
$cargo = $cargoCmd.Source

$fail = 0

Write-Host "== cargo fmt --check =="
& $cargo fmt --all --check
if ($LASTEXITCODE -ne 0) { $fmt = "fail"; $fail++ } else { $fmt = "ok" }

Write-Host "== cargo clippy (workspace, all targets, -D warnings) =="
& $cargo clippy --workspace --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { $clippy = "fail"; $fail++ } else { $clippy = "ok" }

Write-Host "== naming policy =="
& powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "check-naming.ps1")
if ($LASTEXITCODE -ne 0) { $naming = "fail"; $fail++ } else { $naming = "ok" }

Write-Host ("lint: fmt=" + $fmt + " clippy=" + $clippy + " naming=" + $naming)
if ($fail -gt 0) {
    Write-Host ("lint-summary: fail=" + $fail)
    exit 1
}
Write-Host "lint-summary: ok"
exit 0