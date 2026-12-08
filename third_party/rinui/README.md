# RinUI（vendored）

上游：https://github.com/RinLit-233-shiroko/Rin-UI ，MIT，v0.5.0（master 分支，2026-11）。

这里放的是 **裁剪后的 QML 运行时**：只保留 `RinUI/` 下的 QML 模块、字体与翻译，
去掉了 Python（`core/*.py`、`hooks/`）、examples、tests 和 .ts 源文件。
宿主程序（hrafnspan-shell）用 C++ 实现了上游由 PySide 提供的两个全局对象：
`ThemeManager`（见 ui/shell/src/theme_manager.cpp）与 `WinEventManager`（win_event_manager.cpp）。

## 相对上游的改动（升级时需重新应用）

1. **去掉 QtQuick 导入的版本号**：上游写 `import QtQuick 2.15`，在 Qt 6.8 下会把 API 限制在 2.15，
   导致 `Rectangle.bottomRightRadius`（Qt 6.7+）不可用。已把 92 个 .qml 的
   `import QtQuick 2.x` / `QtQuick.Controls 2.x` / `QtQuick.Layouts 2.x` / `QtQuick.Window 2.x` /
   `QtQuick.Templates 2.x` 统一改成不带版本。
2. **windows/FluentWindowBase.qml**：删掉 `topPadding: 0`（Qt 6.8 的 ApplicationWindow 没有 padding 属性）。

除以上两点外未改动组件逻辑。
