# 载入 Hrafnspan 开发环境（. .\scripts\dev-env.ps1）。
# 产出：当前会话的环境变量（CARGO_TARGET_DIR、PATH 等）。
# 说明：不写死磁盘位置；要自定义 Rust 与产物位置，先设好 RUSTUP_HOME、CARGO_HOME、CARGO_TARGET_DIR。

$repo = Split-Path -Parent $PSScriptRoot

if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $repo 'target' }

# cargo 通常就在 PATH 上；只有显式设了 CARGO_HOME 才补 bin 目录。
if ($env:CARGO_HOME) {
    $cargoBin = Join-Path $env:CARGO_HOME 'bin'
    if ((Test-Path $cargoBin) -and ($env:PATH -notlike ('*' + $cargoBin + '*'))) {
        $env:PATH = $cargoBin + ';' + $env:PATH
    }
}

# 命名政策扫描用的禁用词表刻意放在仓库之外（仓库内不得出现这些词），由使用方设置；
# 未设置时 check-naming.ps1 会跳过禁用词扫描，只做脚本编码检查。
if (-not $env:HRAFNSPAN_DENYLIST) {
    Write-Host 'HRAFNSPAN_DENYLIST 未设置，命名检查将跳过禁用词扫描' -ForegroundColor Yellow
}

if (-not $env:HRAFNSPAN_LOG)     { $env:HRAFNSPAN_LOG = 'info' }
if (-not $env:RUST_BACKTRACE)     { $env:RUST_BACKTRACE = '1' }

Write-Host 'Hrafnspan dev env ready' -ForegroundColor Green
Write-Host ('  rustc  : ' + (& rustc --version 2>$null))
Write-Host ('  target : ' + $env:CARGO_TARGET_DIR)