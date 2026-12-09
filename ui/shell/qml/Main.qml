// Qt Quick Controls 兜底界面：RinUI 不可用时加载。
// 只用 Controls 自带类型，保证没装外观模块的机器也能起来并操作。
import QtQuick
import QtQuick.Controls.Basic
import QtQuick.Dialogs
import Hrafnspan

ApplicationWindow {
    id: root

    width: 1280
    height: 800
    minimumWidth: 900
    minimumHeight: 600
    visible: true
    title: qsTr("Hrafnspan")
    color: "#202020"

    property string page: {
        const p = (typeof startupPage === "string" && startupPage.length > 0) ? startupPage : "home";
        if (p === "session" || p === "quality")
            return "session";
        if (p === "settings")
            return "settings";
        return "home";
    }
    property string codec: viewer ? viewer.lastCodec : "h264"
    property int targetFps: viewer ? viewer.lastFps : 60
    property int maxKbps: viewer ? viewer.lastMaxKbps : 8000
    property int fitMode: 0
    property bool addOpen: false

    readonly property string stateLabel: {
        if (!viewer)
            return qsTr("未连接");
        switch (viewer.state) {
        case "connected":    return qsTr("已连接");
        case "playing":      return qsTr("回放中");
        case "connecting":   return qsTr("连接中");
        case "disconnected": return qsTr("未连接");
        case "error":        return qsTr("出错");
        default:              return viewer.state;
        }
    }

    function toLocalPath(u) {
        var s = u.toString();
        if (s.indexOf("file:///") === 0)
            s = s.substring(8);
        return decodeURIComponent(s).replace(/\//g, "\\");
    }

    function connectTo(address, pairCode) {
        if (!viewer || address.length === 0)
            return;
        root.page = "session";
        viewer.start(address, root.codec, root.targetFps, root.maxKbps, pairCode ? pairCode : "");
    }

    // ---- 顶部：只有添加设备与设置两个入口 ----
    Rectangle {
        id: header
        width: parent.width
        height: 48
        color: "#262626"

        Label {
            anchors.left: parent.left
            anchors.leftMargin: 16
            anchors.verticalCenter: parent.verticalCenter
            text: qsTr("Hrafnspan")
            font.pixelSize: 15
            font.bold: true
            color: "#ffffff"
        }

        Row {
            anchors.right: parent.right
            anchors.rightMargin: 12
            anchors.verticalCenter: parent.verticalCenter
            spacing: 8
            visible: root.page === "home"

            Button {
                text: qsTr("添加设备")
                onClicked: root.addOpen = !root.addOpen
            }
            Button {
                text: qsTr("设置")
                onClicked: root.page = "settings"
            }
        }
    }

    // 启动参数 --link-code 也走 connectWithCode（先切页面再连）。
    Component.onCompleted: {
        if (typeof startupLinkCode === "string" && startupLinkCode.length > 0)
            root.connectWithCode(startupLinkCode);
    }

    // 兜底界面也必须能连，否则该入口等于不存在。
    function connectWithCode(code) {
        if (!viewer || !code || code.length === 0)
            return;
        root.page = "session";
        viewer.connectWithLinkCode(code);
    }

    // ---- 添加设备：地址与配对码只在浮层里 ----
    Frame {
        anchors.centerIn: parent
        width: 420
        visible: root.addOpen
        padding: 16

        Column {
            width: parent.width
            spacing: 10

            Label { text: qsTr("添加设备"); font.bold: true }
            Label {
                width: parent.width
                wrapMode: Text.WordWrap
                text: qsTr("填被控端地址；第一次连接要填它日志里的 8 位配对码。")
                color: "#a6a6b2"
            }
            TextField {
                id: addressField
                width: parent.width
                placeholderText: qsTr("192.168.1.20:9700")
                text: (viewer && viewer.lastAddress.length > 0) ? viewer.lastAddress : ""
            }
            TextField {
                id: codeField
                width: parent.width
                placeholderText: qsTr("配对码（已配对过可留空）")
                maximumLength: 8
            }
            Row {
                anchors.right: parent.right
                spacing: 8
                Button {
                    text: qsTr("取消")
                    onClicked: root.addOpen = false
                }
                Button {
                    text: qsTr("连接")
                    enabled: addressField.text.length > 0
                    onClicked: {
                        const addr = addressField.text.trim();
                        const code = codeField.text.trim();
                        root.addOpen = false;
                        root.connectTo(addr, code);
                    }
                }
            }
        }
    }

    // ---- 设备主页 ----
    Flickable {
        anchors.top: header.bottom
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        visible: root.page === "home"
        contentWidth: width
        contentHeight: homeCol.implicitHeight + 40
        clip: true

        Column {
            id: homeCol
            x: 20
            y: 16
            width: parent.width - 40
            spacing: 10

            Label {
                text: qsTr("连接码")
                font.pixelSize: 18
                font.bold: true
                color: "#ffffff"
            }
            Row {
                width: parent.width
                spacing: 8
                TextField {
                    id: linkCodeFieldFallback
                    width: parent.width - 104
                    placeholderText: qsTr("粘贴被控端的连接码")
                    onAccepted: root.connectWithCode(text)
                }
                Button {
                    text: qsTr("连接")
                    enabled: linkCodeFieldFallback.text.trim().length > 0
                    onClicked: root.connectWithCode(linkCodeFieldFallback.text)
                }
            }

            Label {
                text: qsTr("我的设备")
                font.pixelSize: 18
                font.bold: true
                color: "#ffffff"
            }

            Repeater {
                model: viewer ? viewer.deviceInfoList.split("\n").filter(function (s) { return s.length > 0; }) : []
                delegate: Frame {
                    width: homeCol.width
                    height: 64
                    padding: 12

                    property var fields: modelData.split("\t")

                    Row {
                        anchors.fill: parent
                        spacing: 12
                        Column {
                            width: parent.width - 130
                            anchors.verticalCenter: parent.verticalCenter
                            spacing: 2
                            Label {
                                width: parent.width
                                text: fields.length > 1 && fields[1].length > 0 ? fields[1] : fields[0]
                                elide: Text.ElideRight
                                color: "#ffffff"
                            }
                            Label {
                                width: parent.width
                                text: fields[0]
                                elide: Text.ElideRight
                                color: "#a6a6b2"
                                font.pixelSize: 11
                            }
                        }
                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: qsTr("连接")
                            onClicked: root.connectTo(fields[0], "")
                        }
                    }
                }
            }

            Label {
                visible: !viewer || viewer.deviceInfoList.length === 0
                text: qsTr("还没有设备。点右上角「添加设备」加一台。")
                color: "#a6a6b2"
            }
        }
    }

    // ---- 会话页 ----
    Item {
        anchors.top: header.bottom
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        visible: root.page === "session"

        Image {
            id: video
            anchors.fill: parent
            cache: false
            fillMode: root.fitMode === 1 ? Image.PreserveAspectCrop : Image.PreserveAspectFit
            source: (viewer && viewer.frameCount > 0) ? viewer.frameUrl : ""
        }

        // 顶部一行摘要，兜底界面不做淡出。
        Rectangle {
            anchors.horizontalCenter: parent.horizontalCenter
            y: 10
            width: summary.implicitWidth + 24
            height: 30
            radius: 15
            color: "#b3000000"
            border.width: 1
            border.color: "#26ffffff"

            Row {
                id: summary
                anchors.centerIn: parent
                spacing: 8
                Label {
                    text: root.stateLabel
                    color: "#ffffff"
                    font.pixelSize: 12
                }
                Label {
                    // 失败原因（连接码过期、指纹不符…）必须显示出来。
                    visible: viewer && viewer.lastError.length > 0
                    text: viewer ? viewer.lastError : ""
                    color: "#f2c08a"
                    font.pixelSize: 12
                }
                Label {
                    text: (viewer ? viewer.resolution : "—") + " · "
                          + (viewer ? viewer.fps : 0) + " fps · "
                          + (viewer ? viewer.mbps : 0) + " Mbps · "
                          + (viewer ? viewer.latency : "—") + " ms"
                    color: "#dddddd"
                    font.pixelSize: 12
                }
            }
        }

        // 左上角按钮组，兜底版本常驻、不收起。
        Column {
            x: 10
            y: 10
            spacing: 6

            Button {
                text: qsTr("断开")
                onClicked: {
                    if (viewer)
                        viewer.disconnectSession();
                    root.page = "home";
                }
            }
            Button {
                text: qsTr("全屏")
                onClicked: root.visibility === Window.FullScreen ? root.showNormal() : root.showFullScreen()
            }
            Button {
                text: viewer && viewer.recording ? qsTr("停止录制") : qsTr("录制")
                onClicked: {
                    if (!viewer)
                        return;
                    if (viewer.recording)
                        viewer.stopRecording();
                    else
                        viewer.startRecording();
                }
            }
            Button {
                text: qsTr("发文件")
                onClicked: sendDialog.open()
            }
        }

        Label {
            anchors.centerIn: parent
            visible: !viewer || viewer.frameCount === 0
            text: root.stateLabel
            color: "#a6a6b2"
        }
    }

    // ---- 设置页 ----
    Flickable {
        anchors.top: header.bottom
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        visible: root.page === "settings"
        contentWidth: width
        contentHeight: setCol.implicitHeight + 40
        clip: true

        Column {
            id: setCol
            x: 20
            y: 16
            width: Math.min(680, parent.width - 40)
            spacing: 14

            Row {
                spacing: 10
                Button {
                    text: qsTr("返回")
                    onClicked: root.page = "home"
                }
                Label {
                    anchors.verticalCenter: parent.verticalCenter
                    text: qsTr("设置")
                    font.pixelSize: 18
                    font.bold: true
                    color: "#ffffff"
                }
            }

            Label { text: qsTr("连接"); color: "#a6a6b2" }
            Row {
                spacing: 10
                Label { text: qsTr("自动扫描局域网"); color: "#ffffff" }
                Switch {
                    checked: viewer ? viewer.autoScan : false
                    onToggled: if (viewer) viewer.setAutoScan(checked)
                }
            }

            Label { text: qsTr("画质"); color: "#a6a6b2" }
            Row {
                spacing: 10
                Label { text: qsTr("编码"); color: "#ffffff" }
                ComboBox {
                    width: 160
                    // 界面只显示统一叫法（H.264/AVC），下发协议值仍是 h264。
                    model: [qsTr("H.264/AVC"), qsTr("H.265/HEVC")]
                    currentIndex: Math.max(0, ["h264", "hevc"].indexOf(root.codec))
                    onActivated: {
                        root.codec = ["h264", "hevc"][currentIndex];
                        if (viewer) viewer.setDefaultCodec(root.codec);
                    }
                }
            }
            Row {
                spacing: 10
                Label { text: qsTr("码率上限"); color: "#ffffff" }
                Slider {
                    id: kbpsSlider
                    width: 220
                    from: 500
                    to: 20000
                    stepSize: 500
                    value: root.maxKbps
                    onMoved: {
                        root.maxKbps = Math.round(value);
                        if (viewer) viewer.setDefaultQuality(root.targetFps, root.maxKbps);
                    }
                }
                Label { text: Math.round(kbpsSlider.value) + " kbps"; color: "#a6a6b2" }
            }

            Label { text: qsTr("输入"); color: "#a6a6b2" }
            Row {
                spacing: 10
                Label { text: qsTr("音量"); color: "#ffffff" }
                Slider {
                    width: 220
                    from: 0
                    to: 100
                    stepSize: 5
                    value: viewer ? viewer.volume : 100
                    onMoved: if (viewer) viewer.setVolume(Math.round(value))
                }
            }

            Label { text: qsTr("关于"); color: "#a6a6b2" }
            Label {
                text: qsTr("Hrafnspan · AGPL-3.0")
                color: "#a6a6b2"
            }
        }
    }

    FileDialog {
        id: sendDialog
        title: qsTr("选择要发送的文件")
        onAccepted: if (viewer) viewer.sendFile(root.toLocalPath(selectedFile))
    }

    OfflineReturnDialog {}
    WindowsSessionDialog {}

    Connections {
        target: viewer
        ignoreUnknownSignals: true
        function onStateChanged() {
            if (viewer && viewer.state === "connected" && root.page === "home")
                root.page = "session";
        }
    }
}
