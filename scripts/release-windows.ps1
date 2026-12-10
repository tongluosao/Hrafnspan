# Windows 发布包：Rust release → Qt 外壳 → 收运行库 → Inno 安装包（主程序 Hrafnspan.exe，GUI 子系统）。
# 前提：Inno Setup 与 windeployqt 可用，Qt 外壳已构建。
# 产出：dist\release-<ver>\hrafnspan-<ver>-portable-win64.zip（便携版）与 dist\installer-<ver>\hrafnspan-<ver>-setup-win64.exe（安装版），末尾打印 SHA-256。
param(
    [string]$Version = "",
    [string]$QtRoot = $env:QT_ROOT,
    [string]$CargoTarget = '',
    [string]$UiBuildDir = '',
    [string]$OutRoot = '',
    [string]$Iscc = '',
    [string]$ExeName = 'Hrafnspan.exe',
    [switch]$NoLegacyName,
    [switch]$SkipRust,
    [switch]$SkipUi,
    # 打包机不装 Qt 时，复用一个已部署好 Qt 运行时的目录（CI 里由 UI job 产出）。
    [string]$PredeployedQt = '',
    [switch]$SkipInstaller,
    # CI 首次构建需要联网拉 crates；本地默认仍用 --offline 保证可复现。
    [switch]$AllowNetwork,
    [Alias('Pdb')][switch]$IncludePdb,
    [switch]$NoPdb,
    # 出包后可跑 verify-release.ps1 做安装/断言/卸载端到端验收。
    [switch]$Verify,
    [switch]$KeepStage
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $QtRoot -and -not $PredeployedQt) { throw '未设置 QT_ROOT：请设置 QT_ROOT 环境变量指向 Qt 的 msvc2022_64 目录（或用 -QtRoot 传入）' }
if (-not $CargoTarget) {
    if ($env:CARGO_TARGET_DIR) { $CargoTarget = $env:CARGO_TARGET_DIR } else { $CargoTarget = Join-Path $repo 'target' }
}
if (-not $UiBuildDir) { $UiBuildDir = Join-Path $repo 'build\ui-release' }
if (-not $OutRoot) { $OutRoot = Join-Path $repo 'dist' }
if (-not $Iscc) {
    if ($env:INNO_SETUP) {
        $Iscc = if (Test-Path -LiteralPath (Join-Path $env:INNO_SETUP 'ISCC.exe')) { Join-Path $env:INNO_SETUP 'ISCC.exe' } else { $env:INNO_SETUP }
    } else {
        $isccCmd = Get-Command ISCC.exe -ErrorAction SilentlyContinue
        if ($isccCmd) { $Iscc = $isccCmd.Source }
    }
}
$sw = [System.Diagnostics.Stopwatch]::StartNew()
# 发布根目录先绝对化，否则 $stage 变相对路径后按长度截断会错。
$OutRoot = [System.IO.Path]::GetFullPath($OutRoot)

# 点源会执行对方的 param 块，先保存本脚本的主程序名。
$releaseExeName = $ExeName
. (Join-Path $PSScriptRoot 'collect-pdb.ps1')
$ExeName = $releaseExeName

function Assert-VddPayload([string]$dir) {
    $sums = Join-Path $dir 'SHA256SUMS'
    if (-not (Test-Path -LiteralPath $sums)) { throw ('缺少哈希清单：' + $sums) }
    $bad = @()
    foreach ($line in Get-Content -LiteralPath $sums) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        if ($line -notmatch '^([0-9a-fA-F]{64})\s+\*?(\S+)$') { $bad += ('格式不对：' + $line); continue }
        $want = $Matches[1].ToLower()
        $name = $Matches[2]
        $file = Join-Path $dir $name
        if (-not (Test-Path -LiteralPath $file)) { $bad += ($name + ' 缺失'); continue }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLower()
        if ($actual -ne $want) { $bad += ($name + ' 哈希不符（磁盘 ' + $actual + '）') }
    }
    if ($bad.Count -gt 0) { throw ('third_party\vdd 校验失败（' + $dir + '）：' + ($bad -join '; ')) }
}

