# 打包：控制端、被控端、服务、安装器与 Qt 外壳收成解压即用的目录 + zip + 摘要。
# 前提：各组件已构建（-SkipBuild 可跳过重建），PDB 由 collect-pdb.ps1 收集。
# 产出：win64 目录、zip 与 sha256、符号包目录、包内 SHA256SUMS.txt。
param(
    [ValidateSet("debug", "release")][string]$Configuration = "debug",
    [string]$OutputDir = "",
    [string]$TargetDir = "",
    [string]$Version = "",
    [string]$QtRoot = $env:QT_ROOT,
    [string]$ShellExe = "",
    [switch]$SkipBuild,
    [Alias("Pdb")][switch]$IncludePdb,
    [switch]$NoPdb
)

$ErrorActionPreference = "Stop"
$repo = Split-Path -Parent $PSScriptRoot
if (-not $QtRoot) { throw "未设置 QT_ROOT：请设置 QT_ROOT 环境变量指向 Qt 的 msvc2022_64 目录（或用 -QtRoot 传入）" }
if (-not $ShellExe) { $ShellExe = Join-Path $repo "build\shell\bin\hrafnspan-shell.exe" }
. (Join-Path $PSScriptRoot "collect-pdb.ps1")
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
$cargo = if ($cargoCmd) { $cargoCmd.Source } else { $null }
if (-not $cargo -and -not $SkipBuild) { throw "找不到 cargo：请安装 Rust 工具链（rustup）并确保 cargo 在 PATH 中" }
if (-not $TargetDir) {
    if ($env:CARGO_TARGET_DIR) { $TargetDir = $env:CARGO_TARGET_DIR } else { $TargetDir = Join-Path $repo "target" }
}
$env:CARGO_TARGET_DIR = $TargetDir

function Step($name, [scriptblock]$body) {
    Write-Host ("== " + $name + " ==")
    & $body
}

# 版本号与代码版本必须一致：发布说明、卸载项与包名读同一值。
if (-not $Version) {
    $versionLine = (Select-String -Path (Join-Path $repo "Cargo.toml") -Pattern "^version = " | Select-Object -First 1).Line
    $Version = ($versionLine -split [char]34)[1]
}
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+') { throw ("版本号不像三段式：" + $Version) }
if (-not $OutputDir) { $OutputDir = Join-Path $repo ("dist\release-" + $Version) }
# 统一用绝对路径，否则 DIR/PDB_DIR 输出依赖调用方 cwd。
$OutputDir = [System.IO.Path]::GetFullPath($OutputDir)

if (-not $SkipBuild) {
    Step "构建 Rust 二进制" {
        $pkgArgs = @("build", "-q", "-p", "hrafnspan-agent", "-p", "hrafnspan-viewer", "-p", "hrafnspan-service", "-p", "hrafnspan-setup", "-p", "hrafnspan-elevate")
        if ($Configuration -eq "release") { $pkgArgs += "--release" }
        & $cargo @pkgArgs
        if ($LASTEXITCODE -ne 0) { throw "cargo build 失败" }
    }
}

if (-not (Test-Path -LiteralPath $ShellExe)) {
    throw ("找不到外壳程序 " + $ShellExe + "；先跑 scripts\build-ui.ps1")
}

$profileDir = if ($Configuration -eq "release") { "release" } else { "debug" }
$binDir = Join-Path $TargetDir $profileDir
$binaries = @(
    @{ Name = "hrafnspan-agent.exe";   Path = Join-Path $binDir "hrafnspan-agent.exe" },
    @{ Name = "hrafnspan-viewer.exe";  Path = Join-Path $binDir "hrafnspan-viewer.exe" },
    @{ Name = "hrafnspan-service.exe"; Path = Join-Path $binDir "hrafnspan-service.exe" },
    @{ Name = "hrafnspan-setup.exe";   Path = Join-Path $binDir "hrafnspan-setup.exe" },
    @{ Name = "hrafnspan-elevate.exe"; Path = Join-Path $binDir "hrafnspan-elevate.exe" },
    @{ Name = "hrafnspan-shell.exe";   Path = $ShellExe }
)
$panelExe = Join-Path $repo "build\agentui\bin\hrafnspan-agentui.exe"
if (Test-Path -LiteralPath $panelExe) {
    $binaries += @{ Name = "hrafnspan-agentui.exe"; Path = $panelExe }
}
foreach ($b in $binaries) {
    if (-not (Test-Path -LiteralPath $b.Path)) { throw ("缺少 " + $b.Path) }
}

