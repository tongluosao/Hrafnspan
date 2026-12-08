# 构建 Qt 外壳（shell 控制端 / agentui 被控端面板，两个独立 CMake 工程）。
# 前提：Qt 6 msvc2022_64、CMake、Ninja、MSVC 工具链；RinUI 缺失时外壳退回 Main.qml。
# 产出：bin\ 下的可执行文件与 rinui 资源目录。
param(
    [string]$QtRoot = $env:QT_ROOT,
    [string]$BuildDir = '',
    [ValidateSet('shell', 'agentui')]
    [string]$Target = 'shell',
    [switch]$Clean
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot

if (-not $QtRoot) { throw '未设置 QT_ROOT：请设置 QT_ROOT 环境变量指向 Qt 的 msvc2022_64 目录' }

function Find-First($candidates, $what) {
    foreach ($c in $candidates) {
        if ($c -and (Test-Path -LiteralPath $c)) { return $c }
    }
    throw "找不到 $what，请安装 Visual Studio C++ 工作负载，或把它的目录加入 PATH"
}

# 优先用 vswhere 定位 VS（CI 上是 Enterprise，本地可能是 Community 或自定义盘符），再退回常见路径。
$vsRoots = @()
$vswhere = $null
if (${env:ProgramFiles(x86)}) { $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe' }
if ($vswhere -and (Test-Path -LiteralPath $vswhere)) {
    $found = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
    if ($found) { $vsRoots += $found.Trim() }
}
$vsRoots += @(
    'G:\visual studio',
    'C:\Program Files\Microsoft Visual Studio\2022\Community',
    'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools'
)
# Test-Path 先过滤：不存在的盘符直接跳过，不能让 Join-Path 抛 DriveNotFoundException。
$vsRoots = @($vsRoots | Where-Object { $_ -and (Test-Path -LiteralPath $_) })

$cmake = Find-First (@(
    'G:\visual studio\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe',
    'C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
) + @((Get-Command cmake.exe -ErrorAction SilentlyContinue).Source)) 'cmake.exe'

$ninja = Find-First (@(
    'G:\visual studio\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe',
    'C:\Program Files\Microsoft Visual Studio\2022\Community\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja\ninja.exe'
) + @((Get-Command ninja.exe -ErrorAction SilentlyContinue).Source)) 'ninja.exe'

# 导入 MSVC 环境（cl/link/INCLUDE/LIB），Ninja 生成器必须能找到 cl。
# 调用方已经进好 MSVC 环境（如 CI 的 msvc-dev-cmd）时不再重复导入。
if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
    $vcvars = $null
    foreach ($root in $vsRoots) {
        $p = $root + '\VC\Auxiliary\Build\vcvars64.bat'
        if (Test-Path -LiteralPath $p) { $vcvars = $p; break }
    }
    if ($vcvars) {
        $envLines = & cmd.exe /c """$vcvars"" >nul 2>&1 && set"
        foreach ($line in $envLines) {
            if ($line -match '^([^=]+)=(.*)$') {
                [System.Environment]::SetEnvironmentVariable($Matches[1], $Matches[2], 'Process')
            }
        }
    } else {
        Write-Warning '未找到 vcvars64.bat，若 cl.exe 不在 PATH 中构建会失败'
    }
}

$env:PATH = (Split-Path -Parent $cmake) + ';' + (Split-Path -Parent $ninja) + ';' + $env:PATH
$env:VSLANG = '1033'

# 默认构建目录跟着 target 走，避免两个工程抢同一个缓存目录。
if (-not $BuildDir) {
    $BuildDir = if ($Target -eq 'shell') { Join-Path $repo 'build\shell' } else { Join-Path $repo 'build\agentui' }
}
$projectDir = Join-Path $repo ("ui\" + $Target)
$exeName = if ($Target -eq 'shell') { 'hrafnspan-shell.exe' } else { 'hrafnspan-agentui.exe' }

$resolvedBuildDir = [IO.Path]::GetFullPath($BuildDir).TrimEnd('\','/')
$resolvedRepo = [IO.Path]::GetFullPath($repo).TrimEnd('\','/')
if ($resolvedBuildDir -eq [IO.Path]::GetPathRoot($resolvedBuildDir).TrimEnd('\','/') -or
    $resolvedRepo -eq $resolvedBuildDir -or $resolvedRepo.StartsWith($resolvedBuildDir + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw '构建目录不能是磁盘根目录、源码目录或源码目录的上级'
}
$BuildDir = $resolvedBuildDir

if ($Clean -and (Test-Path -LiteralPath $BuildDir)) { Remove-Item -LiteralPath $BuildDir -Recurse -Force }

$cmakeArgs = @(
    '-S', $projectDir,
    '-B', $BuildDir,
    '-G', 'Ninja',
    "-DCMAKE_PREFIX_PATH=$QtRoot",
    '-DCMAKE_BUILD_TYPE=Release',
    "-DCMAKE_MAKE_PROGRAM=$ninja"
)

Write-Host "Qt:    $QtRoot"
Write-Host "CMake: $cmake"
Write-Host "Ninja: $ninja"

& $cmake @cmakeArgs
if ($LASTEXITCODE -ne 0) { throw 'cmake 配置失败' }

# 部分 VS 只有中文编译器语言包，VSLANG 切不到英文，判据按实际原始字节探测。
$probeHeader = Join-Path $BuildDir 'CMakeFiles\hrafnspan-includes-probe.h'
$probeSource = Join-Path $BuildDir 'CMakeFiles\hrafnspan-includes-probe.cpp'
[IO.File]::WriteAllText($probeHeader, "int hrafnspan_include_probe;`n", [Text.Encoding]::ASCII)
[IO.File]::WriteAllText($probeSource, "#include `"hrafnspan-includes-probe.h`"`n", [Text.Encoding]::ASCII)
$compiler = (Get-Command cl.exe -ErrorAction Stop).Source
$info = New-Object Diagnostics.ProcessStartInfo
$info.FileName = $compiler
$info.Arguments = '/nologo /showIncludes /utf-8 /E /TP "' + $probeSource + '"'
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$info.RedirectStandardOutput = $true
$info.RedirectStandardError = $true
$probe = New-Object Diagnostics.Process
$probe.StartInfo = $info
$null = $probe.Start()
$outBytes = New-Object IO.MemoryStream
$errBytes = New-Object IO.MemoryStream
$outRead = $probe.StandardOutput.BaseStream.CopyToAsync($outBytes)
$errRead = $probe.StandardError.BaseStream.CopyToAsync($errBytes)
if (!$probe.WaitForExit(10000)) { $probe.Kill(); throw 'MSVC 依赖前缀探测超时' }
$outRead.GetAwaiter().GetResult()
$errRead.GetAwaiter().GetResult()
if ($probe.ExitCode -ne 0) { throw 'MSVC 依赖前缀探测失败' }
$latin = [Text.Encoding]::GetEncoding(28591)
$raw = $latin.GetString($outBytes.ToArray()) + $latin.GetString($errBytes.ToArray())
$prefix = $null
foreach ($line in ($raw -split "`n")) {
    if ($line.Contains('hrafnspan-includes-probe.h') -and !$line.StartsWith('#') -and $line -match '^(.*?)[A-Za-z]:[\\/]') {
        $prefix = $Matches[1]
        break
    }
}
if (!$prefix) { throw '无法识别 cl /showIncludes 输出，停止构建以免漏掉头文件变更' }
$rules = Join-Path $BuildDir 'CMakeFiles\rules.ninja'
$rulesText = $latin.GetString([IO.File]::ReadAllBytes($rules))
$rulesText = [regex]::Replace($rulesText, '(?m)^msvc_deps_prefix = [^\r\n]*', [Text.RegularExpressions.MatchEvaluator]{ param($m) 'msvc_deps_prefix = ' + $prefix })
[IO.File]::WriteAllBytes($rules, $latin.GetBytes($rulesText))
$marker = Join-Path $BuildDir 'CMakeFiles\hrafnspan-include-prefix.txt'
$prefixId = [Convert]::ToBase64String($latin.GetBytes($prefix))
$cleanObjects = !(Test-Path -LiteralPath $marker) -or ([IO.File]::ReadAllText($marker) -ne $prefixId)
$buildArguments = @('--build', $BuildDir)
if ($cleanObjects) { $buildArguments += '--clean-first' }
& $cmake @buildArguments
if ($LASTEXITCODE -ne 0) { throw 'cmake 构建失败' }

if ($Target -eq 'shell') {
    $dependencies = & $ninja -C $BuildDir -t deps 'CMakeFiles/hrafnspan-shell.dir/src/main.cpp.obj'
    if ($LASTEXITCODE -ne 0 -or !($dependencies -match 'viewer_bridge\.h')) {
        throw 'Ninja 没有记录 bridge 头文件依赖，不能发布可能混用旧对象布局的程序'
    }
    Write-Host '已确认 MSVC/Ninja 正确追踪 bridge 头文件依赖'
}
[IO.File]::WriteAllText($marker, $prefixId, [Text.Encoding]::ASCII)

$exe = Get-ChildItem -LiteralPath $BuildDir -Filter $exeName -Recurse -File -ErrorAction SilentlyContinue | Select-Object -First 1
if ($exe) { Write-Host "构建产物: $($exe.FullName) ($([math]::Round($exe.Length/1KB)) KB)" }
