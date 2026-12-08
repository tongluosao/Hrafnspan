// 会话页左上角图标按钮：悬停高亮 + 右侧气泡说明。
// 气泡自绘：RinUI ToolTip 依赖 Qt 6.9 的 RectangularShadow，6.8.1 下组件加载失败。
import QtQuick
import RinUI

Item {
    id: btn
    property string iconName: ""
    property string label: ""
    property bool checked: false
    property color iconColor: UiTokens.overlayText

    signal clicked()

    implicitWidth: 34
    implicitHeight: 34

    HoverHandler {
        id: hover
        acceptedDevices: PointerDevice.Mouse
        cursorShape: Qt.PointingHandCursor
    }

    Rectangle {
        anchors.fill: parent
        radius: UiTokens.radiusControl
        color: btn.checked ? UiTokens.overlayHoverStrong
                           : hover.hovered ? UiTokens.overlayHover
                                           : "transparent"
        Behavior on color { ColorAnimation { duration: UiTokens.durationFast } }
    }

    Icon {
        anchors.centerIn: parent
        size: 18
        name: btn.iconName
        color: btn.iconColor
    }

    MouseArea {
        anchors.fill: parent
        acceptedButtons: Qt.LeftButton
        onClicked: btn.clicked()
    }

    // 悬停说明：浮在按钮右侧，不参与布局。
    Rectangle {
        x: btn.width + UiTokens.space8
        anchors.verticalCenter: parent.verticalCenter
        width: tipText.implicitWidth + UiTokens.space16
        height: UiTokens.lineCaption + UiTokens.space8
        radius: UiTokens.radiusSmall
        visible: hover.hovered && btn.label.length > 0
        color: UiTokens.overlaySurfaceStrong
        border.width: 1
        border.color: UiTokens.overlayBorder

        Text {
            id: tipText
            anchors.centerIn: parent
            text: btn.label
            typography: Typography.Caption
            font.pixelSize: UiTokens.fontCaption
            lineHeight: UiTokens.lineCaption
            color: UiTokens.overlayText
            wrapMode: Text.NoWrap
        }
    }
}
