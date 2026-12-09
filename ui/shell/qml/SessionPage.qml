// 会话页：画面占满窗口，其余元素浮在画面之上。
// 顶部胶囊 3 秒淡出、鼠标回到顶部再出现；左上角是唯一常驻入口，可收起。
import QtQuick
import QtQuick.Dialogs
import RinUI
// 组件在 qml/components 子目录，需显式导入本模块才能按类型名使用。
import Hrafnspan
// 直传渲染项（C++ 注册）：共享内存槽 → 纹理，不再每帧构造 QImage。
import Hrafnspan.Video 1.0

Item {
    id: page
    property int fitMode: 0
    // 目标帧率（不是实时 fps）：滑杆显示选定的值，不跟着实时帧率抖。
    property int targetFps: 60
    property bool screenshotMode: false
    property bool chromeVisible: true
    property bool railExpanded: true
    property bool qualityOpen: false

    // 计数按实际文件算：拖进目录时控制端逐个文件发 file_begin/file_done。
    property bool transferActive: false
    property bool transferSummary: false
    property int transferDone: 0
    property int transferFailed: 0
    property int transferPercent: 0
    property int transferKbps: 0
    property string transferName: ""
    property string transferLastPath: ""
    // 只在整批全失败时显示最近失败原因，单条失败由计数说明。
    property string transferLastError: ""

    signal disconnectRequested()
    signal backRequested()
    signal reconnectRequested()
    signal codecChosen(string codec)
    signal fpsChosen(int fps)
    signal bitrateChosen(int kbps)
    signal fitModeChosen(int mode)
    signal fullscreenToggleRequested()
    signal outputChosen(int index)

    readonly property string stateLabel: {
        if (!viewer)
            return qsTr("未连接");
        switch (viewer.state) {
        case "connected":    return qsTr("已连接");
        case "playing":      return qsTr("回放中");
        case "finished":     return qsTr("回放结束");
        case "connecting":   return (viewer && viewer.retrying) ? qsTr("连接失败，正在重试…") : qsTr("连接中");
        case "disconnected": return qsTr("未连接");
        case "error":        return qsTr("出错");
        default:              return viewer.state;
        }
    }
    // 控制端只报最终状态、没有阶段事件，这里的进度是按耗时推导的近似值。
    // 若补 session_state 事件，把 connectStepIndex 换成读事件字段即可。
    property int connectElapsed: 0
    property string pendingCodec: ""
    // 换编码要重启视频管线（控制端只在 start 读 --codec），先冻结当前帧。
    // 新编码首帧到了才撤掉，避免黑屏；直传（GPU）拿不到 QImage，不冻。
    property bool keepFrozen: false
    property string frozenFrameUrl: ""
    readonly property var connectSteps: [
        { key: "resolve", label: qsTr("解析地址") },
        { key: "tcp",     label: qsTr("建立 TCP 连接") },
        { key: "tls",     label: qsTr("TLS 握手") },
        { key: "auth",    label: qsTr("配对与鉴权") },
        { key: "stream",  label: qsTr("请求视频流") },
        { key: "frame",   label: qsTr("等待首帧") }
    ]
    readonly property var connectStepAt: [0, 250, 700, 1200, 1800, 2600]
    function connectStepIndex(ms) {
        var idx = 0;
        for (var i = 0; i < page.connectStepAt.length; ++i) {
            if (ms >= page.connectStepAt[i])
                idx = i;
        }
        return idx;
    }
    // 优先用控制端阶段码（0..5 = 解析/TCP/TLS/握手/请求流/首帧）；老控制端不回则按耗时推导。
    readonly property int currentStep: (viewer && viewer.sessionStageCode >= 0
                                        && viewer.sessionStageCode <= 5)
                                       ? viewer.sessionStageCode
                                       : page.connectStepIndex(page.connectElapsed)
    readonly property bool connecting: viewer ? viewer.state === "connecting" : false
    readonly property bool waitingFirstFrame: viewer ? (viewer.state === "connected" && viewer.frameCount === 0) : false
    // 换编码：本地点下即成立（pendingCodec），控制端 restarting 阶段（codec 7）也成立。
    readonly property bool codecSwitching: page.pendingCodec.length > 0
                                           || (viewer && viewer.sessionStage === "restarting")
    // 遮罩只在无画面时出现：连接中、已连但无首帧、换编码中。
    readonly property bool connectOverlayVisible: !page.playing && (page.connecting || page.waitingFirstFrame || (viewer && viewer.captureWaiting && !viewer.remoteLocked))
    readonly property string connectTitle: {
        if (viewer && viewer.captureWaiting && !viewer.remoteLocked)
            return qsTr("正在恢复画面");
        if (page.codecSwitching)
            return qsTr("正在切换编码…");
        if (!viewer)
            return qsTr("未连接");
        if (viewer.retrying)
            return qsTr("连接失败，正在重试…");
        // 阶段文案优先，卡住时能看出卡在握手还是等编码器。
        if (page.connecting && viewer.sessionStageText.length > 0)
            return viewer.sessionStageText;
        if (viewer.state === "connecting")
            return qsTr("正在连接…");
        if (viewer.state === "connected")
            return qsTr("已连接，等待首帧…");
        if (viewer.state === "error")
            return qsTr("连接出错");
        return qsTr("未连接");
    }
    readonly property string connectHint: {
        if (page.codecSwitching)
            return qsTr("画面会保留上一帧，切换完成后自动继续");
        if (viewer && viewer.retrying)
            return (viewer.lastError.length > 0 ? viewer.lastError : qsTr("连接中断")) + qsTr("；正在自动重试");
        if (page.waitingFirstFrame)
            return qsTr("已等待 %1 秒；还没收到第一帧").arg((page.connectElapsed / 1000).toFixed(1));
        if (page.connecting)
            return qsTr("已等待 %1 秒").arg((page.connectElapsed / 1000).toFixed(1));
        return "";
    }
    function noteCodecSwitch(codec) {
        if (!codec || codec.length === 0)
            return;
        page.pendingCodec = codec;
        codecSwitchGuard.restart();
    }

    readonly property bool playing: viewer ? viewer.playMode : false
    readonly property bool connected: viewer ? viewer.state === "connected" : false
    readonly property int frameCount: viewer ? viewer.frameCount : 0
    // 无画面且不在连接中时展示「原因 + 下一步」；控制端重试时也要露出，避免永远转圈。
    readonly property bool showTrouble: !connected && !playing
            && (!viewer || viewer.state !== "connecting" || viewer.retrying)
    // 直传渲染项的条件：开直传、共享内存通道在跑、且不是回放（回放无共享内存槽）。
    readonly property bool directSurface: viewer ? (viewer.zeroCopy && viewer.shmFrame && !viewer.playMode) : false

    function toLocalPath(u) {
        var s = u.toString();
        if (s.indexOf("file:///") === 0)
            s = s.substring(8);
        return decodeURIComponent(s).replace(/\//g, "\\");
    }

    function formatTime(ms) {
        var total = Math.max(0, Math.round(ms / 1000));
        var m = Math.floor(total / 60);
        var sec = total % 60;
        return (m < 10 ? "0" : "") + m + ":" + (sec < 10 ? "0" : "") + sec;
    }

    // SAS（Ctrl+Alt+Del）：安全桌面只接受内核投递的 SAS，必须按真实按下/抬起顺序发三对事件。
    // 键码：Ctrl 0x11/0x1D、Alt 0x12/0x38、Del 0x2E（扩展）/0x53。
    function sendSecureAttention() {
        if (!viewer)
            return;
        viewer.keyEvent(0x11, 0x1D, false, true);
        viewer.keyEvent(0x12, 0x38, false, true);
        viewer.keyEvent(0x2E, 0x53, true, true);
        viewer.keyEvent(0x2E, 0x53, true, false);
        viewer.keyEvent(0x12, 0x38, false, false);
        viewer.keyEvent(0x11, 0x1D, false, false);
    }

    Rectangle {
        id: videoArea
        anchors.fill: parent
        color: "#08080a"

        // 画面实际显示矩形与控件矩形不重合：鼠标坐标先减偏移再除缩放比。
        readonly property real viewScale: {
            if (!viewer || viewer.frameWidth <= 0 || viewer.frameHeight <= 0)
                return 1.0;
            const sx = width / viewer.frameWidth;
            const sy = height / viewer.frameHeight;
            return page.fitMode === 1 ? Math.max(sx, sy) : Math.min(sx, sy);
        }
        readonly property real shownWidth: viewer && viewer.frameWidth > 0 ? viewer.frameWidth * viewScale : width
        readonly property real shownHeight: viewer && viewer.frameHeight > 0 ? viewer.frameHeight * viewScale : height
        readonly property real offsetX: (width - shownWidth) / 2
        readonly property real offsetY: (height - shownHeight) / 2

        // 换编码期间垫在主画面下的上一帧，避免黑屏。
        Image {
            anchors.fill: parent
            visible: page.keepFrozen
            source: page.frozenFrameUrl
            cache: true
            asynchronous: false
            fillMode: page.fitMode === 1 ? Image.PreserveAspectCrop : Image.PreserveAspectFit
        }

        // 共享内存直传：VideoSurface 在渲染线程把槽内像素直接上传为纹理，不再每帧拷 QImage（4K 33 MB/帧）。
        // 管道帧、回放或 --zero-copy off 时退回 Image 路径。
        VideoSurface {
            id: videoSurface
            anchors.fill: parent
            visible: page.directSurface
            fitMode: page.fitMode
        }

        Image {
            id: video
            anchors.fill: parent
            visible: !page.directSurface
            cache: false
            fillMode: page.fitMode === 1 ? Image.PreserveAspectCrop : Image.PreserveAspectFit
            // directSurface 时 Image 虽隐藏仍会请求 provider，产生每帧「Failed to get image from provider」警告。
            // 直传模式下掐掉 source，警告消失，可见行为不变。
            source: (viewer && viewer.frameCount > 0 && !page.directSurface) ? viewer.frameUrl : ""
        }

        Item {
            anchors.fill: parent
            clip: true
            Image {
                readonly property var cursor: viewer ? viewer.remoteCursor : ({})
                visible: page.connected && viewer && viewer.showRemoteCursor && !!cursor.visible
                source: cursor.source || ""
                cache: false
                width: (cursor.width || 0) * videoArea.viewScale
                height: (cursor.height || 0) * videoArea.viewScale
                x: videoArea.offsetX + ((cursor.x || 0) - (cursor.hotX || 0)) * videoArea.viewScale
                y: videoArea.offsetY + ((cursor.y || 0) - (cursor.hotY || 0)) * videoArea.viewScale
            }
        }

        Component.onCompleted: {
            // 渲染项必须显式接给桥：GUI 线程只登记可用帧，读像素发生在渲染线程。
            if (viewer)
                viewer.attachVideoItem(videoSurface);
        }

        // 拖拽发文件/文件夹：计数归 dropHint 统一管理，避免多选时读不到 pendingCount。
        DropArea {
            anchors.fill: parent
            onEntered: function (drag) {
                dropHint.showDrag(drag.urls ? drag.urls.length : 0);
            }
            onExited: dropHint.endDrag()
            onDropped: function (drop) {
                dropHint.endDrag();
                page.transferDone = 0;
                page.transferFailed = 0;
                page.transferSummary = false;
                page.transferActive = false;
                page.transferPercent = 0;
                page.transferKbps = 0;
                page.transferName = "";
                page.transferLastError = "";
                failedTransfers.clear();
                if (!viewer || viewer.state !== "connected") {
                    dropHint.flash(qsTr("未连接，无法发送文件"));
                    return;
                }
                for (var i = 0; i < drop.urls.length; i++)
                    viewer.sendPath(page.toLocalPath(drop.urls[i]));
            }
        }

        Rectangle {
            id: dropHint
            anchors.fill: parent
            visible: false
            color: "#400078d4"
            // 短暂提示出现在拖拽结束后，由定时器收尾，onExited 不立刻抹掉。
            property bool flashing: false
            function showDrag(count) {
                flashing = false;
                hintText.text = count > 1
                        ? qsTr("松开即发送 %1 项").arg(count)
                        : qsTr("松开即可发送到被控端");
                visible = true;
            }
            function endDrag() {
                if (!flashing)
                    visible = false;
            }
            function flash(text) {
                hintText.text = text;
                visible = true;
                flashing = true;
                flashTimer.restart();
            }
            Timer {
                id: flashTimer
                interval: 1800
                onTriggered: {
                    dropHint.flashing = false;
                    dropHint.visible = false;
                }
            }
            Text {
                id: hintText
                anchors.centerIn: parent
                color: "#ffffff"
                typography: Typography.Body
            }
        }

        // 紧凑连接状态：保留最后一帧可见，可取消。
        Rectangle {
            id: connectOverlay
            anchors.centerIn: parent
            visible: page.connectOverlayVisible || page.codecSwitching
            width: Math.min(320, parent.width - 24)
            height: 76
            z: 10
            radius: 16
            color: "#e01a1a1e"
            border.color: "#26ffffff"
            Row {
                x: 16; y: 12; width: parent.width - 32; height: 32; spacing: 12
                Text {
                    width: parent.width - 64
                    anchors.verticalCenter: parent.verticalCenter
                    text: page.connectTitle
                    font.pixelSize: 15
                    color: "white"
                    elide: Text.ElideRight
                }
                Button { width: 52; height: 32; text: qsTr("取消"); onClicked: page.disconnectRequested() }
            }
            Rectangle {
                x: 16; y: 59; width: parent.width - 32; height: 3; radius: 1.5; color: "#42424a"
                clip: true
                Rectangle {
                    width: parent.width * 0.32; height: parent.height; radius: 1.5; color: UiTokens.accent
                    SequentialAnimation on x {
                        loops: Animation.Infinite; running: connectOverlay.visible
                        NumberAnimation { from: -90; to: 290; duration: 1250 }
                    }
                }
            }
        }

        // 键鼠回传：坐标换算成「画面像素坐标」再发，由被控端映射到虚拟桌面。
        MouseArea {
            id: inputArea
            anchors.fill: parent
            enabled: page.frameCount > 0 && !page.connectOverlayVisible && !page.codecSwitching
            hoverEnabled: true
            acceptedButtons: Qt.LeftButton | Qt.RightButton | Qt.MiddleButton
            // 不默认抢焦点，否则窗口一起来所有按键都被送到远端。
            focus: false

            function toRemote(px, py) {
                const rx = Math.round((px - videoArea.offsetX) / videoArea.viewScale);
                const ry = Math.round((py - videoArea.offsetY) / videoArea.viewScale);
                return {
                    x: Math.max(0, Math.min(viewer.frameWidth - 1, rx)),
                    y: Math.max(0, Math.min(viewer.frameHeight - 1, ry))
                };
            }
            // 协议鼠标键序号：0 左、1 右、2 中。
            function buttonIndex(button) {
                return button === Qt.LeftButton ? 0 : (button === Qt.RightButton ? 1 : 2);
            }
            function vkOf(event) {
                return (event.nativeVirtualKey !== undefined && event.nativeVirtualKey > 0)
                       ? event.nativeVirtualKey : event.key;
            }
            function scanOf(event) {
                return (event.nativeScanCode !== undefined) ? event.nativeScanCode : 0;
            }
            // 扩展键必须带 KEYEVENTF_EXTENDEDKEY，否则远端收到的是小键盘数字。
            function isExtended(scan) {
                if (scan === 0x1C)
                    return false;
                if (scan === 0x35 || scan === 0x45)
                    return true;
                return scan >= 0x47 && scan <= 0x53;
            }

            onPressed: function (mouse) {
                forceActiveFocus();
                page.wake();
                const p = toRemote(mouse.x, mouse.y);
                viewer.mouseMove(p.x, p.y);
                viewer.mouseButton(buttonIndex(mouse.button), true, p.x, p.y);
            }
            onReleased: function (mouse) {
                const p = toRemote(mouse.x, mouse.y);
                viewer.mouseButton(buttonIndex(mouse.button), false, p.x, p.y);
            }
            onPositionChanged: function (mouse) {
                page.wake();
                const p = toRemote(mouse.x, mouse.y);
                viewer.mouseMove(p.x, p.y);
            }
            onWheel: function (wheel) {
                const p = toRemote(wheel.x, wheel.y);
                viewer.mouseWheel(wheel.angleDelta.y, p.x, p.y);
            }

            Keys.onPressed: function (event) {
                // F11 是本地全屏开关，不送到远端。
                if (event.key === Qt.Key_F11) {
                    page.fullscreenToggleRequested();
                    event.accepted = true;
                    return;
                }
                if (event.key === Qt.Key_Escape) {
                    inputArea.focus = false;
                    event.accepted = true;
                    return;
                }
                viewer.keyEvent(vkOf(event), scanOf(event), isExtended(scanOf(event)), true);
                event.accepted = true;
            }
            Keys.onReleased: function (event) {
                if (event.key === Qt.Key_Escape) {
                    event.accepted = true;
                    return;
                }
                viewer.keyEvent(vkOf(event), scanOf(event), isExtended(scanOf(event)), false);
                event.accepted = true;
            }
        }

        // 锁屏遮罩：被控端锁屏后采集读不到安全桌面，画面冻结要说明原因。
        Rectangle {
            anchors.fill: parent
            color: "#cc101010"
            visible: viewer ? viewer.remoteLocked : false
            Column {
                anchors.centerIn: parent
                spacing: 8
                Text {
                    anchors.horizontalCenter: parent.horizontalCenter
                    text: qsTr("远端已锁屏")
                    color: "#ffffff"
                    typography: Typography.Subtitle
                }
                Text {
                    anchors.horizontalCenter: parent.horizontalCenter
                    text: qsTr("画面暂停：锁屏的安全桌面无法采集。解锁后自动恢复。")
                    color: "#cfe4ff"
                    typography: Typography.Caption
                }
            }
        }

        // 解释性通告横幅：覆盖「没锁屏但没画面」的情形。
        Rectangle {
            id: noticeBanner
            anchors.horizontalCenter: parent.horizontalCenter
            y: 56
            width: Math.min(noticeText.implicitWidth + 28, parent.width - 80)
            height: noticeText.implicitHeight + 16
            radius: 8
            color: (viewer && viewer.remoteNoticeWarn) ? "#d9821e" : "#303030"
            visible: viewer ? viewer.remoteNotice !== "" && !viewer.captureWaiting : false
            Text {
                id: noticeText
                anchors.centerIn: parent
                width: parent.width - 24
                wrapMode: Text.WordWrap
                horizontalAlignment: Text.AlignHCenter
                text: viewer ? viewer.remoteNotice : ""
                color: "#ffffff"
                typography: Typography.Caption
            }
        }


    }

    // ---- 顶部胶囊：状态 + 路线，点开看详细指标 ----
    StatusCapsule {
        id: capsule
        anchors.horizontalCenter: parent.horizontalCenter
        y: 12
        connected: page.connected || page.playing
        stateText: page.stateLabel
        routeLabel: viewer ? viewer.routeLabel : ""
        // 悬停浮层：完整计划与逐条失败摘要（由 ViewerBridge::ingestRouteLogLine 解析）。
        routePlan: viewer ? viewer.routePlanText : ""
        routeTrace: viewer ? viewer.routeTraceText : ""
        resolution: viewer ? viewer.resolution : "—"
        fps: viewer ? viewer.fps : 0
        mbps: viewer ? viewer.mbps : 0
        latency: viewer ? viewer.latency : "—"
        e2eText: viewer ? viewer.e2eText : "—"
        latencyDetail: viewer ? viewer.latencyDetail : ""
        codec: viewer ? viewer.lastCodec : ""
        gaps: viewer ? viewer.gaps : 0
        decodeErrors: viewer ? viewer.decodeErrors : 0
        fec: viewer ? viewer.fecRecovered : 0
        jitterUs: viewer ? viewer.jitterUs : 0
        opacity: page.chromeVisible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: 220 } }
        onToggleExpanded: capsule.expanded = !capsule.expanded
    }

    // 胶囊淡出后，鼠标回到顶部任意位置就唤醒。
    // 用 HoverHandler 而非 MouseArea：只观察悬停，不吞点击。
    Item {
        id: topWakeArea
        width: parent.width
        height: Math.max(56, capsule.height + 24)
        HoverHandler {
            acceptedDevices: PointerDevice.Mouse
            onHoveredChanged: if (hovered) page.wake()
        }
    }

    // ---- 左上角竖向按钮组：可收起 ----
    Rectangle {
        id: railBg
        x: 12
        y: 12
        width: railCol.implicitWidth + 12
        height: railCol.implicitHeight + 12
        radius: 12
        color: "#a6000000"
        border.width: 1
        border.color: "#26ffffff"
        opacity: page.chromeVisible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: 220 } }

        HoverHandler {
            id: railHover
            acceptedDevices: PointerDevice.Mouse
        }

        Column {
            id: railCol
            x: 6
            y: 6
            spacing: 4

            UiIconButton {
                iconName: page.railExpanded ? "ic_fluent_chevron_left_20_regular"
                                            : "ic_fluent_chevron_right_20_regular"
                label: page.railExpanded ? qsTr("收起") : qsTr("展开")
                onClicked: page.railExpanded = !page.railExpanded
            }
            UiIconButton {
                visible: page.railExpanded
                iconName: "ic_fluent_power_20_regular"
                label: qsTr("断开")
                iconColor: "#ff8f8f"
                onClicked: page.disconnectRequested()
            }
            UiIconButton {
                visible: page.railExpanded
                iconName: "ic_fluent_square_20_regular"
                label: qsTr("全屏（F11）")
                onClicked: page.fullscreenToggleRequested()
            }
            UiIconButton {
                visible: page.railExpanded
                iconName: "ic_fluent_image_20_regular"
                label: qsTr("画质")
                checked: page.qualityOpen
                onClicked: page.qualityOpen = !page.qualityOpen
            }
            UiIconButton {
                visible: page.railExpanded
                iconName: "ic_fluent_send_20_regular"
                label: qsTr("发送文件")
                onClicked: sendDialog.open()
            }
            UiIconButton {
                visible: page.railExpanded
                iconName: "ic_fluent_keyboard_20_regular"
                label: qsTr("Ctrl+Alt+Del（安全桌面）")
                onClicked: page.sendSecureAttention()
            }
            UiIconButton {
                visible: page.railExpanded
                iconName: "ic_fluent_record_20_regular"
                label: (viewer && viewer.recording) ? qsTr("停止录制") : qsTr("开始录制")
                checked: viewer ? viewer.recording : false
                iconColor: (viewer && viewer.recording) ? "#ff8f8f" : "#f4f4f6"
                onClicked: {
                    if (!viewer)
                        return;
                    if (viewer.recording)
                        viewer.stopRecording();
                    else
                        viewer.startRecording();
                }
            }
        }
    }

    QualityDrawer {
        encoderSettingsText: viewer ? viewer.encoderSettingsText : ""
        displayScale: viewer ? viewer.displayScale : ({})
        controllerResolution: viewer ? viewer.controllerResolution() : ({})
        onScaleRequested: function(output, percent) { if (viewer) viewer.setDisplayScale(output, percent); }
        onRevokeRequested: if (viewer) viewer.revokePairing()
        id: drawer
        y: 0
        height: page.height
        open: page.qualityOpen
        codec: viewer ? viewer.lastCodec : "h264"
        targetFps: page.targetFps
        maxKbps: viewer ? viewer.lastMaxKbps : 8000
        fitMode: page.fitMode
        showRemoteCursor: viewer ? viewer.showRemoteCursor : true
        onShowRemoteCursorRequested: function (visible) {
            if (viewer) viewer.showRemoteCursor = visible;
        }
        outputsJson: viewer ? viewer.outputsJson : "[]"
        currentOutput: viewer ? viewer.lastOutput : 0
        resolution: viewer ? viewer.resolution : "—"
        displayModesJson: viewer ? viewer.displayModesJson : "[]"
        originalDisplayModesJson: viewer ? viewer.originalDisplayModesJson : "[]"
        displayModeError: viewer ? viewer.displayModeError : ""
        jitterUs: viewer ? viewer.jitterUs : 0
        onCloseRequested: page.qualityOpen = false
        onApplyCodec: function (c) {
            if (viewer && viewer.frameCount > 0 && !page.directSurface && viewer.frameUrl.length > 0) {
                page.frozenFrameUrl = viewer.frameUrl;
                page.keepFrozen = true;
            }
            page.noteCodecSwitch(c);
            page.codecChosen(c);
        }
        onApplyFps: function (f) {
            page.targetFps = f;
            if (viewer)
                viewer.setFps(f);
            page.fpsChosen(f);
        }
        onApplyKbps: function (k) {
            if (viewer)
                viewer.setBitrate(k);
            page.bitrateChosen(k);
        }
        onApplyFitMode: function (m) {
            page.fitMode = m;
            page.fitModeChosen(m);
        }
        onApplyOutput: function (index) {
            if (viewer)
                viewer.setOutput(index);
            page.outputChosen(index);
        }
        // 抽屉每次打开都重取模式表：期间可能换显示器或改过分辨率。
        onModesRequested: if (viewer) {
            drawer.controllerResolution = viewer.controllerResolution();
            viewer.requestDisplayModes();
        }
        onFollowControllerRequested: if (viewer) {
            drawer.controllerResolution = viewer.controllerResolution();
            drawer.chooseResolution(drawer.controllerResolution, true);
        }
        onApplyDisplayMode: function (output, width, height, refreshHz, followController) {
            if (viewer)
                viewer.setDisplayMode(output, width, height, refreshHz, followController);
        }
        onFollowHostDisplayMode: function (output, width, height, refreshHz) {
            if (viewer) viewer.followHostDisplayMode(output, width, height, refreshHz);
        }
        onRefreshRequested: if (viewer) viewer.requestKeyframe()
        onDisconnectRequested: page.disconnectRequested()
    }

    // 失败项清单：file_done ok=false 的路径，供「重试失败项」再发一次。
    ListModel {
        id: failedTransfers
    }

    // 等 700ms 无新文件才收尾，避免串行队列下一个 file_begin 让卡片闪一下。
    Timer {
        id: transferSummaryTimer
        interval: 700
        repeat: false
        onTriggered: page.transferSummary = (page.transferDone + page.transferFailed) > 0
    }

    Connections {
        target: viewer
        function onTransferEvent(event) {
            if (!event || !event.event)
                return;
            switch (event.event) {
            case "file_begin":
                // 上一批已收尾：新 file_begin 视为新一批，计数先归零。
                if (page.transferSummary) {
                    page.transferDone = 0;
                    page.transferFailed = 0;
                    page.transferSummary = false;
                    failedTransfers.clear();
                }
                page.transferActive = true;
                page.transferPercent = 0;
                page.transferKbps = 0;
                page.transferName = event.name || "";
                page.transferLastError = "";
                transferSummaryTimer.stop();
                break;
            case "file_progress":
                page.transferActive = true;
                page.transferPercent = event.total > 0
                        ? Math.round(event.sent * 100 / event.total) : 0;
                page.transferKbps = event.kbps || 0;
                break;
            case "file_done":
                page.transferActive = false;
                if (event.ok) {
                    page.transferDone += 1;
                } else {
                    page.transferFailed += 1;
                    page.transferLastError = event.error || "";
                    failedTransfers.append({
                        name: event.name || page.transferName,
                        path: event.path || "",
                        reason: event.error || ""
                    });
                }
                if (event.path)
                    page.transferLastPath = event.path;
                transferSummaryTimer.restart();
                break;
            default:
                break;
            }
        }
    }

    // 会话断开不会再有 file_done，卡片不能停在「正在发送」。
    Connections {
        target: viewer
        function onStateChanged() {
            if (!page.transferActive)
                return;
            if (viewer.state === "connected")
                return;
            page.transferActive = false;
            page.transferFailed += 1;
            page.transferLastError = qsTr("会话已断开，传输未完成");
            page.transferSummary = true;
        }
    }

    // 计时只挂真正变化的信号，不用每帧都变的 fps/mbps 当基准。
    Connections {
        target: viewer
        function onStateChanged() {
            page.connectElapsed = 0;
            // 断开/失败时别继续冻着上一帧，否则画面永远不更新。
            if (viewer && viewer.state !== "connected" && viewer.state !== "playing") {
                page.keepFrozen = false;
                page.frozenFrameUrl = "";
            }
        }
    }

    // 首帧到达即视为新编码生效：撤掉冻帧与切换提示（frameCount 从 0 变正）。
    Connections {
        target: viewer
        function onFrameCountChanged() {
            if (!viewer || viewer.frameCount <= 0)
                return;
            if (page.keepFrozen) {
                page.keepFrozen = false;
                page.frozenFrameUrl = "";
            }
            if (page.pendingCodec.length > 0) {
                page.pendingCodec = "";
                codecSwitchGuard.stop();
            }
        }
    }

    Timer {
        id: connectClock
        interval: 100
        repeat: true
        running: page.connecting && !page.codecSwitching
        onTriggered: page.connectElapsed += interval
    }

    Timer {
        id: codecSwitchGuard
        interval: 6000
        onTriggered: {
            page.pendingCodec = "";
            page.keepFrozen = false;
            page.frozenFrameUrl = "";
        }
    }

    FileDialog {
        id: sendDialog
        title: qsTr("选择要发送的文件")
        onAccepted: viewer.sendFile(page.toLocalPath(selectedFile))
    }

    // ---- 文件发送进度：浮在底部中间，不占状态栏 ----
    Rectangle {
        id: uploadCard
        anchors.horizontalCenter: parent.horizontalCenter
        anchors.bottom: parent.bottom
        anchors.bottomMargin: 18
        width: Math.min(460, parent.width - 40)
        height: 46
        radius: 10
        visible: page.transferActive || page.transferSummary || (viewer ? viewer.uploadActive : false)
        color: "#cc101014"
        border.width: 1
        border.color: "#26ffffff"

        readonly property int shownPercent: page.transferActive
                ? page.transferPercent
                : (viewer ? viewer.uploadPercent : 0)

        Rectangle {
            anchors.left: parent.left
            anchors.top: parent.top
            anchors.bottom: parent.bottom
            width: parent.width * Math.max(0, Math.min(100, uploadCard.shownPercent)) / 100
            radius: 10
            color: "#552f7bd6"
        }
        Text {
            anchors.verticalCenter: parent.verticalCenter
            anchors.left: parent.left
            anchors.leftMargin: 12
            anchors.right: buttons.left
            anchors.rightMargin: 8
            elide: Text.ElideRight
            wrapMode: Text.NoWrap
            text: {
                if (page.transferActive) {
                    var line = qsTr("正在发送 ") + (page.transferName || (viewer ? viewer.uploadName : ""))
                            + "  " + uploadCard.shownPercent + "%";
                    if (page.transferKbps > 0)
                        line += "  " + page.transferKbps + " kbps";
                    return line;
                }
                if (page.transferSummary) {
                    // 整批全失败时直接摆原因：空目录、权限不足、会话断开处置不同。
                    if (page.transferDone === 0 && page.transferFailed > 0
                            && page.transferLastError.length > 0)
                        return qsTr("发送失败：") + page.transferLastError;
                    var done = qsTr("已发送 ") + page.transferDone + qsTr(" 个文件");
                    if (page.transferFailed > 0)
                        done += qsTr("，") + page.transferFailed + qsTr(" 个失败");
                    return done;
                }
                return viewer ? (qsTr("正在发送 ") + viewer.uploadName + "  " + viewer.uploadPercent + "%  " + viewer.uploadDetail) : "";
            }
            color: "#ffffff"
            typography: Typography.Caption
        }

        Row {
            id: buttons
            anchors.right: parent.right
            anchors.rightMargin: 6
            anchors.verticalCenter: parent.verticalCenter
            spacing: 2

            UiIconButton {
                visible: page.transferActive
                iconName: "ic_fluent_dismiss_20_regular"
                label: qsTr("取消发送")
                onClicked: viewer.cancelTransfer()
            }
            UiIconButton {
                visible: !page.transferActive && failedTransfers.count > 0
                iconName: "ic_fluent_arrow_clockwise_20_regular"
                label: qsTr("重试失败项")
                onClicked: {
                    // 逐个重发：控制端自己串行排队，这里不要并行起新会话。
                    for (var i = 0; i < failedTransfers.count; i++)
                        viewer.sendPath(failedTransfers.get(i).path);
                    failedTransfers.clear();
                    page.transferFailed = 0;
                    page.transferDone = 0;
                    page.transferSummary = false;
                    page.transferActive = true;
                }
            }
            UiIconButton {
                visible: !page.transferActive && page.transferSummary
                         && page.transferLastPath.length > 0
                iconName: "ic_fluent_folder_open_20_regular"
                label: qsTr("打开所在目录")
                onClicked: viewer.revealPath(page.transferLastPath)
            }
        }
    }

    // ---- 回放进度：只在回放模式出现，同样浮在底部 ----
    Rectangle {
        id: playCard
        anchors.horizontalCenter: parent.horizontalCenter
        anchors.bottom: parent.bottom
        anchors.bottomMargin: 18
        width: Math.min(560, parent.width - 40)
        height: 46
        radius: 12
        visible: page.playing
        color: "#d9101014"
        border.width: 1
        border.color: "#26ffffff"

        Row {
            anchors.fill: parent
            anchors.leftMargin: 10
            anchors.rightMargin: 12
            spacing: 6

            Text {
                anchors.verticalCenter: parent.verticalCenter
                text: page.formatTime(viewer ? viewer.playPositionMs : 0) + " / " + page.formatTime(viewer ? viewer.playDurationMs : 0)
                color: "#cfe4ff"
                typography: Typography.Caption
                wrapMode: Text.NoWrap
            }
            UiIconButton {
                anchors.verticalCenter: parent.verticalCenter
                iconName: (viewer && viewer.playPaused) ? "ic_fluent_play_20_regular" : "ic_fluent_pause_20_regular"
                label: (viewer && viewer.playPaused) ? qsTr("继续（空格）") : qsTr("暂停（空格）")
                onClicked: if (viewer) viewer.pausePlayback(!viewer.playPaused)
            }
            UiIconButton {
                anchors.verticalCenter: parent.verticalCenter
                iconName: "ic_fluent_previous_20_regular"
                label: qsTr("上一帧")
                onClicked: if (viewer) viewer.stepPlayback(-1)
            }
            UiIconButton {
                anchors.verticalCenter: parent.verticalCenter
                iconName: "ic_fluent_next_20_regular"
                label: qsTr("下一帧")
                onClicked: if (viewer) viewer.stepPlayback(1)
            }
            Slider {
                id: playSlider
                width: parent.width - 210
                anchors.verticalCenter: parent.verticalCenter
                from: 0
                to: Math.max(1, viewer ? viewer.playDurationMs : 1)
                live: false
                value: viewer ? viewer.playPositionMs : 0
                onMoved: if (viewer) viewer.seekPlayback(Math.round(value))
            }
        }
    }

    // ---- 断开/失败：一条提示固定在胶囊下方，画面中心保持干净 ----
    // 提示贴着胶囊往下排，避免挡住画面中心与最后几帧。
    Rectangle {
        id: errorBar
        anchors.top: capsule.bottom
        anchors.topMargin: 10
        anchors.horizontalCenter: parent.horizontalCenter
        width: Math.min(620, parent.width - 80)
        height: errColumn.implicitHeight + 20
        radius: 10
        visible: page.showTrouble
        color: "#d9141418"
        border.width: 1
        border.color: "#33ffffff"

        Column {
            id: errColumn
            anchors.centerIn: parent
            width: errorBar.width - 32
            spacing: 6

            Row {
                anchors.horizontalCenter: parent.horizontalCenter
                spacing: 8
                Text {
                    text: page.stateLabel
                    color: "#f4f4f6"
                    typography: Typography.Body
                }
                Text {
                    anchors.verticalCenter: parent.verticalCenter
                    text: (viewer && viewer.lastAddress.length > 0) ? viewer.lastAddress : qsTr("没有活动会话")
                    color: "#a6a6b2"
                    typography: Typography.Caption
                }
            }
            // 失败原因由 ViewerBridge 翻成中文，这里只负责显示。
            Text {
                anchors.horizontalCenter: parent.horizontalCenter
                width: parent.width
                horizontalAlignment: Text.AlignHCenter
                visible: viewer && viewer.lastError.length > 0
                text: viewer ? viewer.lastError : ""
                color: "#f2c08a"
                typography: Typography.Caption
                wrapMode: Text.WordWrap
            }
            // 下一步动作单独一行：原因是事实，这句是动作。
            Text {
                anchors.horizontalCenter: parent.horizontalCenter
                width: parent.width
                horizontalAlignment: Text.AlignHCenter
                visible: viewer && viewer.lastErrorHint.length > 0
                text: viewer ? viewer.lastErrorHint : ""
                color: "#9ecf9e"
                typography: Typography.Caption
                wrapMode: Text.WordWrap
            }
            Row {
                anchors.horizontalCenter: parent.horizontalCenter
                spacing: 10
                topPadding: 2
                Button {
                    text: qsTr("返回主页")
                    implicitWidth: 96
                    onClicked: page.backRequested()
                }
                Button {
                    text: qsTr("重连")
                    implicitWidth: 88
                    backgroundColor: Theme.currentTheme.colors.primaryColor
                    textColor: Theme.currentTheme.colors.textOnAccentColor
                    onClicked: page.reconnectRequested()
                }
            }
        }
    }

    Timer {
        id: idleTimer
        interval: 3000
        repeat: false
        running: page.chromeVisible && !page.screenshotMode && page.frameCount > 0
        onTriggered: {
            // 正在看详情或鼠标停在胶囊/左侧按钮上时不动，避免收走用户刚点开的东西。
            if (page.qualityOpen || capsule.expanded || capsule.mouseOver || railHover.hovered)
                return;
            page.chromeVisible = false;
        }
    }

    function wake() {
        page.chromeVisible = true;
        if (!page.screenshotMode)
            idleTimer.restart();
    }

    onQualityOpenChanged: {
        if (qualityOpen) {
            chromeVisible = true;
            idleTimer.stop();
        } else if (!screenshotMode) {
            idleTimer.restart();
        }
    }

    Component.onCompleted: {
        // 验收用：--stats-open 直接摊开详细指标，便于截图证明两种形态。
        if (typeof startupStatsOpen !== "undefined" && startupStatsOpen)
            capsule.expanded = true;
        if (!screenshotMode)
            idleTimer.start();
    }
}
