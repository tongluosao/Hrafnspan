// 本机被控弹窗：连接码 / 配对码 + 被控开关；编辑类设置留在设置页，避免两处落盘。
// 遮罩必须完全不透明且拦截点击，否则下方设备卡透出、点空白处会误连。
import QtQuick
import RinUI

Item {
    id: dialog
    property bool open: false
    signal closeRequested()

    readonly property bool hosting: host ? host.running : false
    readonly property bool serviceManaged: host ? host.serviceManaged : false
    readonly property int remaining: host ? host.linkCodeRemaining : 0
    readonly property bool offlinePairing: host ? host.offlinePairing : false
    readonly property bool hasCode: host ? !offlinePairing && host.linkCode.length > 0 : false
    readonly property bool hasQr: hasCode && remaining > 0 && host.state !== "starting"
    property bool manualOpen: false
    onOpenChanged: if (!open) manualOpen = false

    function mapState(s) {
        if (s === "waiting") return qsTr("等待控制端连接");
        if (s === "connecting") return qsTr("正在连接…");
        if (s === "streaming") return qsTr("已连接 · 正在串流");
        if (s === "starting") return qsTr("正在启动被控端…");
        if (s === "stopped") return qsTr("已停止");
        if (s === "error") return qsTr("启动出错");
        return qsTr("未启动");
    }

    // 码是 17 组 5 字符，一行放不下：每 9 组折一行，抄写时不会串行。
    function displayCode(code) {
        if (!code || code.length === 0)
            return "";
        var parts = code.split("-");
        if (parts.length <= 10)
            return code;
        var lines = [];
        for (var i = 0; i < parts.length; i += 9)
            lines.push(parts.slice(i, i + 9).join("-"));
        return lines.join("\n");
    }

    function mmss(secs) {
        var s = Math.max(0, secs);
        var m = Math.floor(s / 60);
        var rest = s % 60;
        return (m < 10 ? "0" : "") + m + ":" + (rest < 10 ? "0" : "") + rest;
    }

    anchors.fill: parent
    z: 130
    visible: open

    Rectangle {
        anchors.fill: parent
        color: UiTokens.bg
        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.AllButtons
            hoverEnabled: true
            // preventStealing：从遮罩上按下、拖到窗口边缘时，别让下面的拉伸热区把事件抢走。
            preventStealing: true
            onClicked: dialog.closeRequested()
        }
    }

    Rectangle {
        id: card
        width: Math.min(560, dialog.width - 2 * UiTokens.space32)
        // 高度不足时限制在窗口内并滚动，否则连接码与「关闭」会被裁掉。
        height: Math.min(body.implicitHeight + UiTokens.space24 * 2,
                         dialog.height - 2 * UiTokens.space24)
        anchors.centerIn: parent
        radius: UiTokens.radiusCard
        color: UiTokens.surface
        border.width: 1
        border.color: UiTokens.borderStrong

        // 卡片本体吃掉所有点击：点卡片不该关掉弹窗（只有点遮罩才关）。
        MouseArea {
            anchors.fill: parent
            acceptedButtons: Qt.AllButtons
            preventStealing: true
        }

        Flickable {
            id: scroll
            anchors.fill: parent
            anchors.margins: UiTokens.space24
            contentHeight: body.implicitHeight
            contentWidth: width
            clip: true
            boundsBehavior: Flickable.StopAtBounds

            Column {
            id: body
            width: scroll.width
            // 内容比可视区矮时居中，高了就从头排起（Flickable 的 y 不会被父级居中覆盖）。
            y: Math.max(0, (scroll.height - body.implicitHeight) / 2)
            // 间距取 12 而非 16，让防火墙提示与按钮在小窗口内同屏。
            spacing: UiTokens.space12

            Row {
                width: parent.width
                spacing: UiTokens.space8

                Text {
                    text: qsTr("本机被控")
                    typography: Typography.Body
                    font.pixelSize: UiTokens.fontSectionTitle
                    font.weight: UiTokens.weightStrong
                    lineHeight: UiTokens.lineSectionTitle
                    color: UiTokens.textPrimary
                    wrapMode: Text.NoWrap
                }

                Item { width: parent.width - 300; height: 1 }

                Text {
                    anchors.verticalCenter: parent.verticalCenter
                    text: dialog.mapState(host ? host.state : "idle")
                    typography: Typography.Caption
                    font.pixelSize: UiTokens.fontCaption
                    lineHeight: UiTokens.lineCaption
                    color: dialog.hosting ? UiTokens.success : UiTokens.textSecondary
                    wrapMode: Text.NoWrap
                }

                Switch {
                    anchors.verticalCenter: parent.verticalCenter
                    checked: dialog.hosting
                    enabled: !dialog.serviceManaged
                    primaryColor: UiTokens.accent
                    checkedText: ""
                    uncheckedText: ""
                    // checked 绑在 host.running 上，改它不会自己起进程：必须显式调桥。
                    onClicked: {
                        if (dialog.hosting)
                            host.stop();
                        else
                            host.begin();
                    }
                }
            }

            Text {
                width: parent.width
                visible: dialog.serviceManaged
                text: qsTr("由系统服务运行。请以管理员身份停止 HrafnspanService。")
                typography: Typography.Caption
                font.pixelSize: UiTokens.fontCaption
                lineHeight: UiTokens.lineCaption
                color: UiTokens.warning
                wrapMode: Text.WordWrap
            }

            Row {
                id: qrRow
                width: parent.width
                spacing: UiTokens.space16
                visible: dialog.hasCode && host.state !== "starting"
                readonly property real qrSize: Math.min(160, Math.max(96, width * 0.34))

                Rectangle {
                    visible: dialog.hasQr
                    width: qrRow.qrSize
                    height: width
                    radius: UiTokens.radiusControl
                    color: "#ffffff"

                    Image {
                        anchors.fill: parent
                        anchors.margins: UiTokens.space6
                        source: dialog.open && dialog.hasQr ? host.linkCodeQr(480, host.pairCode) : ""
                        fillMode: Image.PreserveAspectFit
                        smooth: false
                        asynchronous: true
                        cache: false
                    }
                }

                Column {
                    anchors.verticalCenter: parent.verticalCenter
                    width: dialog.hasQr ? parent.width - qrRow.qrSize - parent.spacing : parent.width
                    spacing: UiTokens.space8

                    Text {
                        text: dialog.hasQr ? qsTr("扫码连接") : qsTr("二维码已过期")
                        typography: Typography.Subtitle
                        color: UiTokens.textPrimary
                    }

                    Text {
                        width: parent.width
                        visible: dialog.hasQr
                        text: qsTr("剩余 %1").arg(dialog.mmss(dialog.remaining))
                        typography: Typography.Body
                        color: UiTokens.textSecondary
                    }

                    Text {
                        width: parent.width
                        visible: dialog.hasQr && host && host.pairCode.length > 0
                        text: qsTr("请只向你信任的人展示二维码。")
                        font.pixelSize: UiTokens.fontCaption
                        color: UiTokens.textSecondary
                        wrapMode: Text.WordWrap
                    }

                    Button {
                        text: qsTr("换新码")
                        enabled: host && host.running
                        onClicked: host.refreshLinkCode()
                    }
                }
            }

            Column {
                width: parent.width
                spacing: UiTokens.space12
                visible: dialog.offlinePairing
                Text {
                    text: host && host.connections > 0 ? qsTr("已建立跨网连接") : qsTr("跨网配对")
                    typography: Typography.Subtitle
                    color: UiTokens.textPrimary
                }
                Image {
                    anchors.horizontalCenter: parent.horizontalCenter
                    width: 224; height: 224
                    visible: host && host.running && host.offlineCode.length > 0 && host.connections === 0
                    source: visible ? host.offlineCodeQr(720) : ""
                    fillMode: Image.PreserveAspectFit
                    smooth: false
                }
                Text {
                    width: parent.width
                    visible: host && host.connections === 0
                    text: qsTr("控制端扫码后，将回传码粘贴到这里。")
                    typography: Typography.Body
                    color: UiTokens.textSecondary
                    wrapMode: Text.WordWrap
                }
                TextField {
                    id: offlineReply
                    width: parent.width
                    visible: host && host.connections === 0
                    placeholderText: qsTr("粘贴回传码")
                    maximumLength: 1600
                    onAccepted: host.submitOfflineReturn(text)
                }
                Row {
                    spacing: UiTokens.space8
                    visible: host && host.connections === 0
                    Button {
                        text: qsTr("复制连接码")
                        enabled: host && host.running && host.offlineCode.length > 0
                        onClicked: host.copyOfflineCode()
                    }
                    Button {
                        text: qsTr("连接")
                        enabled: host && host.running && offlineReply.text.length > 0
                        onClicked: host.submitOfflineReturn(offlineReply.text)
                    }
                }
            }

            Row {
                spacing: UiTokens.space8
                visible: !dialog.serviceManaged
                Button {
                    text: dialog.offlinePairing ? qsTr("重新生成跨网码") : qsTr("跨网配对")
                    enabled: host && host.connections === 0
                    onClicked: { offlineReply.text = ""; host.startOfflinePairing(); }
                }
                Button {
                    visible: dialog.offlinePairing
                    text: qsTr("返回普通连接")
                    enabled: host && host.connections === 0
                    onClicked: { offlineReply.text = ""; host.endOfflinePairing(); }
                }
            }

            Button {
                text: dialog.manualOpen ? qsTr("收起手动连接") : qsTr("手动连接")
                visible: !dialog.offlinePairing
                flat: true
                onClicked: dialog.manualOpen = !dialog.manualOpen
            }

            Column {
                width: parent.width
                spacing: UiTokens.space8
                visible: dialog.manualOpen

                Row {
                    width: parent.width
                    spacing: UiTokens.space8
                    visible: dialog.hasCode

                    Text {
                        width: Math.max(0, parent.width - copyConnection.implicitWidth - parent.spacing)
                        anchors.verticalCenter: parent.verticalCenter
                        text: dialog.hasCode ? dialog.displayCode(host.linkCode) : ""
                        color: UiTokens.textPrimary
                        font.pixelSize: UiTokens.fontRowTitle
                        font.family: UiTokens.monoFamily
                        wrapMode: Text.WrapAnywhere
                    }

                    Button {
                        id: copyConnection
                        anchors.verticalCenter: parent.verticalCenter
                        text: qsTr("复制连接码")
                        onClicked: host.copyLinkCode()
                    }
                }

            }

            // ---- 当前生效值（编辑在设置页的「被控」分组）----
            Rectangle {
                visible: dialog.manualOpen
                width: parent.width
                height: infoCol.implicitHeight + UiTokens.space12 * 2
                radius: UiTokens.radiusControl
                color: "transparent"
                border.width: 1
                border.color: UiTokens.border

                Column {
                    id: infoCol
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.leftMargin: UiTokens.space12
                    anchors.rightMargin: UiTokens.space12
                    spacing: UiTokens.space2

                    Repeater {
                        model: [
                            // 中继模式下 agent 不监听端口，显示真实通路而非 9500。
                            { k: qsTr("监听地址"), v: host && host.relayHostEnabled
                                                     ? (host.relayRoom.length > 0
                                                        ? qsTr("经中继 · 房间 %1").arg(host.relayRoom)
                                                        : qsTr("经中继（房间未算出：中继地址无效）"))
                                                     : (host ? host.listenAddress || host.hostListen : "") },
                            { k: qsTr("编码后端"), v: host && host.effectiveEncoder.length > 0
                                                     ? host.encoderPreference + " · " + host.effectiveEncoder
                                                     : (host ? host.encoderPreference : "") },
                            { k: qsTr("设备标识"), v: host ? host.deviceId : "" }
                        ]

                        Row {
                            width: infoCol.width
                            spacing: UiTokens.space12

                            Text {
                                width: 84
                                text: modelData.k
                                typography: Typography.Caption
                                font.pixelSize: UiTokens.fontCaption
                                lineHeight: UiTokens.lineCaption
                                color: UiTokens.textSecondary
                                wrapMode: Text.NoWrap
                            }
                            Text {
                                width: parent.width - 96
                                text: modelData.v && modelData.v.length > 0 ? modelData.v : qsTr("—")
                                typography: Typography.Caption
                                font.pixelSize: UiTokens.fontMonoSmall
                                lineHeight: UiTokens.lineMonoSmall
                                font.family: UiTokens.monoFamily
                                color: UiTokens.textPrimary
                                elide: Text.ElideMiddle
                                wrapMode: Text.NoWrap
                            }
                        }
                    }
                }
            }

            Text {
                width: parent.width
                visible: host && host.lastError.length > 0
                text: host ? host.lastError : ""
                typography: Typography.Caption
                font.pixelSize: UiTokens.fontCaption
                lineHeight: UiTokens.lineCaption
                color: UiTokens.danger
                wrapMode: Text.WordWrap
            }

            Text {
                width: parent.width
                visible: host && host.actionMessage.length > 0
                text: host ? host.actionMessage : ""
                typography: Typography.Caption
                font.pixelSize: UiTokens.fontCaption
                lineHeight: UiTokens.lineCaption
                color: UiTokens.textSecondary
                wrapMode: Text.WordWrap
            }

            // 直连端口未放行时提示并给放行按钮；提权只在点击时发生，成功后写标记不再提示。
            Column {
                width: parent.width
                spacing: UiTokens.space8
                visible: host && host.firewallBlocked

                Text {
                    width: parent.width
                    text: host ? host.firewallHint : ""
                    typography: Typography.Caption
                    font.pixelSize: UiTokens.fontCaption
                    lineHeight: UiTokens.lineCaption
                    color: UiTokens.textSecondary
                    wrapMode: Text.WordWrap
                }

                Row {
                    spacing: UiTokens.space8

                    Button {
                        text: host && host.firewallBusy ? qsTr("正在放行…") : qsTr("放行防火墙")
                        implicitWidth: 132
                        enabled: host && !host.firewallBusy
                        onClicked: host.allowFirewall()
                    }

                    Text {
                        anchors.verticalCenter: parent.verticalCenter
                        text: qsTr("需要管理员权限，会弹一次 UAC")
                        typography: Typography.Caption
                        font.pixelSize: UiTokens.fontCaption
                        color: UiTokens.textSecondary
                        wrapMode: Text.NoWrap
                    }
                }
            }

            Row {
                width: parent.width
                spacing: UiTokens.space8

                Button {
                    text: qsTr("断开当前连接")
                    implicitWidth: 124
                    enabled: host && host.connections > 0
                    onClicked: host.disconnectClient()
                }

                Switch {
                    anchors.verticalCenter: parent.verticalCenter
                    checked: host ? host.autostartEnabled : false
                    primaryColor: UiTokens.accent
                    checkedText: ""
                    uncheckedText: ""
                    onClicked: host.setAutostart(checked)
                }

                Text {
                    anchors.verticalCenter: parent.verticalCenter
                    text: qsTr("开机自启")
                    typography: Typography.Caption
                    font.pixelSize: UiTokens.fontCaption
                    color: UiTokens.textSecondary
                    wrapMode: Text.NoWrap
                }

                Item { width: parent.width - 420; height: 1 }

                Button {
                    text: qsTr("关闭")
                    implicitWidth: 80
                    onClicked: dialog.closeRequested()
                }
            }
            }
        }
    }

    focus: open
    Keys.onEscapePressed: dialog.closeRequested()
}