function Step([string]$name, [scriptblock]$body) {
    Write-Host ''
    Write-Host ('== ' + $name + ' ==') -ForegroundColor Cyan
    $t = [System.Diagnostics.Stopwatch]::StartNew()
    & $body
    Write-Host ('   (' + [math]::Round($t.Elapsed.TotalSeconds, 1) + ' s)') -ForegroundColor DarkGray
}

if (-not $Version) {
    $line = (Select-String -Path (Join-Path $repo 'Cargo.toml') -Pattern '^version = ' | Select-Object -First 1).Line
    $Version = ($line -split [char]34)[1]
}
if ($Version -notmatch '^([0-9]+)\.([0-9]+)\.([0-9]+)$') { throw ('版本号必须是三段式 x.y.z：' + $Version) }
$version4 = $Version + '.0'   # PE 版本资源要四段

$stageName = 'hrafnspan-' + $Version + '-portable-win64'
$stage = Join-Path (Join-Path $OutRoot ('release-' + $Version)) $stageName
$installerDir = Join-Path $OutRoot ('installer-' + $Version)
$pdbDir = Join-Path (Split-Path -Parent $stage) ($stageName + '-pdb')
$pdbZipPath = $pdbDir + '.zip'

$withPdb = $true
if ($NoPdb) { $withPdb = $false }
elseif ($PSBoundParameters.ContainsKey("IncludePdb")) { $withPdb = [bool]$IncludePdb }

Write-Host ('Hrafnspan Windows 发布 版本=' + $Version)
Write-Host ('  仓库     = ' + $repo)
Write-Host ('  发布目录 = ' + $stage)
Write-Host ('  安装包   = ' + $installerDir)

$env:CARGO_TARGET_DIR = $CargoTarget
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
$cargo = if ($cargoCmd) { $cargoCmd.Source } else { $null }
if (-not $cargo -and -not $SkipRust) { throw '找不到 cargo：请安装 Rust 工具链（rustup）并确保 cargo 在 PATH 中' }

if (-not $SkipRust) {
    Step '构建 Rust release（agent/viewer/service/setup）' {
        $pkgs = @('hrafnspan-agent', 'hrafnspan-viewer', 'hrafnspan-service', 'hrafnspan-setup', 'hrafnspan-elevate')
        $args = @('build')
        if (-not $AllowNetwork) { $args += '--offline' }
        $args += '--release'
        $args += ($pkgs | ForEach-Object { @('-p', $_) })
        & $cargo @args
        if ($LASTEXITCODE -ne 0) { throw 'cargo build 失败' }
    }
} else {
    Write-Host '  (跳过 Rust 构建)' -ForegroundColor DarkGray
}

$binDir = Join-Path $CargoTarget 'release'
foreach ($n in 'hrafnspan-agent.exe', 'hrafnspan-viewer.exe', 'hrafnspan-service.exe', 'hrafnspan-setup.exe', 'hrafnspan-elevate.exe') {
    $p = Join-Path $binDir $n
    if (-not (Test-Path -LiteralPath $p)) { throw ('缺少 ' + $p + '（Rust release 没构建？去掉 -SkipRust）') }
}

if (-not $SkipUi) {
    Step '构建 Qt 外壳（独立构建目录）' {
        & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'build-ui.ps1') -BuildDir $UiBuildDir
        if ($LASTEXITCODE -ne 0) { throw 'build-ui.ps1 失败' }
    }
} else {
    Write-Host '  (跳过外壳构建)' -ForegroundColor DarkGray
}

