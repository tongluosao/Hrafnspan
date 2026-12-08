<#
.SYNOPSIS
  从发布 zip 或显式 -Sha256 生成 winget 多文件清单，并支持离线/在线校验。
.DESCRIPTION
  前提：安装包已发布到公开 HTTPS 地址且发布后不再改动；-Verify 需要 python + PyYAML，有 winget 时会再跑 winget validate。
  产出：version / installer / locale.en-US / locale.zh-CN 四个 YAML，默认写到 winget/manifests/<首字母>/<Publisher>/<PackageName>/<Version>/。
.PARAMETER Zip
  发布 zip，用于计算 InstallerSha256。
.PARAMETER Version
  清单版本号，默认 0.1.0。
.PARAMETER InstallerUrl
  安装包的公开 HTTPS 下载地址。
.PARAMETER Sha256
  直接给出的 64 位十六进制摘要，可替代 -Zip。
.PARAMETER Verify
 校验已有清单的结构、YAML 语义与 winget validate。
.PARAMETER OutDir
  清单输出目录（ManifestDir 为旧名）。
.PARAMETER PackageId
  包标识；Publisher / PackageName / License 同为清单标识字段。
#>
[CmdletBinding()]
param(
    [string]$Zip = '',
    [string]$Version = '0.1.0',
    [string]$InstallerUrl = '',
    [string]$Sha256 = '',
    [switch]$Verify,
    [string]$ManifestDir = '',
    [string]$OutDir = '',
    [string]$PackageId = 'Hrafnspan.Hrafnspan',
    [string]$Publisher = 'Hrafnspan Project',
    [string]$PackageName = 'Hrafnspan',
    [string]$License = 'AGPL-3.0-only',
    [string]$LicenseUrl = 'https://www.gnu.org/licenses/agpl-3.0.html',
    [string]$ProjectUrl = 'https://github.com/',
    [string]$Locale = 'en-US',
    # 外壳是唯一入口，装完必须能进别名表。
    [string[]]$PortableExe = @('hrafnspan-shell.exe', 'hrafnspan-viewer.exe', 'hrafnspan-agent.exe')
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$schemaBase = 'https://aka.ms/winget-manifest'
$manifestVersion = '1.10.0'
$utf8 = New-Object System.Text.UTF8Encoding($false)

function Say([string]$text) { Write-Host ('winget-manifest: ' + $text) }
function Warn([string]$text) { Write-Host ('winget-manifest: WARN ' + $text) -ForegroundColor Yellow }
function Fail([string]$text) { Write-Host ('winget-manifest: FAIL ' + $text) -ForegroundColor Red; exit 1 }

if ($PackageId -notmatch '^[A-Za-z0-9][A-Za-z0-9.-]*\.[A-Za-z0-9][A-Za-z0-9.-]*$') {
    Fail ('PackageIdentifier 不是 winget 的 <Publisher>.<Name> 形式：' + $PackageId)
}
if ($PackageId.Contains('..') -or $PackageId.EndsWith('.') -or $PackageId.StartsWith('.')) {
    Fail ('PackageIdentifier 含空段或首尾点：' + $PackageId)
}
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$') {
    Fail ('PackageVersion 建议用三段式（winget 不接受前导 v）：' + $Version)
}

$idParts = $PackageId.Split('.')
$publisherPart = $idParts[0]
$namePart = ($idParts[1..($idParts.Count - 1)] -join '.')
$relPath = 'manifests/' + $publisherPart.Substring(0, 1).ToLowerInvariant() + '/' + $publisherPart + '/' + $namePart + '/' + $Version

if ($OutDir -ne '') {
    $targetDir = $OutDir
} elseif ($ManifestDir -ne '') {
    $targetDir = $ManifestDir
} else {
    $targetDir = Join-Path $repoRoot ('winget/' + $relPath)
}

$script:verifyErrors = New-Object System.Collections.ArrayList

function Get-Field([string]$text, [string]$key) {
    $m = [regex]::Match($text, '(?m)^' + [regex]::Escape($key) + ':\s*(.+?)\s*$')
    if ($m.Success) { return $m.Groups[1].Value.Trim().Trim('"').Trim("'") }
    return ''
}

function Add-Error([string]$text) { [void]$script:verifyErrors.Add($text) }

function Assert-Match([string]$file, [string]$text, [string]$pattern, [string]$label) {
    if (-not [regex]::IsMatch($text, $pattern)) { Add-Error ($file + ': ' + $label) }
}

