// 设置页一行：左标题+说明，右控件，行间细分割线；悬停整行浮淡底。
// 不用 RinUI SettingItem：其文字左缩进写死 58px，单独成行像缺了图标。
import QtQuick
import RinUI

Item {
    id: row
    property string title: ""
    property string description: ""
    property bool divider: true
    default property alias action: actionHost.data

    width: parent ? parent.width : 0
    implicitHeight: Math.max(UiTokens.rowMinHeight, textCol.implicitHeight + UiTokens.space12 * 2)

    HoverHandler {
        id: hover
        acceptedDevices: PointerDevice.Mouse
    }

    Rectangle {
        anchors.fill: parent
        anchors.leftMargin: UiTokens.space6
        anchors.rightMargin: UiTokens.space6
        anchors.topMargin: UiTokens.space2
        anchors.bottomMargin: UiTokens.space2
        radius: UiTokens.radiusSmall
        color: hover.hovered ? UiTokens.surfaceHover : "transparent"
        Behavior on color { ColorAnimation { duration: UiTokens.durationFast } }
    }

    Row {
        id: actionHost
        anchors.right: parent.right
        anchors.rightMargin: UiTokens.space16
        anchors.verticalCenter: parent.verticalCenter
        spacing: UiTokens.space8
    }

    Column {
        id: textCol
        anchors.left: parent.left
        anchors.leftMargin: UiTokens.space16
        anchors.right: actionHost.left
        anchors.rightMargin: UiTokens.space12
        anchors.verticalCenter: parent.verticalCenter
        spacing: 3

        Text {
            width: parent.width
            text: row.title
            typography: Typography.Body
            font.pixelSize: UiTokens.fontRowTitle
            lineHeight: UiTokens.lineRowTitle
            font.weight: UiTokens.weightMedium
            color: UiTokens.textPrimary
            wrapMode: Text.NoWrap
            elide: Text.ElideRight
        }

        Text {
            width: parent.width
            visible: row.description.length > 0
            text: row.description
            typography: Typography.Caption
            font.pixelSize: UiTokens.fontCaption
            lineHeight: UiTokens.lineCaption
            color: UiTokens.textSecondary
            wrapMode: Text.WordWrap
        }
    }

    Rectangle {
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        anchors.leftMargin: UiTokens.space16
        anchors.rightMargin: UiTokens.space16
        height: 1
        visible: row.divider
        color: UiTokens.divider
    }
}
