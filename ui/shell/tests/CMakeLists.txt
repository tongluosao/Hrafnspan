cmake_minimum_required(VERSION 3.21)
project(NetworkSettingsProbe LANGUAGES CXX)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_AUTOMOC ON)
find_package(Qt6 REQUIRED COMPONENTS Core Gui Network)
add_executable(network-settings-probe
    network_settings_probe.cpp
    ../src/host_bridge.cpp ../src/host_bridge.h
    ../src/relay_bridge.cpp ../src/relay_bridge.h
    ../third_party/qrcodegen/qrcodegen.cpp)
target_include_directories(network-settings-probe PRIVATE ../src ../third_party/qrcodegen)
target_link_libraries(network-settings-probe PRIVATE Qt6::Core Qt6::Gui Qt6::Network advapi32 iphlpapi)
enable_testing()
add_test(NAME network-settings-probe COMMAND network-settings-probe)
