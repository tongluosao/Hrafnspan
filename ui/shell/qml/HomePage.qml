// 设备主页：按「我的设备 / 局域网发现 / 已信任设备 / 最近连接」分组，每组带计数与空态提示。
// 地址/配对码等一次性输入收在「添加设备」浮层，主页只留扫描与连接两个主操作。
import QtQuick
import RinUI
// 卡片组件在 qml/components 子目录里，必须显式导入本模块才能按类型名使用。
import Hrafnspan

Item {
    id: page

    signal connectRequested(string address, string name)
    // 账号设备：只带设备 id，由控制端用已保存的账号会话建连（服务端选路/下发中继）。
    signal accountConnectRequested(string deviceId, string name)
    signal forgetRequested(string address)
    // 模式主按钮去向：配对打开发起连接浮层，账号模式切账号页。
    signal addDeviceRequested()
    signal accountRequested()
    // 连接码是文本（OR1-…）而非地址，外壳原样交给 ViewerBridge 展开地址与指纹。
    signal connectCodeRequested(string code)

    // 原始数据每行一条、制表符分隔；用绑定重算成 JS 数组，避免直接读容器属性。
    readonly property string mineRaw: viewer ? viewer.deviceInfoList : ""
    readonly property string discoveredRaw: viewer ? viewer.discoveredInfoList : ""
    readonly property string recentRaw: viewer ? viewer.recentInfoList : ""
    readonly property string activeAddr: viewer ? viewer.activeAddress : ""
    property string connectionMode: "pair"
    readonly property bool accountSignedIn: (typeof account !== "undefined" && account) ? account.signedIn : false

    // 改名先写草稿 renameName，点「保存」才写回设备表。
    property string renameAddress: ""
    property string renameName: ""
    property int peerHostRevision: 0

    Connections {
        target: viewer
        function onDevicesChanged() { ++page.peerHostRevision; }
    }

    function accountDeviceHost(address, fallback, revision) {
        return viewer ? (viewer.deviceHost(address) || viewer.deviceHost(fallback)) : "";
    }

    // 账号设备列表；地址可能为空，卡片用 id 建会话走服务端选路。
    readonly property var accountDevices: {
        if (!page.accountSignedIn || !account)
            return [];
        var raw = account.devicesJson || "[]";
        var arr;
        try { arr = JSON.parse(raw); } catch (e) { return []; }
        var out = [];
        for (var i = 0; i < arr.length; ++i) {
            var d = arr[i] || {};
            var id = (d.id || "").toString();
            if (id.length === 0)
                continue;
            var stamp = Number(d.last_seen !== undefined ? d.last_seen : d.lastSeen) || 0;
            if (stamp > 100000000000) stamp = Math.floor(stamp / 1000);
            out.push({
                id: id,
                address: "account:" + id,
                name: (d.name || "").toString(),
                online: d.online ? 1 : 0,
                stamp: stamp,
                route: "",
                thumb: "",
                account: true,
                realAddress: (d.addr || "").toString()
            });
        }
        return out;
    }
    // 同指纹的多条记录合并，只留最近一条；无指纹才按地址区分。
    readonly property var localDevices: page.dedupe(page.parse(mineRaw, true))
    // 账号已有的设备不再在本机列表重复；账号设备优先（状态来自服务端）。
    readonly property var mineDevices: {
        var out = [];
        for (var i = 0; i < page.localDevices.length; ++i) {
            var d = page.localDevices[i];
            if (d.name && page.accountDeviceByName(d.name))
                continue;
            out.push(d);
        }
        return out;
    }
    function accountDeviceByName(name) {
        for (var i = 0; i < page.accountDevices.length; ++i) {
            if (page.accountDevices[i].name === name)
                return page.accountDevices[i];
        }
        return null;
    }
    readonly property var discoveredDevices: page.parse(discoveredRaw, false)
    // 自动发现未保存的机器直接并入「我的设备」，卡片带「加入我的设备」。
    readonly property var lanDevices: page.lanExtras()
    readonly property var devices: page.mineDevices.concat(page.lanDevices)
    readonly property var recentDevices: page.dedupe(page.parse(recentRaw, false))
    // 最近连接只留未进设备表的历史，最多 6 条。
    readonly property var recentOnlyDevices: {
        var out = []
        for (var i = 0; i < page.recentDevices.length && out.length < 6; ++i) {
            var r = page.recentDevices[i]
            // 已在本机或信任清单里的不重复列（按指纹比对，换地址也算同一台）。
            if (r.address.indexOf("account:") === 0 || page.isMine(r.address) || page.isListed(r))
                continue
            out.push(r)
        }
        return out
    }
    function isTrusted(address) {
        for (var i = 0; i < page.trustedRaw.length; ++i) {
            if (page.trustedRaw[i].address === address)
                return true;
        }
        return false;
    }
    // 扫到但未保存的机器按「未保存」渲染，⋯ 菜单给「加入我的设备」。
    function lanExtras() {
        var out = [];
        for (var i = 0; i < page.discoveredDevices.length; ++i) {
            var d = page.discoveredDevices[i];
            if (page.isMine(d.address) || page.isTrusted(d.address))
                continue;
            d.lan = true;
            d.online = 1;
            out.push(d);
        }
        return out;
    }
    function isMine(address) {
        for (var i = 0; i < page.mineDevices.length; ++i) {
            if (page.mineDevices[i].address === address)
                return true;
        }
        return false;
    }
    // 已信任设备（TOFU 清单）：原始清单留给指纹查询，去重副本只用于渲染。
    readonly property var trustedRaw: page.parseTrusted(viewer ? viewer.trustedInfoList : "")
    readonly property var trustedDevices: page.dedupe(page.trustedRaw)

    readonly property bool scanning: viewer ? viewer.scanning : false
    readonly property bool autoScan: viewer ? viewer.autoScan : false

    // 强调色统一取 UiTokens.accent（已处理主题强调色全透明时退回产品色）。
    readonly property color accentFill: UiTokens.accent
    readonly property color accentFillText: UiTokens.textOnAccent

    // 版心最多 1400，两侧留白对称。
    readonly property int hMargin: 32
    readonly property int contentMaxWidth: 1400
    readonly property int gridSpacing: 12
    // 卡最小宽度 360：再窄设备名就只剩省略号。
    readonly property int cardMinWidth: 360
    readonly property int columns: Math.max(1, Math.min(4,
        Math.floor((content.width + gridSpacing) / (cardMinWidth + gridSpacing))))
    readonly property real cardWidth: (content.width - (columns - 1) * gridSpacing) / columns

    // fields: 地址 	 名字 [	 在线] [	 Unix 秒]
    function parse(text, withOnline) {
        if (!text || text.length === 0)
            return [];
        var lines = text.split("\n");
        var out = [];
        for (var i = 0; i < lines.length; ++i) {
            if (lines[i].length === 0)
                continue;
            var f = lines[i].split("\t");
            var item = { address: f[0], name: f.length > 1 ? f[1] : "" };
            item.online = withOnline && f.length > 2 ? parseInt(f[2], 10) : -1;
            // 字段顺序不一样：我的设备是 地址/名字/在线；最近连接是 地址/名字/Unix 秒。
            item.stamp = withOnline ? (f.length > 3 ? parseInt(f[3], 10) : 0)
                                    : (f.length > 2 ? parseInt(f[2], 10) : 0);
            // 第 5 列（我的设备）/第 4 列（最近连接）是上次成功走的路由中文短语。
            item.route = withOnline ? (f.length > 4 ? f[4] : "")
                                    : (f.length > 3 ? f[3] : "");
            item.thumb = page.thumbOf(f, withOnline ? 5 : 4);
            item.ago = item.stamp > 0 ? page.agoText(item.stamp) : "";
            out.push(item);
        }
        return out;
    }

    // fields: 地址 	 名字 	 最后连接 Unix 秒 	 指纹
    function parseTrusted(text) {
        if (!text || text.length === 0)
            return [];
        var lines = text.split("\n");
        var out = [];
        for (var i = 0; i < lines.length; ++i) {
            if (lines[i].length === 0)
                continue;
            var f = lines[i].split("\t");
            var stamp = f.length > 2 ? parseInt(f[2], 10) : 0;
            out.push({ address: f[0],
                       name: f.length > 1 ? f[1] : "",
                       stamp: stamp,
                       // 第 4 列是完整公钥指纹；卡片只印首尾 4 位，匹配同一台机器要靠整串。
                       fingerprint: f.length > 3 ? f[3] : "",
                       route: f.length > 4 ? f[4] : "",
                       // 第 6 列是缩略图路径（可能为空：还没抓到过画面）。
                       thumb: f.length > 5 ? f[5] : "",
                       ago: stamp > 0 ? page.agoText(stamp) : "" });
        }
        return out;
    }

    // 只做「像不像码」的轻量判断，校验和/有效期/指纹核对都在控制端。
    function normalizeCode(text) {
        return (text || "").replace(/[\s-]/g, "").toUpperCase();
    }
    function looksLikeCode(text) {
        const code = page.normalizeCode(text);
        return code.length >= 16 && /^(OR1|OR2|OR3|ORP1)/.test(code);
    }
    function submitCode(text) {
        const code = page.normalizeCode(text);
        if (!page.looksLikeCode(code))
            return;
        page.connectCodeRequested(code);
    }

    // ---- 重命名 ----
    function beginRename(address, name) {
        page.renameAddress = address || "";
        page.renameName = name || "";
    }
    function cancelRename() {
        page.renameAddress = "";
        page.renameName = "";
    }
    function confirmRename() {
        if (!viewer || page.renameAddress.length === 0)
            return;
        // 空白名字 = 清掉名字、回到只显示地址。
        viewer.renameDevice(page.renameAddress, page.renameName.trim());
        page.cancelRename();
    }

    Component.onCompleted: {
        if (viewer)
            viewer.refreshTrust();
        if (account && account.signedIn)
            account.refresh();
    }

    // 只给相对时间（「6 小时前」），无时间戳返回空串，由卡片显示「从未连接」。
    function agoShort(stamp) {
        if (!stamp || stamp <= 0)
            return "";
        var diff = Math.floor(Date.now() / 1000) - stamp;
        if (diff < 60)
            return qsTr("刚刚");
        if (diff < 3600)
            return Math.floor(diff / 60) + qsTr(" 分钟前");
        if (diff < 86400)
            return Math.floor(diff / 3600) + qsTr(" 小时前");
        return Math.floor(diff / 86400) + qsTr(" 天前");
    }
    function lastSeenText(item) {
        return item && item.stamp > 0 ? page.agoShort(item.stamp) : "";
    }

    // 设备表不记指纹，按地址去 trust 清单借；对不上不是错误。
    function fingerprintFor(address) {
        for (var i = 0; i < page.trustedRaw.length; ++i) {
            if (page.trustedRaw[i].address === address && page.trustedRaw[i].fingerprint)
                return page.trustedRaw[i].fingerprint;
        }
        return "";
    }

    // 缩略图列位置不固定：扫 route 之后的列，只认图片扩展名。
    function thumbOf(fields, from) {
        for (var i = from; i < fields.length; ++i) {
            var v = (fields[i] || "").trim();
            if (/\.(png|jpe?g|webp|bmp|gif)$/i.test(v))
                return v;
        }
        return "";
    }

    // 去重键：有指纹按指纹（同一台机器换地址/端口还是同一台），没指纹才退回地址。
    function dedupeKey(item) {
        if (!item)
            return "";
        var fp = item.fingerprint && item.fingerprint.length > 0
                 ? item.fingerprint
                 : page.fingerprintFor(item.address);
        return fp.length > 0 ? "fp:" + fp.toLowerCase() : "addr:" + item.address;
    }

    // 合并同一台机器：留更新的 lastSeen，名字/缩略图取非空，地址取更新的。
    function mergeDevice(prev, item) {
        var newer = (item.stamp || 0) >= (prev.stamp || 0) ? item : prev;
        var older = newer === item ? prev : item;
        var merged = {
            address: newer.address,
            name: newer.name.length > 0 ? newer.name : older.name,
            online: newer.online,
            stamp: Math.max(prev.stamp || 0, item.stamp || 0),
            route: newer.route,
            thumb: newer.thumb && newer.thumb.length > 0 ? newer.thumb : (older.thumb || ""),
            fingerprint: newer.fingerprint || older.fingerprint || ""
        };
        merged.ago = merged.stamp > 0 ? page.agoText(merged.stamp) : "";
        return merged;
    }

    function dedupe(list) {
        var out = [];
        var at = {};
        for (var i = 0; i < list.length; ++i) {
            var item = list[i];
            var key = page.dedupeKey(item);
            if (at[key] === undefined) {
                at[key] = out.length;
                out.push(item);
            } else {
                out[at[key]] = page.mergeDevice(out[at[key]], item);
            }
        }
        return out;
    }

    function isListed(item) {
        var key = page.dedupeKey(item);
        for (var i = 0; i < page.mineDevices.length; ++i) {
            if (page.dedupeKey(page.mineDevices[i]) === key)
                return true;
        }
        for (var j = 0; j < page.trustedDevices.length; ++j) {
            if (page.dedupeKey(page.trustedDevices[j]) === key)
                return true;
        }
        return false;
    }

    function agoText(stamp) {
        var diff = Math.floor(Date.now() / 1000) - stamp;
        if (diff < 60)
            return qsTr("刚刚");
        if (diff < 3600)
            return qsTr("· ") + Math.floor(diff / 60) + qsTr(" 分钟前");
        if (diff < 86400)
            return qsTr("· ") + Math.floor(diff / 3600) + qsTr(" 小时前");
        return qsTr("· ") + Math.floor(diff / 86400) + qsTr(" 天前");
    }

    // ---- 顶部：标题 + 模式 + 主操作 ----
    Item {
        id: header
        width: parent.width
        // 与设置页页头同高（88）：两页来回切时标题不会上下跳一截。
        height: 88

        Text {
            anchors.left: parent.left
            anchors.leftMargin: page.hMargin
            anchors.verticalCenter: parent.verticalCenter
            text: qsTr("设备")
            typography: Typography.Title
            color: UiTokens.textPrimary
        }

        Row {
            anchors.right: parent.right
            anchors.rightMargin: page.hMargin
            anchors.verticalCenter: parent.verticalCenter
            spacing: 8

            // 自动发现默认开启，不设按钮；只留账号（描边）与手动连接（实心）两个动作。
            Button {
                id: accountButton
                icon.name: "ic_fluent_person_20_regular"
                implicitWidth: 120
                text: page.accountSignedIn ? qsTr("账号") : qsTr("登录账号")
                textColor: UiTokens.textPrimary
                background: Rectangle {
                    radius: UiTokens.radiusControl
                    color: accountButton.hovered ? UiTokens.surfaceHover : "transparent"
                    border.width: 1
                    border.color: accountButton.hovered ? UiTokens.borderStrong : UiTokens.border
                }
                onClicked: page.accountRequested()
            }

            Button {
                id: primaryButton
                icon.name: "ic_fluent_add_20_regular"
                implicitWidth: 144
                text: qsTr("手动连接")
                backgroundColor: page.accentFill
                textColor: page.accentFillText
                onClicked: page.addDeviceRequested()
            }
        }
    }

    Flickable {
        id: flick
        anchors.top: header.bottom
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        contentWidth: width
        // 内容高度取列的真实高度，避免短内容白滚、长内容差几像素。
        contentHeight: Math.max(height, content.implicitHeight)
        clip: true
        boundsBehavior: Flickable.StopAtBounds

        // 与设置页同一根细滚动条（components/UiScrollThumb.qml）。
        UiScrollThumb {
            flickable: flick
        }

        Column {
            id: content
            width: Math.min(page.contentMaxWidth, flick.width - 2 * page.hMargin)
            anchors.horizontalCenter: parent.horizontalCenter
            spacing: 24

            Item { width: 1; height: UiTokens.space12 }

            // ---- 连接码 ----
            // 首次连新机器最省事：码里带对方公钥指纹，连上先核对。
            Rectangle {
                id: codeCard
                width: parent.width
                height: 72
                radius: UiTokens.radiusCard
                // 账号模式下此路径不是主入口，隐藏避免误以为要一起用。
                visible: page.connectionMode !== "account"
                color: UiTokens.surfaceAlt
                border.width: 1
                border.color: UiTokens.border

                Row {
                    anchors.fill: parent
                    anchors.leftMargin: 18
                    anchors.rightMargin: 18
                    spacing: 16

                    Text {
                        id: linkCodeLabel
                        anchors.verticalCenter: parent.verticalCenter
                        text: qsTr("连接码")
                        typography: Typography.BodyStrong
                        color: UiTokens.textPrimary
                    }

                    TextField {
                        id: linkCodeField
                        width: Math.max(0, parent.width - linkCodeLabel.width - linkCodeButton.width - 2 * parent.spacing)
                        anchors.verticalCenter: parent.verticalCenter
                        placeholderText: qsTr("输入或粘贴连接码")
                        onAccepted: page.submitCode(text)
                    }

                    Button {
                        id: linkCodeButton
                        anchors.verticalCenter: parent.verticalCenter
                        text: qsTr("连接")
                        implicitWidth: 96
                        enabled: page.looksLikeCode(linkCodeField.text)
                        backgroundColor: enabled ? page.accentFill : UiTokens.surfaceAlt
                        textColor: enabled ? page.accentFillText : UiTokens.textDisabled
                        onClicked: page.submitCode(linkCodeField.text)
                    }
                }
            }

            // ---- 账号设备 ----
            // 账号设备靠账号会话连接，地址可为空，走服务端选路/中继。
            Column {
                width: parent.width
                spacing: 10
                visible: page.accountSignedIn && page.accountDevices.length > 0

                UiSectionHeader {
                    width: parent.width
                    title: qsTr("账号设备")
                    count: page.accountDevices.length

                    Button {
                        id: manageAccountButton
                        text: qsTr("管理")
                        implicitWidth: 64
                        height: 30
                        textColor: UiTokens.textSecondary
                        background: Rectangle {
                            radius: UiTokens.radiusControl
                            color: manageAccountButton.hovered ? UiTokens.surfaceHover : "transparent"
                            border.width: 1
                            border.color: UiTokens.border
                        }
                        onClicked: page.accountRequested()
                    }
                }

                Grid {
                    width: parent.width
                    columns: page.columns
                    spacing: page.gridSpacing

                    Repeater {
                        model: page.accountDevices
                        DeviceCard {
                            width: page.cardWidth
                            address: modelData.address
                            displayAddress: page.accountDeviceHost(modelData.address, modelData.realAddress, page.peerHostRevision)
                            name: modelData.name
                            online: modelData.online
                            current: page.activeAddr === modelData.address
                            lastSeen: page.lastSeenText(modelData) || qsTr("离线")
                            showForget: false
                            showRename: false
                            onConnectRequested: page.accountConnectRequested(modelData.id, modelData.name)
                        }
                    }
                }
            }

            // ---- 我的设备 ----
            Column {
                width: parent.width
                spacing: 10

                UiSectionHeader {
                    width: parent.width
                    visible: page.devices.length > 0
                    title: qsTr("我的设备")
                }

                Grid {
                    width: parent.width
                    columns: page.columns
                    spacing: page.gridSpacing
                    visible: page.devices.length > 0

                    Repeater {
                        model: page.devices
                        DeviceCard {
                            width: page.cardWidth
                            address: modelData.address
                            displayAddress: viewer ? viewer.deviceHost(modelData.address) : modelData.address
                            name: modelData.name
                            online: modelData.online
                            current: page.activeAddr === modelData.address
                            route: modelData.route
                            lastSeen: page.lastSeenText(modelData)
                            thumb: modelData.thumb || ""
                            // 局域网里刚扫到的机器第二行显示「局域网」：IP 会变，位置不会。
                            lan: modelData.lan === true
                            fingerprint: page.fingerprintFor(modelData.address)
                            // 改名只对已保存设备有效；刚扫到的先给「加入我的设备」。
                            showRename: modelData.lan !== true
                            showSave: modelData.lan === true
                            saved: false
                            onConnectRequested: page.connectRequested(address, name)
                            onSaveRequested: if (viewer) viewer.addDevice(modelData.address, modelData.name)
                            onForgetRequested: page.forgetRequested(address)
                            onRenameRequested: page.beginRename(modelData.address, modelData.name)
                        }
                    }
                }

                UiEmptyState {
                    width: parent.width
                    visible: page.devices.length === 0 && page.accountDevices.length === 0
                             && page.trustedDevices.length === 0 && page.recentOnlyDevices.length === 0
                    iconName: "ic_fluent_laptop_20_regular"
                    text: page.accountSignedIn ? qsTr("还没有设备") : qsTr("还没有设备，登录账号或手动连接一台")
                }
            }

            // 局域网发现结果直接并入「我的设备」，不再单列发现区；自动扫描默认开启。

            // ---- 已信任设备（控制端 devices.json）----
            // 连接码配对过的机器：点卡片用上次地址直连，不再要码。
            Column {
                visible: page.trustedDevices.length > 0
                width: parent.width
                spacing: 10

                UiSectionHeader {
                    width: parent.width
                    title: qsTr("已信任设备")
                }

                Grid {
                    width: parent.width
                    columns: page.columns
                    spacing: page.gridSpacing
                    visible: page.trustedDevices.length > 0

                    Repeater {
                        model: page.trustedDevices
                        DeviceCard {
                            width: page.cardWidth
                            address: modelData.address
                            displayAddress: viewer ? viewer.deviceHost(modelData.address) : modelData.address
                            name: modelData.name
                            online: -1
                            // 先从远端吊销，再删本地信任记录。
                            showForget: true
                            onForgetRequested: page.forgetRequested(address)
                            current: page.activeAddr === modelData.address
                            route: modelData.route
                            lastSeen: page.lastSeenText(modelData)
                            thumb: modelData.thumb || ""
                            fingerprint: modelData.fingerprint
                            onConnectRequested: page.connectRequested(modelData.address, modelData.name)
                        }
                    }
                }

            }

            // ---- 最近连接（只列还没进「我的设备」的）----
            Column {
                width: parent.width
                spacing: 10
                visible: page.recentOnlyDevices.length > 0

                UiSectionHeader {
                    width: parent.width
                    title: qsTr("最近连接")
                }

                Grid {
                    width: parent.width
                    columns: page.columns
                    spacing: page.gridSpacing
                    visible: page.recentOnlyDevices.length > 0

                    Repeater {
                        model: page.recentOnlyDevices
                        DeviceCard {
                            width: page.cardWidth
                            address: modelData.address
                            displayAddress: viewer ? viewer.deviceHost(modelData.address) : modelData.address
                            name: modelData.name
                            online: -1
                            route: modelData.route
                            lastSeen: page.lastSeenText(modelData)
                            thumb: modelData.thumb || ""
                            fingerprint: page.fingerprintFor(modelData.address)
                            showForget: false
                            onConnectRequested: page.connectRequested(address, name)
                        }
                    }
                }

            }

            Item { width: 1; height: UiTokens.space24 }
        }
    }

    // 底部渐隐提示还能滚动；到底撤掉，避免盖住最后一行。
    Rectangle {
        width: parent.width
        anchors.bottom: parent.bottom
        height: UiTokens.space32 + UiTokens.space8
        visible: flick.contentHeight - flick.contentY - flick.height > 1
        gradient: Gradient {
            GradientStop { position: 0.0; color: "transparent" }
            GradientStop { position: 1.0; color: UiTokens.bg }
        }
    }

    // ---- 重命名浮层 ----
    // 就地遮罩改名，不跳页；草稿只在打开时灌入一次。
    Item {
        id: renameOverlay
        anchors.fill: parent
        z: 100
        visible: page.renameAddress.length > 0

        Rectangle {
            anchors.fill: parent
            color: UiTokens.overlaySurface

            MouseArea {
                anchors.fill: parent
                acceptedButtons: Qt.LeftButton
                onClicked: page.cancelRename()
            }
        }

        Rectangle {
            width: Math.min(400, page.width - 2 * page.hMargin)
            height: renameCol.implicitHeight + UiTokens.space20 * 2
            anchors.centerIn: parent
            radius: UiTokens.radiusCard
            // 主题 surface 带 alpha 会透出下方设备名，浮层用接近不透明的 overlaySurfaceStrong。
            color: UiTokens.overlaySurfaceStrong
            border.width: 1
            border.color: UiTokens.borderStrong

            // 点卡片本体不应该关掉浮层（只有点遮罩才关）。
            MouseArea {
                anchors.fill: parent
                acceptedButtons: Qt.LeftButton
            }

            Column {
                id: renameCol
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                anchors.leftMargin: UiTokens.space20
                anchors.rightMargin: UiTokens.space20
                spacing: UiTokens.space12

                Text {
                    text: qsTr("重命名设备")
                    typography: Typography.Body
                    font.pixelSize: UiTokens.fontSectionTitle
                    font.weight: UiTokens.weightStrong
                    lineHeight: UiTokens.lineSectionTitle
                    color: UiTokens.textPrimary
                    wrapMode: Text.NoWrap
                }

                Text {
                    width: parent.width
                    text: page.renameAddress + qsTr("　留空则只显示地址")
                    typography: Typography.Caption
                    font.pixelSize: UiTokens.fontCaption
                    lineHeight: UiTokens.lineCaption
                    color: UiTokens.textMuted
                    elide: Text.ElideMiddle
                    wrapMode: Text.NoWrap
                }

                TextField {
                    id: renameField
                    width: parent.width
                    height: UiTokens.controlHeight
                    placeholderText: qsTr("例如 客厅主机")
                    // 不做双向绑定：草稿只在打开时灌入一次，否则会绑定循环、光标跳动。
                    onTextChanged: if (page.renameAddress.length > 0) page.renameName = text
                    onAccepted: page.confirmRename()
                    Keys.onEscapePressed: page.cancelRename()
                }

                Row {
                    anchors.right: parent.right
                    spacing: UiTokens.space8

                    Button {
                        text: qsTr("取消")
                        flat: true
                        onClicked: page.cancelRename()
                    }

                    Button {
                        text: qsTr("保存")
                        backgroundColor: page.accentFill
                        textColor: page.accentFillText
                        onClicked: page.confirmRename()
                    }
                }
            }
        }

        onVisibleChanged: if (visible) {
            renameField.text = page.renameName;
            renameField.forceActiveFocus();
            renameField.selectAll();
        }
    }
}
