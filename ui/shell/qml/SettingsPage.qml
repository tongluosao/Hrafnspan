// 设置页：左侧分区导航 + 右侧分组表单，导航常驻并随滚动高亮。
// 版心固定（导航 200 + 间距 36 + 内容 860）整体居中。
import QtQuick
import QtQuick.Dialogs
import QtQuick.Dialogs as NativeDialogs
import RinUI
// 设置行/分组组件在 qml/components 子目录，需显式导入本模块才能按类型名使用。
import Hrafnspan

Item {
    id: page
    onVisibleChanged: if (visible && host) host.refreshServiceState()
    property bool authorizedControllersOpen: false
    property var authorizedControllers: []

    NativeDialogs.MessageDialog {
        id: forgetControllerDialog
        property string controllerId
        title: qsTr("删除控制端授权？")
        text: qsTr("该控制端下次连接时需要重新配对。")
        buttons: NativeDialogs.MessageDialog.Ok | NativeDialogs.MessageDialog.Cancel
        onAccepted: {
            if (host && host.forgetController(controllerId))
                page.authorizedControllers = host.authorizedControllers();
        }
    }
    property bool advancedConnectionOpen: false
    property string codec: "h264"
    property int targetFps: 60
    property int maxKbps: 8000
    property int fitMode: 0
    // 当前连接模式（pair / account），由 MainRin 绑定；落盘在 ViewerBridge::setConnectionMode。
    property string connectionMode: "pair"

    signal backRequested()
    signal connectionModeChosen(string mode)
    signal codecChosen(string codec)
    signal fpsChosen(int fps)
    signal bitrateChosen(int kbps)
    signal fitModeChosen(int mode)
    // 「被控」分组的「打开」按钮：本页不持有弹窗，交给 MainRin 打开。
    signal hostOpenRequested()

    // 静音前的音量：取消静音回到原来的电平，不粗暴拉满。
    property int lastAudibleVolume: 100

    // 「清空设备清单」两段式确认：4 秒不动自动退回，不做系统对话框。
    property bool clearArmed: false

    // 正在改 NAT 类型的条目 index（-1 = 没打开）；改类型不重排列表，index 始终指向同一条。
    property int natEditIndex: -1

    function openNatEditor(i) {
        if (i >= 0)
            natEditIndex = i;
    }

    function closeNatEditor() { natEditIndex = -1; }

    // 落盘并关弹层：setPunchExtraNat 只换该条的 # 后缀，列表随后自动刷新。
    function applyNatEdit(natType) {
        if (natEditIndex < 0 || !relaySettings)
            return;
        if (relaySettings.setPunchExtraNat(natEditIndex, natType))
            closeNatEditor();
    }

    readonly property var fpsTable: [15, 24, 30, 45, 60, 120]

    // 界面只出现 H.264/AVC、H.265/HEVC；下发给控制端的仍是协议值。
    readonly property var codecValues: ["h264", "hevc"]

    // 码率滑块用对数刻度：位置 = ln(Mbps)。
    // 这里把位置还原成显示文本与下发用的 kbps（0.5 Mbps = 500 kbps）。
    function mbpsText(mbps) {
        if (mbps >= 10)
            return mbps.toFixed(1) + qsTr(" Mbps");
        return mbps.toFixed(2) + qsTr(" Mbps");
    }

    function mbpsToKbps(mbps) {
        return Math.max(500, Math.min(100000, Math.round(mbps * 1000 / 100) * 100));
    }

    // 进设置页异步探一次出口地址，失败只写 lastError，不影响连接参数。
    Component.onCompleted: {
        if (relaySettings && relaySettings.stunPrimary.length > 0)
            relaySettings.probeStun();
        // --settings-section 指定截图落点；键名用 ASCII，标题会翻译。
        if (typeof startupSettingsSection === "string" && startupSettingsSection.length > 0) {
            var keys = ["connect", "visual", "host", "files", "privacy", "about"];
            var index = keys.indexOf(startupSettingsSection);
            if (index >= 0) {
                // 等一帧再滚：此时各组的 y 才算完，立刻滚会滚到 0。
                Qt.callLater(function () { page.scrollToSection(index); });
            }
        }
    }

    readonly property int navWidth: 200
    readonly property int navGap: 36
    readonly property int contentMaxWidth: 860
    readonly property int layoutWidth: navWidth + navGap + contentMaxWidth
    readonly property int hMargin: 32
    // 内容列上下各留 24，与组间距同档，首末组不贴边。
    readonly property int contentPad: UiTokens.space24

    // 强调色统一取 UiTokens.accent（已处理主题强调色全透明）。
    readonly property color accentFill: UiTokens.accent

    // 分区表导航项与滚动定位共用一份，避免「导航 5 项、内容 6 组」漂移。
    readonly property var sections: [
        { title: qsTr("连接") },
        { title: qsTr("画面") },
        { title: qsTr("被控") },
        { title: qsTr("文件") },
        { title: qsTr("隐私") },
        { title: qsTr("关于") }
    ]
    property int currentSection: 0

    function toLocalPath(u) {
        var s = u.toString();
        if (s.indexOf("file:///") === 0)
            s = s.substring(8);
        return decodeURIComponent(s).replace(/\//g, "\\");
    }

    // 各分组的纵坐标 = 列内 y + contentPad，导航与滚动高亮共用。
    function sectionAnchors() {
        var pad = page.contentPad;
        return [groupConnection.y + pad, groupVisual.y + pad, groupHost.y + pad,
                groupFiles.y + pad, groupPrivacy.y + pad, groupAbout.y + pad];
    }

    // 导航跳转用 260ms 缓动而不是 Behavior：Behavior 在用户拖动时也生效，会慢半拍。
    NumberAnimation {
        id: jumpAnim
        target: flick
        property: "contentY"
        duration: 260
        easing.type: Easing.OutCubic
    }

    function scrollToSection(index) {
        var ys = page.sectionAnchors();
        if (index < 0 || index >= ys.length)
            return;
        var maxY = Math.max(0, flick.contentHeight - flick.height);
        var targetY = Math.min(Math.max(0, ys[index] - 8), maxY);
        page.currentSection = index;
        if (Math.abs(flick.contentY - targetY) < 1)
            return;
        jumpAnim.stop();
        jumpAnim.from = flick.contentY;
        jumpAnim.to = targetY;
        jumpAnim.start();
    }

    // 以视口上方 60px 为探针反推当前分区，滚动时高亮对应导航项。
    function syncSection() {
        var ys = page.sectionAnchors();
        var probe = flick.contentY + 60;
        var idx = 0;
        for (var i = 0; i < ys.length; ++i) {
            if (ys[i] <= probe)
                idx = i;
        }
        page.currentSection = idx;
    }

    // ---- 组内小节标题（中继 / STUN / 高级选项）----
    // 上留白 → 标题 + 说明 → 分界线；字号比组标题降一档。
    component SubHeader: Item {
        id: sub
        property string title: ""
        property string note: ""

        width: parent ? parent.width : 0
        // 位置器按 height 排版，显式绑一次 implicitHeight 更稳。
        height: implicitHeight
        implicitHeight: UiTokens.space16 + head.implicitHeight + UiTokens.space10 + 1

        Column {
            id: head
            x: UiTokens.space16
            y: UiTokens.space16
            width: parent.width - UiTokens.space16 * 2
            spacing: UiTokens.space2

            Text {
                width: parent.width
                text: sub.title
                font.pixelSize: UiTokens.fontBody
                font.weight: UiTokens.weightStrong
                lineHeight: UiTokens.lineBody
                color: UiTokens.textPrimary
                wrapMode: Text.NoWrap
            }

            Text {
                width: parent.width
                visible: sub.note.length > 0
                text: sub.note
                typography: Typography.Caption
                font.pixelSize: UiTokens.fontCaption
                lineHeight: UiTokens.lineCaption
                color: UiTokens.textMuted
                wrapMode: Text.WordWrap
            }
        }

        Rectangle {
            x: UiTokens.space16
            y: head.y + head.implicitHeight + UiTokens.space10
            width: Math.max(0, sub.width - UiTokens.space16 * 2)
            height: 1
            color: UiTokens.divider
        }
    }

    // ---- 顶部：返回（只留图标）+ 标题 + 一句生效说明 ----
    Item {
        id: header
        width: parent.width
        height: 88

        Row {
            // 与版心左边缘对齐：标题与左侧导航在同一列。
            // 用 x 绑定而非 anchors.left: body.left——后者在 body 由 anchors 定位时会拿到 0。
            x: body.x
            anchors.verticalCenter: parent.verticalCenter
            spacing: 14

            Button {
                anchors.verticalCenter: parent.verticalCenter
                text: ""
                implicitWidth: 36
                implicitHeight: 36
                icon.name: "ic_fluent_chevron_left_20_regular"
                onClicked: page.backRequested()
            }

            Text {
                anchors.verticalCenter: parent.verticalCenter
                text: qsTr("设置")
                typography: Typography.Title
                color: UiTokens.textPrimary
                wrapMode: Text.NoWrap
            }
        }
    }

    Item {
        id: body
        anchors.top: header.bottom
        anchors.bottom: parent.bottom
        width: Math.min(parent.width - 2 * page.hMargin, page.layoutWidth)
        x: Math.max(page.hMargin, (parent.width - width) / 2)

        // ---- 左侧分区导航 ----
        Column {
            id: navCol
            anchors.top: parent.top
            anchors.topMargin: 2
            width: page.navWidth
            spacing: 2

            Repeater {
                model: page.sections

                UiNavItem {
                    width: page.navWidth
                    text: modelData.title
                    selected: page.currentSection === index
                    onClicked: page.scrollToSection(index)
                }
            }
        }

        // ---- 右侧内容 ----
        Flickable {
            id: flick
            anchors.left: navCol.right
            anchors.leftMargin: page.navGap
            anchors.right: parent.right
            anchors.top: parent.top
            anchors.bottom: parent.bottom
            contentWidth: width
            // 内容高度 = 列真实 implicitHeight + 上下各 24 留白。
            contentHeight: Math.max(flick.height,
                                    col.implicitHeight + page.contentPad * 2)
            clip: true
            boundsBehavior: Flickable.StopAtBounds
            onContentYChanged: page.syncSection()

            // 细滚动条与首页共用实现：位置按已滚/可滚比例算，到底时贴住视口底边。
            UiScrollThumb {
                flickable: flick
            }

            Column {
                id: col
                // 右留 16 给滚动条，避免压在卡片圆角描边上。
                width: Math.min(page.contentMaxWidth, flick.width - UiTokens.space16)
                // 顶部留白写进列的 y，sectionAnchors() 才能把它算进滚动目标。
                y: page.contentPad
                spacing: UiTokens.space24

                // ===== 连接 =====
                UiSettingGroup {
                    id: groupConnection
                    width: parent.width
                    title: qsTr("连接")

                    UiSettingRow {
                        title: qsTr("连接模式")
                        // 会话中禁用并说明原因：只灰掉不解释，用户会以为坏了。
                        description: viewer && viewer.connectionModeLocked
                                     ? qsTr("会话中不能切换")
                                     : ""

                        // 二选一做下拉而非两个按钮：深色主题下按钮选中态只差几个灰阶。
                        ComboBox {
                            id: modeBox
                            width: 150
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            model: [qsTr("配对模式"), qsTr("账号模式")]
                            currentIndex: page.connectionMode === "account" ? 1 : 0
                            enabled: viewer ? !viewer.connectionModeLocked : true
                            onActivated: function (index) {
                                page.connectionModeChosen(index === 1 ? "account" : "pair")
                            }
                        }
                    }

                    UiSettingRow {
                        title: qsTr("上次连接的地址")
                        divider: false

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: (viewer && viewer.lastAddress.length > 0) ? viewer.lastAddress : qsTr("（无）")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                    }

                    UiSettingRow {
                        title: qsTr("设备地址服务")
                        description: presenceField.invalid
                                     ? qsTr("请输入有效的 HTTPS 或 HTTP 地址")
                                     : qsTr("换网络后查找已配对设备，留空关闭")

                        TextField {
                            id: presenceField
                            property bool invalid: false
                            width: 260
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            placeholderText: "https://"
                            text: viewer ? viewer.presenceServiceUrl : ""
                            onTextEdited: invalid = false
                            onEditingFinished: {
                                if (viewer)
                                    invalid = !viewer.setPresenceServiceUrl(text)
                            }
                        }
                    }

                    // ---- 中继 ----
                    // 房间名由中继地址派生（RelayBridge::deriveRoom），不让手填，避免两端抄错。
                    SubHeader {
                        title: qsTr("中继")
                    }

                    UiSettingRow {
                        title: qsTr("中继地址")
                        description: qsTr("留空使用账号配置")
                        divider: false

                        TextField {
                            id: relayAddrField
                            width: 260
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            placeholderText: qsTr("host:port")
                            text: relaySettings ? relaySettings.relayAddr : ""
                            onEditingFinished: if (relaySettings) relaySettings.relayAddr = text
                        }
                    }

                    // ---- STUN ----
                    SubHeader {
                        title: qsTr("STUN 服务器")
                    }

                    UiSettingRow {
                        title: qsTr("主服务器")

                        TextField {
                            id: stunField
                            width: 260
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            placeholderText: qsTr("域名或 IP")
                            text: relaySettings ? relaySettings.stunPrimary : ""
                            onEditingFinished: {
                                if (relaySettings) {
                                    relaySettings.stunPrimary = text;
                                    // 改 STUN 就重探：出口地址由「问谁」决定。
                                    relaySettings.probeStun();
                                }
                            }
                        }
                    }

                    UiSettingRow {
                        title: qsTr("备用服务器（可选）")

                        TextField {
                            id: stunAltField
                            width: 260
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            placeholderText: qsTr("域名或 IP")
                            text: relaySettings ? relaySettings.stunAlt : ""
                            onEditingFinished: if (relaySettings) relaySettings.stunAlt = text
                        }
                    }

                    // 只改变打洞走哪块网卡；写穿 QSettings，下次拉起控制端时现读，无保存按钮。
                    UiSettingRow {
                        title: qsTr("仅使用物理网络设备")
                        description: qsTr("通过 Wi-Fi 或网线尝试直连，绕过代理虚拟网卡")

                        Switch {
                            anchors.verticalCenter: parent.verticalCenter
                            checked: relaySettings ? relaySettings.physicalOnly : false
                            primaryColor: page.accentFill
                            // 与「自动扫描局域网」一致：不显示 RinUI 自带的英文 On/Off。
                            checkedText: ""
                            uncheckedText: ""
                            onToggled: if (relaySettings) relaySettings.physicalOnly = checked
                        }
                    }

                    // 出口地址自动探测：进页面 / 改 STUN 触发，无按钮；它不改变连接参数。
                    UiSettingRow {
                        title: qsTr("出口地址")
                        divider: false

                        // 结果按等宽字体显示：ip:端口 用比例字体时冒号两侧忽宽忽窄。
                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: {
                                if (relaySettings && relaySettings.probing)
                                    return qsTr("检测中…");
                                if (!relaySettings || relaySettings.probeAddr.length === 0)
                                    return qsTr("（未检测）");
                                var at = relaySettings.probeAt;
                                var when = at > 0 ? Qt.formatDateTime(new Date(at), "MM-dd HH:mm") : "";
                                return when.length > 0
                                    ? relaySettings.probeAddr + " · " + when
                                    : relaySettings.probeAddr;
                            }
                            typography: Typography.Caption
                            font.family: UiTokens.monoFamily
                            font.pixelSize: UiTokens.fontMonoSmall
                            color: UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                    }

                    // 额外出口 IP 收在「高级」下；端口由程序补齐，用户只填 IP。
                    UiSettingRow {
                        title: qsTr("高级设置")
                        divider: page.advancedConnectionOpen
                        Button {
                            text: page.advancedConnectionOpen ? qsTr("收起") : qsTr("展开")
                            onClicked: page.advancedConnectionOpen = !page.advancedConnectionOpen
                        }
                    }

                    Column {
                        width: parent.width
                        visible: page.advancedConnectionOpen

                    UiSettingRow {
                        title: qsTr("强制公网打洞")
                        description: qsTr("调试用，下次连接生效")
                        Switch {
                            anchors.verticalCenter: parent.verticalCenter
                            primaryColor: page.accentFill
                            checkedText: ""
                            uncheckedText: ""
                            checked: relaySettings ? relaySettings.punchOnly : false
                            onToggled: if (relaySettings) relaySettings.punchOnly = checked
                        }
                    }

                    Repeater {
                        // QML 不直接读 QStringList（Qt 6.8 会 RangeError），这里按换行切字符串。
                        model: relaySettings
                               ? relaySettings.punchExtraText.split("\n").filter(function (line) {
                                     return line.length > 0;
                                 })
                               : []

                        delegate: Item {
                            id: punchRowItem
                            width: parent ? parent.width : 0
                            height: punchRow.implicitHeight

                            // 整行点击区垫在条目行下面，两个按钮在更上层先吃掉点击。
                            MouseArea {
                                anchors.fill: parent
                                acceptedButtons: Qt.LeftButton
                                onClicked: page.openNatEditor(index)
                            }

                            UiSettingRow {
                                id: punchRow
                                width: parent.width
                                // 条目存的是「ip#natN」：展示层换成可读文案，不把 # 后缀摊给用户。
                                title: relaySettings ? relaySettings.punchExtraLabelAt(index) : modelData

                                Button {
                                    anchors.verticalCenter: parent.verticalCenter
                                    text: qsTr("改类型")
                                    implicitWidth: 76
                                    flat: true
                                    onClicked: page.openNatEditor(index)
                                }

                                Button {
                                    anchors.verticalCenter: parent.verticalCenter
                                    text: qsTr("删除")
                                    implicitWidth: 64
                                    onClicked: if (relaySettings) relaySettings.removePunchExtra(index)
                                }
                            }
                        }
                    }

                    UiSettingRow {
                        title: qsTr("本机其他公网 IP")
                        description: qsTr("已填 %1/6 条").arg(relaySettings ? relaySettings.punchExtraCount : 0)
                        divider: false

                        TextField {
                            id: punchField
                            width: 200
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            placeholderText: qsTr("公网 IP（不带端口）")
                            onAccepted: {
                                if (relaySettings && relaySettings.addPunchExtra(text, punchNat.currentIndex))
                                    text = "";
                            }
                        }

                        // NAT 类型顺序与协议约定一一对应（currentIndex 就是 natType 0..5）。
                        // NAT4 端口随目的变，只公布预测端口。
                        ComboBox {
                            id: punchNat
                            width: 132
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            model: [qsTr("自动"), qsTr("NAT1 全锥"), qsTr("NAT2 地址限制锥"),
                                    qsTr("NAT3 端口限制锥"), qsTr("NAT4 对称型"), qsTr("端口保持")]
                            currentIndex: 0
                        }

                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: qsTr("添加")
                            implicitWidth: 64
                            onClicked: {
                                if (relaySettings && relaySettings.addPunchExtra(punchField.text, punchNat.currentIndex))
                                    punchField.text = "";
                            }
                        }
                    }

                    // 校验/探测失败原因只在出错时占一行，颜色用 token 的危险色。
                    Item {
                        width: parent.width
                        visible: relaySettings ? relaySettings.lastError.length > 0 : false
                        height: visible ? noteText.implicitHeight + UiTokens.space16 : 0

                        Text {
                            id: noteText
                            x: UiTokens.space16
                            width: parent.width - UiTokens.space16 * 2
                            text: relaySettings ? relaySettings.lastError : ""
                            typography: Typography.Caption
                            font.pixelSize: UiTokens.fontCaption
                            lineHeight: UiTokens.lineCaption
                            color: UiTokens.danger
                            wrapMode: Text.WordWrap
                        }
                    }
                    }
                }

                // ===== 画面 =====
                UiSettingGroup {
                    id: groupVisual
                    width: parent.width
                    title: qsTr("画面")

                    // 编码名只写一套（H.264/AVC、H.265/HEVC）；只列当前协议已接入的编码。
                    UiSettingRow {
                        title: qsTr("编码")

                        ComboBox {
                            width: 160
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            model: [qsTr("H.264/AVC"), qsTr("H.265/HEVC")]
                            currentIndex: Math.max(0, page.codecValues.indexOf(page.codec))
                            onActivated: function (index) { page.codecChosen(page.codecValues[index]); }
                        }
                    }

                    // 帧率线性、码率对数（0.5–100 Mbps）；码率用滑块，实时读数比档位更直观。
                    UiSettingRow {
                        title: qsTr("帧率")

                        Slider {
                            id: fpsSlider
                            width: 190
                            anchors.verticalCenter: parent.verticalCenter
                            from: 15
                            to: 120
                            stepSize: 5
                            live: true
                            value: page.targetFps
                        }
                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            width: 62
                            text: Math.round(fpsSlider.value) + " fps"
                            typography: Typography.Caption
                            font.pixelSize: UiTokens.fontCaption
                            color: UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: qsTr("应用")
                            implicitWidth: 64
                            onClicked: page.fpsChosen(Math.round(fpsSlider.value))
                        }
                    }

                    UiSettingRow {
                        title: qsTr("码率上限")
                        description: qsTr("下次连接时生效")

                        Slider {
                            id: kbpsSlider
                            width: 190
                            anchors.verticalCenter: parent.verticalCenter
                            // 对数刻度：滑块位置 = ln(Mbps)，线性会把 0.5–5 Mbps 挤成几个像素。
                            from: Math.log(0.5)
                            to: Math.log(100)
                            stepSize: 0.01
                            live: true
                            value: Math.log(Math.max(0.5, Math.min(100, page.maxKbps / 1000)))
                        }
                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            width: 82
                            text: page.mbpsText(Math.exp(kbpsSlider.value))
                            typography: Typography.Caption
                            font.pixelSize: UiTokens.fontMonoSmall
                            font.family: UiTokens.monoFamily
                            color: UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: qsTr("应用")
                            implicitWidth: 64
                            onClicked: page.bitrateChosen(page.mbpsToKbps(Math.exp(kbpsSlider.value)))
                        }
                    }

                    UiSettingRow {
                        title: qsTr("显示方式")
                        divider: false

                        ComboBox {
                            width: 150
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            model: [qsTr("适应窗口"), qsTr("填充窗口")]
                            currentIndex: page.fitMode
                            onActivated: function (index) { page.fitModeChosen(index); }
                        }
                    }
                }

                // 被控参数只在设置页改，弹窗只管抄码与开关。
                UiSettingGroup {
                    id: groupHost
                    width: parent.width
                    title: qsTr("被控")

                    UiSettingRow {
                        title: qsTr("连接码 / 配对码")

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: host && host.running ? qsTr("%1 个连接").arg(host.connections)
                                                       : qsTr("未运行")
                            typography: Typography.Caption
                            color: host && host.running ? UiTokens.success : UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                        Button {
                            text: qsTr("打开")
                            implicitWidth: 72
                            onClicked: page.hostOpenRequested()
                        }
                    }

                    UiSettingRow {
                        title: qsTr("编码后端")
                        description: host && host.running ? qsTr("停止被控后可修改") : ""

                        ComboBox {
                            width: 160
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            enabled: host ? !host.running : true
                            model: ["自动", "NVIDIA (NVENC)", "媒体基金会 (MFT)", "软件编码"]
                            currentIndex: Math.max(0, ["auto", "nvenc", "mft", "software"]
                                                      .indexOf(host ? host.encoderPreference : "auto"))
                            onActivated: function (index) {
                                if (host)
                                    host.setEncoderPreference(["auto", "nvenc", "mft", "software"][index]);
                            }
                        }
                    }

                    UiSettingRow {
                        title: qsTr("监听端口")
                        description: qsTr("重启被控端后生效")

                        TextField {
                            id: listenField
                            width: 200
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            placeholderText: "0.0.0.0:9500"
                            // 绑 bridge 的值：不合法输入会被桥拒绝，绑定随即把框里的字打回去。
                            text: host ? host.hostListen : ""
                            onAccepted: if (host) host.setHostListen(text)
                            onEditingFinished: if (host) host.setHostListen(text)
                        }
                    }

                    UiSettingRow {
                        title: qsTr("允许远端调整分辨率")
                        // 唯一会改变本机物理桌面状态的开关，需说明代价。
                        description: qsTr("远端改分辨率会改变本机桌面，被控结束时自动恢复")

                        Switch {
                            anchors.verticalCenter: parent.verticalCenter
                            checked: host ? host.displayModeEnabled : true
                            primaryColor: page.accentFill
                            checkedText: ""
                            uncheckedText: ""
                            onClicked: if (host) host.setDisplayModeEnabled(checked)
                        }
                    }

                    UiSettingRow {
                        title: qsTr("虚拟屏")
                        description: qsTr("需安装虚拟屏幕驱动")

                        ComboBox {
                            width: 120
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            model: [qsTr("自动"), qsTr("关闭")]
                            currentIndex: host && !host.virtualDisplayEnabled ? 1 : 0
                            onActivated: function (index) {
                                if (host)
                                    host.setVirtualDisplayEnabled(index === 0);
                            }
                        }
                    }

                    UiSettingRow {
                        title: qsTr("通过中继被控")
                        // 中继地址只保留「连接」组那一份，两端各填不同地址永远连不上。
                        description: !relaySettings || relaySettings.relayAddr.length === 0
                                     ? qsTr("先在「连接」组填中继地址；被控端在 NAT 后面时靠它连出")
                                     : host && host.relayRoom.length > 0
                                       ? qsTr("中继 %1 · 房间 %2").arg(relaySettings.relayAddr)
                                                                 .arg(host.relayRoom)
                                       : qsTr("中继地址无效，房间没算出来")

                        Switch {
                            anchors.verticalCenter: parent.verticalCenter
                            checked: host ? host.relayHostEnabled : false
                            primaryColor: page.accentFill
                            checkedText: ""
                            uncheckedText: ""
                            onClicked: if (host) host.setRelayHostEnabled(checked)
                        }
                    }

                    UiSettingRow {
                        visible: Qt.platform.os === "windows" && !!host
                        title: qsTr("安全桌面服务")
                        description: {
                            switch (host ? host.elevationServiceState : "") {
                            case "running": return qsTr("运行中")
                            case "start-pending": return qsTr("正在启动")
                            case "stopped": return qsTr("已停止")
                            case "not-installed": return qsTr("未安装")
                            default: return qsTr("状态未知")
                            }
                        }
                    }

                    // 直连端口未放行时才出现，是一步操作而非设置项。
                    UiSettingRow {
                        visible: host && host.firewallBlocked
                        title: qsTr("防火墙放行")
                        description: host ? host.firewallHint : ""
                        divider: true

                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: host && host.firewallBusy ? qsTr("正在放行…") : qsTr("放行防火墙")
                            implicitWidth: 120
                            enabled: host && !host.firewallBusy
                            onClicked: if (host) host.allowFirewall()
                        }
                    }

                    UiSettingRow {
                        title: qsTr("开机自动启动")
                        divider: false

                        Switch {
                            anchors.verticalCenter: parent.verticalCenter
                            checked: host ? host.autostartEnabled : false
                            primaryColor: page.accentFill
                            checkedText: ""
                            uncheckedText: ""
                            onClicked: if (host) host.setAutostart(checked)
                        }
                    }
                }

                // ===== 文件 =====
                UiSettingGroup {
                    id: groupFiles
                    width: parent.width
                    title: qsTr("文件")

                    UiSettingRow {
                        title: qsTr("发送文件")

                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: qsTr("选择文件…")
                            onClicked: sendDialog.open()
                        }
                    }

                    UiSettingRow {
                        title: qsTr("发送文本")

                        TextField {
                            id: textBox
                            width: 260
                            height: UiTokens.controlHeight
                            anchors.verticalCenter: parent.verticalCenter
                            placeholderText: qsTr("输入后回车发送")
                            onAccepted: {
                                if (text.length > 0 && viewer) {
                                    viewer.sendText(text);
                                    text = "";
                                }
                            }
                        }
                    }

                    UiSettingRow {
                        title: qsTr("录制")

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: (viewer && viewer.recording) ? qsTr("正在录制") : qsTr("未录制")
                            typography: Typography.Caption
                            color: (viewer && viewer.recording) ? UiTokens.danger : UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: (viewer && viewer.recording) ? qsTr("停止录制") : qsTr("开始录制")
                            implicitWidth: 100
                            enabled: viewer ? viewer.state === "connected" : false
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

                    UiSettingRow {
                        title: qsTr("回放录像")
                        description: qsTr("选中会先断开当前会话")
                        divider: false

                        Button {
                            anchors.verticalCenter: parent.verticalCenter
                            text: qsTr("选择录像…")
                            onClicked: playDialog.open()
                        }
                    }
                }

                // ===== 隐私 =====
                UiSettingGroup {
                    id: groupPrivacy
                    width: parent.width
                    title: qsTr("隐私")

                    UiSettingRow {
                        title: qsTr("配对与身份")

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: qsTr("本机身份 · 已保存")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                    }

                    UiSettingRow {
                        title: qsTr("已授权控制端")
                        divider: page.authorizedControllersOpen

                        Button {
                            text: page.authorizedControllersOpen ? qsTr("收起") : qsTr("管理")
                            enabled: !!host
                            onClicked: {
                                page.authorizedControllersOpen = !page.authorizedControllersOpen;
                                if (page.authorizedControllersOpen)
                                    page.authorizedControllers = host.authorizedControllers();
                            }
                        }
                    }

                    UiSettingRow {
                        visible: page.authorizedControllersOpen
                        title: page.authorizedControllers.length ? qsTr("控制端") : qsTr("暂无授权记录")
                        description: host ? host.actionMessage : ""
                        divider: false

                        Row {
                            visible: page.authorizedControllers.length > 0
                            spacing: 8

                            ComboBox {
                                id: controllerChoice
                                model: page.authorizedControllers.map(controller => controller.label)
                                implicitWidth: 220
                            }

                            Button {
                                text: qsTr("删除")
                                enabled: controllerChoice.currentIndex >= 0
                                onClicked: {
                                    const item = page.authorizedControllers[controllerChoice.currentIndex];
                                    if (item) {
                                        forgetControllerDialog.controllerId = item.id;
                                        forgetControllerDialog.open();
                                    }
                                }
                            }
                        }
                    }
                }

                // ---- 危险区（不可逆操作放最后，克制的红描边）----
                UiSettingGroup {
                    id: groupDanger
                    width: parent.width
                    danger: true
                    title: qsTr("危险区")

                    UiSettingRow {
                        title: qsTr("清空设备清单")
                        description: qsTr("只删清单，不动身份")
                        divider: false

                        Button {
                            id: clearBtn
                            anchors.verticalCenter: parent.verticalCenter
                            text: page.clearArmed ? qsTr("确认清空") : qsTr("清空")
                            implicitWidth: 96
                            textColor: page.clearArmed ? UiTokens.danger : UiTokens.textSecondary
                            background: Rectangle {
                                radius: UiTokens.radiusControl
                                color: clearBtn.hovered ? UiTokens.surfaceHover : "transparent"
                                border.width: 1
                                border.color: page.clearArmed ? UiTokens.dangerBorder : UiTokens.border
                                Behavior on border.color { ColorAnimation { duration: UiTokens.durationFast } }
                            }
                            onClicked: {
                                if (!page.clearArmed) {
                                    page.clearArmed = true;
                                    clearTimer.restart();
                                    return;
                                }
                                page.clearArmed = false;
                                if (viewer)
                                    viewer.forgetAllDevices();
                            }
                        }
                    }
                }

                // ===== 关于 =====
                UiSettingGroup {
                    id: groupAbout
                    width: parent.width
                    title: qsTr("关于")

                    UiSettingRow {
                        title: qsTr("Hrafnspan 控制端")

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: Qt.application.version.length > 0 ? Qt.application.version : qsTr("开发版")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                    }

                    UiSettingRow {
                        title: qsTr("许可证")
                        description: qsTr("RinUI (MIT) / AGPL-3.0")
                        divider: false

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            text: "AGPL-3.0"
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                            wrapMode: Text.NoWrap
                        }
                    }
                }

                Item { width: 1; height: UiTokens.space24 }
            }
        }
    }

    Timer {
        id: clearTimer
        interval: 4000
        onTriggered: page.clearArmed = false
    }

    // 底部渐隐提示还能滚动；到底撤掉，避免盖住最后一行。
    Rectangle {
        // 渐隐条在 flick 的兄弟层，不能 anchors 到 flick，直接按版心算 x/width。
        x: body.x + page.navWidth + page.navGap
        width: Math.max(0, body.width - page.navWidth - page.navGap)
        anchors.bottom: parent.bottom
        height: UiTokens.space32 + UiTokens.space8
        visible: flick.contentHeight - flick.contentY - flick.height > 1
        gradient: Gradient {
            GradientStop { position: 0.0; color: "transparent" }
            GradientStop { position: 1.0; color: UiTokens.bg }
        }
    }

    // ---- 改 NAT 类型弹层 ----
    // 自绘遮罩而不是 QtQuick.Dialogs：6.8.1 下 Dialog 依赖 Qt 6.9 的 RectangularShadow，加载不了。
    Item {
        id: natEditOverlay
        anchors.fill: parent
        z: 100
        visible: page.natEditIndex >= 0

        Rectangle {
            anchors.fill: parent
            color: UiTokens.overlaySurface

            MouseArea {
                anchors.fill: parent
                acceptedButtons: Qt.LeftButton
                onClicked: page.closeNatEditor()
            }
        }

        Rectangle {
            width: Math.min(420, page.width - 2 * page.hMargin)
            height: natEditCol.implicitHeight + UiTokens.space20 * 2
            anchors.centerIn: parent
            radius: UiTokens.radiusCard
            // 与首页重命名浮层同一块实底：surface* 带 alpha，会透出下面的行。
            color: UiTokens.overlaySurfaceStrong
            border.width: 1
            border.color: UiTokens.borderStrong

            MouseArea {
                anchors.fill: parent
                acceptedButtons: Qt.LeftButton
            }

            Column {
                id: natEditCol
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.leftMargin: UiTokens.space20
                anchors.rightMargin: UiTokens.space20
                spacing: UiTokens.space8

                Text {
                    text: qsTr("改 NAT 类型")
                    typography: Typography.Body
                    font.pixelSize: UiTokens.fontSectionTitle
                    font.weight: UiTokens.weightStrong
                    lineHeight: UiTokens.lineSectionTitle
                    color: UiTokens.textPrimary
                    wrapMode: Text.NoWrap
                }

                Text {
                    width: parent.width
                    text: (relaySettings && page.natEditIndex >= 0
                           ? relaySettings.punchExtraLabelAt(page.natEditIndex)
                           : "")

                    typography: Typography.Caption
                    font.pixelSize: UiTokens.fontCaption
                    lineHeight: UiTokens.lineCaption
                    color: UiTokens.textMuted
                    elide: Text.ElideMiddle
                    wrapMode: Text.NoWrap
                }

                Repeater {
                    model: 6

                    delegate: Item {
                        id: natOptionRow
                        width: natEditCol.width
                        height: optCol.implicitHeight + UiTokens.space8 * 2

                        readonly property bool chosen: relaySettings
                            ? relaySettings.punchExtraNatAt(page.natEditIndex) === index
                            : false

                        Rectangle {
                            anchors.fill: parent
                            radius: UiTokens.radiusSmall
                            color: natOptionHover.hovered ? UiTokens.surfaceHover : "transparent"
                            Behavior on color { ColorAnimation { duration: UiTokens.durationFast } }
                        }

                        HoverHandler {
                            id: natOptionHover
                            acceptedDevices: PointerDevice.Mouse
                        }

                        Column {
                            id: optCol
                            anchors.left: parent.left
                            anchors.leftMargin: UiTokens.space8
                            anchors.right: natChosen.left
                            anchors.rightMargin: UiTokens.space8
                            anchors.verticalCenter: parent.verticalCenter
                            spacing: 2

                            Text {
                                width: parent.width
                                text: relaySettings ? relaySettings.punchNatLabel(index) : ""
                                typography: Typography.Body
                                font.pixelSize: UiTokens.fontRowTitle
                                lineHeight: UiTokens.lineRowTitle
                                font.weight: UiTokens.weightMedium
                                color: UiTokens.textPrimary
                                wrapMode: Text.NoWrap
                                elide: Text.ElideRight
                            }

                            Text {
                                width: parent.width
                                text: relaySettings ? relaySettings.punchNatBrief(index) : ""
                                typography: Typography.Caption
                                font.pixelSize: UiTokens.fontCaption
                                lineHeight: UiTokens.lineCaption
                                color: UiTokens.textSecondary
                                wrapMode: Text.WordWrap
                            }
                        }

                        Text {
                            id: natChosen
                            anchors.right: parent.right
                            anchors.rightMargin: UiTokens.space8
                            anchors.verticalCenter: parent.verticalCenter
                            visible: natOptionRow.chosen
                            text: qsTr("已选")
                            typography: Typography.Caption
                            font.pixelSize: UiTokens.fontCaption
                            color: UiTokens.textMuted
                            wrapMode: Text.NoWrap
                        }

                        MouseArea {
                            anchors.fill: parent
                            acceptedButtons: Qt.LeftButton
                            onClicked: page.applyNatEdit(index)
                        }

                        Rectangle {
                            anchors.left: parent.left
                            anchors.right: parent.right
                            anchors.bottom: parent.bottom
                            anchors.leftMargin: UiTokens.space8
                            anchors.rightMargin: UiTokens.space8
                            height: 1
                            visible: index < 5
                            color: UiTokens.divider
                        }
                    }
                }

                Row {
                    anchors.right: parent.right
                    spacing: UiTokens.space8

                    Button {
                        text: qsTr("取消")
                        flat: true
                        onClicked: page.closeNatEditor()
                    }
                }
            }
        }
    }

    FileDialog {
        id: sendDialog
        title: qsTr("选择要发送的文件")
        onAccepted: if (viewer) viewer.sendFile(page.toLocalPath(selectedFile))
    }

    FileDialog {
        id: playDialog
        title: qsTr("选择要回放的录像")
        onAccepted: if (viewer) viewer.playFile(page.toLocalPath(selectedFile))
    }
}
