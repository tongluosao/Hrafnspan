// 会话页顶部胶囊：收起只显示「状态 + 怎么连上的」，点开才看详细指标。
// 数值每秒在变，铺在画面顶部会持续抢注意力。
import QtQuick
import RinUI

Rectangle {
    id: capsule
    property bool connected: true
    property string stateText: ""
    // 连接路线短语（局域网直连/连接码/账号信令/中继/TURN 中继），来自 viewer.routeLabel。
    // 空串表示控制端还没上报，此时连分隔点一起隐藏。
    property string routeLabel: ""
    // route_plan / route_attempt / route_failed 的解析结果，悬停时显示。
    property string routePlan: ""
    property string routeTrace: ""
    property string resolution: ""
    property int fps: 0
    property int mbps: 0
    // RTT and frame processing are software metrics; neither measures input-to-monitor response.
    property string latency: "—"
    property string e2eText: "—"
    property string latencyDetail: ""
    property string codec: ""
    property int gaps: 0
    property int decodeErrors: 0
    property int fec: 0
    // jitter_us 是微秒；亚毫秒抖动在毫秒刻度上恒为 0，显示时自适应单位。
    property int jitterUs: 0
    readonly property string jitterText: capsule.jitterUs <= 0
        ? "—"
        : (capsule.jitterUs < 1000
           ? (capsule.jitterUs / 1000).toFixed(2) + " ms"
           : (capsule.jitterUs / 1000).toFixed(1) + " ms")
    property bool expanded: false
    // 鼠标是否停在胶囊上：会话页的淡出定时器要据此跳过，不然点开详情后会被收走。
    readonly property alias mouseOver: capsuleHover.hovered

    signal toggleExpanded()

    // 收起时宽度只按摘要行算；展开区的 implicitWidth 也参与会撑成长条。
    width: Math.min(parent ? parent.width - 80 : 640,
                    (capsule.expanded ? Math.max(summaryRow.implicitWidth, detailContent.implicitWidth)
                                      : summaryRow.implicitWidth) + 40)
    height: summaryRow.implicitHeight + (expanded ? detailContent.implicitHeight + 16 : 0) + 16
    radius: height / 2
    // 55% 黑底保证压在明亮画面上仍能读清文字。
    color: UiTokens.overlaySurface
    border.width: 1
    border.color: UiTokens.overlayBorder

    HoverHandler {
        id: capsuleHover
        acceptedDevices: PointerDevice.Mouse
    }

    Behavior on height { NumberAnimation { duration: 160; easing.type: Easing.OutCubic } }
    Behavior on width { NumberAnimation { duration: 160; easing.type: Easing.OutCubic } }

    MouseArea {
        anchors.fill: parent
        acceptedButtons: Qt.LeftButton
        onClicked: capsule.toggleExpanded()
    }

    Column {
        anchors.centerIn: parent
        spacing: capsule.expanded ? 8 : 0

        Row {
            id: summaryRow
            anchors.horizontalCenter: parent.horizontalCenter
            spacing: 8

            Rectangle {
                anchors.verticalCenter: parent.verticalCenter
                width: 8
                height: 8
                radius: 4
                color: capsule.connected ? UiTokens.success
                                         : UiTokens.danger
            }

            Text {
                text: capsule.stateText
                typography: Typography.Caption
                color: Theme.currentTheme.colors.textColor
                wrapMode: Text.NoWrap
            }

            // 「怎么连上的」紧跟状态：同为已连接，直连与中继体验不同。
            Text {
                visible: capsule.routeLabel.length > 0
                text: "·"
                typography: Typography.Caption
                color: UiTokens.overlayTextFaint
            }
            Text {
                visible: capsule.routeLabel.length > 0
                text: capsule.routeLabel
                typography: Typography.Caption
                color: capsule.routeLabel === qsTr("中继") || capsule.routeLabel === qsTr("TURN 中继")
                       ? UiTokens.warning : Theme.currentTheme.colors.textColor
                wrapMode: Text.NoWrap
            }

            Icon {
                anchors.verticalCenter: parent.verticalCenter
                size: 10
                name: capsule.expanded ? "ic_fluent_chevron_left_20_regular" : "ic_fluent_chevron_right_20_regular"
                rotation: 90
                color: UiTokens.overlayTextFaint
            }
        }

        Column {
            id: detailContent
            anchors.horizontalCenter: parent.horizontalCenter
            visible: capsule.expanded
            spacing: 6

            Row {
                anchors.horizontalCenter: parent.horizontalCenter
                spacing: 14
                Text {
                    text: qsTr("路线 ") + (capsule.routeLabel.length > 0 ? capsule.routeLabel : "—")
                    typography: Typography.Caption
                    color: UiTokens.overlayTextDim
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("画面 ") + capsule.resolution
                    typography: Typography.Caption
                    color: UiTokens.overlayTextDim
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("帧率 ") + capsule.fps + " fps"
                    typography: Typography.Caption
                    color: UiTokens.overlayTextDim
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("码率 ") + capsule.mbps + " Mbps"
                    typography: Typography.Caption
                    color: UiTokens.overlayTextDim
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("画面处理 ") + capsule.e2eText
                    typography: Typography.Caption
                    color: UiTokens.overlayTextDim
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("网络 RTT ") + capsule.latency
                    typography: Typography.Caption
                    color: UiTokens.overlayTextDim
                    wrapMode: Text.NoWrap
                }
            }

            Row {
                anchors.horizontalCenter: parent.horizontalCenter
                spacing: 14
                Text {
                    text: qsTr("编码 ") + (capsule.codec.length > 0 ? capsule.codec : "—")
                    typography: Typography.Caption
                    color: UiTokens.overlayTextMuted
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("丢帧 ") + capsule.gaps
                    typography: Typography.Caption
                    color: capsule.gaps > 0 ? UiTokens.warning : UiTokens.overlayTextMuted
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("解码错误 ") + capsule.decodeErrors
                    typography: Typography.Caption
                    color: capsule.decodeErrors > 0 ? UiTokens.warning : UiTokens.overlayTextMuted
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("抖动 ") + capsule.jitterText
                    typography: Typography.Caption
                    color: UiTokens.overlayTextMuted
                    wrapMode: Text.NoWrap
                }
                Text {
                    text: qsTr("FEC 救回 ") + capsule.fec
                    typography: Typography.Caption
                    color: UiTokens.overlayTextMuted
                    wrapMode: Text.NoWrap
                }
                // 三段拆解只在展开且 viewer 报过样本时显示，空 Text 会撑宽详情行。
                Text {
                    visible: capsule.latencyDetail.length > 0
                    text: capsule.latencyDetail
                    typography: Typography.Caption
                    color: UiTokens.overlayTextMuted
                    wrapMode: Text.NoWrap
                }
            }
        }
    }

    // ---- 悬停：完整连接计划 + 逐条失败摘要 ----
    // 排障要回答「为什么最后是这条」，所以摊开每一步；内容为空时整块不出现。
    Rectangle {
        id: routeTip
        anchors.top: parent.bottom
        anchors.topMargin: 8
        anchors.horizontalCenter: parent.horizontalCenter
        z: 5
        width: Math.min(560, parent ? parent.width - 80 : 560)
        height: tipColumn.implicitHeight + UiTokens.space20
        radius: UiTokens.radiusControl
        color: UiTokens.overlaySurfaceStrong
        border.width: 1
        border.color: UiTokens.overlayBorderStrong
        visible: capsule.mouseOver
                 && (capsule.routePlan.length > 0 || capsule.routeTrace.length > 0)

        // 吃掉点击：提示条不该被当成"点一下展开胶囊"的区域。
        MouseArea { anchors.fill: parent }

        Column {
            id: tipColumn
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.margins: 12
            spacing: 6

            Text {
                visible: capsule.routePlan.length > 0
                width: parent.width
                text: qsTr("连接计划")
                typography: Typography.Caption
                color: UiTokens.overlayTextMuted
                wrapMode: Text.NoWrap
            }
            Text {
                visible: capsule.routePlan.length > 0
                width: parent.width
                text: capsule.routePlan
                typography: Typography.Caption
                color: UiTokens.overlayText
                wrapMode: Text.WordWrap
            }
            Text {
                visible: capsule.routeTrace.length > 0
                width: parent.width
                text: qsTr("尝试记录")
                typography: Typography.Caption
                color: UiTokens.overlayTextMuted
                wrapMode: Text.NoWrap
            }
            Text {
                visible: capsule.routeTrace.length > 0
                width: parent.width
                text: capsule.routeTrace
                typography: Typography.Caption
                color: UiTokens.warning
                wrapMode: Text.WordWrap
            }
        }
    }
}
