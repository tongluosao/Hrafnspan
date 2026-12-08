// 设置页左侧导航项：选中为「淡强调底 + 左侧竖条」，未选中仅文字，悬停浮一层底。
// 高度 38 / 圆角 8 与设置页行控件一致。
import QtQuick
import RinUI

Item {
    id: nav
    property string text: ""
    property bool selected: false
    signal clicked()

    width: parent ? parent.width : 0
    implicitHeight: 38

    HoverHandler {
        id: navHover
        cursorShape: Qt.PointingHandCursor
    }

    MouseArea {
        anchors.fill: parent
        acceptedButtons: Qt.LeftButton
        onClicked: nav.clicked()
    }

    Rectangle {
        anchors.fill: parent
        radius: UiTokens.radiusControl
        color: nav.selected ? UiTokens.accentSoft
                            : navHover.hovered ? UiTokens.surfaceHover
                                               : "transparent"
        Behavior on color { ColorAnimation { duration: UiTokens.duration; easing.type: Easing.OutQuart } }
    }

    Rectangle {
        visible: nav.selected
        anchors.left: parent.left
        anchors.leftMargin: UiTokens.space6
        anchors.verticalCenter: parent.verticalCenter
        width: 3
        height: UiTokens.space16
        radius: 1.5
        color: UiTokens.accent
    }

    Text {
        anchors.left: parent.left
        anchors.leftMargin: UiTokens.space16
        anchors.right: parent.right
        anchors.rightMargin: UiTokens.space10
        anchors.verticalCenter: parent.verticalCenter
        text: nav.text
        typography: Typography.Body
        font.pixelSize: UiTokens.fontBody
        lineHeight: UiTokens.lineBody
        font.weight: nav.selected ? UiTokens.weightStrong : Font.Normal
        color: nav.selected ? UiTokens.textPrimary
                            : navHover.hovered ? UiTokens.textPrimary : UiTokens.textSecondary
        elide: Text.ElideRight
        wrapMode: Text.NoWrap
        Behavior on color { ColorAnimation { duration: UiTokens.durationFast } }
    }
}
