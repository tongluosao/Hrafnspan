// 设置页分组卡片：标题与说明在卡片内，标题下一条分界线，之后是各行。
// danger 仅描淡红边与淡红底，不整块染红（用于不可逆操作）。
import QtQuick
import RinUI

Item {
    id: group
    property string title: ""
    property string description: ""
    property bool danger: false
    default property alias content: contentCol.data

    width: parent ? parent.width : 0
    implicitHeight: card.height

    Rectangle {
        id: card
        width: parent.width
        height: host.implicitHeight
        radius: UiTokens.radiusCard
        color: group.danger ? UiTokens.dangerSoft : UiTokens.surface
        border.width: 1
        border.color: group.danger ? UiTokens.dangerBorder : UiTokens.border

        Column {
            id: host
            width: parent.width

            // ---- 组标题（卡片内）----
            Item {
                id: headerArea
                width: parent.width
                visible: group.title.length > 0
                implicitHeight: visible ? headerCol.implicitHeight + UiTokens.space16 + UiTokens.space12 : 0

                Column {
                    id: headerCol
                    x: UiTokens.space16
                    y: UiTokens.space16
                    width: parent.width - UiTokens.space16 * 2
                    spacing: UiTokens.space2

                    Text {
                        width: parent.width
                        text: group.title
                        typography: Typography.Body
                        font.pixelSize: UiTokens.fontSectionTitle
                        font.weight: UiTokens.weightStrong
                        lineHeight: UiTokens.lineSectionTitle
                        color: group.danger ? UiTokens.danger : UiTokens.textPrimary
                        wrapMode: Text.NoWrap
                    }

                    Text {
                        width: parent.width
                        visible: group.description.length > 0
                        text: group.description
                        typography: Typography.Caption
                        font.pixelSize: UiTokens.fontCaption
                        lineHeight: UiTokens.lineCaption
                        color: UiTokens.textMuted
                        wrapMode: Text.WordWrap
                    }
                }
            }

            // 分界线左右内缩 16，避免戳出卡片圆角。
            Rectangle {
                id: headerRule
                visible: group.title.length > 0 && group.title.length > 0
                x: UiTokens.space16
                width: Math.max(0, parent.width - UiTokens.space16 * 2)
                height: 1
                color: UiTokens.divider
            }

            Column {
                id: contentCol
                width: parent.width
            }
        }
    }
}
