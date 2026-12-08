// Gradle 工程：Android 控制端。
// 为什么现在引入 Gradle：Miuix 是 Compose 库，无 Gradle 的 aapt2+javac+d8 链路
// 无法可靠地处理 AAR 资源合并与 Compose 编译器插件；旧链路保留为兜底（build.ps1）。
pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}
dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}
rootProject.name = "hrafnspan-android"
