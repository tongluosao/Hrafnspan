<#
.SYNOPSIS
  构建 VIIPER 命名管道 fork（产物 viiper.exe，与安装目录/agent 查找的名字一致）。

.DESCRIPTION
  1) 下载（或复用）上游 VIIPER v0.9.0 源码 zip，并校验 SHA-256；
  2) 解压到临时目录，把 src-overlay/ 覆盖到源码树上；
  3) 用固定好的 GOTOOLCHAIN/GOPROXY 编译 ./cmd/viiper；
  4) 产出 viiper.exe 与 SHA256SUMS。

  失败的每一步都会 throw（不产生"看起来成功"的半成品）。
  不依赖 git：只用 Expand-Archive + 文件覆盖。

.PARAMETER OutDir
  产物目录。默认 <repo>/third_party/hid/viiper-pipe/out。

.PARAMETER SourceZip
  复用本地已下载的 zip（仍会校验 SHA-256）。

.PARAMETER KeepWork
  保留临时构建目录，便于排查编译错误。
#>
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $PSScriptRoot 'out'),
    [string]$SourceZip = '',
    [string]$GoExe = 'go',
    [switch]$KeepWork
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$UpstreamTag    = 'v0.9.0'
$UpstreamUrl    = 'https://github.com/Alia5/VIIPER/archive/refs/tags/' + $UpstreamTag + '.zip'
# 实测：2026-12-05 从上面的 URL 下载得到的 zip，与 or-tp 里的本地副本逐字节一致。
$UpstreamSha256 = '303C9CA3613863DC8EB9FA432F092D70B3240C514D898920199AFA68B5651918'