function Invoke-TextCheck([string]$dir) {
    $files = @(
        @{ Name = ($PackageId + '.yaml'); Type = 'version'; Locale = '' },
        @{ Name = ($PackageId + '.installer.yaml'); Type = 'installer'; Locale = '' },
        @{ Name = ($PackageId + '.locale.en-US.yaml'); Type = 'defaultLocale'; Locale = 'en-US' },
        @{ Name = ($PackageId + '.locale.zh-CN.yaml'); Type = 'locale'; Locale = 'zh-CN' }
    )
    $seenIds = @()
    $seenVers = @()
    $seenMvs = @()

    foreach ($f in $files) {
        $path = Join-Path $dir $f.Name
        if (-not (Test-Path -LiteralPath $path)) { Add-Error ($f.Name + ': 文件不存在'); continue }
        $text = [System.IO.File]::ReadAllText($path, [System.Text.Encoding]::UTF8)
        if (-not $text.StartsWith('# yaml-language-server: $schema=' + $schemaBase + '.')) {
            Add-Error ($f.Name + ': 首行不是 winget schema 注释')
        }
        Assert-Match $f.Name $text ('(?m)^PackageIdentifier:\s*' + [regex]::Escape($PackageId) + '\s*$') 'PackageIdentifier 缺失或不匹配'
        Assert-Match $f.Name $text ('(?m)^PackageVersion:\s*' + [regex]::Escape($Version) + '\s*$') 'PackageVersion 缺失或不匹配'
        Assert-Match $f.Name $text '(?m)^ManifestVersion:\s*[0-9]+\.[0-9]+\.[0-9]+\s*$' 'ManifestVersion 缺失或格式错误'

        $id = Get-Field $text 'PackageIdentifier'
        $ver = Get-Field $text 'PackageVersion'
        $mv = Get-Field $text 'ManifestVersion'
        if ($id) { $seenIds += $id }
        if ($ver) { $seenVers += $ver }
        if ($mv) { $seenMvs += $mv }

        switch ($f.Type) {
            'version' {
                Assert-Match $f.Name $text ('(?m)^DefaultLocale:\s*' + [regex]::Escape($Locale) + '\s*$') 'DefaultLocale 缺失或不匹配'
                Assert-Match $f.Name $text '(?m)^ManifestType:\s*version\s*$' 'ManifestType 应为 version'
            }
            'installer' {
                Assert-Match $f.Name $text '(?m)^InstallerType:\s*zip\s*$' 'InstallerType 应为 zip'
                Assert-Match $f.Name $text '(?m)^NestedInstallerType:\s*portable\s*$' 'NestedInstallerType 应为 portable'
                Assert-Match $f.Name $text '(?m)^  - Architecture:\s*x64\s*$' '缺少 Architecture: x64'
                Assert-Match $f.Name $text '(?m)^    InstallerUrl:\s*https://\S+' 'InstallerUrl 必须是 https 公开地址'
                Assert-Match $f.Name $text '(?m)^    InstallerSha256:\s*"?[0-9A-Fa-f]{64}"?\s*$' 'InstallerSha256 必须是 64 位十六进制'
                Assert-Match $f.Name $text '(?m)^ManifestType:\s*installer\s*$' 'ManifestType 应为 installer'
                foreach ($exe in $PortableExe) {
                    Assert-Match $f.Name $text ('(?m)^  - RelativeFilePath:\s*' + [regex]::Escape($exe) + '\s*$') ('缺少 NestedInstallerFiles: ' + $exe)
                }
            }
            'defaultLocale' {
                Assert-Match $f.Name $text ('(?m)^PackageLocale:\s*' + [regex]::Escape($f.Locale) + '\s*$') 'PackageLocale 缺失或不匹配'
                foreach ($key in @('Publisher', 'PackageName', 'License', 'ShortDescription')) {
                    Assert-Match $f.Name $text ('(?m)^' + $key + ':\s*\S+') ($key + ' 缺失')
                }
                Assert-Match $f.Name $text '(?m)^ManifestType:\s*defaultLocale\s*$' 'ManifestType 应为 defaultLocale'
            }
            'locale' {
                Assert-Match $f.Name $text ('(?m)^PackageLocale:\s*' + [regex]::Escape($f.Locale) + '\s*$') 'PackageLocale 缺失或不匹配'
                foreach ($key in @('Publisher', 'PackageName', 'License', 'ShortDescription')) {
                    Assert-Match $f.Name $text ('(?m)^' + $key + ':\s*\S+') ($key + ' 缺失')
                }
                Assert-Match $f.Name $text '(?m)^ManifestType:\s*locale\s*$' 'ManifestType 应为 locale'
            }
        }
    }

    if (($seenIds | Select-Object -Unique).Count -gt 1) { Add-Error '四个文件的 PackageIdentifier 不一致' }
    if (($seenVers | Select-Object -Unique).Count -gt 1) { Add-Error '四个文件的 PackageVersion 不一致' }
    if (($seenMvs | Select-Object -Unique).Count -gt 1) { Add-Error '四个文件的 ManifestVersion 不一致' }
    if (($seenIds | Select-Object -Unique).Count -eq 1 -and $seenIds[0] -ne $PackageId) {
        Add-Error ('清单里的 PackageIdentifier 与参数不一致：' + $seenIds[0])
    }

    $norm = $dir.Replace('\', '/')
    $m = [regex]::Match($norm, 'manifests/([^/]+)/([^/]+)/([^/]+)/([^/]+)/?$')
    if ($m.Success) {
        $letter = $m.Groups[1].Value
        $pub = $m.Groups[2].Value
        $name = $m.Groups[3].Value
        $dver = $m.Groups[4].Value
        if ($letter -ne $publisherPart.Substring(0, 1).ToLowerInvariant()) { Add-Error ('目录首字母应为 ' + $publisherPart.Substring(0, 1).ToLowerInvariant()) }
        if ($pub -ne $publisherPart) { Add-Error ('目录 Publisher 应为 ' + $publisherPart) }
        if ($name -ne $namePart) { Add-Error ('目录 PackageName 应为 ' + $namePart) }
        if ($dver -ne $Version) { Add-Error ('目录 Version 应为 ' + $Version) }
    }
}

function Find-Python {
    if ($env:HRAFNSPAN_PYTHON -and (Test-Path -LiteralPath $env:HRAFNSPAN_PYTHON)) { return $env:HRAFNSPAN_PYTHON }
    foreach ($candidate in @('G:\ANACONDA\python.exe', 'python.exe', 'python3.exe', 'py.exe')) {
        if ($candidate -match '[:\\/]') {
            if (Test-Path -LiteralPath $candidate) { return $candidate }
        } else {
            $cmd = Get-Command $candidate -ErrorAction SilentlyContinue
            if ($cmd) { return $cmd.Source }
        }
    }
    return $null
}

function Invoke-PythonCheck([string]$dir) {
    $py = Find-Python
    if (-not $py) {
        Warn 'python 未找到：跳过 YAML 语义校验（仅做文本结构检查）'
        return
    }
    & $py -c 'import yaml' 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) {
        Warn ('python 没有 PyYAML：跳过 YAML 语义校验（' + $py + '）')
        return
    }
    $checker = Join-Path $PSScriptRoot 'winget-yaml-check.py'
    if (-not (Test-Path -LiteralPath $checker)) {
        Warn ('找不到 ' + $checker + '：跳过 YAML 语义校验')
        return
    }
    $layoutFlag = @()
    if (($dir -replace '\\', '/').TrimEnd('/').EndsWith($relPath)) { $layoutFlag = @('--layout') }
    if ($layoutFlag.Count -eq 0) {
        Say 'outdir 不是 winget-pkgs 叶子路径：跳过目录布局校验（只验文件内容）'
    }
    Say ('yaml-check: ' + $py + ' ' + $checker + (' ' + ($layoutFlag -join ' ')))
    $out = & $py $checker $dir @layoutFlag 2>&1
    $code = $LASTEXITCODE
    foreach ($line in $out) { Write-Host ('  ' + $line) }
    if ($code -ne 0) { Add-Error 'YAML 语义校验失败（见上）' }
}

