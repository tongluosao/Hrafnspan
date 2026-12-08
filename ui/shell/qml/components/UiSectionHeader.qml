// 分组标题：左「标题 + 计数胶囊」，右为由使用方声明的操作区。
// 计数为负数时不显示；标题字号与设置页组标题同档。
import QtQuick
import RinUI

Item {
    id: header
    property string title: ""
    property int count: -1
    property string countSuffix: qsTr("台")
    default property alias actions: actionHost.data

    width: parent ? parent.width : 0
    implicitHeight: Math.max(UiTokens.lineSectionTitle + 4, actionHost.implicitHeight)

    Text {
        id: titleText
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        text: header.title
        typography: Typography.Body
        font.pixelSize: UiTokens.fontSectionTitle
        font.weight: UiTokens.weightStrong
        lineHeight: UiTokens.lineSectionTitle
        color: UiTokens.textPrimary
        wrapMode: Text.NoWrap
    }

    Rectangle {
        id: countChip
        anchors.left: titleText.right
        anchors.leftMargin: UiTokens.space8
        anchors.verticalCenter: parent.verticalCenter
        visible: header.count >= 0
        width: countText.implicitWidth + UiTokens.space8 * 2
        height: UiTokens.lineCaption + 2
        radius: UiTokens.radiusPill
        color: UiTokens.surfaceHover

        Text {
            id: countText
            anchors.centerIn: parent
            text: header.count + " " + header.countSuffix
            typography: Typography.Caption
            font.pixelSize: UiTokens.fontCaption
            lineHeight: UiTokens.lineCaption
            color: UiTokens.textSecondary
            wrapMode: Text.NoWrap
        }
    }

    Row {
        id: actionHost
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        spacing: UiTokens.space8
    }
}
