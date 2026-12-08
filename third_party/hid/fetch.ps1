<#
.SYNOPSIS
  准备虚拟 HID 的两个第三方组件：VIIPER 用命名管道 fork 现场构建，usbip-win2 按 pin 下载；两者都校验 SHA-256。

.DESCRIPTION
  本脚本是 third_party/hid 的唯一部署入口：哈希写死在脚本里，与 SHA256SUMS、
  SOURCE.txt 保持同一组值。**校验失败一律中止**（非零退出），安装器必须据此
  失败，绝不允许"下载失败就跳过"——虚拟 HID 装一半比不装更危险。

  下载物不落在仓库里（.gitignore 已排除 third_party/hid/bin），默认落到
  %ProgramData%\Hrafnspan\third_party\hid\0.9.0\。

.PARAMETER OutDir
  输出目录。默认 %ProgramData%\Hrafnspan\third_party\hid\<VIIPER 版本>\。

.PARAMETER Force
  已存在且哈希正确时也重新下载。

.EXAMPLE
  pwsh -File third_party/hid/fetch.ps1
  pwsh -File third_party/hid/fetch.ps1 -OutDir C:\Temp\hid -Force

.NOTES
  需要网络（仅 usbip）与 Go 工具链（构建 VIIPER fork，脚本会自动切到 go.mod 要求的版本）。
  usbip 安装需要管理员，本脚本**不安装**任何驱动，只准备文件并校验。