function Get-Sha256([string]$Path) {
    (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToUpperInvariant()
}

function Write-Step([string]$Text) {
    Write-Host ""
    Write-Host ("== " + $Text) -ForegroundColor Cyan
}

Write-Step ("VIIPER named-pipe fork build (" + $UpstreamTag + ")")

$goCmd = Get-Command $GoExe -ErrorAction SilentlyContinue
if (-not $goCmd) {
    throw ("找不到 Go 工具链（" + $GoExe + "）。请先安装 Go，或用 -GoExe 指定路径。")
}
$goVersion = (& $GoExe version)
Write-Host ("go: " + $goVersion)

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("viiper-pipe-build-" + [Guid]::NewGuid().ToString("n"))
New-Item -ItemType Directory -Force -Path $work | Out-Null
$script:BuildOk = $false

try {
    Write-Step "1/5 获取上游源码 zip"
    $zip = Join-Path $work "VIIPER-$UpstreamTag.zip"
    if ($SourceZip -ne "") {
        if (-not (Test-Path -LiteralPath $SourceZip)) { throw ("SourceZip 不存在：" + $SourceZip) }
        Copy-Item -LiteralPath $SourceZip -Destination $zip -Force
        Write-Host ("reuse: " + $SourceZip)
    } else {
        Write-Host ("download: " + $UpstreamUrl)
        $oldProtocol = [Net.ServicePointManager]::SecurityProtocol
        try {
            [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
            Invoke-WebRequest -Uri $UpstreamUrl -OutFile $zip -UseBasicParsing -TimeoutSec 300
        } finally {
            [Net.ServicePointManager]::SecurityProtocol = $oldProtocol
        }
    }

    Write-Step "2/5 校验 SHA-256"
    $actual = Get-Sha256 $zip
    Write-Host ("expected: " + $UpstreamSha256)
    Write-Host ("actual  : " + $actual)
    if ($actual -ne $UpstreamSha256) {
        throw ("上游 zip 的 SHA-256 不匹配：期望 " + $UpstreamSha256 + "，实际 " + $actual + "。拒绝用未经验证的源码构建。")
    }
    $size = (Get-Item -LiteralPath $zip).Length
    Write-Host ("ok: " + $size + " bytes")

    Write-Step "3/5 解压并覆盖 src-overlay"
    $extract = Join-Path $work "extract"
    Expand-Archive -LiteralPath $zip -DestinationPath $extract -Force
    $roots = @(Get-ChildItem -LiteralPath $extract -Directory)
    if ($roots.Count -ne 1) {
        throw ("解压后应只有一个顶层目录，实际 " + $roots.Count + " 个：" + (($roots | ForEach-Object Name) -join ", "))
    }
    $srcRoot = $roots[0].FullName
    Write-Host ("src: " + $srcRoot)

    $overlay = Join-Path $PSScriptRoot "src-overlay"
    if (-not (Test-Path -LiteralPath $overlay)) { throw ("缺少 src-overlay 目录：" + $overlay) }
    $overlayFiles = @(Get-ChildItem -LiteralPath $overlay -Recurse -File)
    if ($overlayFiles.Count -eq 0) { throw ("src-overlay 是空的：" + $overlay) }
    foreach ($f in $overlayFiles) {
        $rel = $f.FullName.Substring($overlay.Length).TrimStart([char]92, [char]47)
        $dst = Join-Path $srcRoot $rel
        $dstDir = Split-Path -Parent $dst
        if ($dstDir -and -not (Test-Path -LiteralPath $dstDir)) {
            New-Item -ItemType Directory -Force -Path $dstDir | Out-Null
        }
        Copy-Item -LiteralPath $f.FullName -Destination $dst -Force
        Write-Host ("  overlay: " + $rel)
    }

    # go:embed all:bundle 需要 bundle 目录里有可嵌入文件；zip 里只有 .gitignore。
    # all:bundle 会把点文件也算进去，所以 .gitignore 正好够用（与本地已验证做法一致）。

    Write-Step "4/5 go build"
    $env:GOTOOLCHAIN = "auto"
    $env:GOPROXY = "https://goproxy.cn,https://proxy.golang.org,direct"
    $env:GOSUMDB = "sum.golang.google.cn"
    $env:CGO_ENABLED = "0"
    $env:GOFLAGS = "-mod=mod"

    $exe = Join-Path $work "viiper.exe"
    Push-Location $srcRoot
    try {
        # 固定 ldflags：与上游 release 一样带上版本信息，且保持可复现（Date 写死）。
        $ldflags = "-X main.Version=0.9.0-hrafnspan.1 -X main.Commit=hrafnspan-pipe -X main.Date=2026-12-05T00:00:00Z -X github.com/Alia5/VIIPER/internal/codegen/common.Version=0.9.0-hrafnspan.1"
        & $GoExe build -trimpath -buildvcs=false -ldflags $ldflags -o $exe ./cmd/viiper
        if ($LASTEXITCODE -ne 0) {
            throw ("go build 失败（exit " + $LASTEXITCODE + "）")
        }
    } finally {
        Pop-Location
    }
    if (-not (Test-Path -LiteralPath $exe)) { throw ("go build 未产出可执行文件：" + $exe) }

    Write-Step "5/5 产出"
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $final = Join-Path $OutDir "viiper.exe"
    Copy-Item -LiteralPath $exe -Destination $final -Force
    $exeHash = Get-Sha256 $final
    $exeSize = (Get-Item -LiteralPath $final).Length
    $sums = Join-Path $OutDir "SHA256SUMS"
    # sha256sum 兼容格式（二进制模式用 *）
    ($exeHash.ToLowerInvariant() + " *viiper.exe") | Set-Content -LiteralPath $sums -Encoding ascii

    Write-Host ""
    Write-Host ("exe    : " + $final)
    Write-Host ("size   : " + $exeSize + " bytes")
    Write-Host ("sha256 : " + $exeHash)
    Write-Host ("sums   : " + $sums)
    Write-Host ""
    $script:BuildOk = $true
    Write-Host "build OK" -ForegroundColor Green
    exit 0
} catch {
    Write-Host ""
    Write-Host ("BUILD FAILED: " + $_.Exception.Message) -ForegroundColor Red
    Write-Host ("work dir kept for inspection: " + $work) -ForegroundColor Yellow
    throw
} finally {
    if (-not $KeepWork -and $script:BuildOk) {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}