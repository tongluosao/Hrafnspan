#pragma once

#include <QByteArray>
#include <QElapsedTimer>
#include <QJsonArray>
#include <QJsonObject>
#include <QList>
#include <QObject>
#include <QProcess>
#include <QString>
#include <QStringList>

#include <memory>

class QSettings;
class QTimer;

// 账号桥：外壳里唯一处理账号的地方，登录/刷新/导入都调 hrafnspan-viewer 的 --account-* 子命令（--json 单行输出）。
// 密码只进 QProcess 参数，绝不进日志、设置文件或任何 qInfo/qWarning。
class AccountBridge : public QObject
{
    Q_OBJECT
    // signed-out / signing-in / signed-in；设备刷新失败不回退到 signed-out。
    Q_PROPERTY(QString state READ state NOTIFY stateChanged)
    Q_PROPERTY(bool signedIn READ signedIn NOTIFY stateChanged)
    Q_PROPERTY(bool busy READ busy NOTIFY busyChanged)
    // 表单初值（上次登录的服务器与邮箱）：只存这两个，密码永远不落盘。
    Q_PROPERTY(QString server READ server NOTIFY formChanged)
    Q_PROPERTY(QString email READ email NOTIFY formChanged)
    // 设备列表紧凑 JSON（QML 自己 parse）：[{id,name,online,lastSeen(毫秒),addr,endpoints[]}]；用字符串避免 Qt 6.8 容器序列化坑。
    Q_PROPERTY(QString devicesJson READ devicesJson NOTIFY devicesChanged)
    Q_PROPERTY(int deviceCount READ deviceCount NOTIFY devicesChanged)
    // 账号设备表紧凑 JSON（分页抓全，每页 200、最多 50 页；含 revoked/email/pubkeyFingerprint）。
    // addr 只在按 id 问过 /api/devices 后有值；addrNote 说明为什么没有地址。
    Q_PROPERTY(QString accountDevicesJson READ accountDevicesJson NOTIFY accountDevicesChanged)
    // 服务端报的总台数（可能大于 accountDeviceCount：上限保护会截断）。
    Q_PROPERTY(int accountDeviceTotal READ accountDeviceTotal NOTIFY accountDevicesChanged)
    Q_PROPERTY(int accountDeviceCount READ accountDeviceCount NOTIFY accountDevicesChanged)
    // 导入区提示（读表失败/导入结果/缺地址），与 hint 分开，两件事同时发生时不互相覆盖。
    Q_PROPERTY(QString importHint READ importHint NOTIFY importHintChanged)
    // 给用户看的失败原因（中文），空串表示当前没有错误。
    Q_PROPERTY(QString error READ error NOTIFY errorChanged)
    // 点设备时的就地提示（例如「该设备暂未上报地址」）；点设备不是失败，不放 error。
    Q_PROPERTY(QString hint READ hint NOTIFY hintChanged)
    // 注册可用性：unknown / bootstrap / open / invite / closed（GET /api/auth/config）。
    Q_PROPERTY(QString registrationMode READ registrationMode NOTIFY authConfigChanged)
    Q_PROPERTY(bool inviteCodes READ inviteCodes NOTIFY authConfigChanged)
    Q_PROPERTY(bool emailVerificationRequired READ emailVerificationRequired NOTIFY authConfigChanged)
    // 注册/找回密码的一次性提示（成功也走这里，error 只放失败）。
    Q_PROPERTY(QString authNotice READ authNotice NOTIFY authNoticeChanged)
    // 邮箱验证码 challengeId；有值时界面显示验证码输入框。
    Q_PROPERTY(QString registrationChallenge READ registrationChallenge NOTIFY registrationChallengeChanged)

public:
    explicit AccountBridge(QString viewerPath, QObject *parent = nullptr);
    ~AccountBridge() override;

