import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application") version "9.5.2"
    // Kotlin 2.0 起 Compose 编译器单独成插件，版本必须与 Kotlin 完全一致。
    id("org.jetbrains.kotlin.plugin.compose") version "2.4.21"
}

// Rust 数据面的产物位置：由 CARGO_TARGET_DIR 决定，缺省指向仓库旁的 target 目录。
val cargoTarget = System.getenv("CARGO_TARGET_DIR")?.takeIf { it.isNotBlank() }
    ?: rootDir.parentFile.resolve("target").absolutePath
val rustSo = file("$cargoTarget/aarch64-linux-android/release/libhrafnspan_mobile.so")
val jniDir = layout.buildDirectory.dir("jniLibs")
val jniDirFile = layout.buildDirectory.get().asFile.resolve("jniLibs")

val syncRustSo by tasks.registering(Copy::class) {
    from(rustSo) { into("arm64-v8a") }
    into(jniDir)
    doFirst {
        if (!rustSo.exists()) {
            throw GradleException("找不到 Rust 动态库：${rustSo.absolutePath}\n先交叉编译 aarch64-linux-android（scripts\\release-android.ps1 会做），或设置 CARGO_TARGET_DIR 指向已有的构建目录。")
        }
    }
}

android {
    namespace = "com.hrafnspan.mobile"
    compileSdk = 37
    // 依赖（compose 1.13 / miuix 0.9.5）要求 API 37.1+；AGP 9 用 compileSdkMinor 表达小版本。
    compileSdkMinor = 2

    defaultConfig {
        // 应用身份：改名后与旧包互不相干，旧用户需重装并迁移数据。
        applicationId = "com.hrafnspan.mobile"
        minSdk = 26
        targetSdk = 37
        // ART 按 versionCode 判断是否需要重新编译 dex：同版本号覆盖安装时，
        // 旧的 vdex 会被继续复用，改了 native 方法签名的 Java 侧会「看起来没生效」。
        versionCode = 48
        versionName = "0.1.2"
        ndk { abiFilters += "arm64-v8a" }
    }

    signingConfigs {
        create("localDebug") {
            // 与旧构建链完全相同的调试证书，保证覆盖安装不会因签名不同而失败。
            storeFile = file("debug.keystore")
            storePassword = "android"
            keyAlias = "androiddebugkey"
            keyPassword = "android"
        }
        // 正式签名：只有显式给了 HRAFNSPAN_RELEASE_KEYSTORE（仓库外的 keystore 绝对路径）才注册。
        // 不给时 release 继续用 localDebug——本机已有的安装能覆盖升级，仓库里也不会多出密钥；
        // 口令只从进程环境变量读（scripts/release-android.ps1 负责注入），不落盘、不进版本库。
        val releaseStore = System.getenv("HRAFNSPAN_RELEASE_KEYSTORE")?.takeIf { it.isNotBlank() }
        if (releaseStore != null) {
            create("release") {
                storeFile = file(releaseStore)
                storePassword = System.getenv("HRAFNSPAN_RELEASE_STORE_PASSWORD").orEmpty()
                keyAlias = System.getenv("HRAFNSPAN_RELEASE_KEY_ALIAS") ?: "hrafnspan"
                keyPassword = System.getenv("HRAFNSPAN_RELEASE_KEY_PASSWORD").orEmpty()
            }
        }
    }

    buildTypes {
        getByName("debug") {
            signingConfig = signingConfigs.getByName("localDebug")
        }
        getByName("release") {
            isMinifyEnabled = false
            // 有正式签名就用它，没有就沿用调试证书（见上面 signingConfigs 的说明）。
            signingConfig = signingConfigs.findByName("release") ?: signingConfigs.getByName("localDebug")
        }
    }

    sourceSets["main"].apply {
        manifest.srcFile("AndroidManifest.xml")
        java.srcDirs("java")
        kotlin.srcDirs("kotlin")
        jniLibs.srcDir(jniDirFile)
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    packaging {
        jniLibs { useLegacyPackaging = false }
    }

    buildFeatures {
        buildConfig = true
        // 入口页/设置页用 Compose（Miuix）；会话页仍是手写 SurfaceView，零拷贝路径不动。
        compose = true
    }
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_17)
    }
}

tasks.named("preBuild") { dependsOn(syncRustSo) }

dependencies {
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    // Compose 1.13 稳定版（与 Miuix 0.9.5-rc01 同代；Miuix 传递依赖 compose.foundation 1.13.0-rc01，这里锁更高稳定版）。
    implementation("androidx.compose.ui:ui:1.13.0")
    implementation("androidx.compose.ui:ui-graphics:1.13.0")
    implementation("androidx.compose.foundation:foundation:1.13.0")
    implementation("androidx.compose.material3:material3:1.5.0")
    implementation("androidx.activity:activity-compose:1.13.0")
    // 入口页视觉框架：Miuix（小米 HyperOS 风格的 Compose 组件库）。
    // 0.9.5-rc01 = Kotlin 2.4.21 + Compose 1.13.0-rc01，与上面的工具链一致。
    implementation("top.yukonga.miuix.kmp:miuix-ui:0.9.5-rc01")
    // Miuix 官方图标集（ImageVector，与 miuix-ui 同版本）：设置/联系人/加号/链接/更多/重命名
    // 直接用官方图形，不再用「✎」这种文本字形，也不用自绘 Canvas 拼图标。
    implementation("top.yukonga.miuix.kmp:miuix-icons:0.9.5-rc01")
    // 目录上传：SAF 只给 content:// URI，用 DocumentFile 递归枚举这棵树（不引入额外传递依赖）。
    implementation("androidx.documentfile:documentfile:1.0.1")
    // 扫码连接（ROADMAP 6B「二维码扫描」）：CameraX 负责预览与取 Y 平面，
    // zxing:core 是纯 JVM 的二维码解码（Apache-2.0），刻意不引 ML Kit / Play Services——
    // 一条连接码用不到按机型下发模型的识别库，而且那样就没法在 JVM 单测里跑解码链路。
    implementation("androidx.camera:camera-core:1.7.0")
    implementation("androidx.camera:camera-camera2:1.7.0")
    implementation("androidx.camera:camera-lifecycle:1.7.0")
    implementation("androidx.camera:camera-view:1.7.0")
    implementation("com.google.zxing:core:3.5.4")
    debugImplementation("androidx.compose.ui:ui-tooling:1.13.0")
    testImplementation("junit:junit:4.13.2")
}