$stageName = "hrafnspan-" + $Version + "-" + $Configuration + "-win64"
$stage = Join-Path $OutputDir $stageName
if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
$stage = (Resolve-Path -LiteralPath $stage).Path

$pdbExplicit = $PSBoundParameters.ContainsKey("IncludePdb")
$withPdb = if ($NoPdb) {
    $false
} elseif ($pdbExplicit) {
    [bool]$IncludePdb
} else {
    $Configuration -eq "release"
}
$pdbDir = $null
$pdbZip = $null
if ($withPdb) {
    $pdbDir = Join-Path $OutputDir ($stageName + "-pdb")
    $pdbZip = Join-Path $OutputDir ($stageName + "-pdb.zip")
}

# 外壳与控制端必须同目录，外壳按 exe 同级目录找 hrafnspan-viewer.exe。
Step "摆二进制" {
    foreach ($b in $binaries) {
        Copy-Item -LiteralPath $b.Path -Destination (Join-Path $stage $b.Name) -Force
    }
    Copy-Item -LiteralPath (Join-Path $repo "LICENSE") -Destination (Join-Path $stage "LICENSE") -Force
    Copy-Item -LiteralPath (Join-Path $repo "NOTICE") -Destination (Join-Path $stage "NOTICE") -Force
    Copy-Item -LiteralPath (Join-Path $repo "README.md") -Destination (Join-Path $stage "README.md") -Force
    $binaries | ForEach-Object { "  " + $_.Name + "  " + [math]::Round((Get-Item -LiteralPath $_.Path).Length / 1MB, 1) + " MB" }
}

