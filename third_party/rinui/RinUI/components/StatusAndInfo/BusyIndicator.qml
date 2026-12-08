import QtQuick
import QtQuick.Controls.Basic
import QtQuick.Layouts
import "../../themes"
import "../../components"

ProgressRing {
    property bool running: true  // 兼容BusyIndicator
    state: ProgressRing.Running
    indeterminate: running
}
