# Hrafnspan 桌面外壳（Qt 6 + QML）
#
# 设计约束：
# - 外壳只做控制面（设备、参数、状态），媒体面仍在 Rust 进程里
# - 界面外观用 RinUI（third_party/rinui，MIT）；RinUI 缺失时 shell 仍能跑，
#   此时加载 qml/Main.qml（只用 Qt Quick Controls 的兜底界面）。

cmake_minimum_required(VERSION 3.21)
project(hrafnspan-shell LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

# Widgets 只为托盘：QSystemTrayIcon / QMenu 都在 QtWidgets 里，而它们在
# QGuiApplication 下不可用（QSystemTrayIcon 内部要建一个隐藏的 QWidget 窗口）。
# Concurrent 只为一件事：缩略图的 PNG 编码与写盘要离开 GUI 线程
# （见 viewer_bridge.cpp 的 maybeCaptureThumb：主线程缩放、QtConcurrent 编码落盘）。
find_package(Qt6 6.5 REQUIRED COMPONENTS Core Gui Widgets Qml Quick QuickControls2 Network Concurrent)

# qmlcachegen 在编译期也要能解析 `import RinUI`，否则 QML_FILES 里的页面会报模块找不到。
set(QML_IMPORT_PATH "${CMAKE_CURRENT_SOURCE_DIR}/../../third_party/rinui" CACHE STRING "QML import path" FORCE)

qt_add_executable(hrafnspan-shell
    src/main.cpp
    src/frame_item.cpp
    # GPU 零拷贝消费端（docs/DESIGN-ZEROCOPY.md §5 第 3 条）：
    # DuplicateHandle + OpenSharedResource1 → QRhiTexture → QSGTexture，按句柄缓存。
    src/gpu_frame.cpp
    src/frame_provider.cpp
    src/viewer_bridge.cpp
    # 本机被控桥：并进外壳之前它是 ui/agentui 的 AgentBridge，两者只该有一份。
    src/host_bridge.cpp
    # 托盘常驻：关窗口只隐藏、退出走托盘菜单（见 docs/DESIGN-APP.md 的 M2）。
    src/tray_controller.cpp
    # 账号桥：调控制端的 --account-login/--account-devices，把 JSON 翻成 QML 用的形状。
    src/account_bridge.cpp
    # 中继/STUN/打洞地址设置桥：QSettings 落盘 + 借 --probe-stun 探测出口地址。
    src/relay_bridge.cpp
    # "找不到控制端"的同一句话：会话页与账号页共用，避免两处说法分叉。
    src/viewer_launch.cpp
    # RinUI（MIT）的两个 Python 单例的 C++ 替身：主题/强调色/Mica 与原生拖拽/最大化。
    src/theme_manager.cpp
    src/win_event_manager.cpp
    # 二维码编码（Nayuki QR Code generator，MIT）：把连接码画成图给手机扫，
    # 省掉抄 90 多个字符。Windows 侧只编不解，Android 侧用 zxing 解。
    third_party/qrcodegen/qrcodegen.cpp
)

qt_add_resources(hrafnspan-shell brand_icon PREFIX "/brand" FILES hrafnspan.ico)
qt_add_resources(hrafnspan-shell brand_svg
    PREFIX "/brand"
    BASE "${CMAKE_CURRENT_SOURCE_DIR}/../../docs/branding"
    FILES "${CMAKE_CURRENT_SOURCE_DIR}/../../docs/branding/hrafnspan.svg"
)

# qrcodegen.hpp 是按 "qrcodegen.hpp" 引用的（库内没有目录前缀），单独加一条搜索路径。
target_include_directories(hrafnspan-shell PRIVATE "${CMAKE_CURRENT_SOURCE_DIR}/third_party/qrcodegen")

# 让 QML 模块的资源前缀固定为 /qt/qml/（QTP0001），loadFromModule 才能稳定解析
if (QT_VERSION GREATER_EQUAL 6.5)
    qt_policy(SET QTP0001 NEW)
endif ()

# UiTokens 是 QML 单例（pragma Singleton）：必须显式告诉 qt_add_qml_module，
# 否则生成的 qmldir 里它只是个普通类型，import Hrafnspan 之后按名字取不到 UiTokens。
set_source_files_properties(qml/components/UiTokens.qml PROPERTIES QT_QML_SINGLETON_TYPE TRUE)

qt_add_qml_module(hrafnspan-shell
    URI Hrafnspan
    VERSION 1.0
    # 资源前缀固定 /qt/qml，qrc 里的 qmldir 就是 loadFromModule 的默认查找位置之一
    RESOURCE_PREFIX "/qt/qml"
    # 同时把模块目录放到 exe 旁边（bin/Hrafnspan），开发时也走文件系统导入
    OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin"
    QML_FILES
        qml/Main.qml
        qml/MainRin.qml
        # 三个页面 + 画质抽屉 / 添加设备对话框（界面信息架构重构）
        qml/HomePage.qml
        qml/SessionPage.qml
        qml/SettingsPage.qml
        # 账号页（登录 + 设备列表 + 点设备直连），跨网时替代连接码
        qml/AccountPage.qml
        # 设计 token 单例：颜色/字号/圆角/间距/控件高度只在这里定义一次。
        qml/components/UiTokens.qml
        # 通用小组件：设备卡片、状态胶囊、画质抽屉、设置行/分组、图标按钮、窗口按钮
        qml/components/DeviceCard.qml
        qml/components/StatusCapsule.qml
        qml/components/QualityDrawer.qml
        qml/components/UiSettingRow.qml
        qml/components/UiSettingGroup.qml
        # 本机被控弹窗（连接码/配对码）：原来是 HostPage 整页，现在从顶栏点开。
        qml/components/HostCodeDialog.qml
        qml/components/OfflineReturnDialog.qml
        qml/components/WindowsSessionDialog.qml
        # 首页/设置页的分组标题、空状态与分区导航：两页共用，放在组件目录里各注册一次。
        qml/components/UiSectionHeader.qml
        qml/components/UiEmptyState.qml
        qml/components/UiNavItem.qml
        qml/components/UiIconButton.qml
        qml/components/UiWindowButton.qml
        # 细滚动条：首页与设置页共用一份，滑块位移按比例算（不是 contentY 直接当位移）。
        qml/components/UiScrollThumb.qml
)

# Qt6::GuiPrivate 是 INTERFACE target（Windows 上没有独立的 Qt6GuiPrivate.lib，
# 相关符号都在 Qt6Gui 里），它只补私有头搜索路径。设计文档 §1.3 要求有它：
# qrhid3d11_p.h 里的 RHI 内部结构从此可见。当前实现刻意只走公开的
# QRhi::nativeHandles()（rhi/qrhi_platform.h）取 ID3D11Device*，不碰私有布局——
# 私有 API 布局随 Qt 小版本变化，靠它在现场会直接崩（见 §6.1 风险）。
# 注意 Qt6::GuiPrivate 不是可 find_package 的组件（Qt6Gui 目录里没有
# Qt6GuiPrivateConfig.cmake），它由 Qt6GuiAdditionalTargetInfo.cmake 在
# find_package(Qt6 COMPONENTS Gui) 时提升成全局导入目标，直接 link 即可。
target_link_libraries(hrafnspan-shell PRIVATE
    Qt6::Core Qt6::Gui Qt6::Widgets Qt6::Qml Qt6::Quick Qt6::QuickControls2 Qt6::Network
    Qt6::Concurrent
    Qt6::GuiPrivate
)

# Mica / 深色标题栏 / 圆角要用 DWM API。
if (WIN32)
    # advapi32 是 SCM 查询（OpenSCManagerW / QueryServiceStatusEx）的入口，
    # 用来判断被控端是否已由 hrafnspan-service 托管。
    # iphlpapi 是 GetExtendedTcpTable 的入口：监听端口被占时要点名占用进程（host_bridge.cpp）。
    target_link_libraries(hrafnspan-shell PRIVATE dwmapi advapi32 iphlpapi)
endif ()

# 版本号只有一个来源：工作区 Cargo.toml 的 [workspace.package] version。
# 之前这里手写 "0.1.0"，Rust 侧到 0.3.0 时外壳日志还印 0.1.0，用户看到的与实际不一致。
file(STRINGS "${CMAKE_CURRENT_SOURCE_DIR}/../../Cargo.toml" _version_line
    REGEX "^version = \"[0-9]+\\.[0-9]+\\.[0-9]+\"")
string(REGEX MATCH "[0-9]+\\.[0-9]+\\.[0-9]+" HRAFNSPAN_VERSION "${_version_line}")
if (NOT HRAFNSPAN_VERSION)
    message(FATAL_ERROR "无法从 Cargo.toml 解析版本号")
endif ()
message(STATUS "Hrafnspan 外壳版本: ${HRAFNSPAN_VERSION}")

if (WIN32)
    enable_language(RC)
    string(REPLACE "." "," HRAFNSPAN_VERSION_COMMA "${HRAFNSPAN_VERSION}")
    configure_file(windows-version.rc.in "${CMAKE_CURRENT_BINARY_DIR}/hrafnspan-version.rc" @ONLY)
    set_source_files_properties("${CMAKE_CURRENT_BINARY_DIR}/hrafnspan-version.rc"
        PROPERTIES OBJECT_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/hrafnspan.ico")
    target_sources(hrafnspan-shell PRIVATE "${CMAKE_CURRENT_BINARY_DIR}/hrafnspan-version.rc")
endif ()

target_compile_definitions(hrafnspan-shell PRIVATE
    HRAFNSPAN_VERSION="${HRAFNSPAN_VERSION}"
    # 开发时直接从源码树加载 RinUI QML，改组件不用重建 exe；发布包由下面的 copy_directory 复制。
    HRAFNSPAN_RINUI_DIR="${CMAKE_CURRENT_SOURCE_DIR}/../../third_party/rinui"
    # 开发机没装发布包：允许外壳从仓库根找 scripts/allow-firewall.ps1（「放行防火墙」按钮）。
    # 发布包里脚本就在 exe 旁边的 scripts/，走 HostBridge::resolveFirewallScript 的前几条候选。
    HRAFNSPAN_REPO_ROOT="${CMAKE_CURRENT_SOURCE_DIR}/../.."
)

# 把 RinUI（third_party/rinui，MIT）复制到 exe 旁边的 rinui/，运行时由 addImportPath 加载。
add_custom_command(TARGET hrafnspan-shell POST_BUILD
    COMMAND "${CMAKE_COMMAND}" -E copy_directory
        "${CMAKE_CURRENT_SOURCE_DIR}/../../third_party/rinui"
        "$<TARGET_FILE_DIR:hrafnspan-shell>/rinui"
    COMMENT "复制 RinUI QML 模块到输出目录"
)

set_target_properties(hrafnspan-shell PROPERTIES
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin"
)

# 发布符号包需要外壳的 PDB：MSVC Release 默认不生成调试信息，这里显式打开。
# 只影响编译/链接的调试信息，不改变优化；PDB 不进发布目录，由 package.ps1 /
# release-windows.ps1 单独收进 -pdb.zip（见 docs/DISTRIBUTION.md §4.2）。
if (MSVC)
    target_compile_options(hrafnspan-shell PRIVATE $<$<CONFIG:Release>:/Zi>)
    target_link_options(hrafnspan-shell PRIVATE $<$<CONFIG:Release>:/DEBUG>)
endif ()