$uiBin = Join-Path $UiBuildDir 'bin'
$shellExe = $null
foreach ($n in 'Hrafnspan.exe', 'hrafnspan-shell.exe') {
    $cand = Join-Path $uiBin $n
    if (Test-Path -LiteralPath $cand) { $shellExe = $cand; break }
}
if ($null -eq $shellExe) {
    throw ('找不到外壳产物，查找过：' + (Join-Path $uiBin 'Hrafnspan.exe') + ' 与 ' + (Join-Path $uiBin 'hrafnspan-shell.exe'))
}
$builtName = Split-Path -Leaf $shellExe
$shellTime = (Get-Item -LiteralPath $shellExe).LastWriteTime
Write-Host ('  外壳产物 = ' + $shellExe + '  (' + [math]::Round((Get-Item -LiteralPath $shellExe).Length / 1KB) + ' KB，' + $shellTime.ToString('yyyy-MM-dd HH:mm') + ')')
$qmlNewest = Get-ChildItem -LiteralPath (Join-Path $repo 'ui\shell\qml') -Recurse -File |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1
if ($qmlNewest) { Write-Host ('  最新 QML = ' + $qmlNewest.Name + '（' + $qmlNewest.LastWriteTime.ToString('yyyy-MM-dd HH:mm') + '）') }

