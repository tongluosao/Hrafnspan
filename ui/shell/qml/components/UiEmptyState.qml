// 空 / 加载状态共用一块低对比卡片：写明下一步动作，busy 时左侧换转圈，切换不跳版。
import QtQuick
import RinUI

Item {
    id: empty
    property string iconName: "ic_fluent_info_20_regular"
    property string text: ""
    property bool busy: false
    default property alias actions: actionHost.data

    width: parent ? parent.width : 0
    implicitHeight: Math.max(72, hint.implicitHeight + UiTokens.space20 * 2 - 8)

    Rectangle {
        anchors.fill: parent
        radius: UiTokens.radiusCard
        color: UiTokens.surfaceAlt
        border.width: 1
        border.color: UiTokens.border
    }

    Icon {
        id: icon
        visible: !empty.busy
        anchors.left: parent.left
        anchors.leftMargin: UiTokens.space16
        anchors.verticalCenter: parent.verticalCenter
        size: 16
        name: empty.iconName
        color: UiTokens.textMuted
    }

    ProgressRing {
        id: spinner
        visible: empty.busy
        anchors.left: parent.left
        anchors.leftMargin: UiTokens.space16
        anchors.verticalCenter: parent.verticalCenter
        size: 16
        strokeWidth: 2
        primaryColor: UiTokens.accent
        backgroundColor: "transparent"
    }

    Text {
        id: hint
        anchors.left: icon.right
        anchors.leftMargin: UiTokens.space12
        anchors.right: actionHost.left
        anchors.rightMargin: UiTokens.space12
        anchors.verticalCenter: parent.verticalCenter
        text: empty.text
        typography: Typography.Body
        font.pixelSize: UiTokens.fontBody
        lineHeight: UiTokens.lineBody
        color: UiTokens.textSecondary
        wrapMode: Text.WordWrap
    }

    Row {
        id: actionHost
        anchors.right: parent.right
        anchors.rightMargin: UiTokens.space16
        anchors.verticalCenter: parent.verticalCenter
        spacing: UiTokens.space8
    }
}
