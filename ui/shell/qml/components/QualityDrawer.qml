// 画质抽屉：从会话页右侧滑出，集中放会话中会调的旋钮。
// 自绘滑入而不用 RinUI Popup/Dialog：Popup 抢焦点会断画面输入，Dialog 依赖 Qt 6.9 的 RectangularShadow。
import QtQuick
import RinUI

Rectangle {
    id: drawer
    property bool open: false
    property string codec: "h264"
    property int targetFps: 60
    property int maxKbps: 8000
    property int fitMode: 0
    property bool showRemoteCursor: true
    property string outputsJson: "[]"
    property int currentOutput: 0
    property string resolution: ""
    // 被控端每块屏的真实模式表（ViewerBridge.displayModesJson 的原文）。
    property string displayModesJson: "[]"
    property string originalDisplayModesJson: "[]"
    // 最近一次切换被拒绝的原因（空串 = 上一次成功或还没切过）。
    property string displayModeError: ""
    property int jitterUs: 0
    property string encoderSettingsText: ""
    property var displayScale: ({})
    property var controllerResolution: ({})
    property bool resolutionExpanded: false
    property bool scalingExpanded: false
    property var selectedResolution: null
    property bool confirmRevoke: false
    signal scaleRequested(int output, int percent)
    signal revokeRequested()

    signal closeRequested()
    signal disconnectRequested()
    signal applyCodec(string codec)
    signal applyFps(int fps)
    signal applyKbps(int kbps)
    signal applyFitMode(int mode)
    signal showRemoteCursorRequested(bool visible)
    signal applyOutput(int index)
    // 请求被控端重发模式表：抽屉每次打开都刷一次，避免显示上一台机器/切换前的旧列表。
    signal modesRequested()
    signal applyDisplayMode(int output, int width, int height, int refreshHz, bool followController)
    signal followHostDisplayMode(int output, int width, int height, int refreshHz)
    signal followControllerRequested()
    signal refreshRequested()

    onOpenChanged: {
        if (!open) return;
        modesRequested();
        if (scalingExpanded) scaleRequested(modeOutput, 0);
    }
    onModeOutputChanged: if (open && scalingExpanded) scaleRequested(modeOutput, 0)
    onDisplayModesJsonChanged: if (open && scalingExpanded) scaleRequested(modeOutput, 0)

    width: Math.min(resolutionExpanded ? 680 : 360, parent ? parent.width : 680)
    height: parent ? parent.height : 600
    x: parent ? (open ? parent.width - width : parent.width) : 0
    visible: parent ? x < parent.width : false
    color: Theme.currentTheme.colors.backgroundColor
    border.width: 1
    border.color: UiTokens.border

    Behavior on x {
        NumberAnimation { duration: 220; easing.type: Easing.OutCubic }
    }

    // 被控端推来的显示器列表：[{index,label}]。解析失败就当空列表。
    property var outputs: {
        try {
            var list = JSON.parse(outputsJson);
            return Array.isArray(list) ? list : [];
        } catch (e) {
            return [];
        }
    }

    // 模式表：[{index,width,height,refresh,current,modes:[{width,height,refresh,label}]}]。
    property var modeTables: {
        try {
            var list = JSON.parse(displayModesJson);
            return Array.isArray(list) ? list : [];
        } catch (e) {
            return [];
        }
    }
    // 当前选中的那块屏（顺序以被控端上报为准，找不到就退回第一条）。
    property var currentModes: {
        for (var i = 0; i < modeTables.length; i++) {
            if (modeTables[i].index === currentOutput)
                return modeTables[i];
        }
        return modeTables.length > 0 ? modeTables[0] : null;
    }
    readonly property int modeOutput: currentModes ? currentModes.index : currentOutput
    readonly property bool virtualDisplayActive: outputs.some(output => (output.label || "").includes("MTT VDD"))
    readonly property var selectableModes: virtualDisplayActive ? originalMode : currentModes
    property var resolutions: {
        var all = selectableModes && selectableModes.modes ? selectableModes.modes : [];
        var result = [], seen = {};
        for (var i = 0; i < all.length; ++i) {
            var m = all[i], key = m.width + "×" + m.height;
            if (!seen[key] && (m.width !== controllerResolution.width || m.height !== controllerResolution.height)) {
                seen[key] = true;
                result.push(m);
            }
        }
        return result;
    }
    readonly property var originalMode: {
        const modes = JSON.parse(originalDisplayModesJson);
        return modes.find(m => m.index === currentOutput) || modes[0] || null;
    }
    function chooseResolution(mode, followRefresh) {
        selectedResolution = mode;
        const rates = refreshRates(mode);
        const refresh = followRefresh && mode.refresh > 0 ? mode.refresh : rates[rates.length - 1];
        applyDisplayMode(modeOutput, mode.width, mode.height, refresh, !!followRefresh);
    }
    function refreshRates(mode) {
        var all = selectableModes && selectableModes.modes ? selectableModes.modes : [];
        var result = [];
        for (var i = 0; i < all.length; ++i) {
            var m = all[i];
            if (m.width === mode.width && m.height === mode.height && m.refresh > 0 && result.indexOf(m.refresh) < 0)
                result.push(m.refresh);
        }
        if (!result.length) result.push(mode.refresh || 0);
        return result.sort(function(a,b) {return a-b;});
    }
    Column {
        anchors.fill: parent
        anchors.margins: 18
        spacing: 14

        Row {
            width: parent.width
            spacing: 8

            Text {
                text: qsTr("画质")
                typography: Typography.Subtitle
                color: Theme.currentTheme.colors.textColor
                wrapMode: Text.NoWrap
            }

            Item { width: parent.width - 150; height: 1 }

            ToolButton {
                width: 32
                height: 32
                text: ""
                icon.name: "ic_fluent_dismiss_20_regular"
                onClicked: drawer.closeRequested()
            }
        }

        Flickable {
            width: parent.width
            height: parent.height - 56
            contentWidth: width
            contentHeight: form.implicitHeight + 12
            clip: true

            Column {
                id: form
                width: parent.width
                spacing: 16

                Switch {
                    text: qsTr("显示被控端鼠标")
                    checked: drawer.showRemoteCursor
                    onToggled: drawer.showRemoteCursorRequested(checked)
                }

                Text {
                    width: parent.width
                    text: drawer.encoderSettingsText
                    visible: text.length > 0
                    color: Theme.currentTheme.colors.textSecondaryColor
                    wrapMode: Text.WordWrap
                    typography: Typography.Body
                }

                // ---- 编码 ----
                Column {
                    width: parent.width
                    spacing: 6
                    Text {
                        text: qsTr("编码")
                        typography: Typography.Caption
                        color: Theme.currentTheme.colors.textSecondaryColor
                    }
                    // 只显示 H.264/AVC 与 H.265/HEVC 两套叫法，下发给控制端仍是 h264/hevc。
                    ComboBox {
                        width: parent.width
                        model: [qsTr("H.264/AVC"), qsTr("H.265/HEVC")]
                        currentIndex: Math.max(0, ["h264", "hevc"].indexOf(drawer.codec))
                        onActivated: function (index) {
                            drawer.applyCodec(["h264", "hevc"][index]);
                        }
                    }
                }

                // ---- 帧率 ----
                Column {
                    width: parent.width
                    spacing: 6
                    Row {
                        width: parent.width
                        Text {
                            text: qsTr("帧率")
                            typography: Typography.Caption
                            color: Theme.currentTheme.colors.textSecondaryColor
                        }
                        Item { width: parent.width - 90; height: 1 }
                        Text {
                            text: Math.round(fpsSlider.value) + " fps"
                            typography: Typography.Caption
                            color: Theme.currentTheme.colors.textColor
                        }
                    }
                    Slider {
                        id: fpsSlider
                        width: parent.width
                        from: 15
                        to: 120
                        stepSize: 5
                        value: drawer.targetFps
                        onMoved: drawer.applyFps(Math.round(value))
                    }
                }

                // ---- 码率 ----
                Column {
                    width: parent.width
                    spacing: 6
                    Row {
                        width: parent.width
                        Text {
                            text: qsTr("码率上限")
                            typography: Typography.Caption
                            color: Theme.currentTheme.colors.textSecondaryColor
                        }
                        Item { width: parent.width - 120; height: 1 }
                        Text {
                            text: {
                                var mbps = Math.exp(kbpsSlider.value);
                                return (mbps >= 10 ? mbps.toFixed(1) : mbps.toFixed(2)) + " Mbps";
                            }
                            typography: Typography.Caption
                            color: Theme.currentTheme.colors.textColor
                        }
                    }
                    // 滑块位置取 ln(Mbps)：线性刻度下 0.5–5 Mbps 只占不到 5% 行程。
                    Slider {
                        id: kbpsSlider
                        width: parent.width
                        from: Math.log(0.5)
                        to: Math.log(100)
                        stepSize: 0.01
                        value: Math.log(Math.max(0.5, Math.min(100, drawer.maxKbps / 1000)))
                        onMoved: {
                            var kbps = Math.max(500, Math.min(100000, Math.round(Math.exp(value) * 10) * 100));
                            drawer.applyKbps(kbps);
                        }
                    }
                }

                Column {
                    width: parent.width
                    spacing: 8
                    Button {
                        width: parent.width
                        text: qsTr("分辨率") + "  " + (drawer.currentModes ? drawer.currentModes.width + "×" + drawer.currentModes.height : drawer.resolution) + (drawer.resolutionExpanded ? "  ‹" : "  ›")
                        onClicked: {
                            drawer.resolutionExpanded = !drawer.resolutionExpanded;
                            if (drawer.resolutionExpanded) {
                                drawer.selectedResolution = drawer.currentModes;
                            }
                        }
                    }
                    Row {
                        width: parent.width
                        visible: drawer.resolutionExpanded
                        height: visible ? 310 : 0
                        spacing: 12
                        Flickable {
                            width: (parent.width - 12) * 0.55
                            height: parent.height
                            contentHeight: dimensionList.implicitHeight
                            clip: true
                            Column {
                                id: dimensionList
                                width: parent.width
                                spacing: 6
                                Button {
                                    width: dimensionList.width
                                    text: qsTr("跟随被控端") + (drawer.originalMode
                                        ? "  " + drawer.originalMode.width + "×" + drawer.originalMode.height : "")
                                    enabled: !!drawer.originalMode
                                    onClicked: {
                                        const original = drawer.originalMode;
                                        drawer.selectedResolution = original;
                                        drawer.followHostDisplayMode(drawer.modeOutput, original.width, original.height, original.refresh || 0);
                                    }
                                }
                                Button {
                                    width: dimensionList.width
                                    text: qsTr("跟随本机") + (drawer.controllerResolution.width > 0
                                        ? "  " + drawer.controllerResolution.width + "×" + drawer.controllerResolution.height
                                          + (drawer.controllerResolution.refresh > 0 ? " · " + drawer.controllerResolution.refresh + " Hz" : "") : "")
                                    enabled: drawer.controllerResolution.width > 0 && drawer.controllerResolution.height > 0
                                    onClicked: drawer.followControllerRequested()
                                }
                                Button {
                                    width: dimensionList.width
                                    text: qsTr("退出虚拟屏")
                                    visible: drawer.virtualDisplayActive
                                    enabled: !!drawer.originalMode
                                    onClicked: {
                                        const original = drawer.originalMode;
                                        drawer.selectedResolution = original;
                                        drawer.followHostDisplayMode(drawer.modeOutput, original.width, original.height, original.refresh || 0);
                                    }
                                }
                                Repeater {
                                    model: drawer.resolutions
                                    delegate: Button {
                                        required property var modelData
                                        width: dimensionList.width
                                        text: modelData.width + "×" + modelData.height
                                        onClicked: drawer.chooseResolution(modelData)
                                    }
                                }
                            }
                        }
                        Flickable {
                            width: (parent.width - 12) * 0.45
                            height: parent.height
                            contentHeight: resolutionDetails.implicitHeight
                            clip: true
                            Column {
                                id: resolutionDetails
                                width: parent.width
                                spacing: 6
                                Text { text: qsTr("刷新率"); font.pixelSize: 14; color: "white" }
                                Repeater {
                                    model: drawer.selectedResolution ? drawer.refreshRates(drawer.selectedResolution) : []
                                    delegate: Button {
                                        required property int modelData
                                        width: resolutionDetails.width
                                        text: modelData > 0 ? modelData + " Hz" : qsTr("最高可用")
                                        onClicked: {
                                            var m = drawer.selectedResolution;
                                            drawer.applyDisplayMode(drawer.modeOutput, m.width, m.height, modelData, false);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Text {
                        width: parent.width
                        visible: drawer.displayModeError.length > 0
                        text: drawer.displayModeError
                        color: UiTokens.warning
                        wrapMode: Text.WordWrap
                    }
                }

                Button {
                    width: parent.width
                    text: qsTr("Windows 缩放") + (drawer.displayScale.current ? "  " + drawer.displayScale.current + "%" : "")
                    onClicked: {
                        drawer.scalingExpanded = !drawer.scalingExpanded;
                        if (drawer.scalingExpanded) drawer.scaleRequested(drawer.modeOutput, 0);
                    }
                }
                ComboBox {
                    width: parent.width
                    visible: drawer.scalingExpanded && model.length > 0
                    readonly property var percentages: drawer.displayScale.choices || []
                    model: percentages.map(value => value + "%")
                    currentIndex: percentages.indexOf(drawer.displayScale.current)
                    onActivated: function (index) { drawer.scaleRequested(drawer.modeOutput, percentages[index]); }
                }

                // ---- 显示器选择 ----
                Column {
                    width: parent.width
                    spacing: 6
                    Text {
                        text: qsTr("显示器")
                        typography: Typography.Caption
                        color: Theme.currentTheme.colors.textSecondaryColor
                    }
                    ComboBox {
                        width: parent.width
                        model: drawer.outputs.length > 0
                               ? drawer.outputs.map(function (o) { return o.label; })
                               : [qsTr("被控端只报告了一个桌面")];
                        // 回显正在采集的那块屏：不绑定的话切换后下拉仍停在第一项。
                        currentIndex: {
                            for (var i = 0; i < drawer.outputs.length; i++) {
                                if (drawer.outputs[i].index === drawer.currentOutput)
                                    return i;
                            }
                            return 0;
                        }
                        enabled: drawer.outputs.length > 1
                        onActivated: function (index) {
                            if (index < drawer.outputs.length)
                                drawer.applyOutput(drawer.outputs[index].index);
                        }
                    }
                }

                // ---- 适应方式 ----
                Column {
                    width: parent.width
                    spacing: 6
                    Text {
                        text: qsTr("画面适应")
                        typography: Typography.Caption
                        color: Theme.currentTheme.colors.textSecondaryColor
                    }
                    ComboBox {
                        width: parent.width
                        model: [qsTr("完整显示（留黑边）"), qsTr("铺满（裁切）")]
                        currentIndex: drawer.fitMode
                        onActivated: function (index) {
                            drawer.applyFitMode(index);
                        }
                    }
                }

                // ---- 刷新画面 ----
                Button {
                    width: parent.width
                    text: qsTr("刷新画面")
                    icon.name: "ic_fluent_arrow_clockwise_20_regular"
                    onClicked: drawer.refreshRequested()
                }

                Button {
                    width: parent.width
                    text: drawer.confirmRevoke ? qsTr("确认撤销配对并断开") : qsTr("撤销配对")
                    onClicked: {
                        if (drawer.confirmRevoke) { drawer.confirmRevoke = false; drawer.revokeRequested(); }
                        else drawer.confirmRevoke = true;
                    }
                }
                Button {
                    visible: drawer.confirmRevoke
                    width: parent.width
                    text: qsTr("取消撤销")
                    onClicked: drawer.confirmRevoke = false
                }
                Button {
                    width: parent.width
                    text: qsTr("断开连接")
                    onClicked: drawer.disconnectRequested()
                }
            }
        }
    }
}
