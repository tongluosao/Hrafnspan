# 质量门禁：格式 + 静态检查 + 单元测试 + 命名政策 + 端到端自检
. "$PSScriptRoot\dev-env.ps1"

$ErrorActionPreference = 'Stop'
Push-Location (Split-Path -Parent $PSScriptRoot)
$sw = [System.Diagnostics.Stopwatch]::StartNew()

try {
    Write-Host ''
    Write-Host '[1/5] cargo fmt --check' -ForegroundColor Cyan
    cargo fmt --all -- --check
    if ($LASTEXITCODE -ne 0) { throw '格式检查失败（先跑 cargo fmt --all）' }

    Write-Host ''
    Write-Host '[2/5] cargo clippy' -ForegroundColor Cyan
    cargo clippy --workspace --all-targets -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw 'clippy 未通过' }

    Write-Host ''
    Write-Host '[3/5] cargo test' -ForegroundColor Cyan
    cargo test --workspace
    if ($LASTEXITCODE -ne 0) { throw '测试未通过' }

    Write-Host ''
    Write-Host '[4/5] 命名政策检查' -ForegroundColor Cyan
    & "$PSScriptRoot\check-naming.ps1"
    if ($LASTEXITCODE -ne 0) { throw '命名政策检查未通过' }

    Write-Host ''
    Write-Host '[5/5] 端到端自检' -ForegroundColor Cyan
    $env:HRAFNSPAN_LOG = 'warn'
    cargo run -q -p hrafnspan-dev -- selftest --frames 60 --width 640 --height 360
    if ($LASTEXITCODE -ne 0) { throw '端到端自检失败' }
    cargo run -q -p hrafnspan-dev -- selftest --frames 30 --width 1280 --height 720
    if ($LASTEXITCODE -ne 0) { throw '720p 自检失败' }

    $sw.Stop()
    Write-Host ''
    Write-Host ("全部通过（{0:N1} 秒）" -f $sw.Elapsed.TotalSeconds) -ForegroundColor Green
}
finally {
    Pop-Location
}