$script:pdbZip = $null
Step '收集 PDB 调试符号（发布符号包）' {
    if (-not $withPdb) {
        Write-Host '  (跳过 PDB 符号包：-NoPdb)' -ForegroundColor DarkGray
        return
    }
    if (Test-Path -LiteralPath $pdbDir) { Remove-Item -LiteralPath $pdbDir -Recurse -Force }
    $symbolExes = @(
        'hrafnspan-agent.exe',
        'hrafnspan-viewer.exe',
        'hrafnspan-service.exe',
        'hrafnspan-elevate.exe',
        'hrafnspan-setup.exe'
    ) | ForEach-Object { Join-Path $binDir $_ }
    $symbolExes += $shellExe
    $r = Copy-HrafnspanPdb -ExePath $symbolExes -OutDir $pdbDir
    $copied = @($r.Copied)
    if ($copied.Count -eq 0) {
        Write-Warning ('没有找到任何 PDB，跳过符号包：' + $binDir)
        return
    }
    if (@($r.Missing).Count -gt 0) {
        Write-Warning ('这些二进制没有 PDB（不影响主包）：' + (@($r.Missing) -join ', '))
    }
    $manifest = @($r.Items | ForEach-Object {
        if ($_.Copied) { $_.Exe + ' -> ' + $_.Pdb + '  sha256=' + $_.Sha256 }
        else { $_.Exe + ' -> (missing)' }
    })
    [System.IO.File]::WriteAllLines((Join-Path $pdbDir 'PDB-MANIFEST.txt'), $manifest, [System.Text.UTF8Encoding]::new($false))
    $sums = @(Get-ChildItem -LiteralPath $pdbDir -File |
        Where-Object { $_.Name -ne 'PDB-MANIFEST.txt' -and $_.Name -ne 'SHA256SUMS.txt' } |
        Sort-Object Name |
        ForEach-Object { (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLower() + '  ' + $_.Name })
    [System.IO.File]::WriteAllLines((Join-Path $pdbDir 'SHA256SUMS.txt'), $sums, [System.Text.UTF8Encoding]::new($false))
    if (Test-Path -LiteralPath $pdbZipPath) { Remove-Item -LiteralPath $pdbZipPath -Force }
    Compress-Archive -Path (Join-Path $pdbDir '*') -DestinationPath $pdbZipPath -CompressionLevel Optimal
    $pdbHash = (Get-FileHash -LiteralPath $pdbZipPath -Algorithm SHA256).Hash.ToLower()
    [System.IO.File]::WriteAllText($pdbZipPath + '.sha256', ($pdbHash + '  ' + (Split-Path -Leaf $pdbZipPath) + [Environment]::NewLine), [System.Text.UTF8Encoding]::new($false))
    $script:pdbZip = $pdbZipPath
    Write-Host ('  ' + (Split-Path -Leaf $pdbZipPath) + '  ' + [math]::Round((Get-Item -LiteralPath $pdbZipPath).Length / 1MB, 1) + ' MB  ' + $copied.Count + ' 个 PDB')
}

function Get-PeSubsystem([string]$path) {
    $fs = [System.IO.File]::Open($path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read)
    try {
        $br = New-Object System.IO.BinaryReader($fs)
        $fs.Position = 0x3C
        $lfanew = $br.ReadInt32()
        if ($lfanew -le 0 -or ($lfanew + 0x60) -gt $fs.Length) { throw ('不是合法 PE：' + $path) }
        $fs.Position = $lfanew + 0x18 + 0x44
        return [int]$br.ReadUInt16()
    } finally { $fs.Dispose() }
}
function Set-PeSubsystemWindows([string]$path) {
    $fs = [System.IO.File]::Open($path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite)
    try {
        $br = New-Object System.IO.BinaryReader($fs)
        $fs.Position = 0x3C
        $lfanew = $br.ReadInt32()
        $fs.Position = $lfanew + 0x18 + 0x44
        $bw = New-Object System.IO.BinaryWriter($fs)
        $bw.Write([uint16]2)
        $bw.Flush()
    } finally { $fs.Dispose() }
}

if ((Test-Path -LiteralPath $stage) -and -not $KeepStage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
$stage = (Resolve-Path -LiteralPath $stage).Path
# -KeepStage may reuse a directory made before relay moved to the server project.
foreach ($legacyRelay in 'hrafnspan-relay.exe', 'openremote-relay.exe') {
    $legacyRelayPath = Join-Path $stage $legacyRelay
    if (Test-Path -LiteralPath $legacyRelayPath -PathType Leaf) {
        Remove-Item -LiteralPath $legacyRelayPath -Force
    }
}
$stagedExe = Join-Path $stage $ExeName

Step '摆二进制与文档' {
    foreach ($n in 'hrafnspan-agent.exe', 'hrafnspan-viewer.exe', 'hrafnspan-service.exe', 'hrafnspan-setup.exe', 'hrafnspan-elevate.exe') {
        Copy-Item -LiteralPath (Join-Path $binDir $n) -Destination (Join-Path $stage $n) -Force
    }
    Copy-Item -LiteralPath $shellExe -Destination (Join-Path $stage $ExeName) -Force
    if ($builtName -eq 'hrafnspan-shell.exe' -and $ExeName -ne 'hrafnspan-shell.exe' -and -not $NoLegacyName) {
        Copy-Item -LiteralPath $shellExe -Destination (Join-Path $stage 'hrafnspan-shell.exe') -Force
        Write-Host '  hrafnspan-shell.exe 兼容副本已放（给 crates/hrafnspan-setup 的安装按钮用）'
    }
    foreach ($d in 'LICENSE', 'NOTICE', 'README.md') {
        Copy-Item -LiteralPath (Join-Path $repo $d) -Destination (Join-Path $stage $d) -Force
    }
    $quick = Join-Path $repo 'docs\QUICKSTART.md'
    if (Test-Path -LiteralPath $quick) { Copy-Item -LiteralPath $quick -Destination (Join-Path $stage 'QUICKSTART.md') -Force }

    # 驱动哈希不符直接 throw：不接受未审核的二进制进包。
    $vddSrc = Join-Path $repo 'third_party\vdd'
    if (-not (Test-Path -LiteralPath $vddSrc)) { throw ('缺少第三方 VDD 载荷：' + $vddSrc) }
    Assert-VddPayload $vddSrc
    $vddDst = Join-Path $stage 'third_party\vdd'
    Copy-Item -LiteralPath $vddSrc -Destination $vddDst -Recurse -Force
    Assert-VddPayload $vddDst
    Write-Host '  third_party\vdd：4 个文件已放，SHA256 校验通过'

    $rinuiSrc = Join-Path (Split-Path -Parent $shellExe) 'rinui'
    # 打包机只拿得到预部署目录时，RinUI 从那里取（CI 的外壳 artifact 只带 bin 下的 exe）。
    if (-not (Test-Path -LiteralPath (Join-Path $rinuiSrc 'RinUI\qmldir')) -and $PredeployedQt) {
        $fallback = Join-Path $PredeployedQt 'rinui'
        if (Test-Path -LiteralPath (Join-Path $fallback 'RinUI\qmldir')) { $rinuiSrc = $fallback }
    }
    if (-not (Test-Path -LiteralPath (Join-Path $rinuiSrc 'RinUI\qmldir'))) {
        throw ('缺少 RinUI 模块 ' + $rinuiSrc + '；先跑 scripts\build-ui.ps1（POST_BUILD 会复制）')
    }
    Copy-Item -LiteralPath $rinuiSrc -Destination (Join-Path $stage 'rinui') -Recurse -Force
    Write-Host ('  rinui\RinUI：' + (@(Get-ChildItem -LiteralPath (Join-Path $stage 'rinui') -Recurse -File).Count) + ' 个文件')

    $stageScripts = Join-Path $stage 'scripts'
    New-Item -ItemType Directory -Force -Path $stageScripts | Out-Null
    $fwScript = Join-Path $repo 'scripts\allow-firewall.ps1'
    if (-not (Test-Path -LiteralPath $fwScript)) { throw ('缺少防火墙脚本 ' + $fwScript) }
    Copy-Item -LiteralPath $fwScript -Destination (Join-Path $stageScripts 'allow-firewall.ps1') -Force
    Write-Host '  scripts\allow-firewall.ps1：已放'
}

Step '写入 BUILD-INFO.txt（构建溯源）' {
    $gitCommit = ((& git -C $repo rev-parse --short HEAD) -join '')
    $worktreeState = if ((& git -C $repo status --porcelain --untracked-files=normal)) { 'dirty' } else { 'clean' }
    $sourceLines = @(& git -C $repo -c core.quotepath=false ls-files --cached --others --exclude-standard |
        Sort-Object -Unique | Where-Object { $_ -match '^(crates/|ui/|scripts/|Cargo\.(toml|lock)$)' } |
        ForEach-Object {
            $sourcePath = Join-Path $repo $_
            if (Test-Path -LiteralPath $sourcePath -PathType Leaf) {
                (Get-FileHash -LiteralPath $sourcePath -Algorithm SHA256).Hash.ToLower() + '  ' + $_
            }
        })
    $sourceManifest = Join-Path $stage 'SOURCE-SHA256SUMS.txt'
    [System.IO.File]::WriteAllText($sourceManifest, ($sourceLines -join "`n") + "`n", [System.Text.UTF8Encoding]::new($false))
    $sourceHash = (Get-FileHash -LiteralPath $sourceManifest -Algorithm SHA256).Hash.ToLower()
    $qmlNote = '无'
    if ($qmlNewest) { $qmlNote = $qmlNewest.Name + '（' + $qmlNewest.LastWriteTime.ToString('yyyy-MM-dd HH:mm') + '）' }
    $buildLines = @(
        ('产品：Hrafnspan ' + $Version),
        ('版本资源：' + $Version + '.0'),
        ('构建时间：' + (Get-Date -Format 'yyyy-MM-dd HH:mm:ss')),
        ('git HEAD：' + $gitCommit),
        ('工作区：' + $worktreeState),
        ('打包时源码清单 SHA256：' + $sourceHash),
        ('最新 QML 改动：' + $qmlNote),
        ('外壳 exe 时间：' + $shellTime.ToString('yyyy-MM-dd HH:mm')),
        ('主程序文件名：' + $ExeName),
        ('PE 子系统：WINDOWS(GUI)，双击无控制台黑框'),
        ('构建脚本：scripts\release-windows.ps1')
    )
    $enc = New-Object System.Text.UTF8Encoding($true)
    [System.IO.File]::WriteAllText((Join-Path $stage 'BUILD-INFO.txt'), (($buildLines -join [Environment]::NewLine) + [Environment]::NewLine), $enc)
    Write-Host ('  BUILD-INFO.txt：git ' + $gitCommit + ' / 最新 QML ' + $qmlNote)
}

Step '部署 Qt 运行时' {
    if ($PredeployedQt) {
        if (-not (Test-Path -LiteralPath $PredeployedQt)) { throw ('找不到预部署的 Qt 运行时目录：' + $PredeployedQt) }
        # robocopy 覆盖合并到发布目录（Copy-Item -Recurse 遇到已存在子目录会嵌套）。
        & robocopy $PredeployedQt $stage /E /NFL /NDL /NJH /NJS /NP | Out-Null
        if ($LASTEXITCODE -ge 8) { throw ('复制预部署 Qt 运行时失败（robocopy 退出码 ' + $LASTEXITCODE + '）') }
        Write-Host ('  (复用 UI job 预部署的 Qt 运行时：' + $PredeployedQt + ')')
    } else {
        $wind = Join-Path $QtRoot 'bin\windeployqt.exe'
        if (-not (Test-Path -LiteralPath $wind)) { throw ('找不到 windeployqt：' + $wind) }

        & $wind $stagedExe --no-translations --include-plugins qico --qmldir (Join-Path $repo 'ui\shell\qml') | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'windeployqt（外壳）失败' }

        & $wind $stagedExe --no-translations --qmldir (Join-Path $stage 'rinui') | Out-Null
        if ($LASTEXITCODE -ne 0) { throw 'windeployqt（RinUI 依赖）失败' }
    }

    # 用 vswhere 枚举所有 VS 安装，再退到 Program Files 通配；不写死盘符（CI 与其他机器的 VS 路径不同）。
    $redistPatterns = @()
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere) {
        foreach ($vsRoot in @(& $vswhere -all -products * -property installationPath 2>$null)) {
            if ($vsRoot) { $redistPatterns += (Join-Path $vsRoot.Trim() 'VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT') }
        }
    }
    $redistPatterns += @(
        (Join-Path $env:ProgramFiles 'Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT'),
        (Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT')
    )
    $redist = @()
    foreach ($pattern in $redistPatterns) {
        if ($redist.Count -gt 0) { break }
        $redist = @(Get-ChildItem -Path $pattern -Directory -ErrorAction SilentlyContinue | Sort-Object FullName)
    }
    if ($redist.Count -gt 0) {
        $crt = $redist[-1]
        Get-ChildItem -LiteralPath $crt.FullName -Filter '*.dll' | ForEach-Object {
            Copy-Item -LiteralPath $_.FullName -Destination $stage -Force
        }
        Write-Host ('  MSVC 运行库 ' + (@(Get-ChildItem -LiteralPath $crt.FullName -Filter '*.dll').Count) + ' 个（' + $crt.Name + '）')
    } else {
        Write-Warning '找不到 MSVC Redist 目录，未装 VC++ 运行库的机器上可能起不来'
    }

    # 运行时集合断言：缺目录时表现为打不开窗口/崩在 QML，而非可读报错。
    $required = @(
        @{ Path = 'platforms\qwindows.dll';                 What = 'Qt 平台插件' },
        @{ Path = 'styles\qmodernwindowsstyle.dll';          What = 'Qt 原生控件样式' },
        @{ Path = 'qml\QtQuick\Controls\Basic\qmldir';       What = 'QML Basic 控件（兜底界面）' },
        @{ Path = 'qml\QtQuick\Effects\qmldir';              What = 'QtQuick.Effects（RinUI 阴影）' },
        @{ Path = 'qml\QtQuick\Shapes\qmldir';               What = 'QtQuick.Shapes（RinUI 图形）' },
        @{ Path = 'qml\Qt5Compat\GraphicalEffects\qmldir';   What = 'Qt5Compat.GraphicalEffects（RinUI import）' },
        @{ Path = 'rinui\RinUI\qmldir';                      What = 'RinUI 模块' }
    )
    foreach ($r in $required) {
        if (-not (Test-Path -LiteralPath (Join-Path $stage $r.Path))) { throw ('发布目录缺少 ' + $r.Path + '：' + $r.What) }
    }
    $qtDlls = @(Get-ChildItem -LiteralPath $stage -Filter 'Qt6*.dll')
    if ($qtDlls.Count -eq 0) { throw 'windeployqt 没有拷出 Qt6 运行库' }
    Write-Host ('  Qt6 运行库 ' + $qtDlls.Count + ' 个；运行时集合齐全')
}

Step '核对 GUI 子系统（无控制台黑框）' {
    $sub = Get-PeSubsystem $stagedExe
    if ($sub -eq 3) {
        Set-PeSubsystemWindows $stagedExe
        $sub = Get-PeSubsystem $stagedExe
        Write-Host '  PE 子系统原为 CONSOLE(3)，已改为 WINDOWS(2)（等价 editbin /SUBSYSTEM:WINDOWS）'
    }
    if ($sub -ne 2) { throw ('发布目录主程序子系统不是 GUI：' + $sub) }
    Write-Host ('  子系统 = WINDOWS(2)  ' + $stagedExe)
    $legacy = Join-Path $stage 'hrafnspan-shell.exe'
    if (Test-Path -LiteralPath $legacy) {
        if ((Get-PeSubsystem $legacy) -ne 2) { Set-PeSubsystemWindows $legacy }
    }
    $exeVersion = "$((Get-Item -LiteralPath $stagedExe).VersionInfo.FileVersion)".Trim()
    if (-not $exeVersion) {
        throw '主程序缺少 Windows 版本资源，请重新构建外壳后发布'
    } elseif (-not ($exeVersion -like ($Version + '*'))) {
        throw ('主程序 FileVersion=' + $exeVersion + ' 与版本 ' + $Version + ' 不一致')
    } else {
        Write-Host ('  主程序 FileVersion = ' + $exeVersion)
    }
}

Step '生成 SHA256SUMS.txt' {
    $lines = @()
    Get-ChildItem -LiteralPath $stage -Recurse -File | Sort-Object FullName | ForEach-Object {
        if ($_.Name -eq 'SHA256SUMS.txt') { return }
        $rel = $_.FullName.Substring($stage.Length + 1).Replace('\', '/')
        $lines += ((Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLower() + '  ' + $rel)
    }
    [System.IO.File]::WriteAllLines((Join-Path $stage 'SHA256SUMS.txt'), $lines)
    Write-Host ('  ' + $lines.Count + ' 个文件')
}

# Step 的脚本体在子作用域执行，写 $zip 只改到子作用域，需用脚本作用域变量。
$script:zip = $null
Step '压缩发布目录（分发备份）' {
    $script:zip = $stage + '.zip'
    if (Test-Path -LiteralPath $script:zip) { Remove-Item -LiteralPath $script:zip -Force }
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $script:zip -CompressionLevel Optimal
    Write-Host ('  ' + (Split-Path -Leaf $script:zip) + '  ' + [math]::Round((Get-Item -LiteralPath $script:zip).Length / 1MB, 1) + ' MB')
}

$script:setupExe = $null
if (-not $SkipInstaller) {
    Step '编译 Inno 安装包' {
        if (-not $Iscc) { throw '找不到 Inno Setup 编译器 ISCC.exe：请安装 Inno Setup，或设置 INNO_SETUP 环境变量指向 ISCC.exe' }
        if (-not (Test-Path -LiteralPath $Iscc)) { throw ('找不到 Inno Setup 编译器：' + $Iscc + '（检查 INNO_SETUP 环境变量或用 -Iscc 指定）') }
        $iss = Join-Path $repo 'installer\hrafnspan.iss'
        if (-not (Test-Path -LiteralPath $iss)) { throw ('缺少 Inno 脚本：' + $iss) }
        New-Item -ItemType Directory -Force -Path $installerDir | Out-Null
        & $Iscc ('/DAppVersion=' + $Version) ('/DVersionInfo4=' + $version4) ('/DShellExe=' + $ExeName) ('/DDistDir=' + $stage) ('/DOutDir=' + $installerDir) $iss | ForEach-Object { Write-Host ('  ' + $_) }
        if ($LASTEXITCODE -ne 0) { throw ('ISCC 编译失败，退出码 ' + $LASTEXITCODE) }

        $script:setupExe = Join-Path $installerDir ('hrafnspan-' + $Version + '-setup-win64.exe')
        if (-not (Test-Path -LiteralPath $script:setupExe)) { throw ('ISCC 报成功但没有产物：' + $script:setupExe) }
        # Inno 写入的字符串按固定宽度补空格，比较前必须 Trim。
        $vi = (Get-Item -LiteralPath $script:setupExe).VersionInfo
        $fileVersion = "$($vi.FileVersion)".Trim()
        $productName = "$($vi.ProductName)".Trim()
        if (-not ($fileVersion -like ($Version + '*'))) { throw ('安装包版本资源不对：FileVersion=' + $fileVersion + '，期望 ' + $version4) }
        if ($productName -ne 'Hrafnspan') { throw ('安装包 ProductName 不对：' + $productName) }
        Write-Host ('  ' + (Split-Path -Leaf $script:setupExe) + '  ' + [math]::Round((Get-Item -LiteralPath $script:setupExe).Length / 1MB, 1) + ' MB  版本=' + $fileVersion)
    }
}

$verifyResult = ''
if ($Verify -and $script:setupExe) {
    Step '端到端验收（scripts/verify-release.ps1）' {
        & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'verify-release.ps1') -Version $Version
        $verifyResult = if ($LASTEXITCODE -eq 0) { 'PASS' } else { 'FAIL' }
        if ($LASTEXITCODE -ne 0) { throw ('验收失败（见上方 FAIL 行）') }
    }
} elseif ($Verify) {
    Write-Warning '-Verify 需要安装包；本次用了 -SkipInstaller，验收跳过'
}

$zipHash = if ($script:zip -and (Test-Path -LiteralPath $script:zip)) { (Get-FileHash -LiteralPath $script:zip -Algorithm SHA256).Hash.ToLower() } else { '' }
Write-Host ''
Write-Host ('完成，用时 ' + [math]::Round($sw.Elapsed.TotalMinutes, 1) + ' 分钟') -ForegroundColor Green
Write-Output ('VERSION=' + $Version)
Write-Output ('DIST=' + $stage)
Write-Output ('ZIP=' + $script:zip)
Write-Output ('ZIP_SHA256=' + $zipHash)
if ($script:pdbZip) {
    $pdbHash = (Get-FileHash -LiteralPath $script:pdbZip -Algorithm SHA256).Hash.ToLower()
    Write-Output ('PDB_DIR=' + $pdbDir)
    Write-Output ('PDB_ZIP=' + $script:pdbZip)
    Write-Output ('PDB_ZIP_SHA256=' + $pdbHash)
    Write-Output ('PDB_MB=' + [math]::Round((Get-Item -LiteralPath $script:pdbZip).Length / 1MB, 1))
}
if ($script:setupExe) {
    $setupHash = (Get-FileHash -LiteralPath $script:setupExe -Algorithm SHA256).Hash.ToLower()
    Write-Output ('SETUP=' + $script:setupExe)
    Write-Output ('SETUP_SHA256=' + $setupHash)
    Write-Output ('SETUP_MB=' + [math]::Round((Get-Item -LiteralPath $script:setupExe).Length / 1MB, 1))
}
if ($verifyResult) { Write-Output ('VERIFY=' + $verifyResult) }
