import QtQuick
import QtQuick.Layouts
import QtQuick.Controls

// 没装 FluentUI 时的兜底外观：功能完全一致，只是不好看。
ApplicationWindow {
    id: root
    width: 520
    height: 420
    title: qsTr("Hrafnspan 被控端")
    visible: true

    ColumnLayout {
        anchors.fill: parent
        anchors.margins: 18
        spacing: 12

        Label {
            text: qsTr("状态：") + bridge.state
            font.pixelSize: 18
        }
        Label {
            text: qsTr("配对码：") + (bridge.pairCode.length > 0 ? bridge.pairCode : "—")
            font.pixelSize: 28
        }
        RowLayout {
            Button {
                text: qsTr("复制")
                enabled: bridge.pairCode.length > 0
                onClicked: bridge.copyPairCode()
            }
            Button {
                text: qsTr("停止")
                enabled: bridge.running
                onClicked: bridge.stop()
            }
            Button {
                text: qsTr("启动")
                enabled: !bridge.running
                onClicked: bridge.begin()
            }
        }
        Label { text: qsTr("监听：") + bridge.listenAddress }
        Label { text: qsTr("采集：") + bridge.capture }
        Label { text: qsTr("设备：") + bridge.deviceId }
        Label { text: bridge.actionMessage }
        CheckBox {
            text: qsTr("开机启动")
            checked: bridge.autostartEnabled
            onClicked: bridge.setAutostart(checked)
        }
        Item { Layout.fillHeight: true }
    }
}