if ($withPdb) {
    Step "收集 PDB 符号" {
        if (Test-Path -LiteralPath $pdbDir) { Remove-Item -LiteralPath $pdbDir -Recurse -Force }
        New-Item -ItemType Directory -Force -Path $pdbDir | Out-Null
        $r = Copy-HrafnspanPdb -ExePath @($binaries | ForEach-Object { $_.Path }) -OutDir $pdbDir
        foreach ($i in $r.Items) {
            if ($i.Copied) {
                "  " + $i.Exe + " -> " + $i.Pdb + "  " + [math]::Round($i.Bytes / 1MB, 1) + " MB"
            } else {
                Write-Warning ("没有 PDB：" + $i.Exe + "（这个二进制的崩溃栈只能到地址）")
            }
        }
        if (@($r.Copied).Count -eq 0) {
            throw ("一个 PDB 都没找到（" + $binDir + "）：确认用的是 MSVC 工具链，且 Cargo.toml 没把 strip 设成 symbols/true")
        }
        $tab = [string][char]9
        $manifest = @()
        $manifest += ("# Hrafnspan " + $Version + "（" + $Configuration + "）PDB 符号包")
        $manifest += ("# 生成时间：" + (Get-Date -Format "yyyy-MM-dd HH:mm:ss"))
        $manifest += "# 文件名保持 PE 里 CodeView 记录的原样，不要改名（改名后调试器按名字找不到符号）。"
        $manifest += "# windbg：.sympath+ <本目录> 然后 .reload。"
        $manifest += "#"
        $manifest += (@("exe", "pdb", "bytes", "sha256") -join $tab)
        foreach ($i in $r.Items) {
            if ($i.Copied) {
                $manifest += (@($i.Exe, $i.Pdb, $i.Bytes, $i.Sha256) -join $tab)
            } else {
                $manifest += (@($i.Exe, "(none)", "", "") -join $tab)
            }
        }
        $utf8bom = New-Object System.Text.UTF8Encoding($true)
        [System.IO.File]::WriteAllText((Join-Path $pdbDir "PDB-MANIFEST.txt"), (($manifest -join [Environment]::NewLine) + [Environment]::NewLine), $utf8bom)
        $pdbDirReal = (Get-Item -LiteralPath $pdbDir).FullName
        $sums = @()
        Get-ChildItem -LiteralPath $pdbDir -Recurse -File | Sort-Object FullName | ForEach-Object {
            if ($_.Name -eq "SHA256SUMS.txt") { return }
            $rel = $_.FullName.Substring($pdbDirReal.Length + 1).Replace("\", "/")
            $sums += ((Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLower() + "  " + $rel)
        }
        [System.IO.File]::WriteAllLines((Join-Path $pdbDir "SHA256SUMS.txt"), $sums)
        $sumMb = (@(Get-ChildItem -LiteralPath $pdbDir -Filter *.pdb | Measure-Object -Property Length -Sum).Sum) / 1MB
        "  " + @($r.Copied).Count + " 份符号，" + [math]::Round($sumMb, 1) + " MB"
    }
}

# rinui 目录按 --rinui > 环境变量 > exe 同级 > 源码树查找，必须随包带上。
$shellDir = Split-Path -Parent $ShellExe
$rinuiSrc = Join-Path $shellDir "rinui"
Step "摆 RinUI" {
    if (-not (Test-Path -LiteralPath (Join-Path $rinuiSrc "RinUI\qmldir"))) {
        throw ("缺少 RinUI 模块目录 " + $rinuiSrc + "；先跑 scripts\build-ui.ps1（它的 POST_BUILD 会复制）")
    }
    Copy-Item -LiteralPath $rinuiSrc -Destination (Join-Path $stage "rinui") -Recurse -Force
    "  rinui\RinUI 已就位（" + (@(Get-ChildItem -LiteralPath (Join-Path $stage "rinui") -Recurse -File).Count) + " 个文件）"
}

Step "部署 Qt 运行时" {
    $wind = Join-Path $QtRoot "bin\windeployqt.exe"
    if (-not (Test-Path -LiteralPath $wind)) { throw ("找不到 windeployqt: " + $wind) }
    $shellInStage = Join-Path $stage "hrafnspan-shell.exe"
    $deployArgs = @(
        $shellInStage,
        "--no-translations",
        "--include-plugins", "qico",
        "--qmldir", (Join-Path $repo "ui\shell\qml")
    )
    & $wind @deployArgs | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "windeployqt 失败" }
    $deployRinui = @(
        $shellInStage,
        "--no-translations",
        "--qmldir", $rinuiSrc
    )
    & $wind @deployRinui | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "windeployqt（RinUI 依赖）失败" }
    $redist = @(Get-ChildItem -Path "C:\Program Files\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT" -Directory -ErrorAction SilentlyContinue)
    $crt = if ($redist.Count -gt 0) { $redist[-1] } else { $null }
    if ($null -eq $crt) {
        $redist = @(Get-ChildItem -Path "C:\Program Files\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT" -Directory -ErrorAction SilentlyContinue)
        $crt = if ($redist.Count -gt 0) { $redist[-1] } else { $null }
    }
    if ($null -ne $crt) {
        Get-ChildItem -LiteralPath $crt.FullName -Filter "*.dll" | ForEach-Object {
            Copy-Item -LiteralPath $_.FullName -Destination $stage -Force
        }
        "  MSVC 运行库 " + (@(Get-ChildItem -LiteralPath $crt.FullName -Filter "*.dll").Count) + " 个"
    } else {
        Write-Warning "找不到 MSVC 运行库目录，分发包可能在没装 VC++ 运行库的机器上起不来"
    }
    $qtDlls = @(Get-ChildItem -LiteralPath $stage -Filter "Qt6*.dll")
    if ($qtDlls.Count -eq 0) { throw "windeployqt 没有拷出 Qt6 运行库" }
    "  Qt6 运行库 " + $qtDlls.Count + " 个"

    $required = @(
        @{ Path = "platforms\qwindows.dll";        What = "Qt 平台插件（没有它连窗口都建不起来）" },
        @{ Path = "styles\qmodernwindowsstyle.dll"; What = "Qt 原生控件样式（文件对话框/托盘菜单）" },
        @{ Path = "qml\QtQuick\Controls\Basic\qmldir"; What = "QML Basic 控件（Main.qml 兜底界面）" },
        @{ Path = "qml\QtQuick\Effects\qmldir";    What = "QtQuick.Effects（RinUI 阴影）" },
        @{ Path = "qml\QtQuick\Shapes\qmldir";     What = "QtQuick.Shapes（RinUI 图形）" },
        @{ Path = "qml\Qt5Compat\GraphicalEffects\qmldir"; What = "Qt5Compat.GraphicalEffects（RinUI import）" },
        @{ Path = "rinui\RinUI\qmldir";            What = "RinUI 模块（Fluent 界面）" }
    )
    foreach ($r in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $stage $r.Path))) {
            throw ("分发包缺少 " + $r.Path + "：" + $r.What)
        }
    }
    "  运行时集合齐全（platforms / styles / qml.QtQuick.Controls.Basic / Qt5Compat / rinui）"
}

