# Hrafnspan 被控端面板（Qt 6 + QML）
#
# 职责边界：只管"被控端在不在跑、配对码是多少、谁连过"，媒体面全部在 hrafnspan-agent 里。
# 面板本身是 agent 的父进程（QProcess 拉起），关掉窗口就结束 agent——
# 被人随手关掉后发现连不上，比留着后台进程更糟。

cmake_minimum_required(VERSION 3.21)
project(hrafnspan-agentui LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

find_package(Qt6 6.5 REQUIRED COMPONENTS Core Gui Qml Quick QuickControls2)

qt_add_executable(hrafnspan-agentui
    src/main.cpp
    src/agent_bridge.cpp
)

set(brand_icon "${CMAKE_CURRENT_SOURCE_DIR}/../shell/hrafnspan.ico")
set_source_files_properties("${brand_icon}" PROPERTIES QT_RESOURCE_ALIAS hrafnspan.ico)
qt_add_resources(hrafnspan-agentui brand_icon PREFIX "/brand" FILES "${brand_icon}")
if (WIN32)
    enable_language(RC)
    configure_file(windows-icon.rc.in "${CMAKE_CURRENT_BINARY_DIR}/windows-icon.rc" @ONLY)
    set_source_files_properties("${CMAKE_CURRENT_BINARY_DIR}/windows-icon.rc"
        PROPERTIES OBJECT_DEPENDS "${brand_icon}")
    target_sources(hrafnspan-agentui PRIVATE "${CMAKE_CURRENT_BINARY_DIR}/windows-icon.rc")
endif ()

if (QT_VERSION GREATER_EQUAL 6.5)
    qt_policy(SET QTP0001 NEW)
endif ()

qt_add_qml_module(hrafnspan-agentui
    URI HrafnspanAgent
    VERSION 1.0
    RESOURCE_PREFIX "/qt/qml"
    OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin"
    QML_FILES
        qml/MainFluent.qml
        qml/Main.qml
)

target_link_libraries(hrafnspan-agentui PRIVATE
    Qt6::Core Qt6::Gui Qt6::Qml Qt6::Quick Qt6::QuickControls2
)

target_compile_definitions(hrafnspan-agentui PRIVATE
    HRAFNSPAN_VERSION="0.1.0"
)

set_target_properties(hrafnspan-agentui PROPERTIES
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}/bin"
)
