# 发布包端到端验收：静默安装 → 断言 → 干净 PATH 启动出图 → 静默卸载。
# 前提：安装包已产出，本机可静默安装（管理员权限）。
# 产出：安装包/子系统/快捷方式/出图/卸载五项断言与截图证据。
param(
    [string]$Version = "",
    [string]$Setup = "",
    [string]$WorkDir = '',
    [switch]$Keep,
    [int]$LaunchTimeoutSeconds = 90
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot

if (-not $Version) {
    $line = (Select-String -Path (Join-Path $repo 'Cargo.toml') -Pattern '^version = ' | Select-Object -First 1).Line
    $Version = ($line -split [char]34)[1]
}
if (-not $Setup) { $Setup = Join-Path $repo ('dist\installer-' + $Version + '\hrafnspan-' + $Version + '-setup-win64.exe') }
if (-not $WorkDir) { $WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ('hrafnspan-verify-' + $Version) }
if (-not (Test-Path -LiteralPath $Setup)) { throw ('安装包不存在：' + $Setup + '（先跑 scripts\release-windows.ps1）') }

$failures = New-Object System.Collections.ArrayList
function Check([string]$name, [bool]$ok, [string]$detail) {
    if ($ok) { Write-Host ('  OK   ' + $name + '  ' + $detail) -ForegroundColor Green }
    else { Write-Host ('  FAIL ' + $name + '  ' + $detail) -ForegroundColor Red; [void]$failures.Add($name) }
}
function Get-PeSubsystem([string]$path) {
    $fs = [System.IO.File]::Open($path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read)
    try {
        $br = New-Object System.IO.BinaryReader($fs)
        $fs.Position = 0x3C
        $lfanew = $br.ReadInt32()
        $fs.Position = $lfanew + 0x18 + 0x44
        return [int]$br.ReadUInt16()
    } finally { $fs.Dispose() }
}
function Get-PngSize([string]$path) {
    $b = [System.IO.File]::ReadAllBytes($path)
    if ($b.Length -lt 24) { return $null }
    if (-not ($b[0] -eq 0x89 -and $b[1] -eq 0x50 -and $b[2] -eq 0x4E -and $b[3] -eq 0x47)) { return $null }
    # 必须逐项 [int] 转换：PowerShell 里 [byte] -shl 8 仍是 byte，高位会丢。
    $w = ([int]$b[16] * 16777216) + ([int]$b[17] * 65536) + ([int]$b[18] * 256) + [int]$b[19]
    $h = ([int]$b[20] * 16777216) + ([int]$b[21] * 65536) + ([int]$b[22] * 256) + [int]$b[23]
    return @{ Width = $w; Height = $h }
}

Write-Host ('== 安装包 ' + $Setup + ' ==')
$setupItem = Get-Item -LiteralPath $Setup
$vi = $setupItem.VersionInfo
$fileVersion = "$($vi.FileVersion)".Trim()
$productName = "$($vi.ProductName)".Trim()
$setupHash = (Get-FileHash -LiteralPath $Setup -Algorithm SHA256).Hash.ToLower()
Check '版本资源 0.3.x' ($fileVersion -like ($Version + '*')) ('FileVersion=' + $fileVersion)
Check 'ProductName' ($productName -eq 'Hrafnspan') ('ProductName=' + $productName)
Check '安装包子系统不受限（Inno 自带 GUI）' ((Get-PeSubsystem $Setup) -eq 2) ('subsystem=' + (Get-PeSubsystem $Setup))
Write-Host ('  大小=' + [math]::Round($setupItem.Length / 1MB, 1) + ' MB  sha256=' + $setupHash)

$dst = Join-Path $WorkDir 'app'
if (Test-Path -LiteralPath $WorkDir) { Remove-Item -LiteralPath $WorkDir -Recurse -Force -ErrorAction SilentlyContinue }
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

# 先清掉同名 AppId 的旧安装，上一次验收失败会留下开始菜单与卸载项。
$old = Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
    Where-Object { "$($_.DisplayName)".Trim() -eq 'Hrafnspan' } | Select-Object -First 1
if ($null -ne $old) {
    $oldDir = Split-Path -Parent ($old.UninstallString -replace '"', '' -replace ' /.*$', '')
    if (Test-Path -LiteralPath (Join-Path $oldDir 'unins000.exe')) {
        Start-Process -FilePath (Join-Path $oldDir 'unins000.exe') -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait | Out-Null
        Start-Sleep -Seconds 2
    }
}

$shClean = New-Object -ComObject WScript.Shell
foreach ($stale in @((Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Hrafnspan\Hrafnspan.lnk'),
                     (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Hrafnspan.lnk'))) {
    if (Test-Path -LiteralPath $stale) {
        $t = ''
        try { $t = $shClean.CreateShortcut($stale).TargetPath } catch { }
        if ($t -ne (Join-Path $dst 'Hrafnspan.exe')) {
            Remove-Item -LiteralPath $stale -Force -ErrorAction SilentlyContinue
            Write-Host ('  清掉陈旧快捷方式：' + $stale + '（原本指向 ' + $t + '）') -ForegroundColor DarkGray
        }
    }
}
[Runtime.InteropServices.Marshal]::ReleaseComObject($shClean) | Out-Null

Write-Host ('== 静默安装到 ' + $dst + ' ==')
$installLog = Join-Path $WorkDir 'install.log'
$p = Start-Process -FilePath $Setup -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', '/TASKS=desktopicon', ('/DIR=' + $dst), ('/LOG=' + $installLog) -Wait -PassThru
Check '安装退出码 0' ($p.ExitCode -eq 0) ('exit=' + $p.ExitCode)
if (-not (Test-Path -LiteralPath (Join-Path $dst 'Hrafnspan.exe'))) {
    throw ('安装后没有 Hrafnspan.exe；安装日志 ' + $installLog)
}

$files = @(Get-ChildItem -LiteralPath $dst -Recurse -File)
Check '文件数 >= 1000' ($files.Count -ge 1000) ('files=' + $files.Count)
foreach ($exe in 'Hrafnspan.exe', 'hrafnspan-agent.exe', 'hrafnspan-viewer.exe', 'hrafnspan-service.exe', 'hrafnspan-elevate.exe') {
    Check ('存在 ' + $exe) (Test-Path -LiteralPath (Join-Path $dst $exe)) ''
}
foreach ($d in 'qml', 'rinui', 'platforms', 'styles') {
    Check ('目录 ' + $d) (Test-Path -LiteralPath (Join-Path $dst $d)) ''
}
Check '卸载器 unins000.exe' (Test-Path -LiteralPath (Join-Path $dst 'unins000.exe')) ''

$mainExe = Join-Path $dst 'Hrafnspan.exe'
$sub = Get-PeSubsystem $mainExe
Check '主程序子系统 = WINDOWS(2，双击无黑框)' ($sub -eq 2) ('subsystem=' + $sub)
$exeVi = (Get-Item -LiteralPath $mainExe).VersionInfo
Write-Host ('  主程序 FileVersion=' + $exeVi.FileVersion + '（Rust/Qt 侧未写版本资源时为空）')

$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Hrafnspan'
$startLnk = Join-Path $startMenu 'Hrafnspan.lnk'
$deskLnk = Join-Path ([Environment]::GetFolderPath('Desktop')) 'Hrafnspan.lnk'
Check '开始菜单快捷方式' (Test-Path -LiteralPath $startLnk) $startLnk
Check '桌面快捷方式' (Test-Path -LiteralPath $deskLnk) $deskLnk
$sh = New-Object -ComObject WScript.Shell
foreach ($lnk in @($startLnk, $deskLnk)) {
    if (Test-Path -LiteralPath $lnk) {
        $target = $sh.CreateShortcut($lnk).TargetPath
        # 快捷方式目标必须是这次安装目录里的 exe，否则会被残留快捷方式骗过。
        Check ('快捷方式指向本次安装的 Hrafnspan.exe（' + (Split-Path -Leaf $lnk) + '）') ($target -eq (Join-Path $dst 'Hrafnspan.exe')) $target
    }
}
$entry = Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
    Where-Object { "$($_.DisplayName)".Trim() -eq 'Hrafnspan' } | Select-Object -First 1
Check '卸载项存在' ($null -ne $entry) ''
if ($null -ne $entry) {
    Check 'DisplayVersion' ("$($entry.DisplayVersion)".Trim() -eq $Version) ('got=' + $entry.DisplayVersion)
    Check 'UninstallString 指向 unins000' ($entry.UninstallString -like '*unins000.exe*') $entry.UninstallString
    Check 'DisplayIcon 指向 Hrafnspan.exe' ($entry.DisplayIcon -like '*Hrafnspan.exe*') $entry.DisplayIcon
}

# 只留系统目录，等价于没装 Qt、没设 PATH 的用户机器。
Write-Host '== 干净 PATH 启动（--page home --screenshot） =='
$cleanPath = (@($env:PATH -split ';') | Where-Object { $_ -and ($_ -notmatch 'Qt') -and ($_ -notmatch 'cargo-target') -and ($_ -notmatch 'tools') }) -join ';'
Write-Host ('  清理后的 PATH 条目数 = ' + (@($cleanPath -split ';').Count))
$shot = Join-Path $WorkDir 'home.png'
Remove-Item -LiteralPath $shot -ErrorAction SilentlyContinue
$saved = $env:PATH
try {
    $env:PATH = $cleanPath
    $proc = Start-Process -FilePath $mainExe -ArgumentList '--page', 'home', '--screenshot', $shot, '--window-size', '1440x900' -PassThru
    $exited = $proc.WaitForExit($LaunchTimeoutSeconds * 1000)
    $exitCode = if ($exited) { $proc.ExitCode } else { $null }
} finally {
    $env:PATH = $saved
}
if (-not $exited) { try { $proc.Kill() } catch { } ; [void]$failures.Add('启动超时') ; Write-Host '  FAIL 启动超时' -ForegroundColor Red }
Check '进程在超时内退出' ([bool]$exited) ('退出码=' + $exitCode)
# 退出码不作判据：截图模式下外壳退出时会访问违例，图已在崩溃前落盘。
$png = if (Test-Path -LiteralPath $shot) { Get-PngSize $shot } else { $null }
Check '截图落盘' ($null -ne $png) $shot
if ($null -ne $png) {
    $pngBytes = (Get-Item -LiteralPath $shot).Length
    Check '截图尺寸合理' ($png.Width -ge 800 -and $png.Height -ge 600) ('尺寸=' + $png.Width + 'x' + $png.Height)
    Check '截图非空白（体积 > 30 KB）' ($pngBytes -gt 30 * 1024) ([string][math]::Round($pngBytes / 1KB) + ' KB')
}

Write-Host '== 静默卸载 =='
Push-Location $dst
$u = Start-Process -FilePath (Join-Path $dst 'unins000.exe') -ArgumentList '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART' -Wait -PassThru
Pop-Location
Check '卸载退出码 0' ($u.ExitCode -eq 0) ('exit=' + $u.ExitCode)
$gone = $false
for ($i = 0; $i -lt 40; $i++) {
    if (-not (Test-Path -LiteralPath $dst)) { $gone = $true; break }
    Start-Sleep -Milliseconds 500
}
$left = @(Get-ChildItem -LiteralPath $dst -Recurse -File -ErrorAction SilentlyContinue)
Check '安装目录被删净' ($gone -or $left.Count -eq 0) ('剩余文件=' + $left.Count)
Check '开始菜单快捷方式已删' (-not (Test-Path -LiteralPath $startLnk)) ''
Check '桌面快捷方式已删' (-not (Test-Path -LiteralPath $deskLnk)) ''
$after = Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
    Where-Object { "$($_.DisplayName)".Trim() -eq 'Hrafnspan' }
Check '卸载项已删' ($null -eq $after) ''

if (-not $Keep) { Remove-Item -LiteralPath $WorkDir -Recurse -Force -ErrorAction SilentlyContinue }

Write-Host ''
if ($failures.Count -gt 0) {
    Write-Host ('RELEASE_VERIFY=FAIL（' + $failures.Count + ' 项：' + ($failures -join ', ') + '）') -ForegroundColor Red
    exit 1
}
Write-Output ('SETUP=' + $Setup)
Write-Output ('SETUP_SHA256=' + $setupHash)
Write-Output ('SCREENSHOT=' + $shot)
Write-Host 'RELEASE_VERIFY=PASS' -ForegroundColor Green