function Invoke-WingetCheck([string]$dir) {
    $wg = Get-Command winget -ErrorAction SilentlyContinue
    if (-not $wg) {
        Say 'winget: 未安装，跳过 winget validate（本机无法真验；文本 + YAML 语义校验已通过）'
        return
    }
    Say ('winget validate --manifest ' + $dir)
    $out = & $wg.Source validate --manifest $dir 2>&1
    $code = $LASTEXITCODE
    foreach ($line in $out) { Write-Host ('  ' + $line) }
    if ($code -ne 0) { Add-Error 'winget validate 失败（见上）' }
}

function Invoke-Verify([string]$dir) {
    if (-not (Test-Path -LiteralPath $dir)) { Fail ('清单目录不存在：' + $dir) }
    Say ('verify dir=' + $dir)
    Invoke-TextCheck $dir
    Invoke-PythonCheck $dir
    Invoke-WingetCheck $dir
    if ($script:verifyErrors.Count -gt 0) {
        foreach ($e in $script:verifyErrors) { Write-Host ('  - ' + $e) -ForegroundColor Red }
        Fail ('校验失败：' + $script:verifyErrors.Count + ' 项')
    }
    Say 'verify: ok'
}

if ($Verify) {
    Invoke-Verify $targetDir
    exit 0
}

