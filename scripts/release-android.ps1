# Android 发布 APK：Rust 数据面（按需）→ gradle assembleRelease → 签名与版本校验。
# 前提：Android SDK/gradle 可用；默认沿用仓库内 debug.keystore 以保证覆盖安装。
# 产出：android-release\Hrafnspan-<版本>-arm64.apk 与 .sha256。
param(
    [string]$Version = "",
    [string]$Sdk = '',
    [string]$Jdk = $env:JAVA_HOME,
    [string]$Gradle = '',
    # target 目录默认走仓库内 target（CARGO_TARGET_DIR 已设置时优先）。
    [string]$CargoTarget = '',
    [string]$OutDir = '',
    # 正式签名（可选）：keystore 必须在仓库外，口令缺失即报错，不退化成无签名包。
    [string]$Keystore = '',
    [string]$KeystorePassword = '',
    [string]$KeyAlias = 'hrafnspan',
    [string]$KeyPassword = '',
    [switch]$GenerateKeystore,
    [switch]$SkipRust,
    [Alias('So')]
    [string]$SoPath = '',
    [switch]$Install,
    [string]$AdbSerial = '',
    [int]$FreshEditSeconds = 180,
    [int]$FreshWaitSeconds = 900,
    [switch]$SkipPreflight,
    # 构建前先跑 cargo check（不链接），比等 gradle 跑完再报错便宜。
    [switch]$SkipCargoCheck
)
$ErrorActionPreference = 'Stop'
# CI 与命令行都通过 ANDROID_HOME 指定 SDK；没给 -Sdk 时按这个顺序回落。
if (-not $Sdk) {
    if ($env:ANDROID_HOME) { $Sdk = $env:ANDROID_HOME }
    elseif ($env:ANDROID_SDK_ROOT) { $Sdk = $env:ANDROID_SDK_ROOT }
    else { $Sdk = Join-Path $env:LOCALAPPDATA 'Android\Sdk' }
}
$repo = Split-Path -Parent $PSScriptRoot
$androidDir = Join-Path $repo 'android'
if (-not $Jdk) { throw '找不到 JDK：请设置 JAVA_HOME 指向 JDK 17+ 的安装目录（或用 -Jdk 传入）' }
if (-not $Gradle) {
    $gradleBat = if ($env:GRADLE_HOME) { Join-Path $env:GRADLE_HOME 'bin\gradle.bat' } else { $null }
    $gradleCmd = Get-Command gradle.bat -ErrorAction SilentlyContinue
    if (-not $gradleCmd) { $gradleCmd = Get-Command gradle -ErrorAction SilentlyContinue }
    $Gradle = if ($gradleBat -and (Test-Path -LiteralPath $gradleBat)) { $gradleBat } elseif ($gradleCmd) { $gradleCmd.Source } else { $null }
    if (-not $Gradle) { throw '找不到 Gradle：请设置 GRADLE_HOME（指向含 bin\gradle.bat 的目录），或把 gradle.bat／gradle 加入 PATH' }
}
if (-not $CargoTarget) {
    if ($env:CARGO_TARGET_DIR) { $CargoTarget = $env:CARGO_TARGET_DIR } else { $CargoTarget = Join-Path $repo 'target' }
}
if (-not $OutDir) { $OutDir = Join-Path $repo 'dist\android' }
$nl = [Environment]::NewLine
$sw = [System.Diagnostics.Stopwatch]::StartNew()

function Step([string]$name, [scriptblock]$body) {
    Write-Host ''
    Write-Host ('== ' + $name + ' ==') -ForegroundColor Cyan
    $t = [System.Diagnostics.Stopwatch]::StartNew()
    & $body
    Write-Host ('   (' + [math]::Round($t.Elapsed.TotalSeconds, 1) + ' s)') -ForegroundColor DarkGray
}
function Find-BuildTool([string]$sdk, [string]$exe) {
    $root = Join-Path $sdk 'build-tools'
    if (-not (Test-Path -LiteralPath $root)) { throw ('找不到 build-tools：' + $root) }
    $hit = Get-ChildItem -LiteralPath $root -Directory |
        Sort-Object { try { [version]$_.Name } catch { [version]'0.0.0' } } -Descending |
        ForEach-Object { Join-Path $_.FullName $exe } |
        Where-Object { Test-Path -LiteralPath $_ } |
        Select-Object -First 1
    if (-not $hit) { throw ('build-tools 里没有 ' + $exe) }
    return $hit
}