    QString state() const { return m_state; }
    bool signedIn() const { return m_state == QStringLiteral("signed-in"); }
    bool busy() const { return m_busy; }
    QString server() const { return m_server; }
    QString email() const { return m_email; }
    QString devicesJson() const;
    int deviceCount() const { return int(m_devices.size()); }
    QString accountDevicesJson() const { return m_accountDevicesJson; }
    int accountDeviceTotal() const { return m_accountDeviceTotal; }
    int accountDeviceCount() const { return int(m_accountDeviceRows.size()); }
    QString importHint() const { return m_importHint; }
    QString error() const { return m_error; }
    QString hint() const { return m_hint; }
    QString registrationMode() const { return m_registrationMode; }
    bool inviteCodes() const { return m_inviteCodes; }
    bool emailVerificationRequired() const { return m_emailVerificationRequired; }
    QString authNotice() const { return m_authNotice; }
    QString registrationChallenge() const { return m_registrationChallenge; }

    void setViewerPath(const QString &path) { m_viewerPath = path; }
    // 身份文件：契约里 --account-devices 靠它找回已存 cookie，必须与控制端用同一个。
    void setIdentityPath(const QString &path);
    // 未显式设置时用控制端默认落点 %LOCALAPPDATA%/Hrafnspan/client.bin——指向别的文件等于另起一个会话。
    QString identityFilePath() const;
    // 预填服务器/邮箱（--account-server/--account-email 与界面输入框共用）。
    void setPrefill(const QString &server, const QString &email);

    // 登录；totp 为空表示没开两步验证。参数不用默认值：QML 按参数个数匹配，缺参数会运行期报错。
    Q_INVOKABLE void login(const QString &server, const QString &email, const QString &password,
                           const QString &totp);
    // 退出登录：清掉本机保存的登录态与设备缓存。
    Q_INVOKABLE void logout();
    // 重新拉设备列表（复用已存 cookie）；未登录时什么也不做。
    Q_INVOKABLE void refresh();
    // 仅在距离上次成功刷新超过 minAgeMs 时才刷新（切回前台/断开会话后复用，避免重复请求）。
    Q_INVOKABLE void refreshIfStale(int minAgeMs = 30000);
    Q_INVOKABLE void revokeDevice(const QString &id);
    // 重新读账号设备表（分页抓全）；登录成功后自动调一次，这里给「刷新列表」按钮用。
    Q_INVOKABLE void refreshAccountDevices();
    // 设备列表与账号设备表各刷一次：两条命令共用一个 QProcess，所以串行执行。
    Q_INVOKABLE void refreshAll();
    // 导入勾选设备：idsCsv 为逗号分隔 id；按 id 问 /api/devices 取地址，拿不到就如实标注，绝不编地址。
    Q_INVOKABLE void importDevices(const QString &idsCsv);
    // 读服务端注册开关（匿名 GET /api/auth/config）；打开注册表单前刷新。
    Q_INVOKABLE void checkAuthConfig(const QString &server);
    // 注册新账号；不自动登录（服务端注册接口不下发会话）。
    Q_INVOKABLE void registerAccount(const QString &server, const QString &email,
                                     const QString &password, const QString &inviteCode,
                                     const QString &emailChallengeId, const QString &emailCode);
    // 发送注册邮箱验证码，成功后在 registrationChallenge 里给出 challengeId。
    Q_INVOKABLE void requestRegistrationCode(const QString &server, const QString &email,
                                             const QString &inviteCode);
    // 忘记密码：服务端永远 200，界面只提示「如果邮箱存在，重置邮件已发送」。
    Q_INVOKABLE void requestPasswordReset(const QString &server, const QString &email);
    // 清掉注册/找回密码的一次性提示（切换表单时用）。
    Q_INVOKABLE void clearAuthNotice();
    // 点第 index 台设备：有地址发 connectRequested，没有只设 hint，不假装能连。
    Q_INVOKABLE void activateDevice(int index);

signals:
    void stateChanged();
    void busyChanged();
    void formChanged();
    void devicesChanged();
    void accountDevicesChanged();
    void importHintChanged();
    void errorChanged();
    void hintChanged();
    void authConfigChanged();
    void authNoticeChanged();
    void registrationChallengeChanged();
    // 一次注册尝试结束（成功也发；成功后由界面切回登录）。
    void registerFinished(bool ok);
    // 上层据此发起连接（与首页点卡片同一路径）；保留给导入的直连设备。
    void connectRequested(const QString &address);
    // 点账号设备：只带 id 与显示名，控制端用已保存会话建信令会话，不靠地址。
    void accountConnectRequested(const QString &id, const QString &name);
    // 一次登录尝试结束（自动化等这个信号再点设备）。
    void loginFinished(bool ok);
    // 拿到可拨地址：上层调 viewer.addDevice 收进本机列表；桥不认识 ViewerBridge。
    void deviceImportable(const QString &id, const QString &address, const QString &name);
    // 一次导入收尾：imported = 拿到地址并已发出的台数，missing = 没有可拨地址的台数。
    void importFinished(int imported, int missing);

private slots:
    void onFinished(int exitCode, QProcess::ExitStatus status);
    void onTimeout();

private:
    // 一次子进程调用；purpose 只用于日志（login / devices / table / import），不含密码。
    void run(const QStringList &args, const QString &purpose);
    // run() 一次只能有一个子进程：登录撞上刷新时排队，不能静默丢掉用户的登录点击。
    void startQueuedLogin();
    // 服务端明确不认 Cookie（401/no-session）时把外壳的已登录也撤掉，网络类失败不动登录态。
    // 返回 true 表示本次失败已把状态切回未登录。
    bool dropExpiredSession(const QJsonObject &reply);
    void finishWithError(const QString &message, const char *kind);
    void applyDevices(const QJsonArray &devices);
    void applyAccountDevices(const QJsonArray &devices, int total);
    void applyImportChunk(const QJsonObject &obj);
    void startNextImportChunk();
    void finishImport(bool aborted);
    // 行上补/换地址与原因；改完由 publishAccountDevices() 统一序列化并只发一次信号。
    void setRowAddress(const QString &id, const QString &address, const QString &note);
    void publishAccountDevices();
    void clearAccountDevices();
    QJsonObject rowById(const QString &id) const;
    void setState(const QString &state);
    void setBusy(bool busy);
    void setError(const QString &text);
    void setHint(const QString &text);
    void setImportHint(const QString &text);
    void setAuthNotice(const QString &text);
    void loadSettings();
    void saveLogin(const QString &server, const QString &email, bool authenticated = true);
    std::unique_ptr<QSettings> m_settings;

