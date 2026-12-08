// 设备卡片：一台机器一张卡，只留设备名 / 地址或「局域网」/ 状态点三层信息。
// 指纹与路由只出现在「⋯」详情里；左侧 96x54 缩略图位，无图用首字占位。
import QtQuick
import RinUI
import QtQuick.Dialogs as NativeDialogs

Item {
    id: card

    property string address: ""
    property string displayAddress: {
        if (address.indexOf("[") === 0) return address.substring(1).split("]")[0];
        return address.split(":").length === 2 ? address.split(":")[0] : address;
    }
    property string name: ""
    // 缩略图（本地路径或 file://）；空串显示首字占位
    property string thumb: ""
    // 1 = 在线，0 = 离线，-1 = 未探测：只决定状态点的颜色，卡片上不再印"未探测"这类文字档位
    property int online: 0
    property bool current: false
    property string route: ""
    // "6 小时前"这类相对时间；空串表示从没连过
    property string lastSeen: ""
    property string fingerprint: ""
    property bool lan: false
    // 只读来源的清单关掉删除入口：无效按钮比没有按钮更让人困惑。
    property bool showForget: true
    // 「加入我的设备」只出现在还能再收一处的清单里（局域网发现）
    property bool showSave: false
    property bool saved: false
    // 只有「我的设备」里能改名：renameDevice 只认已保存的地址
    property bool showRename: false
    property bool copied: false

    signal connectRequested()
    signal forgetRequested()
    signal saveRequested()
    signal renameRequested()

    readonly property bool hovered: hover.hovered || connectBtn.hovered || moreBtn.hovered
    readonly property string title: card.name.length > 0 && card.name !== card.address ? card.name : card.displayAddress
    readonly property bool showSubtitle: card.displayAddress.length > 0 && card.title !== card.displayAddress
    readonly property string subtitle: card.displayAddress
    // 缩略图四角"挖洞"要跟卡片底色同色，否则 hover 时四个角会亮一小块。
    readonly property color surfaceColor: card.current ? UiTokens.surfaceActive
                                        : card.hovered ? UiTokens.surfaceHover
                                                       : UiTokens.surface
    // 无名字时取首字；只有地址时取端口尾两位，避免一屏卡显示同一个字。
    readonly property string initial: {
        if (card.name.length > 0)
            return card.name.substr(0, 1).toUpperCase();
        var m = card.address.match(/(\d{2})\s*$/);
        if (m)
            return m[1];
        var t = card.title;
        return t.length > 0 ? t.substr(0, 1).toUpperCase() : "?";
    }
    // 本地路径补 file:/// 前缀并统一斜杠，QML Image 只认 URL。
    readonly property string thumbUrl: {
        var t = card.thumb;
        if (!t || t.length === 0)
            return "";
        if (t.indexOf("://") >= 0)
            return t;
        return "file:///" + t.replace(/\\/g, "/");
    }
    readonly property string fingerprintShort: {
        var raw = (card.fingerprint || "").replace(/[^0-9a-fA-F]/g, "");
        if (raw.length < 8)
            return "";
        return raw.substr(0, 4).toLowerCase() + "\u00b7" + raw.substr(raw.length - 4).toLowerCase();
    }
    // 在线且无时间戳说「在线」；从未连过且离线说「从未连接」。
    readonly property string statusText: card.current ? qsTr("当前设备")
        : card.online === 1 ? qsTr("在线") : card.lastSeen
    readonly property color statusColor: card.current ? UiTokens.accent
                                       : card.online === 1 ? UiTokens.success
                                                           : UiTokens.textMuted

    implicitWidth: 340
    // 54(缩略图) + 上下各 17 = 88；每张都同高，同一行的卡不会参差。
    implicitHeight: 88
    height: implicitHeight

    Rectangle {
        id: bg
        anchors.fill: parent
        radius: UiTokens.radiusCard
        color: card.surfaceColor
        border.width: 1
        border.color: card.current ? UiTokens.accentBorder
                     : card.hovered ? UiTokens.borderStrong
                                    : UiTokens.border
        Behavior on color { ColorAnimation { duration: UiTokens.duration; easing.type: Easing.OutQuart } }
        Behavior on border.color { ColorAnimation { duration: UiTokens.duration; easing.type: Easing.OutQuart } }
    }

    Rectangle {
        visible: card.current
        anchors.left: parent.left
        anchors.leftMargin: 1
        anchors.verticalCenter: parent.verticalCenter
        width: 3
        height: 22
        radius: 1.5
        color: UiTokens.accent
    }

    // 整卡点击放在内容下层，动作按钮自己先吃掉点击。
    MouseArea {
        anchors.fill: parent
        acceptedButtons: Qt.LeftButton
        onClicked: card.connectRequested()
    }

    HoverHandler {
        id: hover
        cursorShape: Qt.PointingHandCursor
    }

    // ---- 缩略图 ----
    Rectangle {
        id: thumbBox
        width: 96
        height: 54
        radius: UiTokens.radiusSmall
        anchors.left: parent.left
        anchors.leftMargin: UiTokens.cardPadding
        anchors.verticalCenter: parent.verticalCenter
        color: UiTokens.surfaceAlt
        clip: true

        Text {
            anchors.centerIn: parent
            visible: card.thumbUrl.length === 0
            text: card.initial
            font.pixelSize: 20
            font.weight: UiTokens.weightStrong
            color: UiTokens.textMuted
        }

        Image {
            anchors.fill: parent
            visible: card.thumbUrl.length > 0
            source: card.thumbUrl
            asynchronous: true
            cache: false
            fillMode: Image.PreserveAspectCrop
            sourceSize.width: 192
            sourceSize.height: 108
        }

        // 矩形 clip 只能切直角，用四块卡片底色小圆盖住四角。
        Repeater {
            model: 4
            delegate: Rectangle {
                width: 12
                height: 12
                radius: 6
                color: card.surfaceColor
                x: (index % 2 === 0) ? -6 : thumbBox.width - 6
                y: (index < 2) ? -6 : thumbBox.height - 6
            }
        }
    }

    // ---- 动作区：连接（主）+ 更多（次）----
    Row {
        id: actions
        anchors.right: parent.right
        anchors.rightMargin: UiTokens.cardPadding
        anchors.verticalCenter: parent.verticalCenter
        spacing: UiTokens.space4

        Button {
            id: connectBtn
            text: qsTr("连接")
            implicitWidth: 64
            height: 34
            // 默认描边，悬停 / 当前会话才变实心强调色。
            textColor: card.hovered || card.current ? UiTokens.textOnAccent : UiTokens.accent
            background: Rectangle {
                radius: UiTokens.radiusControl
                color: card.hovered || card.current ? UiTokens.accent : "transparent"
                border.width: 1
                border.color: card.hovered || card.current ? "transparent" : UiTokens.accentBorder
                Behavior on color { ColorAnimation { duration: UiTokens.durationFast } }
            }
            onClicked: card.connectRequested()
        }

        Button {
            id: moreBtn
            text: ""
            implicitWidth: 34
            height: 34
            icon.name: "ic_fluent_more_horizontal_20_regular"
            backgroundColor: moreBtn.hovered ? UiTokens.surfaceHover : "transparent"
            textColor: UiTokens.textSecondary
            onClicked: moreMenu.popup()
        }
    }

    // ---- 文本区：名称 / 一行灰色小字 / 状态点+时间 ----
    Column {
        id: info
        anchors.left: thumbBox.right
        anchors.leftMargin: UiTokens.space12
        anchors.right: actions.left
        anchors.rightMargin: UiTokens.space8
        anchors.verticalCenter: parent.verticalCenter
        spacing: UiTokens.space2

        Row {
            width: parent.width
            spacing: UiTokens.space4

            Text {
                id: titleText
                // 留出铅笔的位置：名字长了先省略名字，不要让图标被挤出卡片。
                width: Math.max(0, Math.min(implicitWidth,
                                             parent.width - (pencilBtn.visible ? pencilBtn.width + parent.spacing : 0)))
                text: card.title
                typography: Typography.Body
                font.pixelSize: UiTokens.fontSectionTitle
                font.weight: UiTokens.weightStrong
                lineHeight: UiTokens.lineSectionTitle
                color: UiTokens.textPrimary
                elide: Text.ElideRight
                wrapMode: Text.NoWrap
            }

            // 改名入口贴着标题，平时不显形，hover 才出现。
            Item {
                id: pencilBtn
                width: 20
                height: 20
                visible: card.showRename && (card.hovered || pencilArea.containsMouse)

                Icon {
                    anchors.centerIn: parent
                    size: 14
                    name: "ic_fluent_edit_20_regular"
                    color: pencilArea.containsMouse ? UiTokens.accent : UiTokens.textMuted
                }

                MouseArea {
                    id: pencilArea
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: card.renameRequested()
                }
            }
        }

        Text {
            width: parent.width
            visible: card.showSubtitle
            text: card.subtitle
            typography: Typography.Caption
            font.pixelSize: UiTokens.fontCaption
            lineHeight: UiTokens.lineCaption
            color: card.copied ? UiTokens.accent : UiTokens.textSecondary
            elide: Text.ElideMiddle
            wrapMode: Text.NoWrap
            Behavior on color { ColorAnimation { duration: UiTokens.durationFast } }
        }

        Row {
            width: parent.width
            spacing: UiTokens.space6
            visible: card.statusText.length > 0

            Rectangle {
                visible: card.current || card.online === 1
                anchors.verticalCenter: parent.verticalCenter
                width: 6
                height: 6
                radius: 3
                color: card.statusColor
            }

            Text {
                anchors.verticalCenter: parent.verticalCenter
                text: card.statusText
                typography: Typography.Caption
                font.pixelSize: UiTokens.fontCaption
                lineHeight: UiTokens.lineCaption
                color: card.current ? UiTokens.accent : UiTokens.textMuted
                wrapMode: Text.NoWrap
            }
        }
    }

    // Qt Quick 没有剪贴板 API，借不可见 TextEdit 选中后 copy()。
    TextEdit {
        id: clipboard
        visible: false
        width: 1
        height: 1
        readOnly: true
    }

    Timer {
        id: copyTimer
        interval: 1400
        onTriggered: card.copied = false
    }

    function copyAddress() {
        if (card.address.length === 0)
            return;
        clipboard.text = card.address;
        clipboard.selectAll();
        clipboard.copy();
        card.copied = true;
        copyTimer.restart();
    }

    // 「更多」放动作，地址 / 指纹只读详情，用于区分同名机器。
    Menu {
        id: moreMenu
        position: Position.Bottom

        MenuItem {
            text: qsTr("连接")
            onTriggered: card.connectRequested()
        }
        MenuItem {
            text: qsTr("重命名")
            visible: card.showRename
            onTriggered: card.renameRequested()
        }
        MenuItem {
            text: card.saved ? qsTr("已在我的设备里") : qsTr("加入我的设备")
            visible: card.showSave
            enabled: !card.saved
            onTriggered: card.saveRequested()
        }
        MenuItem {
            text: qsTr("删除设备")
            visible: card.showForget
            onTriggered: forgetDialog.open()
        }
        MenuItem {
            text: qsTr("复制地址")
            visible: card.address.length > 0
            onTriggered: card.copyAddress()
        }
        MenuItem {
            text: qsTr("地址 ") + card.address
            visible: card.address.length > 0
            enabled: false
        }
        MenuItem {
            text: qsTr("指纹 ") + card.fingerprintShort
            visible: card.fingerprintShort.length > 0
            enabled: false
        }
    }
    NativeDialogs.MessageDialog {
        id: forgetDialog
        title: qsTr("删除设备？")
        text: qsTr("从本机设备列表和最近连接中移除。")
        buttons: NativeDialogs.MessageDialog.Ok | NativeDialogs.MessageDialog.Cancel
        onAccepted: card.forgetRequested()
    }

}