#>
[CmdletBinding()]
param(
    [string]$OutDir,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# --- pin（改这里必须同步 SOURCE.txt / SHA256SUMS / config.rs 的 VIIPER_VERSION）---
$ViiperVersion = '0.9.0'
$UsbipVersion  = '0.9.8.1'

# VIIPER 用本仓库的命名管道 fork 现场构建（不再下载上游 exe）：产物哈希固定，
# 与 build.ps1 的两次独立构建实测一致。
$ViiperExeSha256 = '04a88179735f270427b0df36cee428dba73d0cf0958068f82ba6dd6c2c86b0d8'
$ViiperExeSize   = 20385280
$PipeBuild       = Join-Path $PSScriptRoot 'viiper-pipe\build.ps1'

$Items = @(
    [pscustomobject]@{
        Name   = 'USBip-0.9.8.1-x64.exe'
        Url    = 'https://github.com/vadimgrn/usbip-win2/releases/download/v.0.9.8.1/USBip-0.9.8.1-x64.exe'
        Sha256 = '38cad6d4432b52d5bb9409d9ad03b72fdffc4ada4cd3a48fbeca1a2752a8518a'
        Size   = 26083632
        Note   = 'BSD-2-Clause；安装 UDE 驱动需要管理员'
    }
)

if (-not $OutDir) {
    $OutDir = Join-Path $env:ProgramData "Hrafnspan\third_party\hid\$ViiperVersion"
}
if (-not (Test-Path -LiteralPath $OutDir)) {
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
}

Write-Host "虚拟 HID 第三方组件 -> $OutDir" -ForegroundColor Cyan
Write-Host "  VIIPER    $ViiperVersion (GPL-3.0-or-later)" -ForegroundColor DarkGray
Write-Host "  usbip-win2 $UsbipVersion (BSD-2-Clause)" -ForegroundColor DarkGray

$failures = @()

# --- VIIPER：现场构建命名管道 fork（不下载上游 exe）---
$viiperDest = Join-Path $OutDir "viiper.exe"
$needBuild = $true
if ((Test-Path -LiteralPath $viiperDest) -and -not $Force) {
    $existing = (Get-FileHash -LiteralPath $viiperDest -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($existing -eq $ViiperExeSha256) {
        Write-Host "[skip] viiper.exe 已存在且哈希正确（命名管道 fork）" -ForegroundColor Green
        $needBuild = $false
    } else {
        Write-Host "[redo] viiper.exe 已存在但哈希不符（$existing），重新构建" -ForegroundColor Yellow
    }
}
if ($needBuild) {
    $buildOut = Join-Path $env:TEMP ("viiper-fork-" + [Guid]::NewGuid().ToString("n"))
    try {
        Write-Host "[build] 命名管道 fork：$PipeBuild"
        & pwsh -NoProfile -ExecutionPolicy Bypass -File $PipeBuild -OutDir $buildOut
        if ($LASTEXITCODE -ne 0) { throw "build.ps1 退出码 $LASTEXITCODE" }
        $built = Join-Path $buildOut "viiper.exe"
        $size = (Get-Item -LiteralPath $built).Length
        if ($size -ne $ViiperExeSize) { throw "大小不符：期望 $ViiperExeSize，实际 $size" }
        $hash = (Get-FileHash -LiteralPath $built -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($hash -ne $ViiperExeSha256) { throw "SHA-256 不符：期望 $ViiperExeSha256，实际 $hash" }
        Copy-Item -LiteralPath $built -Destination $viiperDest -Force
        Write-Host "[ok  ] viiper.exe  $hash" -ForegroundColor Green
    } catch {
        Write-Host "[fail] viiper.exe：$($_.Exception.Message)" -ForegroundColor Red
        $failures += "viiper.exe: $($_.Exception.Message)"
    } finally {
        if (Test-Path -LiteralPath $buildOut) { Remove-Item -LiteralPath $buildOut -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

foreach ($item in $Items) {
    $dest = Join-Path $OutDir $item.Name
    $needDownload = $true
    if ((Test-Path -LiteralPath $dest) -and -not $Force) {
        $existing = (Get-FileHash -LiteralPath $dest -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($existing -eq $item.Sha256) {
            Write-Host "[skip] $($item.Name) 已存在且哈希正确" -ForegroundColor Green
            $needDownload = $false
        } else {
            Write-Host "[redo] $($item.Name) 已存在但哈希不符（$existing），重新下载" -ForegroundColor Yellow
        }
    }

    if ($needDownload) {
        $tmp = "$dest.part"
        try {
            Write-Host "[get ] $($item.Url)"
            # 用系统自带 curl：Invoke-WebRequest 在 GitHub release 上可能长时间无进展且无超时。
            & curl.exe -L --fail --silent --show-error --retry 3 --connect-timeout 20 --max-time 1800 -o $tmp $item.Url
            if ($LASTEXITCODE -ne 0) { throw "curl 退出码 $LASTEXITCODE" }
            $size = (Get-Item -LiteralPath $tmp).Length
            if ($size -ne $item.Size) {
                throw "大小不符：期望 $($item.Size)，实际 $size"
            }
            $hash = (Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($hash -ne $item.Sha256) {
                throw "SHA-256 不符：期望 $($item.Sha256)，实际 $hash"
            }
            Move-Item -LiteralPath $tmp -Destination $dest -Force
            Write-Host "[ok  ] $($item.Name)  $hash" -ForegroundColor Green
        }
        catch {
            if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
            Write-Host "[fail] $($item.Name)：$($_.Exception.Message)" -ForegroundColor Red
            $failures += "$($item.Name): $($_.Exception.Message)"
        }
    }
}

if ($failures.Count -gt 0) {
    Write-Host ""
    Write-Host "下载/校验失败，虚拟 HID 不可用（安装器应据此失败，不要静默继续）：" -ForegroundColor Red
    $failures | ForEach-Object { Write-Host "  - $_" -ForegroundColor Red }
    exit 1
}

Write-Host ""
Write-Host "全部就绪。后续步骤（都需要管理员，本脚本不做）：" -ForegroundColor Cyan
Write-Host "  1) 安装 USB/IP 驱动：& '$OutDir\USBip-0.9.8.1-x64.exe'"
Write-Host "  2) 确认 usbip.exe 在 PATH（VIIPER 的自动挂载依赖它）"
Write-Host "  3) 启用虚拟 HID：把 enabled=true 写进 %ProgramData%\Hrafnspan\hid\config.json"
Write-Host "  4) 冒烟：cargo run -p hrafnspan-hid --example smoke_viiper_pipe（设 VIIPER_EXE）"
exit 0
