// 账号页：登录、账号状态、账号设备管理。
// 设备连接统一在「设备」主页完成，这里只做账号本身的操作。
import QtQuick
import QtQuick.Dialogs as NativeDialogs
import RinUI
import Hrafnspan

Item {
    id: page

    NativeDialogs.MessageDialog {
        id: removeAccountDevice
        property string deviceId
        title: qsTr("从账号移除设备？")
        text: qsTr("这台设备会从账号中删除，并由服务器撤销它的登录。")
        buttons: NativeDialogs.MessageDialog.Ok | NativeDialogs.MessageDialog.Cancel
        onAccepted: if (account) account.revokeDevice(deviceId)
    }

    signal backRequested()
    // 兼容旧入口：账号页不再主动发起连接。
    signal connectRequested(string address)

    readonly property bool signedIn: account ? account.signedIn : false
    readonly property bool busy: account ? account.busy : false
    property string formMode: "login"
    readonly property string registration: account ? account.registrationMode : "unknown"
    // 注册开关是「按服务器」的：换一个地址就要重新读，不能拿上一台的 open 继续用。
    property string configServer: ""
    readonly property bool registrationReady: page.registration !== "unknown"
                                                && page.configServer === registerServerField.text.trim()
    readonly property bool registrationOpen: page.registrationReady
                                                && (page.registration === "open"
                                                    || page.registration === "invite"
                                                    || page.registration === "bootstrap")
    readonly property bool inviteRequired: page.registration === "invite"
    readonly property var devices: page.parse(account ? account.devicesJson : "[]")
    readonly property int contentWidth: Math.min(760, Math.max(320, width - (page.wide ? 128 : 48)))
    readonly property bool wide: width >= 1000

    function parse(text) {
        if (!text || text.length === 0)
            return [];
        try {
            const list = JSON.parse(text);
            return Array.isArray(list) ? list : [];
        } catch (e) {
            return [];
        }
    }

    function shortId(id) {
        if (!id)
            return "";
        return id.length > 8 ? id.substring(0, 8) : id;
    }

    function agoText(ms) {
        if (!ms || ms <= 0)
            return qsTr("从未上线");
        const diff = Math.max(0, Math.floor(Date.now() / 1000 - ms / 1000));
        if (diff < 60)
            return qsTr("刚刚");
        if (diff < 3600)
            return Math.floor(diff / 60) + qsTr(" 分钟前");
        if (diff < 86400)
            return Math.floor(diff / 3600) + qsTr(" 小时前");
        return Math.floor(diff / 86400) + qsTr(" 天前");
    }

    function submitLogin() {
        if (!account || page.busy)
            return;
        account.login(serverField.text.trim(), emailField.text.trim(), passwordField.text,
                      totpField.text.trim());
    }

    function openRegister() {
        page.formMode = "register";
        if (!account)
            return;
        account.clearAuthNotice();
        if (registerServerField.text.trim().length === 0)
            registerServerField.text = serverField.text.trim();
        if (registerEmailField.text.trim().length === 0)
            registerEmailField.text = emailField.text.trim();
        const server = registerServerField.text.trim();
        if (server.length === 0) {
            // 空地址不发请求，等用户输入后由 onTextChanged 读取。
            page.configServer = "";
            return;
        }
        page.configServer = server;
        if (page.registration === "unknown")
            account.checkAuthConfig(server);
    }

    // 注册卡改服务器地址后防抖重读开关：空地址不发请求，也不保留上一台的状态。
    function scheduleAuthConfigCheck() {
        if (!account || page.busy || page.formMode !== "register")
            return;
        const server = registerServerField.text.trim();
        if (server.length === 0 || server === page.configServer)
            return;
        authConfigTimer.restart();
    }

    function runAuthConfigCheck() {
        if (!account)
            return;
        const server = registerServerField.text.trim();
        if (server.length === 0 || server === page.configServer)
            return;
        page.configServer = server;
        account.checkAuthConfig(server);
    }

    function openForgot() {
        page.formMode = "forgot";
        if (!account)
            return;
        account.clearAuthNotice();
        if (forgotServerField.text.trim().length === 0)
            forgotServerField.text = serverField.text.trim();
        if (forgotEmailField.text.trim().length === 0)
            forgotEmailField.text = emailField.text.trim();
    }

    function submitRegister() {
        if (!account || page.busy)
            return;
        account.registerAccount(registerServerField.text.trim(), registerEmailField.text.trim(),
                                registerPasswordField.text,
                                inviteField.text.trim(),
                                account.registrationChallenge,
                                emailCodeField.text.trim());
    }

    function sendRegisterCode() {
        if (!account || page.busy)
            return;
        account.requestRegistrationCode(registerServerField.text.trim(),
                                        registerEmailField.text.trim(),
                                        inviteField.text.trim());
    }

    function submitForgot() {
        if (!account || page.busy)
            return;
        account.requestPasswordReset(forgotServerField.text.trim(), forgotEmailField.text.trim());
    }

    // ---- 顶部 ----
    Item {
        id: header
        width: parent.width
        height: 72

        Row {
            anchors.left: parent.left
            anchors.leftMargin: page.wide ? 64 : 24
            anchors.verticalCenter: parent.verticalCenter
            spacing: 12

            Button {
                text: qsTr("返回")
                icon.name: "ic_fluent_chevron_left_20_regular"
                implicitWidth: 92
                textColor: UiTokens.textPrimary
                background: Rectangle {
                    radius: UiTokens.radiusControl
                    color: parent.hovered ? UiTokens.surfaceHover : "transparent"
                    border.width: 1
                    border.color: UiTokens.border
                }
                onClicked: page.backRequested()
            }

            Text {
                anchors.verticalCenter: parent.verticalCenter
                text: qsTr("账号")
                typography: Typography.Subtitle
                color: UiTokens.textPrimary
            }
        }
    }

    Flickable {
        id: flick
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: header.bottom
        anchors.bottom: parent.bottom
        contentWidth: width
        contentHeight: Math.max(height, col.implicitHeight + 48)
        clip: true
        boundsBehavior: Flickable.StopAtBounds

        UiScrollThumb { flickable: flick }

        Column {
            id: col
            width: page.contentWidth
            anchors.horizontalCenter: parent.horizontalCenter
            y: 8
            spacing: 20

            // ===== 未登录：一张安静的表单卡 =====
            Rectangle {
                width: parent.width
                visible: !page.signedIn && page.formMode === "login"
                height: visible ? loginCol.implicitHeight + 40 : 0
                radius: UiTokens.radiusCard
                color: UiTokens.surface
                border.width: 1
                border.color: UiTokens.border

                Column {
                    id: loginCol
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.top: parent.top
                    anchors.margins: 20
                    spacing: 14

                    Text {
                        text: qsTr("登录账号")
                        typography: Typography.Body
                        font.pixelSize: UiTokens.fontSectionTitle
                        font.weight: UiTokens.weightStrong
                        color: UiTokens.textPrimary
                    }

                    Text {
                        width: parent.width
                        text: qsTr("登录后，账号下的在线设备会直接出现在「设备」主页；跨网连接由服务端选择中继，不需要手填地址。")
                        typography: Typography.Caption
                        font.pixelSize: UiTokens.fontCaption
                        lineHeight: UiTokens.lineCaption
                        color: UiTokens.textSecondary
                        wrapMode: Text.WordWrap
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("服务器地址")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: serverField
                            width: parent.width
                            text: account ? account.server : ""
                            placeholderText: qsTr("https://你的信令服务器")
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("邮箱")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: emailField
                            width: parent.width
                            text: account ? account.email : ""
                            placeholderText: qsTr("you@example.com")
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("密码")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: passwordField
                            width: parent.width
                            echoMode: TextInput.Password
                            clearEnabled: false
                            placeholderText: qsTr("••••••••")
                            onAccepted: page.submitLogin()
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("两步验证码（可选）")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: totpField
                            width: 180
                            placeholderText: qsTr("6 位数字")
                            maximumLength: 6
                            inputMethodHints: Qt.ImhDigitsOnly
                            onAccepted: page.submitLogin()
                        }
                    }

                    Row {
                        width: parent.width
                        spacing: 12

                        Button {
                            text: page.busy ? qsTr("登录中…") : qsTr("登录")
                            implicitWidth: 120
                            enabled: !page.busy
                                     && serverField.text.trim().length > 0
                                     && emailField.text.trim().length > 0
                                     && passwordField.text.length > 0
                            backgroundColor: enabled ? UiTokens.accent : UiTokens.surfaceAlt
                            textColor: enabled ? UiTokens.textOnAccent : UiTokens.textDisabled
                            onClicked: page.submitLogin()
                        }

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            visible: page.busy
                            text: qsTr("正在连接服务器…")
                            typography: Typography.Caption
                            color: UiTokens.textMuted
                        }
                    }

                    Rectangle {
                        width: parent.width
                        height: 1
                        color: UiTokens.divider
                    }

                    Row {
                        width: parent.width
                        spacing: 16

                        Button {
                            id: openRegisterButton
                            text: qsTr("注册账号")
                            implicitWidth: 96
                            enabled: !page.busy
                            textColor: UiTokens.accent
                            background: Rectangle {
                                radius: UiTokens.radiusControl
                                color: openRegisterButton.hovered ? Qt.alpha(UiTokens.accent, 0.10)
                                                                  : "transparent"
                                border.width: 1
                                border.color: Qt.alpha(UiTokens.accent, 0.45)
                            }
                            onClicked: page.openRegister()
                        }

                        Button {
                            id: openForgotButton
                            text: qsTr("忘记密码")
                            implicitWidth: 96
                            enabled: !page.busy
                            textColor: UiTokens.textSecondary
                            background: Rectangle {
                                radius: UiTokens.radiusControl
                                color: openForgotButton.hovered ? UiTokens.surfaceHover : "transparent"
                                border.width: 1
                                border.color: UiTokens.border
                            }
                            onClicked: page.openForgot()
                        }

                        Text {
                            anchors.verticalCenter: parent.verticalCenter
                            visible: page.registration === "closed"
                            text: qsTr("这个服务器已关闭自助注册")
                            typography: Typography.Caption
                            color: UiTokens.textMuted
                        }
                    }
                }
            }

            // ===== 未登录：注册 =====
            Rectangle {
                width: parent.width
                visible: !page.signedIn && page.formMode === "register"
                height: visible ? registerCol.implicitHeight + 40 : 0
                radius: UiTokens.radiusCard
                color: UiTokens.surface
                border.width: 1
                border.color: UiTokens.border

                Column {
                    id: registerCol
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.top: parent.top
                    anchors.margins: 20
                    spacing: 14

                    Text {
                        text: qsTr("注册账号")
                        typography: Typography.Body
                        font.pixelSize: UiTokens.fontSectionTitle
                        font.weight: UiTokens.weightStrong
                        color: UiTokens.textPrimary
                    }

                    Text {
                        width: parent.width
                        text: !page.registrationReady
                              ? (registerServerField.text.trim().length === 0
                                 ? qsTr("先填服务器地址，再读取是否可以自助注册。")
                                 : qsTr("正在读取服务器的注册开关…"))
                              : (page.registrationOpen
                                 ? qsTr("注册成功后不会自动登录，回到登录页用刚才的邮箱和密码登录即可。")
                                 : qsTr("这个服务器没有开放自助注册，请联系管理员开通账号。"))
                        typography: Typography.Caption
                        font.pixelSize: UiTokens.fontCaption
                        lineHeight: UiTokens.lineCaption
                        color: page.registrationReady && !page.registrationOpen
                               ? UiTokens.warning : UiTokens.textSecondary
                        wrapMode: Text.WordWrap
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("服务器地址")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: registerServerField
                            width: parent.width
                            text: account ? account.server : ""
                            placeholderText: qsTr("https://你的信令服务器")
                            onTextChanged: page.scheduleAuthConfigCheck()
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("邮箱")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: registerEmailField
                            width: parent.width
                            text: account ? account.email : ""
                            placeholderText: qsTr("you@example.com")
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("密码（至少 8 位）")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: registerPasswordField
                            width: parent.width
                            echoMode: TextInput.Password
                            clearEnabled: false
                            placeholderText: qsTr("••••••••")
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        visible: page.inviteRequired || (account ? account.inviteCodes : false)
                        Text {
                            text: qsTr("邀请码")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: inviteField
                            width: parent.width
                            placeholderText: qsTr("管理员发的邀请码")
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        visible: account ? account.emailVerificationRequired : false
                        Text {
                            text: qsTr("邮箱验证码")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        Row {
                            width: parent.width
                            spacing: 10
                            TextField {
                                id: emailCodeField
                                width: Math.max(120, parent.width - sendCodeButton.width - 10)
                                placeholderText: qsTr("6 位数字")
                                maximumLength: 6
                                inputMethodHints: Qt.ImhDigitsOnly
                            }
                            Button {
                                id: sendCodeButton
                                text: qsTr("发送验证码")
                                implicitWidth: 108
                                height: 36
                                enabled: !page.busy
                                         && registerServerField.text.trim().length > 0
                                         && registerEmailField.text.trim().length > 0
                                textColor: UiTokens.textPrimary
                                background: Rectangle {
                                    radius: UiTokens.radiusControl
                                    color: sendCodeButton.hovered ? UiTokens.surfaceHover : "transparent"
                                    border.width: 1
                                    border.color: UiTokens.border
                                }
                                onClicked: page.sendRegisterCode()
                            }
                        }
                    }

                    Row {
                        width: parent.width
                        spacing: 12

                        Button {
                            id: registerButton
                            text: page.busy ? qsTr("注册中…") : qsTr("注册")
                            implicitWidth: 120
                            enabled: !page.busy
                                     && page.registrationOpen
                                     && registerServerField.text.trim().length > 0
                                     && registerEmailField.text.trim().length > 0
                                     && registerPasswordField.text.length >= 8
                                     && (!page.inviteRequired || inviteField.text.trim().length > 0)
                                     && (!account || !account.emailVerificationRequired
                                         || emailCodeField.text.trim().length > 0)
                            backgroundColor: enabled ? UiTokens.accent : UiTokens.surfaceAlt
                            textColor: enabled ? UiTokens.textOnAccent : UiTokens.textDisabled
                            onClicked: page.submitRegister()
                        }

                        Button {
                            id: backToLoginButton
                            text: qsTr("返回登录")
                            implicitWidth: 104
                            textColor: UiTokens.textSecondary
                            background: Rectangle {
                                radius: UiTokens.radiusControl
                                color: backToLoginButton.hovered ? UiTokens.surfaceHover : "transparent"
                                border.width: 1
                                border.color: UiTokens.border
                            }
                            onClicked: page.formMode = "login"
                        }
                    }
                }
            }

            // ===== 未登录：忘记密码 =====
            Rectangle {
                width: parent.width
                visible: !page.signedIn && page.formMode === "forgot"
                height: visible ? forgotCol.implicitHeight + 40 : 0
                radius: UiTokens.radiusCard
                color: UiTokens.surface
                border.width: 1
                border.color: UiTokens.border

                Column {
                    id: forgotCol
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.top: parent.top
                    anchors.margins: 20
                    spacing: 14

                    Text {
                        text: qsTr("找回密码")
                        typography: Typography.Body
                        font.pixelSize: UiTokens.fontSectionTitle
                        font.weight: UiTokens.weightStrong
                        color: UiTokens.textPrimary
                    }

                    Text {
                        width: parent.width
                        text: qsTr("输入账号邮箱，服务器会发送一封重置密码的邮件。为了避免泄露账号是否存在，无论邮箱是否注册都会提示已发送。")
                        typography: Typography.Caption
                        font.pixelSize: UiTokens.fontCaption
                        lineHeight: UiTokens.lineCaption
                        color: UiTokens.textSecondary
                        wrapMode: Text.WordWrap
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("服务器地址")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: forgotServerField
                            width: parent.width
                            text: account ? account.server : ""
                            placeholderText: qsTr("https://你的信令服务器")
                        }
                    }

                    Column {
                        width: parent.width
                        spacing: 6
                        Text {
                            text: qsTr("邮箱")
                            typography: Typography.Caption
                            color: UiTokens.textSecondary
                        }
                        TextField {
                            id: forgotEmailField
                            width: parent.width
                            text: account ? account.email : ""
                            placeholderText: qsTr("you@example.com")
                        }
                    }

                    Row {
                        width: parent.width
                        spacing: 12

                        Button {
                            id: forgotButton
                            text: page.busy ? qsTr("发送中…") : qsTr("发送重置邮件")
                            implicitWidth: 132
                            enabled: !page.busy
                                     && forgotServerField.text.trim().length > 0
                                     && forgotEmailField.text.trim().length > 0
                            backgroundColor: enabled ? UiTokens.accent : UiTokens.surfaceAlt
                            textColor: enabled ? UiTokens.textOnAccent : UiTokens.textDisabled
                            onClicked: page.submitForgot()
                        }

                        Button {
                            id: forgotBackButton
                            text: qsTr("返回登录")
                            implicitWidth: 104
                            textColor: UiTokens.textSecondary
                            background: Rectangle {
                                radius: UiTokens.radiusControl
                                color: forgotBackButton.hovered ? UiTokens.surfaceHover : "transparent"
                                border.width: 1
                                border.color: UiTokens.border
                            }
                            onClicked: page.formMode = "login"
                        }
                    }
                }
            }

            // ===== 已登录：账号状态 =====
            Rectangle {
                width: parent.width
                visible: page.signedIn
                height: visible ? accountRow.implicitHeight + 36 : 0
                radius: UiTokens.radiusCard
                color: UiTokens.surface
                border.width: 1
                border.color: UiTokens.border

                Row {
                    id: accountRow
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.leftMargin: 20
                    anchors.rightMargin: 20
                    spacing: 14

                    Rectangle {
                        width: 40
                        height: 40
                        radius: 20
                        color: Qt.alpha(UiTokens.accent, 0.16)
                        Text {
                            anchors.centerIn: parent
                            text: account && account.email.length > 0
                                  ? account.email.substr(0, 1).toUpperCase() : "?"
                            font.pixelSize: 18
                            font.weight: UiTokens.weightStrong
                            color: UiTokens.accent
                        }
                    }

                    Column {
                        width: Math.max(120, parent.width - 40 - actions.width - 28)
                        anchors.verticalCenter: parent.verticalCenter
                        spacing: 3

                        Text {
                            width: parent.width
                            text: account ? account.email : ""
                            typography: Typography.Body
                            font.pixelSize: UiTokens.fontSectionTitle
                            font.weight: UiTokens.weightStrong
                            color: UiTokens.textPrimary
                            elide: Text.ElideRight
                        }

                        Text {
                            width: parent.width
                            text: (account ? account.server : "") + qsTr(" · 已登录")
                            typography: Typography.Caption
                            font.pixelSize: UiTokens.fontCaption
                            color: UiTokens.textSecondary
                            elide: Text.ElideMiddle
                        }
                    }

                    Row {
                        id: actions
                        anchors.verticalCenter: parent.verticalCenter
                        spacing: 8

                        Button {
                            id: refreshButton
                            text: qsTr("刷新")
                            implicitWidth: 76
                            enabled: !page.busy
                            textColor: UiTokens.textPrimary
                            background: Rectangle {
                                radius: UiTokens.radiusControl
                                color: refreshButton.hovered ? UiTokens.surfaceHover : "transparent"
                                border.width: 1
                                border.color: UiTokens.border
                            }
                            onClicked: if (account) account.refresh()
                        }

                        Button {
                            id: logoutButton
                            text: qsTr("退出登录")
                            implicitWidth: 92
                            enabled: !page.busy
                            textColor: UiTokens.danger
                            background: Rectangle {
                                radius: UiTokens.radiusControl
                                color: logoutButton.hovered ? Qt.alpha(UiTokens.danger, 0.10) : "transparent"
                                border.width: 1
                                border.color: Qt.alpha(UiTokens.danger, 0.45)
                            }
                            onClicked: if (account) account.logout()
                        }
                    }
                }
            }

            // ===== 已登录：设备管理 =====
            Column {
                width: parent.width
                visible: page.signedIn
                spacing: 10

                Row {
                    width: parent.width
                    spacing: 8

                    Text {
                        anchors.verticalCenter: parent.verticalCenter
                        text: qsTr("账号设备")
                        typography: Typography.Body
                        font.pixelSize: UiTokens.fontSectionTitle
                        font.weight: UiTokens.weightStrong
                        color: UiTokens.textPrimary
                    }

                    Text {
                        anchors.verticalCenter: parent.verticalCenter
                        text: page.devices.length + qsTr(" 台")
                        typography: Typography.Caption
                        color: UiTokens.textMuted
                    }

                    Item { width: Math.max(0, parent.width - 220); height: 1 }

                    Button {
                        id: manageRefresh
                        text: qsTr("刷新列表")
                        implicitWidth: 96
                        enabled: !page.busy
                        textColor: UiTokens.textSecondary
                        background: Rectangle {
                            radius: UiTokens.radiusControl
                            color: manageRefresh.hovered ? UiTokens.surfaceHover : "transparent"
                            border.width: 1
                            border.color: UiTokens.border
                        }
                        onClicked: if (account) account.refresh()
                    }
                }

                Text {
                    width: parent.width
                    visible: page.devices.length === 0
                    text: page.busy ? qsTr("正在读取账号设备…")
                                    : qsTr("这个账号下还没有设备。在要控制的那台机器上登录同一个账号即可。")
                    typography: Typography.Caption
                    color: UiTokens.textSecondary
                    wrapMode: Text.WordWrap
                }

                Rectangle {
                    width: parent.width
                    visible: page.devices.length > 0
                    height: deviceList.implicitHeight + 8
                    radius: UiTokens.radiusCard
                    color: UiTokens.surface
                    border.width: 1
                    border.color: UiTokens.border

                    Column {
                        id: deviceList
                        anchors.left: parent.left
                        anchors.right: parent.right
                        anchors.top: parent.top
                        anchors.margins: 4

                        Repeater {
                            model: page.devices

                            Item {
                                width: deviceList.width
                                height: 58

                                Row {
                                    anchors.left: parent.left
                                    anchors.right: parent.right
                                    anchors.verticalCenter: parent.verticalCenter
                                    anchors.leftMargin: 14
                                    anchors.rightMargin: 18
                                    spacing: 12

                                    Rectangle {
                                        anchors.verticalCenter: parent.verticalCenter
                                        width: 8
                                        height: 8
                                        radius: 4
                                        color: modelData.online ? UiTokens.success : UiTokens.textDisabled
                                    }

                                    Column {
                                        width: Math.max(120, parent.width - revokeButton.width - 220)
                                        anchors.verticalCenter: parent.verticalCenter
                                        spacing: 2

                                        Text {
                                            width: parent.width
                                            text: modelData.name && modelData.name.length > 0
                                                  ? modelData.name : qsTr("未命名设备")
                                            typography: Typography.Body
                                            color: UiTokens.textPrimary
                                            elide: Text.ElideRight
                                        }

                                        Text {
                                            width: parent.width
                                            text: qsTr("ID ") + page.shortId(modelData.id)
                                            typography: Typography.Caption
                                            color: UiTokens.textMuted
                                            elide: Text.ElideRight
                                        }
                                    }

                                    Text {
                                        anchors.verticalCenter: parent.verticalCenter
                                        text: modelData.online ? qsTr("在线") : qsTr("离线")
                                        typography: Typography.Caption
                                        color: modelData.online ? UiTokens.success : UiTokens.textMuted
                                    }

                                    Text {
                                        anchors.verticalCenter: parent.verticalCenter
                                        width: 92
                                        text: page.agoText(modelData.lastSeen)
                                        typography: Typography.Caption
                                        color: UiTokens.textMuted
                                        elide: Text.ElideRight
                                    }

                                    Button {
                                        id: revokeButton
                                        anchors.verticalCenter: parent.verticalCenter
                                        text: qsTr("移除")
                                        implicitWidth: 64
                                        height: 30
                                        enabled: !page.busy
                                        textColor: UiTokens.textSecondary
                                        background: Rectangle {
                                            radius: UiTokens.radiusControl
                                            color: revokeButton.hovered ? UiTokens.surfaceHover : "transparent"
                                            border.width: 1
                                            border.color: UiTokens.border
                                        }
                                        onClicked: {
                                            removeAccountDevice.deviceId = modelData.id;
                                            removeAccountDevice.open();
                                        }
                                    }
                                }

                                Rectangle {
                                    anchors.left: parent.left
                                    anchors.right: parent.right
                                    anchors.bottom: parent.bottom
                                    height: 1
                                    color: UiTokens.divider
                                    visible: index < page.devices.length - 1
                                }
                            }
                        }
                    }
                }
            }

            Text {
                width: parent.width
                visible: !page.signedIn && account && account.authNotice.length > 0
                text: account ? account.authNotice : ""
                typography: Typography.Caption
                color: UiTokens.success
                wrapMode: Text.WordWrap
            }

            Text {
                width: parent.width
                visible: account && account.error.length > 0
                text: account ? account.error : ""
                typography: Typography.Caption
                color: UiTokens.danger
                wrapMode: Text.WordWrap
            }

            Text {
                width: parent.width
                visible: account && account.hint.length > 0
                text: account ? account.hint : ""
                typography: Typography.Caption
                color: UiTokens.warning
                wrapMode: Text.WordWrap
            }

            Item { width: 1; height: 8 }
        }
    }

    Timer {
        id: authConfigTimer
        interval: 700
        repeat: false
        onTriggered: page.runAuthConfigCheck()
    }

    Component.onCompleted: {
        if (!page.signedIn && account && account.server.length > 0) {
            page.configServer = account.server;
            account.checkAuthConfig(account.server);
        }
    }

    Connections {
        target: account
        ignoreUnknownSignals: true

        function onStateChanged() {
            // 账号/服务器变化时重置注册与找回卡的预填值，避免串号。
            registerServerField.text = account ? account.server : "";
            registerEmailField.text = account ? account.email : "";
            forgotServerField.text = account ? account.server : "";
            forgotEmailField.text = account ? account.email : "";
            if (page.signedIn) {
                passwordField.text = "";
                page.formMode = "login";
            }
        }

        // 读配置期间地址又改：旧响应回来时按当前地址再读一次，否则注册按钮停在「未就绪」。
        function onAuthConfigChanged() {
            if (page.formMode === "register" && !page.busy)
                page.runAuthConfigCheck();
        }

        function onRegisterFinished(ok) {
            if (ok) {
                registerPasswordField.text = "";
                emailCodeField.text = "";
                page.formMode = "login";
            }
        }
    }
}
