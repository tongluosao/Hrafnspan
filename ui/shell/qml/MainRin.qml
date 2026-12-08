// 控制端外壳：无边框窗口 + 自绘标题栏，三个页面 + 画质抽屉。
// 用 import ... as QW 绑定 Qt 的 Window：RinUI 也导出同名 Window，裸用会解析到后者（双标题栏、改 flags）。
import QtQuick
import QtQuick.Window as QW
import RinUI
// 组件放在 qml/components 子目录里，要显式导入本模块才能按类型名使用。
import Hrafnspan

QW.Window {
    id: root

    // 尺寸可由 --window-size 覆盖，便于同一尺寸下对比改前/改后。
    width: shellWindowWidth > 0 ? shellWindowWidth : 1280
    height: shellWindowHeight > 0 ? shellWindowHeight : 800
    minimumWidth: 960
    minimumHeight: 640
    visible: true
    title: qsTr("Hrafnspan")
    color: Theme.currentTheme.colors.backgroundColor
    flags: Qt.Window | Qt.FramelessWindowHint

    // 当前页面：home / session / settings / account；--page 只决定启动落点。
    property string page: {
        const p = (typeof startupPage === "string" && startupPage.length > 0) ? startupPage : "home";
        if (p === "session" || p === "quality")
            return "session";
        if (p === "settings")
            return "settings";
        if (p === "account")
            return "account";
        return "home";
    }

    // --page host 现在表示启动即打开本机被控弹窗。
    property bool hostOpen: (typeof startupPage === "string" && startupPage === "host")

    // 会话/设置里的修改存在外壳上，切页不丢，连接时再带下去。
    // connectionMode（pair / account）来自 ViewerBridge，切换即时生效。
    readonly property string connectionMode: viewer ? viewer.connectionMode : "pair"
    property string codec: (viewer && viewer.lastCodec.length > 0) ? viewer.lastCodec : "h264"
    property int targetFps: viewer ? viewer.lastFps : 60
    property int maxKbps: viewer ? viewer.lastMaxKbps : 8000
    property int fitMode: 0

    // --open-add：启动即打开「添加设备」（截图/验收用，见 main.cpp）。
    property bool addOpen: (typeof startupAddOpen === "boolean" && startupAddOpen)
    property bool toastVisible: false
    property string toastText: ""

    // 截图模式（main.cpp 里由 --screenshot 置位）：浮层不要自动淡出，否则抓到的图缺两块。
    readonly property bool shotMode: (typeof startupScreenshot === "boolean" && startupScreenshot)

    // 画质抽屉在启动时就要展开（--page quality 的截图用）。
    readonly property bool startQuality: (typeof startupPage === "string" && startupPage === "quality")

    readonly property bool sessionActive: page === "session"
    readonly property int titleBarHeight: root.sessionActive ? 0 : 48

    // 换页：淡入 + 10px 上推，OutCubic 220ms。
    readonly property int pageFadeDuration: 220
    readonly property int pageSlideOffset: 10

    function connectTo(address, pairCode) {
        if (!viewer || address.length === 0)
            return;
        root.page = "session";
        const quality = viewer.deviceQuality(address);
        root.targetFps = quality.fps;
        root.maxKbps = quality.kbps;
        viewer.start(address, root.codec, root.targetFps, root.maxKbps, pairCode ? pairCode : "");
    }

    // 连接码自带走哪连谁，不做地址兜底；账号设备只给 id，由服务端选路建信令会话。
    // 与 connectTo 分开：地址连接可带手动中继/连接码，账号连接必须服务端选路。
    function connectAccount(deviceId, name) {
        if (!viewer || !deviceId || deviceId.length === 0)
            return;
        root.page = "session";
        const quality = viewer.deviceQuality(deviceId);
        root.targetFps = quality.fps;
        root.maxKbps = quality.kbps;
        viewer.startAccountSession(deviceId, root.codec, root.targetFps, root.maxKbps);
    }

    function connectWithCode(code) {
        if (!viewer || code.length === 0)
            return;
        root.page = "session";
        viewer.connectWithLinkCode(code);
    }

    // --link-code 也走同一入口（先切页再连），onCompleted 时桥已就绪。
    Component.onCompleted: {
        if (typeof startupLinkCode === "string" && startupLinkCode.length > 0)
            root.connectWithCode(startupLinkCode);
    }

    // 切换编码 = 带新编码重连：控制端只在启动时读 --codec；会话页已冻结上一帧，不会黑屏。
    function switchCodec(c) {
        if (!c || c.length === 0 || c === root.codec)
            return;
        const live = viewer && (viewer.state === "connected" || viewer.state === "playing")
                     && viewer.lastAddress.length > 0 && root.page === "session";
        root.codec = c;
        if (viewer) viewer.setDefaultCodec(c);
        if (!live)
            return;
        if (viewer.lastAddress.indexOf("account:") === 0)
            viewer.startAccountSession(viewer.lastAddress.slice(8), c, root.targetFps, root.maxKbps);
        else
            viewer.start(viewer.lastAddress, c, root.targetFps, root.maxKbps, "");
    }

    function toggleFullScreen() {
        if (root.visibility === QW.Window.FullScreen)
            root.showNormal();
        else
            root.showFullScreen();
    }

    function showToast(text) {
        root.toastText = text;
        root.toastVisible = true;
        toastTimer.restart();
    }

    // ---- 自绘标题栏 ----
    Item {
        id: titleBar
        width: parent.width
        height: root.titleBarHeight
        visible: height > 0
        clip: true

        // 拖动区放在最下层，按钮声明在后，点击先被按钮吃掉。
        MouseArea {
            anchors.fill: parent
            onPressed: root.startSystemMove()
            onDoubleClicked: {
                if (root.visibility === 4)
                    root.showNormal();
                else
                    root.showMaximized();
            }
        }

        Row {
            anchors.left: parent.left
            anchors.leftMargin: 14
            anchors.verticalCenter: parent.verticalCenter
            spacing: 10

            Rectangle {
                anchors.verticalCenter: parent.verticalCenter
                width: 22
                height: 22
                radius: 6
                color: Theme.currentTheme.colors.primaryColor
                Icon {
                    anchors.centerIn: parent
                    size: 14
                    name: "ic_fluent_video_20_regular"
                    color: Theme.currentTheme.colors.textOnAccentColor
                }
            }

            Column {
                anchors.verticalCenter: parent.verticalCenter
                spacing: 0
                Text {
                    text: qsTr("Hrafnspan")
                    typography: Typography.BodyStrong
                    color: Theme.currentTheme.colors.textColor
                    wrapMode: Text.NoWrap
                }
                Text {
                    visible: root.page !== "home"
                    text: root.page === "session"
                          ? (viewer && viewer.lastAddress.indexOf("account:") === 0
                             ? qsTr("账号设备")
                             : ((viewer && viewer.lastAddress.length > 0) ? viewer.lastAddress : qsTr("会话")))
                          : (root.page === "account" ? qsTr("账号") : qsTr("设置"))
                    typography: Typography.Caption
                    color: Theme.currentTheme.colors.textTertialyColor
                    wrapMode: Text.NoWrap
                }
            }
        }

        Row {
            anchors.right: windowButtons.left
            anchors.rightMargin: 12
            anchors.verticalCenter: parent.verticalCenter
            spacing: 8
            visible: root.page === "home"

            Button {
                anchors.verticalCenter: parent.verticalCenter
                // 「本机被控」与「添加设备」成对：前者打开弹窗，不是页面。
                text: host && host.state === "connecting" ? qsTr("正在连接")
                      : host && host.state === "streaming" ? qsTr("连接中 · 串流")
                      : qsTr("本机被控")
                icon.name: "ic_fluent_phone_desktop_20_regular"
                implicitWidth: 118
                onClicked: root.hostOpen = true
            }
            // 账号：跨网时无需连接码，与「添加设备」并列。
            Button {
                anchors.verticalCenter: parent.verticalCenter
                visible: root.connectionMode !== "account"
                text: qsTr("账号")
                icon.name: "ic_fluent_person_20_regular"
                implicitWidth: 96
                onClicked: root.page = "account"
            }
            Button {
                anchors.verticalCenter: parent.verticalCenter
                text: qsTr("设置")
                icon.name: "ic_fluent_settings_20_regular"
                implicitWidth: 96
                onClicked: root.page = "settings"
            }
        }

        Row {
            id: windowButtons
            anchors.right: parent.right
            anchors.top: parent.top
            UiWindowButton {
                mode: 1
                targetWindow: root
            }
            UiWindowButton {
                mode: 0
                targetWindow: root
            }
            UiWindowButton {
                mode: 2
                targetWindow: root
            }
        }

        Rectangle {
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.bottom: parent.bottom
            height: 1
            color: Theme.currentTheme.colors.cardBorderColor
        }
    }

    // ---- 页面 ----

    // 首屏只实例化当前页，其余页首次进入才建；五页全建会把解析/实例化同步开销压在首帧前。
    // HRAFNSPAN_LAZY_PAGES=0 可退回五页全建，用于改前/改后对比与现场退避。
    readonly property bool lazyPages: (typeof startupLazyPages === "boolean") ? startupLazyPages : true


    // 每页「已建过」标记只置真不回退，否则切页会反复销毁重建（含视频项）。
    property bool homeBuilt: !lazyPages
    property bool sessionBuilt: !lazyPages
    property bool hostBuilt: !lazyPages
    property bool accountBuilt: !lazyPages
    property bool settingsBuilt: !lazyPages

    property bool addBuilt: false

    Loader {
        id: homeLoader
        anchors.fill: parent
        visible: root.page === "home"
        // 进场淡入 + 10px 上推；页面互斥，退场直接隐藏。
        opacity: root.page === "home" ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: root.pageFadeDuration; easing.type: Easing.OutCubic } }
        transform: Translate {
            y: root.page === "home" ? 0 : root.pageSlideOffset
            Behavior on y { NumberAnimation { duration: root.pageFadeDuration; easing.type: Easing.OutCubic } }
        }
        asynchronous: false
        active: root.page === "home" || root.homeBuilt
        onLoaded: root.homeBuilt = true
        sourceComponent: Component {
            HomePage {
                anchors.fill: parent
                anchors.topMargin: root.titleBarHeight
                visible: root.page === "home"
                connectionMode: root.connectionMode
                onConnectRequested: function (address, name) { root.connectTo(address, "") }
                onAccountConnectRequested: function (deviceId, name) { root.connectAccount(deviceId, name) }
                onForgetRequested: function (address) { if (viewer) viewer.forgetDevice(address); }
                onConnectCodeRequested: function (code) { root.connectWithCode(code) }
                onAddDeviceRequested: root.addOpen = true
                onAccountRequested: root.page = "account"
            }
        }
    }

    Loader {
        id: sessionLoader
        anchors.fill: parent
        visible: root.sessionActive
        // 会话页只淡入不上推：画面跟着位移会像在抖动。
        opacity: root.sessionActive ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: 160; easing.type: Easing.OutCubic } }
        asynchronous: false
        active: root.sessionActive || root.sessionBuilt
        onLoaded: root.sessionBuilt = true
        sourceComponent: Component {
            SessionPage {
                id: sessionPage
                anchors.fill: parent
                visible: root.sessionActive
                fitMode: root.fitMode
                targetFps: root.targetFps
                // 截图模式常显浮层，否则 3 秒无操作会淡出，图里就没了。
                screenshotMode: root.shotMode
                qualityOpen: root.startQuality && root.sessionActive
                onDisconnectRequested: {
                    if (viewer)
                        viewer.stop();
                    root.page = "home";
                }
                onBackRequested: {
                    if (viewer)
                        viewer.stop();
                    root.page = "home";
                }
                onReconnectRequested: {
                    if (!viewer)
                        return;
                    if (viewer.lastAddress.indexOf("account:") === 0)
                        root.connectAccount(viewer.lastAddress.slice(8), "");
                    else
                        root.connectTo(viewer.lastAddress, "");
                }
                onCodecChosen: function (c) { root.switchCodec(c) }
                onFpsChosen: function (f) { root.targetFps = f }
                onBitrateChosen: function (k) { root.maxKbps = k }
                onFitModeChosen: function (m) { root.fitMode = m }
                onFullscreenToggleRequested: root.toggleFullScreen()
            }
        }
    }

    Loader {
        id: accountLoader
        anchors.fill: parent
        visible: root.page === "account"
        opacity: root.page === "account" ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: root.pageFadeDuration; easing.type: Easing.OutCubic } }
        transform: Translate {
            y: root.page === "account" ? 0 : root.pageSlideOffset
            Behavior on y { NumberAnimation { duration: root.pageFadeDuration; easing.type: Easing.OutCubic } }
        }
        asynchronous: false
        active: root.page === "account" || root.accountBuilt
        onLoaded: root.accountBuilt = true
        sourceComponent: Component {
            AccountPage {
                anchors.fill: parent
                anchors.topMargin: root.titleBarHeight
                visible: root.page === "account"
                onBackRequested: root.page = "home"
                // 点设备即连接：与首页点卡片走同一个 connectTo。
                onConnectRequested: function (address) { root.connectTo(address, "") }
            }
        }
    }

    Loader {
        id: settingsLoader
        anchors.fill: parent
        visible: root.page === "settings"
        opacity: root.page === "settings" ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: root.pageFadeDuration; easing.type: Easing.OutCubic } }
        transform: Translate {
            y: root.page === "settings" ? 0 : root.pageSlideOffset
            Behavior on y { NumberAnimation { duration: root.pageFadeDuration; easing.type: Easing.OutCubic } }
        }
        asynchronous: false
        active: root.page === "settings" || root.settingsBuilt
        onLoaded: root.settingsBuilt = true
        sourceComponent: Component {
            SettingsPage {
                anchors.fill: parent
                anchors.topMargin: root.titleBarHeight
                visible: root.page === "settings"
                codec: root.codec
                targetFps: root.targetFps
                maxKbps: root.maxKbps
                fitMode: root.fitMode
                connectionMode: root.connectionMode
                onBackRequested: root.page = "home"
                onConnectionModeChosen: function (mode) {
                    if (!viewer)
                        return;
                    // 会话进行中桥会拒绝切换（按钮同时禁用），这里再兜一句提示。
                    if (!viewer.setConnectionMode(mode)) {
                        root.showToast(qsTr("会话进行中不能切换连接模式：先断开当前会话"));
                        return;
                    }
                    root.showToast(mode === "account"
                                   ? qsTr("已切到账号模式：登录后选设备")
                                   : qsTr("已切到配对模式：用地址或连接码"));
                }
                onCodecChosen: function (c) {
                    root.codec = c;
                    if (viewer) viewer.setDefaultCodec(c);
                }
                onFpsChosen: function (f) {
                    root.targetFps = f;
                    if (viewer) viewer.setDefaultQuality(f, root.maxKbps);
                }
                onBitrateChosen: function (k) {
                    root.maxKbps = k;
                    if (viewer) viewer.setDefaultQuality(root.targetFps, k);
                }
                onFitModeChosen: function (m) { root.fitMode = m }
            }
        }
    }

    Loader {
        id: addLoader
        anchors.fill: parent
        // 模态层 z 写死压在页面与标题栏之上，不依赖声明顺序。
        z: 140
        visible: root.addOpen
        // 关闭时连命中测试一起关：Loader.visible 只影响绘制，事件仍会落到子项。
        enabled: root.addOpen
        asynchronous: false
        active: root.addOpen || root.addBuilt
        onLoaded: root.addBuilt = true
        sourceComponent: Component {
            Rectangle {
                anchors.fill: parent
                // 模态必须不透明并接住所有输入，好看是第二位。
                color: UiTokens.bg
                visible: root.addOpen
                focus: root.addOpen

                // 拦截所有鼠标键：只接受左键时右键/中键会下沉到下面的卡片。
                MouseArea {
                    anchors.fill: parent
                    acceptedButtons: Qt.AllButtons
                    hoverEnabled: true
                    preventStealing: true
                    onClicked: root.addOpen = false
                }

                Keys.onEscapePressed: root.addOpen = false

                Rectangle {
                    id: addCard
                    property bool useAddress: false
                    anchors.centerIn: parent
                    width: 440
                    // 弹出淡入 + 0.97→1 放大，180ms。
                    opacity: root.addOpen ? 1 : 0
                    scale: root.addOpen ? 1 : 0.97
                    Behavior on opacity { NumberAnimation { duration: 160; easing.type: Easing.OutCubic } }
                    Behavior on scale { NumberAnimation { duration: 180; easing.type: Easing.OutCubic } }
                    height: addCol.implicitHeight + 40
                    radius: UiTokens.radiusCard
                    // 实底：surface* 只有 3%~7% 的白，铺在页面上会透出下面的字。
                    color: UiTokens.surface
                    border.width: 1
                    border.color: UiTokens.borderStrong

                    MouseArea {
                        anchors.fill: parent
                        acceptedButtons: Qt.AllButtons
                        preventStealing: true
                    }

                    Column {
                        id: addCol
                        anchors.left: parent.left
                        anchors.right: parent.right
                        anchors.top: parent.top
                        anchors.margins: 20
                        spacing: 12

                        Text {
                            text: qsTr("手动连接")
                            typography: Typography.Subtitle
                            color: Theme.currentTheme.colors.textColor
                            wrapMode: Text.NoWrap
                        }
                        TextField {
                            id: invitationField
                            width: parent.width
                            visible: !addCard.useAddress
                            placeholderText: qsTr("输入或粘贴连接码")
                            onAccepted: if (connectButton.enabled) connectButton.clicked()
                        }
                        Button {
                            text: addCard.useAddress ? qsTr("改用连接码") : qsTr("按地址连接")
                            flat: true
                            onClicked: {
                                addCard.useAddress = !addCard.useAddress;
                                if (addCard.useAddress) addressField.forceActiveFocus();
                                else invitationField.forceActiveFocus();
                            }
                        }

                        Text {
                            visible: addCard.useAddress
                            text: qsTr("地址")
                            typography: Typography.Body
                            color: Theme.currentTheme.colors.textSecondaryColor
                        }
                        TextField {
                            id: addressField
                            visible: addCard.useAddress
                            width: parent.width
                            placeholderText: qsTr("例如：192.168.1.20:9700")
                            text: (viewer && viewer.lastAddress.length > 0) ? viewer.lastAddress : ""
                            onAccepted: if (connectButton.enabled) connectButton.clicked()
                        }

                        Text {
                            visible: addCard.useAddress
                            text: qsTr("配对码（首次连接）")
                            typography: Typography.Body
                            color: Theme.currentTheme.colors.textSecondaryColor
                        }
                        TextField {
                            id: codeField
                            visible: addCard.useAddress
                            width: parent.width
                            placeholderText: qsTr("8 位数字")
                            maximumLength: 8
                            inputMethodHints: Qt.ImhDigitsOnly
                            onAccepted: if (connectButton.enabled) connectButton.clicked()
                        }

                        onVisibleChanged: {
                            if (visible) invitationField.forceActiveFocus();
                            else {
                                addCard.useAddress = false;
                                invitationField.clear();
                                codeField.clear();
                            }
                        }

                        Row {
                            anchors.right: parent.right
                            spacing: 8
                            topPadding: 4

                            Button {
                                text: qsTr("取消")
                                implicitWidth: 80
                                onClicked: root.addOpen = false
                            }
                            Button {
                                id: connectButton
                                text: qsTr("连接")
                                implicitWidth: 88
                                enabled: (addCard.useAddress ? addressField.text : invitationField.text).trim().length > 0
                                backgroundColor: enabled ? Theme.currentTheme.colors.primaryColor
                                                         : Theme.currentTheme.colors.controlColor
                                textColor: enabled ? Theme.currentTheme.colors.textOnAccentColor
                                                   : Theme.currentTheme.colors.textDisabledColor
                                onClicked: {
                                    if (!addCard.useAddress) {
                                        const invitation = invitationField.text.trim();
                                        root.addOpen = false;
                                        root.connectWithCode(invitation);
                                        return;
                                    }
                                    const addr = addressField.text.trim();
                                    const code = codeField.text.trim();
                                    root.addOpen = false;
                                    root.connectTo(addr, code);
                                }
                            }
                        }
                    }
                }
            }
        }
    }


    // 本机被控弹窗惰性创建，z 比添加设备浮层再高一层。
    Loader {
        id: hostLoader
        anchors.fill: parent
        z: 150
        visible: root.hostOpen
        enabled: root.hostOpen
        asynchronous: false
        active: root.hostOpen || root.hostBuilt
        onLoaded: root.hostBuilt = true
        sourceComponent: Component {
            HostCodeDialog {
                open: root.hostOpen
                onCloseRequested: root.hostOpen = false
            }
        }
    }

    OfflineReturnDialog {}
    WindowsSessionDialog {}

    // ---- 提示条：连接失败、扫描结果这类一句话提示 ----
    Rectangle {
        anchors.horizontalCenter: parent.horizontalCenter
        anchors.bottom: parent.bottom
        anchors.bottomMargin: 24
        width: toastText.implicitWidth + 32
        height: 36
        radius: 8
        color: "#f21a1a1e"
        border.width: 1
        border.color: "#33ffffff"
        visible: root.toastVisible
        opacity: root.toastVisible ? 1 : 0
        Behavior on opacity { NumberAnimation { duration: 180 } }

        Text {
            id: toastText
            anchors.centerIn: parent
            text: root.toastText
            typography: Typography.Caption
            color: Theme.currentTheme.colors.textColor
            wrapMode: Text.NoWrap
        }
    }

    Timer {
        id: toastTimer
        interval: 2600
        onTriggered: root.toastVisible = false
    }

    Connections {
        target: account
        ignoreUnknownSignals: true
        // 账号桥发起的连接也走 connectAccount，不落到按地址的 connectTo。
        function onAccountConnectRequested(deviceId, name) {
            root.connectAccount(deviceId, name);
        }
    }

    Connections {
        target: viewer
        ignoreUnknownSignals: true
        function onStateChanged() {
            if (!viewer)
                return;
            if (viewer.state === "connected" && root.page === "home")
                root.page = "session";
        }
        function onFailed(message) {
            root.showToast(message);
        }
        function onScanFinished(found) {
            root.showToast(found > 0 ? qsTr("发现 ") + found + qsTr(" 台设备") : qsTr("没有发现设备"));
        }
    }

    // ---- 无边框窗口的拉伸热区 ----
    // 弹窗打开时不接拉伸，否则遮罩边缘按下会把窗口拉大。
    MouseArea {
        width: 6
        height: parent.height
        anchors.left: parent.left
        enabled: !root.addOpen && !root.hostOpen
        cursorShape: Qt.SizeHorCursor
        onPressed: root.startSystemResize(Qt.LeftEdge)
    }
    MouseArea {
        width: 6
        height: parent.height
        anchors.right: parent.right
        enabled: !root.addOpen && !root.hostOpen
        cursorShape: Qt.SizeHorCursor
        onPressed: root.startSystemResize(Qt.RightEdge)
    }
    MouseArea {
        height: 6
        width: parent.width
        anchors.bottom: parent.bottom
        enabled: !root.addOpen && !root.hostOpen
        cursorShape: Qt.SizeVerCursor
        onPressed: root.startSystemResize(Qt.BottomEdge)
    }
}
