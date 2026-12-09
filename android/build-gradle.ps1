# Android 控制端：Gradle + Kotlin 构建入口（旧的无 Gradle 链路 build.ps1 仍保留兜底）。
#
# 用法：
#   .\android\build-gradle.ps1              # 编译 debug APK
#   .\android\build-gradle.ps1 -Install     # 编译并安装到已连接设备
#   .\android\build-gradle.ps1 -BuildRust   # 顺手交叉编译 Rust 数据面
#
# 约定：
#   - JAVA_HOME 必须是 17 以上（AGP 9.x 的硬要求），JDK 由 JAVA_HOME 指定；
#   - Rust 动态库位置由 CARGO_TARGET_DIR 决定；
#   - 产物复制到 android\build\hrafnspan-debug.apk，签名与旧链路一致。
param(
    [switch]$Install,
    [switch]$BuildRust,
    [string]$Sdk = '',
    [string]$Addr = ""
)

$ErrorActionPreference = "Stop"
if (-not $Sdk) {
    if ($env:ANDROID_HOME) { $Sdk = $env:ANDROID_HOME }
    elseif ($env:ANDROID_SDK_ROOT) { $Sdk = $env:ANDROID_SDK_ROOT }
    else { $Sdk = Join-Path $env:LOCALAPPDATA 'Android\Sdk' }
}
$root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$androidDir = Join-Path $root "android"
$buildDir = Join-Path $androidDir "build"
$gradle = $null
if ($env:GRADLE_HOME) {
    $gradleBat = Join-Path $env:GRADLE_HOME "bin\gradle.bat"
    if (Test-Path -LiteralPath $gradleBat) { $gradle = $gradleBat }
}
if (-not $gradle) {
    $gradleCmd = Get-Command gradle.bat -ErrorAction SilentlyContinue
    if (-not $gradleCmd) { $gradleCmd = Get-Command gradle -ErrorAction SilentlyContinue }
    if ($gradleCmd) { $gradle = $gradleCmd.Source }
}
if (-not $gradle) { throw "找不到 Gradle：请设置 GRADLE_HOME（指向含 bin\gradle.bat 的目录），或把 gradle.bat／gradle 加入 PATH" }

function Find-Jdk21 {
    $candidates = @($env:JAVA_HOME)
    foreach ($c in $candidates) {
        if (-not $c) { continue }
        $java = Join-Path $c "bin\java.exe"
        if (Test-Path $java) {
            # java -version 把版本号写到 stderr，在 EAP=Stop 下会被当成终止错误，这里用 cmd 合并两路输出。
            $ver = (& cmd /c ($java + " -version 2>&1") | Select-Object -First 1) -join ""
            if ($ver -match "version ""(\d+)") {
                if ([int]$matches[1] -ge 17) { return $c }
            }
        }
    }
    throw "找不到 JDK 17+：请设置 JAVA_HOME（AGP 9.x 不支持 JDK 11）"
}

function Find-Ndk([string]$sdk) {
    $dir = Join-Path $sdk "ndk"
    if (-not (Test-Path $dir)) { throw "找不到 NDK：$dir" }
    $candidates = Get-ChildItem $dir -Directory | Sort-Object { [version]$_.Name } -Descending
    foreach ($c in $candidates) {
        $clang = Join-Path $c.FullName "toolchains\llvm\prebuilt\windows-x86_64\bin\aarch64-linux-android26-clang.cmd"
        if (Test-Path $clang) { return $c.FullName }
    }
    throw "NDK 里没有 aarch64-linux-android26-clang：$dir"
}

$jdk = Find-Jdk21
$env:JAVA_HOME = $jdk
$env:ANDROID_HOME = $Sdk
$env:ANDROID_SDK_ROOT = $Sdk
Write-Host "JDK         : $jdk"
Write-Host "Android SDK : $Sdk"

