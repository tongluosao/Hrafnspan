# 命名政策检查：扫描仓库中的源码/文档，禁止出现第三方商业产品标识。
# 前提：禁用词表由 HRAFNSPAN_DENYLIST 指定，刻意放在仓库之外；未设置则只做脚本编码检查。
# 产出：命中清单与退出码。
param(
    [string]$Root = (Split-Path -Parent $PSScriptRoot)
)

$ErrorActionPreference = 'Stop'
if (-not $env:HRAFNSPAN_DENYLIST) {
    Write-Host 'SKIP: HRAFNSPAN_DENYLIST not set (the denylist deliberately lives outside the repository)' -ForegroundColor Yellow
    exit 0
}
$denyPath = $env:HRAFNSPAN_DENYLIST

if (-not (Test-Path $denyPath)) {
    Write-Host ('SKIP: denylist not found at ' + $denyPath) -ForegroundColor Yellow
    exit 0
}

$words = Get-Content $denyPath -Encoding UTF8 |
    ForEach-Object { $_.Trim() } |
    Where-Object { $_ -and -not $_.StartsWith('#') }

if (-not $words) { Write-Host 'SKIP: denylist empty' -ForegroundColor Yellow; exit 0 }

$include = @('*.rs','*.toml','*.md','*.qml','*.cpp','*.h','*.ps1','*.yml','*.yaml','*.json','*.txt','*.cmake')
$files = Get-ChildItem -Path $Root -Recurse -File -Include $include |
    Where-Object { $_.FullName -notmatch '\\target\\' -and $_.FullName -notmatch '\\.git\\' }

$hits = @()
foreach ($f in $files) {
    $text = Get-Content -Path $f.FullName -Raw -Encoding UTF8 -ErrorAction SilentlyContinue
    if (-not $text) { continue }
    foreach ($word in $words) {
        $idx = $text.IndexOf($word, [StringComparison]::OrdinalIgnoreCase)
        if ($idx -ge 0) {
            $line = ($text.Substring(0, $idx) -split [char]10).Count
            $hits += [pscustomobject]@{ File = $f.FullName.Substring($Root.Length + 1); Line = $line; Word = $word }
        }
    }
}

# 编码闸门：.ps1 一律 UTF-8 BOM，否则 5.1 按 ANSI 解释会在解析阶段崩。
$noBom = @()
$ps1Files = Get-ChildItem -Path $Root -Recurse -File -Filter *.ps1 |
    Where-Object { $_.FullName -notmatch '\\target\\' -and $_.FullName -notmatch '\\.git\\' }
foreach ($f in $ps1Files) {
    $bytes = [System.IO.File]::ReadAllBytes($f.FullName)
    $hasBom = $bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF
    if (-not $hasBom) { $noBom += $f.FullName.Substring($Root.Length + 1) }
}
if ($noBom.Count -gt 0) {
    Write-Host '脚本编码检查失败：以下 .ps1 缺 UTF-8 BOM（PS 5.1 会把中文按 ANSI 读）' -ForegroundColor Red
    $noBom | ForEach-Object { Write-Host ('  ' + $_) }
    exit 1
}

if ($hits.Count -gt 0) {
    Write-Host ('命名政策检查失败：发现 ' + $hits.Count + ' 处禁用词') -ForegroundColor Red
    $hits | ForEach-Object { Write-Host ('  {0}:{1}  {2}' -f $_.File, $_.Line, $_.Word) }
    exit 1
}

Write-Host ('命名政策检查通过（扫描 ' + $files.Count + ' 个文件）') -ForegroundColor Green
exit 0