if (-not $Version) {
    $line = (Select-String -Path (Join-Path $repo 'Cargo.toml') -Pattern '^version = ' | Select-Object -First 1).Line
    $Version = ($line -split [char]34)[1]
}
$gradleVersion = ((Select-String -Path (Join-Path $androidDir 'build.gradle.kts') -Pattern 'versionName = "([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value)
if (-not $gradleVersion) { throw '读不到 android/build.gradle.kts 里的 versionName' }
if ($gradleVersion -ne $Version) {
    Write-Warning ('gradle versionName(' + $gradleVersion + ') 与 Cargo.toml 版本(' + $Version + ') 不一致；以 gradle 为准打 APK，请让人对齐')
} else {
    Write-Host ('版本 ' + $Version + '（Cargo.toml 与 build.gradle.kts 一致）')
}

if (-not (Test-Path -LiteralPath (Join-Path $Jdk 'bin\java.exe'))) { throw ('找不到 JDK：' + $Jdk) }
$env:JAVA_HOME = $Jdk
$env:ANDROID_HOME = $Sdk
$env:ANDROID_SDK_ROOT = $Sdk
$env:CARGO_TARGET_DIR = $CargoTarget
$env:PATH = (Join-Path $Jdk 'bin') + ';' + $env:PATH
if (-not (Test-Path -LiteralPath $Gradle)) { throw ('找不到 Gradle：' + $Gradle) }

$ndk = $null
$ndkRoot = Join-Path $Sdk 'ndk'
if (Test-Path -LiteralPath $ndkRoot) {
    $ndk = (Get-ChildItem -LiteralPath $ndkRoot -Directory | Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1).FullName
}
if ($ndk) {
    $tc = Join-Path $ndk 'toolchains\llvm\prebuilt\windows-x86_64\bin'
    $cmakeBin = (Get-ChildItem -LiteralPath (Join-Path $Sdk 'cmake') -Directory -ErrorAction SilentlyContinue |
        Sort-Object Name -Descending | ForEach-Object { Join-Path $_.FullName 'bin' } |
        Where-Object { Test-Path (Join-Path $_ 'ninja.exe') } | Select-Object -First 1)
    $clang = Join-Path $tc 'aarch64-linux-android26-clang.cmd'
    $clangxx = Join-Path $tc 'aarch64-linux-android26-clang++.cmd'
    if (Test-Path -LiteralPath $clang) {
        $env:CC_aarch64_linux_android = $clang
        $env:CXX_aarch64_linux_android = $clangxx
        $env:AR_aarch64_linux_android = (Join-Path $tc 'llvm-ar.exe')
        $env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = $clang
        $env:ANDROID_NDK_HOME = $ndk
        $env:CMAKE_TOOLCHAIN_FILE_aarch64_linux_android = (Join-Path $ndk 'build\cmake\android.toolchain.cmake')
        $env:CMAKE_GENERATOR = 'Ninja'
        $pathAdd = $tc
        if ($cmakeBin) { $pathAdd = $pathAdd + ';' + $cmakeBin }
        $env:PATH = $pathAdd + ';' + $env:PATH
    } else {
        Write-Warning ('NDK 里找不到 ' + $clang + '，前置 cargo check 可能失败')
    }
} else {
    Write-Warning '找不到 Android NDK，跳过 NDK 交叉编译环境设置'
}


$so = Join-Path $CargoTarget 'aarch64-linux-android\release\libhrafnspan_mobile.so'
if ($SoPath) {
    if (-not (Test-Path -LiteralPath $SoPath)) { throw ('指定的 .so 不存在：' + $SoPath) }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $so) | Out-Null
    if ($SoPath -ne $so) { Copy-Item -LiteralPath $SoPath -Destination $so -Force }
    Write-Host ('  使用指定数据面：' + $SoPath + '（' + (Get-Item -LiteralPath $SoPath).LastWriteTime.ToString('yyyy-MM-dd HH:mm') + '）')
}
$needsRust = $false
$reason = ''
if ($SoPath) {
} elseif (-not (Test-Path -LiteralPath $so)) {
    $needsRust = $true; $reason = 'Rust 数据面还没交叉编译过'
} elseif (-not $SkipRust) {
    $soTime = (Get-Item -LiteralPath $so).LastWriteTimeUtc
    $newest = Get-ChildItem -LiteralPath (Join-Path $repo 'crates') -Recurse -File -Filter '*.rs' |
        Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
    if ($newest -and $newest.LastWriteTimeUtc -gt $soTime) {
        $needsRust = $true
        $reason = ('Rust 源码比 .so 新：' + $newest.FullName.Substring($repo.Length + 1) + '（差 ' + [math]::Round(($newest.LastWriteTimeUtc - $soTime).TotalMinutes) + ' 分钟）')
    }
}

if (-not $SkipPreflight) {
    Step '前置检查（源码新鲜度 + cargo check）' {
        if ($FreshEditSeconds -gt 0) {
            $notDeps = @('hrafnspan-agent\', 'hrafnspan-viewer\', 'hrafnspan-service\', 'hrafnspan-setup\', 'hrafnspan-input\', 'hrafnspan-elevate\', 'hrafnspan-dev\')
            $cratesDir = Join-Path $repo 'crates'
            $waited = 0
            while ($true) {
                $newestRs = Get-ChildItem -LiteralPath $cratesDir -Recurse -File -Filter '*.rs' |
                    Where-Object { $rel = $_.FullName.Substring($cratesDir.Length + 1); ($rel -notmatch '\\tests\\|\\examples\\') -and -not ($notDeps | Where-Object { $rel.StartsWith($_) }) } |
                    Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
                if (-not $newestRs) { break }
                $ageSec = ((Get-Date).ToUniversalTime() - $newestRs.LastWriteTimeUtc).TotalSeconds
                if ($ageSec -ge $FreshEditSeconds) {
                    $who = $newestRs.FullName.Substring($repo.Length + 1)
                    Write-Host ('  最新源码改动：' + $who + '（' + [math]::Round($ageSec / 60, 1) + ' 分钟前）') -ForegroundColor DarkGray
                    break
                }
                if ($waited -ge $FreshWaitSeconds) {
                    $who = $newestRs.FullName.Substring($repo.Length + 1)
                    throw ('crates/ 下 ' + $who + ' 一直在改（等了 ' + [math]::Round($waited / 60, 1) + ' 分钟仍不到 ' + $FreshEditSeconds +
                        's 安静），放弃开编。确认对方改完再跑，或加 -FreshEditSeconds 0 强行开编。')
                }
                $left = [math]::Max(0, [math]::Round($FreshEditSeconds - $ageSec))
                Write-Host ('  源码刚被改过（' + [math]::Round($ageSec) + 's 前，' + $newestRs.Name + '），等安静窗口，还需约 ' + $left + 's…') -ForegroundColor DarkYellow
                Start-Sleep -Seconds 15
                $waited += 15
            }
        }
        if (-not $SkipCargoCheck) {
            $checkLog = Join-Path $OutDir 'cargo-check.log'
            $checkErr = Join-Path $OutDir 'cargo-check.err.log'
            New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
            # 不能用 & cargo ... 2>&1：cargo 进度写在 stderr，会被当成错误记录。
            $cp = Start-Process -FilePath 'cargo' -NoNewWindow -Wait -PassThru -ArgumentList @('check', '-p', 'hrafnspan-mobile', '--target', 'aarch64-linux-android', '--offline') -RedirectStandardOutput $checkLog -RedirectStandardError $checkErr
            if ($cp.ExitCode -ne 0) {
                $errs = @(Get-Content -LiteralPath $checkErr, $checkLog -ErrorAction SilentlyContinue |
                    Select-String -Pattern '^error(\[|:)' | Select-Object -First 8 |
                    ForEach-Object { '    ' + $_.Line.Trim() })
                throw ('cargo check 没过（' + $checkErr + '）：' + $nl + ($errs -join $nl))
            }
            Write-Host '  cargo check -p hrafnspan-mobile --target aarch64-linux-android 通过' -ForegroundColor DarkGray
        }
    }
}

if ($needsRust) {
    Step ('交叉编译 Rust 数据面：' + $reason) {
        & powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $androidDir 'build-gradle.ps1') -BuildRust -Sdk $Sdk
        if ($LASTEXITCODE -ne 0) { throw 'build-gradle.ps1 -BuildRust 失败' }
    }
    if (-not (Test-Path -LiteralPath $so)) { throw ('交叉编译后仍找不到 ' + $so) }
} else {
    Write-Host ('复用已有数据面：' + $so + '（' + (Get-Item -LiteralPath $so).LastWriteTime.ToString('yyyy-MM-dd HH:mm') + '）') -ForegroundColor DarkGray
}

$signMode = 'localDebug（android\debug.keystore）'
if ($GenerateKeystore) {
    $keyDir = Join-Path $OutDir 'keys'
    New-Item -ItemType Directory -Force -Path $keyDir | Out-Null
    $jks = Join-Path $keyDir 'hrafnspan-release.jks'
    if (Test-Path -LiteralPath $jks) { throw ('一次性 keystore 已存在：' + $jks + '（要换就自己删掉再生成）') }
    $rnd = New-Object byte[] 18
    [System.Security.Cryptography.RandomNumberGenerator]::Fill($rnd)
    $pw = [Convert]::ToBase64String($rnd).Replace('/', 'a').Replace('+', 'b').Replace('=', '')
    $keytool = Join-Path $Jdk 'bin\keytool.exe'
    $ktArgs = @(
        '-genkeypair', '-keystore', $jks, '-storetype', 'PKCS12', '-alias', $KeyAlias,
        '-keyalg', 'RSA', '-keysize', '3072', '-validity', '9125',
        '-storepass', $pw, '-keypass', $pw,
        '-dname', 'CN=Hrafnspan Build, O=Hrafnspan, C=TW'
    )
    & $keytool @ktArgs
    if ($LASTEXITCODE -ne 0) { throw 'keytool 生成 keystore 失败' }
    $sidecar = Join-Path $keyDir 'hrafnspan-release.keystore.txt'
    $lines = @(
        ('keystore=' + $jks),
        ('alias=' + $KeyAlias),
        ('storepass=' + $pw),
        ('keypass=' + $pw),
        '# 一次性签名密钥：只在仓库外，绝不要提交。用它签的包装不进现有 debug 签名的安装，需先卸载。'
    )
    [System.IO.File]::WriteAllText($sidecar, ($lines -join $nl) + $nl)
    Write-Host ('  一次性 keystore：' + $jks + '（口令见 ' + $sidecar + '）')
    $Keystore = $jks; $KeystorePassword = $pw; $KeyPassword = $pw
}
if ($Keystore) {
    $resolved = (Resolve-Path -LiteralPath $Keystore).Path
    if ($resolved.StartsWith($repo, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw ('keystore 在仓库里，拒绝使用（绝不能提交密钥）：' + $resolved)
    }
    if (-not $KeystorePassword) { throw '给了 -Keystore 就必须给 -KeystorePassword' }
    $env:HRAFNSPAN_RELEASE_KEYSTORE = $resolved
    $env:HRAFNSPAN_RELEASE_STORE_PASSWORD = $KeystorePassword
    $env:HRAFNSPAN_RELEASE_KEY_ALIAS = $KeyAlias
    $env:HRAFNSPAN_RELEASE_KEY_PASSWORD = if ($KeyPassword) { $KeyPassword } else { $KeystorePassword }
    $signMode = '正式 keystore（' + $resolved + '，alias=' + $KeyAlias + '）'
} else {
    Write-Host '  签名：沿用 android\debug.keystore（覆盖安装兼容；不是对外发布证书）' -ForegroundColor DarkGray
}

$env:CARGO_TARGET_DIR = $CargoTarget
Step 'gradle assembleRelease' {
    Push-Location $androidDir
    try {
        & $Gradle 'assembleRelease' '--console=plain' '--no-daemon'
        if ($LASTEXITCODE -ne 0) { throw 'gradle assembleRelease 失败' }
    } finally { Pop-Location }
}

$apkSrc = Join-Path $androidDir 'build\outputs\apk\release'
$apk = @(Get-ChildItem -LiteralPath $apkSrc -Filter '*.apk' -File | Sort-Object LastWriteTime -Descending) | Select-Object -First 1
if ($null -eq $apk) { throw ('找不到 release APK：' + $apkSrc) }

$script:signer = ''
$script:badge = $null
Step '校验 APK（aapt2 badging + apksigner verify）' {
    $aapt2 = Find-BuildTool $Sdk 'aapt2.exe'
    $apksigner = Find-BuildTool $Sdk 'apksigner.bat'
    $badging = (& $aapt2 'dump' 'badging' $apk.FullName) -join $nl
    $pkg = if ($badging -match "package: name='([^']+)'") { $Matches[1] } else { '' }
    $vname = if ($badging -match "versionName='([^']+)'") { $Matches[1] } else { '' }
    $vcode = if ($badging -match "versionCode='([^']+)'") { $Matches[1] } else { '' }
    $sdkMin = if ($badging -match "sdkVersion:'([^']+)'") { $Matches[1] } else { '' }
    $sdkTarget = if ($badging -match "targetSdkVersion:'([^']+)'") { $Matches[1] } else { '' }
    $nativeCode = if ($badging -match "native-code: '([^']+)'") { $Matches[1] } else { '' }
    Write-Host ('  package=' + $pkg + '  versionName=' + $vname + '  versionCode=' + $vcode)
    Write-Host ('  minSdk=' + $sdkMin + '  targetSdk=' + $sdkTarget + '  native-code=' + $nativeCode)
    if ($pkg -ne 'com.hrafnspan.mobile') { throw ('包名不对：' + $pkg) }
    if ($vname -ne $gradleVersion) { throw ('versionName 不是 gradle 里写的 ' + $gradleVersion + '，实际 ' + $vname) }
    if ($nativeCode -notmatch 'arm64-v8a') { throw ('APK 里没有 arm64-v8a 的 native 库：' + $nativeCode) }

    # 必须带 -v：否则 apksigner 不打印签名方案行，断言拿到空值。
    $cert = (& $apksigner 'verify' '-v' '--print-certs' $apk.FullName 2>&1) -join $nl
    if ($LASTEXITCODE -ne 0) { throw ('apksigner verify 失败：' + $nl + $cert) }
    $signer = if ($cert -match 'certificate DN: (.+)') { $Matches[1].Trim() } else { '' }
    $schemes = @()
    if ($cert -match 'Verified using v1 scheme[^:]*: true') { $schemes += 'v1' }
    if ($cert -match 'Verified using v2 scheme[^:]*: true') { $schemes += 'v2' }
    if ($cert -match 'Verified using v3 scheme[^:]*: true') { $schemes += 'v3' }
    Write-Host ('  签名证书：' + $signer + '  方案=' + ($schemes -join '/'))
    if (-not $signer) { throw 'apksigner 没给出证书 DN' }
    $script:signer = $signer
    $script:badge = @{ versionName = $vname; versionCode = $vcode; minSdk = $sdkMin; targetSdk = $sdkTarget }

    # 包里的 .so 必须是本轮编出的版本，gradle 读 CARGO_TARGET_DIR 指错会抄到旧库。
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $z = [System.IO.Compression.ZipFile]::OpenRead($apk.FullName)
    try {
        $entry = $z.Entries | Where-Object { $_.FullName -eq 'lib/arm64-v8a/libhrafnspan_mobile.so' }
        if (-not $entry) { throw 'APK 里没有 lib/arm64-v8a/libhrafnspan_mobile.so' }
        $script:apkSoBytes = $entry.Length
        $script:apkSoTime = $entry.LastWriteTime.ToString('yyyy-MM-dd HH:mm')
        $sha = [System.Security.Cryptography.SHA256]::Create()
        try {
            $s = $entry.Open()
            try { $script:apkSoSha = ([BitConverter]::ToString($sha.ComputeHash($s)) -replace '-', '').ToLowerInvariant() }
            finally { $s.Dispose() }
        } finally { $sha.Dispose() }
        Write-Host ('  包内 native 库：lib/arm64-v8a/libhrafnspan_mobile.so  ' + $entry.Length.ToString('N0') + ' B  mtime=' + $script:apkSoTime + '  sha256=' + $script:apkSoSha)
    } finally { $z.Dispose() }

    $soBuilt = Join-Path $CargoTarget 'aarch64-linux-android\release\libhrafnspan_mobile.so'
    if (Test-Path -LiteralPath $soBuilt) {
        $bi = Get-Item -LiteralPath $soBuilt
        $script:soBytes = $bi.Length
        $script:soTime = $bi.LastWriteTime.ToString('yyyy-MM-dd HH:mm')
        Write-Host ('  构建产物：' + $soBuilt + '  ' + $bi.Length.ToString('N0') + ' B  mtime=' + $script:soTime)
        if ($bi.Length -ne $script:apkSoBytes) {
            throw ('包内 .so 与构建产物大小不一致：' + $script:apkSoBytes + ' vs ' + $bi.Length + '（gradle 的 CARGO_TARGET_DIR 和脚本不是同一个）')
        }
        $script:soSha = (Get-FileHash -LiteralPath $soBuilt -Algorithm SHA256).Hash.ToLower()
        if ($script:soSha -ne $script:apkSoSha) {
            throw ('包内 .so 的 sha256 与构建产物不一致：' + $script:apkSoSha + ' vs ' + $script:soSha)
        }
        Write-Host ('  包内 .so 与本轮构建产物 sha256 一致：' + $script:soSha) -ForegroundColor DarkGray
    } else {
        Write-Warning ('找不到构建产物 ' + $soBuilt + '，跳过包内 .so 一致性检查')
    }
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$outApk = Join-Path $OutDir ('Hrafnspan-' + $gradleVersion + '-arm64.apk')
Copy-Item -LiteralPath $apk.FullName -Destination $outApk -Force
$hash = (Get-FileHash -LiteralPath $outApk -Algorithm SHA256).Hash.ToLower()
[System.IO.File]::WriteAllText(($outApk + '.sha256'), ($hash + '  ' + (Split-Path -Leaf $outApk) + $nl))
$mb = [math]::Round((Get-Item -LiteralPath $outApk).Length / 1MB, 2)

if ($Install) {
    if (-not $AdbSerial) { throw '带 -Install 时必须指定设备：请用 -AdbSerial 传序列号（可用 adb devices 查看）' }
    $adb = Join-Path $Sdk 'platform-tools\adb.exe'
    Step ('adb install -r（设备 ' + $AdbSerial + '）') {
        & $adb '-s' $AdbSerial 'install' '-r' $outApk
        if ($LASTEXITCODE -ne 0) { throw 'adb install 失败' }
    }
}

Write-Host ''
Write-Host ('完成，用时 ' + [math]::Round($sw.Elapsed.TotalMinutes, 1) + ' 分钟') -ForegroundColor Green
Write-Output ('APK=' + $outApk)
Write-Output ('APK_MB=' + $mb)
Write-Output ('APK_SHA256=' + $hash)
Write-Output ('VERSION_NAME=' + $gradleVersion)
Write-Output ('VERSION_CODE=' + $script:badge.versionCode)
Write-Output ('PACKAGE=com.hrafnspan.mobile')
Write-Output ('SIGNER=' + $script:signer)
Write-Output ('SIGN_MODE=' + $signMode)
