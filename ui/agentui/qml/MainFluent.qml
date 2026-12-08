import QtQuick
import QtQuick.Layouts
import QtQuick.Controls
import FluentUI

FluWindow {
    id: root
    width: 520
    // 预留连接码整串换行（最多两行）的高度。
    height: 520
    minimumWidth: 480
    minimumHeight: 480
    title: qsTr("Hrafnspan 被控端")
    visible: true

    // 连接码只提供全文复制，不引入二维码编码库。
    // 状态文案在 UI 翻译，C++ 只给机器状态名。
    readonly property string stateText: {
        switch (bridge.state) {
        case "idle": return qsTr("未启动")
        case "starting": return qsTr("启动中…")
        case "waiting": return qsTr("等待控制端连接")
        case "connected": return qsTr("控制端已连接")
        case "streaming": return qsTr("正在推流")
        case "stopped": return qsTr("已停止")
        case "error": return qsTr("出错")
        default: return bridge.state
        }
    }
    readonly property color stateColor: {
        switch (bridge.state) {
        case "streaming": return "#3aa76d"
        case "connected": return "#3aa76d"
        case "waiting": return "#2f6fd0"
        case "error": return "#c0392b"
        default: return "#8a8a8a"
        }
    }

    FluFrame {
        anchors.fill: parent
        anchors.margins: 16
        radius: 8

        ColumnLayout {
            anchors.fill: parent
            anchors.margins: 18
            spacing: 14

            RowLayout {
                Layout.fillWidth: true
                spacing: 10
                Rectangle {
                    width: 10
                    height: 10
                    radius: 5
                    color: root.stateColor
                }
                FluText {
                    text: root.stateText
                    font: FluTextStyle.BodyStrong
                }
                Item { Layout.fillWidth: true }
                FluText {
                    text: qsTr("已连接过 ") + bridge.connections + qsTr(" 次")
                    font: FluTextStyle.Caption
                    textColor: FluTheme.fontSecondaryColor
                    visible: bridge.connections > 0
                }
            }

            FluDivider { Layout.fillWidth: true }

            FluText {
                text: qsTr("配对码（10 分钟内有效）")
                font: FluTextStyle.Caption
                textColor: FluTheme.fontSecondaryColor
            }
            RowLayout {
                Layout.fillWidth: true
                spacing: 12
                FluText {
                    text: bridge.pairCode.length > 0 ? bridge.pairCode : "— — — — — — — —"
                    font: FluTextStyle.TitleLarge
                    textColor: bridge.pairCode.length > 0 ? FluTheme.primaryColor : FluTheme.fontSecondaryColor
                }
                Item { Layout.fillWidth: true }
                FluFilledButton {
                    text: qsTr("复制")
                    enabled: bridge.pairCode.length > 0
                    onClicked: bridge.copyPairCode()
                }
            }

            FluText {
                text: qsTr("控制端首次连接时填这个码，之后会记住；撤销授权删掉被控端 trusted 目录里的文件即可。")
                font: FluTextStyle.Caption
                textColor: FluTheme.fontSecondaryColor
                wrapMode: Text.WordWrap
                Layout.fillWidth: true
                visible: bridge.pairCode.length > 0
            }

            FluDivider { Layout.fillWidth: true }

            FluText {
                text: qsTr("连接码（60 秒内有效，控制端粘这一串就能连）")
                font: FluTextStyle.Caption
                textColor: FluTheme.fontSecondaryColor
            }
            RowLayout {
                Layout.fillWidth: true
                spacing: 12
                FluText {
                    // 连接码必须整串显示，不能省略，放不下就换行。
                    Layout.fillWidth: true
                    text: bridge.linkCode.length > 0 ? bridge.linkCode : "—"
                    font: FluTextStyle.Body
                    wrapMode: Text.WrapAnywhere
                    textColor: bridge.linkCodeRemaining > 0 ? FluTheme.primaryColor
                                                            : FluTheme.fontSecondaryColor
                }
                FluFilledButton {
                    text: qsTr("复制")
                    enabled: bridge.linkCode.length > 0
                    onClicked: bridge.copyLinkCode()
                }
            }

            FluText {
                Layout.fillWidth: true
                font: FluTextStyle.Caption
                textColor: bridge.linkCodeRemaining > 0 ? FluTheme.fontSecondaryColor : "#c0392b"
                wrapMode: Text.WordWrap
                text: bridge.linkCode.length === 0
                      ? qsTr("启动被控端后这里会出现连接码。")
                      : bridge.linkCodeRemaining > 0
                        ? qsTr("还剩 ") + bridge.linkCodeRemaining + qsTr(" 秒；过期后点「停止」再「启动」换新码。")
                        : qsTr("已过期：这个码已经不能用了，点「停止」再「启动」换新码。")
            }

            FluDivider { Layout.fillWidth: true }

            GridLayout {
                Layout.fillWidth: true
                columns: 2
                rowSpacing: 8
                columnSpacing: 16
                FluText { text: qsTr("监听地址"); font: FluTextStyle.Caption; textColor: FluTheme.fontSecondaryColor }
                FluText {
                    text: bridge.listenAddress.length > 0 ? bridge.listenAddress : "—"
                    font: FluTextStyle.Body
                }
                FluText { text: qsTr("采集源"); font: FluTextStyle.Caption; textColor: FluTheme.fontSecondaryColor }
                FluText {
                    text: bridge.capture.length > 0 ? bridge.capture : "—"
                    font: FluTextStyle.Body
                }
                FluText { text: qsTr("设备标识"); font: FluTextStyle.Caption; textColor: FluTheme.fontSecondaryColor }
                FluText {
                    text: bridge.deviceId.length > 0 ? bridge.deviceId.substring(0, 16) : "—"
                    font: FluTextStyle.Body
                }
            }

            // 有连接时把「断开」放在最显眼处，便于踢掉异常连接。
            FluFrame {
                Layout.fillWidth: true
                radius: 6
                visible: bridge.state === "connected" || bridge.state === "streaming"
                ColumnLayout {
                    anchors.fill: parent
                    anchors.margins: 12
                    spacing: 8
                    FluText {
                        text: qsTr("当前有控制端连着")
                        font: FluTextStyle.BodyStrong
                    }
                    FluText {
                        text: qsTr("断开只会结束这一次会话，被控端继续等待下一次连接（审计与未传完的文件都会保留）。")
                        font: FluTextStyle.Caption
                        textColor: FluTheme.fontSecondaryColor
                        wrapMode: Text.WordWrap
                        Layout.fillWidth: true
                    }
                    RowLayout {
                        Layout.fillWidth: true
                        Item { Layout.fillWidth: true }
                        FluButton {
                            text: qsTr("断开当前连接")
                            onClicked: bridge.disconnectClient()
                        }
                    }
                }
            }

            Item { Layout.fillHeight: true }

            // 操作反馈与开机自启放最后一行，避免正文变动时按钮跳动。
            FluText {
                Layout.fillWidth: true
                text: bridge.actionMessage
                font: FluTextStyle.Caption
                textColor: FluTheme.fontSecondaryColor
                elide: Text.ElideRight
            }

            RowLayout {
                Layout.fillWidth: true
                spacing: 12
                FluToggleSwitch {
                    id: autostartSwitch
                    text: qsTr("开机启动")
                    checked: bridge.autostartEnabled
                    onClicked: bridge.setAutostart(checked)
                    Connections {
                        target: bridge
                        function onAutostartChanged() { autostartSwitch.checked = bridge.autostartEnabled }
                    }
                }
                Item { Layout.fillWidth: true }
                FluText {
                    text: bridge.running ? qsTr("被控端运行中") : qsTr("被控端未运行")
                    font: FluTextStyle.Caption
                    textColor: FluTheme.fontSecondaryColor
                }
                FluButton {
                    text: bridge.running ? qsTr("停止") : qsTr("启动")
                    onClicked: bridge.running ? bridge.stop() : bridge.begin()
                }
                FluButton {
                    text: qsTr("关闭")
                    onClicked: Qt.quit()
                }
            }
        }
    }
}