    QProcess m_proc;
    QByteArray m_out;
    QByteArray m_err;
    QString m_purpose;
    QStringList m_queuedLoginArgs;
    QString m_viewerPath;
    QString m_identityPath;
    QTimer *m_timeout = nullptr;

    QString m_state = QStringLiteral("signed-out");
    bool m_busy = false;
    QString m_server;
    QString m_email;
    QString m_error;
    QString m_hint;
    // 注册请求里的服务器/邮箱：成功后回填登录表单，用户不用再抄一遍。
    QString m_authServer;
    QString m_authEmail;
    QString m_registrationMode = QStringLiteral("unknown");
    bool m_inviteCodes = false;
    bool m_emailVerificationRequired = false;
    QString m_authNotice;
    QString m_registrationChallenge;
    QString m_devicesJson = QStringLiteral("[]");
    QList<QJsonObject> m_devices;

    QString m_accountDevicesJson = QStringLiteral("[]");
    QList<QJsonObject> m_accountDeviceRows;
    int m_accountDeviceTotal = 0;
    QString m_importHint;
    // refreshAll() 的第二步：设备列表刷完就补账号设备表。
    bool m_tableAfterDevices = false;
    QElapsedTimer m_lastRefreshTimer;
    // 导入分批状态（CLI 单次上限 50 台，见 account_cli.rs MAX_ADDRESS_LOOKUPS）；结束后清零。
    QStringList m_importIds;
    int m_importCursor = 0;
    int m_importedOk = 0;
    int m_importMissing = 0;
};
