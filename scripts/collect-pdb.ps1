# 给发布二进制找齐 Windows PDB 调试符号并拷到一个目录。
# 前提：bin 目录已有构建产物；也可被 package.ps1 点源当作函数库。
# 产出：OutDir 下的 PDB、manifest 与逐项结果对象（含缺失清单）。
param(
    [string]$BinDir = "",
    [string[]]$ExeName = @(),
    [string]$OutDir = ""
)

function Get-HrafnspanPdbForExe {
    # 查找顺序：同目录同名 .pdb，其次按 '-'/'_' 归一后同名；找不到返回 $null。
    param([Parameter(Mandatory = $true)][string]$ExePath)

    $dir = Split-Path -Parent $ExePath
    if ([string]::IsNullOrEmpty($dir) -or -not (Test-Path -LiteralPath $dir)) { return $null }
    $base = [System.IO.Path]::GetFileNameWithoutExtension($ExePath)
    $pdbs = @(Get-ChildItem -LiteralPath $dir -Filter "*.pdb" -File -ErrorAction SilentlyContinue)
    if ($pdbs.Count -eq 0) { return $null }
    foreach ($p in $pdbs) {
        if ($p.BaseName -ieq $base) { return $p }
    }
    $want = $base.ToLowerInvariant().Replace("-", "_")
    foreach ($p in $pdbs) {
        if ($p.BaseName.ToLowerInvariant().Replace("-", "_") -eq $want) { return $p }
    }
    return $null
}

function Copy-HrafnspanPdb {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string[]]$ExePath,
        [Parameter(Mandatory = $true)][string]$OutDir,
        # 严格模式下任何二进制缺 PDB 就 throw；默认只记进 Missing。
        [switch]$Strict
    )

    if (-not (Test-Path -LiteralPath $OutDir)) { New-Item -ItemType Directory -Force -Path $OutDir | Out-Null }
    $items = New-Object System.Collections.ArrayList
    $missing = New-Object System.Collections.ArrayList
    foreach ($exe in $ExePath) {
        if (-not (Test-Path -LiteralPath $exe)) { throw ("PDB 收集：找不到 " + $exe) }
        $name = Split-Path -Leaf $exe
        $pdb = Get-HrafnspanPdbForExe -ExePath $exe
        if ($null -eq $pdb) {
            [void]$missing.Add($name)
            [void]$items.Add([pscustomobject]@{ Exe = $name; Pdb = $null; Copied = $false; Bytes = 0; Sha256 = "" })
            continue
        }
        $dst = Join-Path $OutDir $pdb.Name
        Copy-Item -LiteralPath $pdb.FullName -Destination $dst -Force
        # 摘要按拷贝后的字节计算，符号包与 manifest 的值必须对得上。
        $hash = (Get-FileHash -LiteralPath $dst -Algorithm SHA256).Hash.ToLower()
        [void]$items.Add([pscustomobject]@{ Exe = $name; Pdb = $pdb.Name; Copied = $true; Bytes = $pdb.Length; Sha256 = $hash })
    }
    if ($Strict -and $missing.Count -gt 0) {
        throw ("这些二进制没有 PDB：" + ($missing -join ", "))
    }
    return [pscustomobject]@{
        Items   = $items.ToArray()
        Copied  = @($items | Where-Object { $_.Copied })
        Missing = $missing.ToArray()
    }
}

# 给了 -BinDir 才执行，被点源时不产生副作用。
if ($BinDir) {
    if (-not $OutDir) { throw "单独执行时必须给 -OutDir（符号落到哪个目录）" }
    $names = @($ExeName)
    if ($names.Count -eq 0) {
        $names = @(Get-ChildItem -LiteralPath $BinDir -Filter "*.exe" -File | ForEach-Object { $_.Name })
    }
    $exePaths = @($names | ForEach-Object { Join-Path $BinDir $_ })
    $r = Copy-HrafnspanPdb -ExePath $exePaths -OutDir $OutDir
    foreach ($i in $r.Items) {
        if ($i.Copied) {
            "  " + $i.Exe + " -> " + $i.Pdb + "  " + [math]::Round($i.Bytes / 1MB, 1) + " MB"
        } else {
            Write-Warning ("没有 PDB：" + $i.Exe)
        }
    }
    Write-Output ("PDB_DIR=" + (Resolve-Path -LiteralPath $OutDir).Path)
    Write-Output ("PDB_COUNT=" + @($r.Copied).Count)
}