if (-not (Test-Path $gradle)) { throw "找不到 Gradle：$gradle（检查 GRADLE_HOME 或 PATH）" }

if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $root "target" }
$soSrc = Join-Path $env:CARGO_TARGET_DIR "aarch64-linux-android\release\libhrafnspan_mobile.so"

if ($BuildRust -or -not (Test-Path $soSrc)) {
    Write-Host "交叉编译 Rust 数据面（aarch64-linux-android）..."
    $ndk = Find-Ndk $Sdk
    $toolchain = Join-Path $ndk "toolchains\llvm\prebuilt\windows-x86_64\bin"
    $env:CC_aarch64_linux_android = Join-Path $toolchain "aarch64-linux-android26-clang.cmd"
    $env:CXX_aarch64_linux_android = Join-Path $toolchain "aarch64-linux-android26-clang++.cmd"
    $env:AR_aarch64_linux_android = Join-Path $toolchain "llvm-ar.exe"
    $env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = $env:CC_aarch64_linux_android
    # opus 的构建脚本走 CMake：必须给 NDK 的 toolchain 文件，并且用 Ninja 而不是
    # 默认的 Visual Studio 生成器（后者会去要 VCTargetsPath，交叉编译直接失败）。
    $env:ANDROID_NDK_HOME = $ndk
    $env:CMAKE_TOOLCHAIN_FILE_aarch64_linux_android = Join-Path $ndk "build\cmake\android.toolchain.cmake"
    $env:CMAKE_GENERATOR = "Ninja"
    $cmakeBin = Get-ChildItem (Join-Path $Sdk "cmake") -Directory -ErrorAction SilentlyContinue |
        Sort-Object Name -Descending |
        ForEach-Object { Join-Path $_.FullName "bin" } |
        Where-Object { Test-Path (Join-Path $_ "ninja.exe") } |
        Select-Object -First 1
    if (-not $cmakeBin) { throw "SDK 里找不到带 ninja.exe 的 cmake（cmake\<ver>\bin\ninja.exe）" }
    $oldPath = $env:PATH
    $env:PATH = $toolchain + ";" + $cmakeBin + ";" + $oldPath
    Push-Location $root
    try {
        $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
        if (-not $cargoCmd) { throw "找不到 cargo：请安装 Rust 工具链（rustup）并确保 cargo 在 PATH 中" }
        $cargoExe = $cargoCmd.Source
        & $cargoExe build -p hrafnspan-mobile --target aarch64-linux-android --release
        if ($LASTEXITCODE -ne 0) { throw "cargo 交叉编译失败" }
    } finally {
        Pop-Location
        $env:PATH = $oldPath
    }
}

Push-Location $androidDir
try {
    & $gradle assembleDebug --console=plain --no-daemon
    if ($LASTEXITCODE -ne 0) { throw "gradle assembleDebug 失败" }
} finally {
    Pop-Location
}

$apkSrc = Join-Path $androidDir "build\outputs\apk\debug\hrafnspan-android-debug.apk"
if (-not (Test-Path $apkSrc)) { throw "找不到 Gradle 产物：$apkSrc" }
New-Item -ItemType Directory -Force -Path $buildDir | Out-Null
$apk = Join-Path $buildDir "hrafnspan-debug.apk"
Copy-Item $apkSrc $apk -Force
$size = [math]::Round((Get-Item $apk).Length / 1MB, 2)
Write-Host "APK=$apk"
Write-Host "APK_SIZE_MB=$size"

if ($Install) {
    $adb = Join-Path $Sdk "platform-tools\adb.exe"
    & $adb install -r $apk
    if ($LASTEXITCODE -ne 0) { throw "adb install 失败" }
    $argsList = @("shell", "am", "start", "-n", "com.hrafnspan.mobile/com.hrafnspan.mobile.MainActivity")
    if ($Addr) { $argsList += @("--es", "addr", $Addr) }
    & $adb @argsList
}