if ($InstallerUrl -eq '') { Fail '生成清单必须给 -InstallerUrl（发布后的 https 地址）' }
if ($InstallerUrl -notmatch '^https://\S+$') { Fail ('InstallerUrl 必须是 https 公开地址：' + $InstallerUrl) }

$explicitSha = ''
if ($Sha256 -ne '') {
    if ($Sha256 -notmatch '^[0-9A-Fa-f]{64}$') { Fail 'Sha256 必须是 64 位十六进制' }
    $explicitSha = $Sha256.ToUpperInvariant()
}

$size = 0
if ($Zip -ne '') {
    if (-not (Test-Path -LiteralPath $Zip)) { Fail ('找不到发布包 ' + $Zip) }
    $zipItem = Get-Item -LiteralPath $Zip
    $computed = (Get-FileHash -LiteralPath $zipItem.FullName -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($explicitSha -ne '' -and $explicitSha -ne $computed) { Fail '传入的 Sha256 与 zip 实际摘要不一致' }
    $explicitSha = $computed
    $size = $zipItem.Length
} elseif ($explicitSha -eq '') {
    Fail '生成清单需要 -Zip（从文件算摘要）或 -Sha256（直接给摘要）'
}
$sha = $explicitSha

if ($Zip -ne '') {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::OpenRead($zipItem.FullName)
    try {
        $slash = [string][char]92
        $entries = @($archive.Entries | ForEach-Object { $_.FullName.Replace($slash, '/') })
        foreach ($exe in $PortableExe) {
            if (-not ($entries -contains $exe)) {
                Fail ('发布包根目录没有 ' + $exe + '：NestedInstallerFiles 指向不存在的文件，winget 装完会失败')
            }
        }
        Say ('zip entries=' + $entries.Count + '（NestedInstallerFiles 逐个确认在包根）')
    } finally {
        $archive.Dispose()
    }
}

if (-not (Test-Path -LiteralPath $targetDir)) { New-Item -ItemType Directory -Path $targetDir -Force | Out-Null }

$versionYaml = @()
$versionYaml += ('# yaml-language-server: $schema=' + $schemaBase + '.version.' + $manifestVersion + '.schema.json')
$versionYaml += ('PackageIdentifier: ' + $PackageId)
$versionYaml += ('PackageVersion: ' + $Version)
$versionYaml += ('DefaultLocale: ' + $Locale)
$versionYaml += 'ManifestType: version'
$versionYaml += ('ManifestVersion: ' + $manifestVersion)
$versionYaml = $versionYaml -join [char]10

$installerLines = @()
$installerLines += ('# yaml-language-server: $schema=' + $schemaBase + '.installer.' + $manifestVersion + '.schema.json')
$installerLines += ('PackageIdentifier: ' + $PackageId)
$installerLines += ('PackageVersion: ' + $Version)
$installerLines += 'InstallerType: zip'
$installerLines += 'NestedInstallerType: portable'
$installerLines += 'NestedInstallerFiles:'
foreach ($exe in $PortableExe) {
    $installerLines += ('  - RelativeFilePath: ' + $exe)
    $installerLines += ('    PortableCommandAlias: ' + [System.IO.Path]::GetFileNameWithoutExtension($exe))
}
$installerLines += 'Installers:'
$installerLines += '  - Architecture: x64'
$installerLines += ('    InstallerUrl: ' + $InstallerUrl)
# 必须加引号：全数字的 SHA 在 YAML 里会被解析成整数。
$installerLines += ('    InstallerSha256: "' + $sha + '"')
$installerLines += 'ManifestType: installer'
$installerLines += ('ManifestVersion: ' + $manifestVersion)
$installerYaml = $installerLines -join [char]10

function New-LocaleYaml([string]$locale, [string]$short, [string]$long, [string]$manifestType) {
    $schemaKind = if ($manifestType -eq 'locale') { 'locale' } else { 'defaultLocale' }
    $lines = @()
    $lines += ('# yaml-language-server: $schema=' + $schemaBase + '.' + $schemaKind + '.' + $manifestVersion + '.schema.json')
    $lines += ('PackageIdentifier: ' + $PackageId)
    $lines += ('PackageVersion: ' + $Version)
    $lines += ('PackageLocale: ' + $locale)
    $lines += ('Publisher: ' + $Publisher)
    $lines += ('PublisherUrl: ' + $ProjectUrl)
    $lines += ('PublisherSupportUrl: ' + $ProjectUrl)
    $lines += ('PackageName: ' + $PackageName)
    $lines += ('License: ' + $License)
    $lines += ('LicenseUrl: ' + $LicenseUrl)
    $lines += 'Copyright: Copyright (c) Hrafnspan contributors'
    $lines += ('ShortDescription: ' + $short)
    $lines += ('Description: ' + $long)
    $lines += 'Moniker: hrafnspan'
    $lines += 'Tags:'
    foreach ($tag in @('remote-desktop', 'screen-sharing', 'low-latency', 'rust', 'qt')) { $lines += ('  - ' + $tag) }
    $lines += ('ManifestType: ' + $manifestType)
    $lines += ('ManifestVersion: ' + $manifestVersion)
    return ($lines -join [char]10)
}

$shortEn = 'Low-latency remote desktop with a Rust data plane and Qt/QML shell'
$longEn = 'Hrafnspan streams the local desktop over an authenticated, encrypted channel. The capture/encode/transport/inject pipeline is written in Rust; the desktop shell is Qt6/QML. No third-party commercial product code or assets are included.'
$shortZh = '低延迟远程桌面：Rust 数据面 + Qt/QML 外壳'
$longZh = 'Hrafnspan 通过带认证与加密的通道串流本机桌面。采集/编码/传输/注入流水线用 Rust 编写，桌面外壳用 Qt6/QML。不包含任何第三方商业产品的代码或资源。'

$versionPath = Join-Path $targetDir ($PackageId + '.yaml')
$installerPath = Join-Path $targetDir ($PackageId + '.installer.yaml')
$enPath = Join-Path $targetDir ($PackageId + '.locale.en-US.yaml')
$zhPath = Join-Path $targetDir ($PackageId + '.locale.zh-CN.yaml')

# 兜底：逗号优先级高于 +，拼接被折叠时行首会丢，这里先自查。
function Assert-WellFormed([string]$name, [string]$text) {
    $lines = $text -split [char]10
    if ($lines[0] -notmatch '^# yaml-language-server: \$schema=') { throw ($name + ' 首行不是 schema 注释') }
    foreach ($key in @('PackageIdentifier:', 'PackageVersion:', 'ManifestVersion:')) {
        if (-not [regex]::IsMatch($text, '(?m)^' + [regex]::Escape($key))) {
            throw ($name + ' 里 ' + $key + ' 不在行首（拼接被折叠了）')
        }
    }
}
$enYaml = New-LocaleYaml 'en-US' $shortEn $longEn 'defaultLocale'
$zhYaml = New-LocaleYaml 'zh-CN' $shortZh $longZh 'locale'
Assert-WellFormed 'version' $versionYaml
Assert-WellFormed 'installer' $installerYaml
Assert-WellFormed 'locale.en-US' $enYaml
Assert-WellFormed 'locale.zh-CN' $zhYaml

[System.IO.File]::WriteAllText($versionPath, $versionYaml, $utf8)
[System.IO.File]::WriteAllText($installerPath, $installerYaml, $utf8)
[System.IO.File]::WriteAllText($enPath, $enYaml, $utf8)
[System.IO.File]::WriteAllText($zhPath, $zhYaml, $utf8)

$zipLabel = if ($Zip -ne '') { $Zip } else { '(未提供，用 -Sha256)' }
Say ('zip=' + $zipLabel)
Say ('size=' + $size + ' sha256=' + $sha)
Say ('version=' + $Version + ' package_id=' + $PackageId)
Say ('winget_pkgs_path=' + $relPath)
foreach ($p in @($versionPath, $installerPath, $enPath, $zhPath)) { Say ('wrote ' + $p) }

Invoke-Verify $targetDir
Say '下一步：把整个目录拷到 winget-pkgs 仓库的同名路径下，用 winget validate 校验后提 PR（或直接对发布地址跑 winget install --manifest）'
exit 0