Step "写快速上手" {
    $quickDoc = Join-Path $repo "docs\QUICKSTART.md"
    if (-not (Test-Path -LiteralPath $quickDoc)) { throw ("缺少 " + $quickDoc + "：快速上手只有这一份源文件") }
    $markdown = [System.IO.File]::ReadAllText($quickDoc, [System.Text.Encoding]::UTF8)
    $bt = [string][char]96
    $plain = @()
    foreach ($line in ($markdown -split "\r?\n")) {
        $t = $line
        $t = [regex]::Replace($t, '^#{1,6}\s+', '')
        $t = [regex]::Replace($t, '\[([^\]]+)\]\(([^)]+)\)', '$1 ($2)')
        $t = [regex]::Replace($t, '\*\*([^*]+)\*\*', '$1')
        $t = [regex]::Replace($t, ('' + $bt + '([^' + $bt + ']+)' + $bt), '$1')
        $fence = $bt + $bt + $bt
        if ($t.StartsWith($fence)) { continue }
        $plain += $t.TrimEnd()
    }
    $quick = @(("Hrafnspan " + $Version + "（" + $Configuration + "）"))
    $quick += ""
    $quick += $plain
    [System.IO.File]::WriteAllText((Join-Path $stage "QUICKSTART.txt"), ($quick -join [Environment]::NewLine))
    "  QUICKSTART.txt 来自 docs\QUICKSTART.md（" + $plain.Count + " 行）"
}

Step "生成校验和" {
    $lines = @()
    Get-ChildItem -LiteralPath $stage -Recurse -File | Sort-Object FullName | ForEach-Object {
        if ($_.Name -eq "SHA256SUMS.txt") { return }
        $rel = $_.FullName.Substring($stage.Length + 1).Replace("\", "/")
        $hash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLower()
        $lines += ($hash + "  " + $rel)
    }
    [System.IO.File]::WriteAllLines((Join-Path $stage "SHA256SUMS.txt"), $lines)
    "  " + $lines.Count + " 个文件已计算摘要"
}

# 包内保持「解压即用、只依赖系统 PATH」的形状，发布验证按这个形状检查。
Step "压缩" {
    New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
    $zip = Join-Path $OutputDir ($stageName + ".zip")
    if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
    Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip -CompressionLevel Optimal
    $item = Get-Item -LiteralPath $zip
    $zipHash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLower()
    [System.IO.File]::WriteAllText((Join-Path $OutputDir ($stageName + ".zip.sha256")), ($zipHash + "  " + $item.Name + [Environment]::NewLine))
    "  " + $item.Name + "  " + [math]::Round($item.Length / 1MB, 1) + " MB"
    "  sha256 " + $zipHash
    Write-Output ("DIR=" + $stage)
    Write-Output ("ZIP=" + $item.FullName)
    Write-Output ("SHA256=" + $zipHash)
    Write-Output ("DIST=" + $item.FullName)
}

if ($withPdb) {
    Step "压缩 PDB 包" {
        if (Test-Path -LiteralPath $pdbZip) { Remove-Item -LiteralPath $pdbZip -Force }
        Compress-Archive -Path (Join-Path $pdbDir "*") -DestinationPath $pdbZip -CompressionLevel Optimal
        $pdbItem = Get-Item -LiteralPath $pdbZip
        $pdbHash = (Get-FileHash -LiteralPath $pdbZip -Algorithm SHA256).Hash.ToLower()
        [System.IO.File]::WriteAllText((Join-Path $OutputDir ($stageName + "-pdb.zip.sha256")), ($pdbHash + "  " + $pdbItem.Name + [Environment]::NewLine))
        "  " + $pdbItem.Name + "  " + [math]::Round($pdbItem.Length / 1MB, 1) + " MB"
        "  sha256 " + $pdbHash
    }
} else {
    $pdbSkipWhy = if ($NoPdb) { "-NoPdb" } else { "debug 默认不出；要符号加 -IncludePdb" }
    Write-Host ("  （跳过 PDB 符号包：" + $pdbSkipWhy + "）")
}

if ($withPdb -and (Test-Path -LiteralPath $pdbZip)) {
    Write-Output ("PDB_DIR=" + $pdbDir)
    Write-Output ("PDB_ZIP=" + $pdbZip)
    Write-Output ("PDB_ZIP_SHA256=" + ((Get-FileHash -LiteralPath $pdbZip -Algorithm SHA256).Hash.ToLower()))
}
