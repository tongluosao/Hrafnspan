#include "account_bridge.h"
#include "viewer_launch.h"

#include <QCoreApplication>
#include <QDateTime>
#include <QDebug>
#include <QFile>
#include <QFile>
#include <QFileInfo>
#include <QJsonDocument>
#include <QJsonValue>
#include <QSettings>
#include <QSignalBlocker>
#include <QTimer>

namespace {

// 与 ViewerBridge 共用设置文件；HRAFNSPAN_SETTINGS 可指到临时文件，验证脚本靠它隔离。
std::unique_ptr<QSettings> makeSettings()
{
    const QString override = qEnvironmentVariable("HRAFNSPAN_SETTINGS").trimmed();
    if (!override.isEmpty())
        return std::make_unique<QSettings>(override, QSettings::IniFormat);
    return std::make_unique<QSettings>(QSettings::IniFormat, QSettings::UserScope,
                                      QStringLiteral("Hrafnspan"), QStringLiteral("Shell"));
}

// 子命令上限 25 秒：服务端慢时基本就是连不通，不设上限界面会永远停在「正在登录」。
constexpr int kRunTimeoutMs = 25000;

// 控制端单次最多解析 50 台地址（account_cli.rs MAX_ADDRESS_LOOKUPS），超出由桥分批。
constexpr int kMaxImportBatch = 50;

// 账号错误分类（用于日志/脚本断言）与中文文案：分类看英文关键词/状态码。
const char *accountErrorKind(const QString &raw)
{
    const QString t = raw.toLower();
    if (t.contains(QStringLiteral("invalid credentials")) || t.contains(QStringLiteral("invalid_credentials"))
        || t.contains(QStringLiteral("邮箱或密码")) || t.contains(QStringLiteral("401"))
        || t.contains(QStringLiteral("unauthorized")))
        return "credentials";
    if (t.contains(QStringLiteral("totp")) || t.contains(QStringLiteral("两步"))
        || t.contains(QStringLiteral("验证码")))
        return "totp";
    if (t.contains(QStringLiteral("429")) || t.contains(QStringLiteral("rate limit"))
        || t.contains(QStringLiteral("频繁")))
        return "rate";
    if (t.contains(QStringLiteral("refused")) || t.contains(QStringLiteral("10061"))
        || t.contains(QStringLiteral("无法连接")) || t.contains(QStringLiteral("connect error")))
        return "network";
    if (t.contains(QStringLiteral("timed out")) || t.contains(QStringLiteral("timeout"))
        || t.contains(QStringLiteral("超时")))
        return "timeout";
    if (t.contains(QStringLiteral("没有已保存")) || t.contains(QStringLiteral("未登录"))
        || t.contains(QStringLiteral("no session")) || t.contains(QStringLiteral("no saved")))
        return "no-session";
    if (t.contains(QStringLiteral("500")) || t.contains(QStringLiteral("502"))
        || t.contains(QStringLiteral("503")) || t.contains(QStringLiteral("服务器")))
        return "server";
    return "unknown";
}

QString friendlyAccountError(const QString &raw)
{
    auto T = [](const char *s) { return QCoreApplication::translate("AccountBridge", s); };
    const QString text = raw.trimmed();
    if (text.isEmpty())
        return T("登录失败：控制端没有给出原因（详细原因见日志）");

    const QString kind = QString::fromLatin1(accountErrorKind(text));
    if (kind == QLatin1String("credentials"))
        return T("邮箱或密码不对：确认大小写，必要时先在网页端试一次");
    if (kind == QLatin1String("totp"))
        return T("需要两步验证码：把验证器上当前那 6 位数字填进 TOTP");
    if (kind == QLatin1String("rate"))
        return T("尝试太频繁：等一分钟再试（连续输错会临时锁定）");
    if (kind == QLatin1String("network"))
        return T("连不上服务器：确认地址写全了（含 http:// 或 https://）且本机能上网");
    if (kind == QLatin1String("timeout"))
        return T("服务器没有响应：检查地址与网络后再试一次");
    if (kind == QLatin1String("no-session"))
        return T("本机还没有可复用的登录：先在这页登录一次");
    if (kind == QLatin1String("server"))
        return T("服务器出错了：稍后重试；一直这样说明服务端在维护");
    if (kind == QLatin1String("no-viewer"))
        return viewerMissingMessage();
    // 原文本身就是给人看的中文（信令层已翻译）就原样显示。
    for (const QChar ch : text) {
        if (ch.unicode() >= 0x4E00 && ch.unicode() <= 0x9FFF)
            return text;
    }
    return T("登录失败：检查邮箱、密码与服务器地址（详细原因见日志）");
}

// 读表/导入的失败文案不复用登录那句：它们与密码无关，多数是会话过期或设备已吊销。
QString friendlyTableError(const QString &raw)
{
    auto T = [](const char *s) { return QCoreApplication::translate("AccountBridge", s); };
    const QString text = raw.trimmed();
    if (text.isEmpty())
        return T("账号设备表读取失败：控制端没有给出原因（详细原因见日志）");
    const QString kind = QString::fromLatin1(accountErrorKind(text));
    if (kind == QLatin1String("no-session") || kind == QLatin1String("credentials"))
        return T("未登录或会话已过期：先在这页重新登录一次");
    if (kind == QLatin1String("network"))
        return T("连不上服务器：确认地址写全了（含 http:// 或 https://）且本机能上网");
    if (kind == QLatin1String("timeout"))
        return T("服务器没有响应：稍后重试");
    if (kind == QLatin1String("server"))
        return T("服务器出错了：稍后重试；一直这样说明服务端在维护");
    if (kind == QLatin1String("no-viewer"))
        return viewerMissingMessage();
    // 信令层的中文原文（如「账号下找不到这台设备」）直接带给用户。
    for (const QChar ch : text) {
        if (ch.unicode() >= 0x4E00 && ch.unicode() <= 0x9FFF)
            return text;
    }
    return T("账号设备表读取失败：%1").arg(text.left(200));
}

// 取最后一行能解析成 JSON 对象的 stdout：告警可能混进 stdout，按行倒查比整块 parse 稳。
QJsonObject lastJsonObject(const QByteArray &out)
{
    const QList<QByteArray> lines = out.split('\n');
    for (int i = lines.size() - 1; i >= 0; --i) {
        const QByteArray line = lines.at(i).trimmed();
        if (line.isEmpty() || !line.startsWith('{'))
            continue;
        QJsonParseError err{};
        const QJsonDocument doc = QJsonDocument::fromJson(line, &err);
        if (err.error == QJsonParseError::NoError && doc.isObject())
            return doc.object();
    }
    return {};
}

} // namespace

AccountBridge::AccountBridge(QString viewerPath, QObject *parent)
    : QObject(parent), m_settings(makeSettings()), m_viewerPath(std::move(viewerPath))
{
    m_timeout = new QTimer(this);
    m_timeout->setSingleShot(true);
    connect(m_timeout, &QTimer::timeout, this, &AccountBridge::onTimeout);
    connect(&m_proc, &QProcess::finished, this, &AccountBridge::onFinished);
    connect(&m_proc, &QProcess::errorOccurred, this, [this](QProcess::ProcessError error) {
        // FailedToStart 不会来 finished：必须在这里收尾，否则 busy 永远为 true。
        if (error != QProcess::FailedToStart)
            return;
        m_timeout->stop();
        const QString purpose = m_purpose;
        m_purpose.clear();
        setBusy(false);
        finishWithError(tr("找不到控制端程序：%1").arg(m_viewerPath), "no-viewer");
        if (purpose == QLatin1String("login")) {
            setState(QStringLiteral("signed-out"));
            emit loginFinished(false);
        }
        startQueuedLogin();
    });
    loadSettings();
}

AccountBridge::~AccountBridge()
{
    if (m_proc.state() != QProcess::NotRunning) {
        m_proc.kill();
        m_proc.waitForFinished(500);
    }
}

QString AccountBridge::devicesJson() const
{
    return m_devicesJson;
}

QString AccountBridge::identityFilePath() const
{
    if (!m_identityPath.isEmpty())
        return m_identityPath;
    const QString base = qEnvironmentVariable("LOCALAPPDATA");
    if (base.isEmpty())
        return QStringLiteral("client.bin");
    return base + QStringLiteral("/Hrafnspan/client.bin");
}

void AccountBridge::setIdentityPath(const QString &path)
{
    m_identityPath = path;
}

void AccountBridge::setPrefill(const QString &server, const QString &email)
{
    bool changed = false;
    if (!server.trimmed().isEmpty() && server != m_server) {
        m_server = server.trimmed();
        changed = true;
    }
    if (!email.trimmed().isEmpty() && email != m_email) {
        m_email = email.trimmed();
        changed = true;
    }
    if (changed)
        emit formChanged();
}

void AccountBridge::loadSettings()
{
    // 不写死默认服务器地址：尤其本机地址会让用户对着不存在的服务反复试。
    m_server = m_settings->value(QStringLiteral("account/server")).toString().trimmed();
    m_email = m_settings->value(QStringLiteral("account/email")).toString().trimmed();
    // 上次会话还在（cookie 由控制端保存）：直接进已登录态并刷新，用户不用再输密码。
    if (m_settings->value(QStringLiteral("account/saved"), false).toBool() && !m_email.isEmpty())
        m_state = QStringLiteral("signed-in");
}

void AccountBridge::saveLogin(const QString &server, const QString &email, bool authenticated)
{
    m_server = server.trimmed();
    m_email = email.trimmed();
    m_settings->setValue(QStringLiteral("account/server"), m_server);
    m_settings->setValue(QStringLiteral("account/email"), m_email);
    if (authenticated)
        m_settings->setValue(QStringLiteral("account/saved"), true);
    m_settings->sync();
    emit formChanged();
}

void AccountBridge::setState(const QString &state)
{
    if (m_state == state)
        return;
    m_state = state;
    // 回未登录就清掉设备表，否则用户会以为还能导入上一个账号的设备。
    if (m_state == QLatin1String("signed-out")) {
        m_tableAfterDevices = false;
        clearAccountDevices();
    }
    emit stateChanged();
}

void AccountBridge::setBusy(bool busy)
{
    if (m_busy == busy)
        return;
    m_busy = busy;
    emit busyChanged();
}

void AccountBridge::setError(const QString &text)
{
    if (m_error == text)
        return;
    m_error = text;
    emit errorChanged();
}

void AccountBridge::setHint(const QString &text)
{
    if (m_hint == text)
        return;
    m_hint = text;
    emit hintChanged();
}

void AccountBridge::clearAuthNotice()
{
    setAuthNotice(QString());
}

void AccountBridge::setAuthNotice(const QString &text)
{
    if (m_authNotice == text)
        return;
    m_authNotice = text;
    emit authNoticeChanged();
}

void AccountBridge::login(const QString &server, const QString &email, const QString &password,
                          const QString &totp)
{
    // 不用 m_busy 直接返回：刷新在跑时登录要排队，否则用户的登录会被静默丢掉。
    QStringList args;
    args << QStringLiteral("--account-login");
    args << QStringLiteral("--server") << server.trimmed();
    args << QStringLiteral("--email") << email.trimmed();
    args << QStringLiteral("--password") << password;
    if (!totp.trimmed().isEmpty())
        args << QStringLiteral("--totp") << totp.trimmed();
    args << QStringLiteral("--identity") << identityFilePath();
    args << QStringLiteral("--json");
    // 记住表单值（不含密码）：登录失败后重试时用户只需改密码。
    if (m_server != server.trimmed() || m_email != email.trimmed()) {
        saveLogin(server, email, false);
    }
    // 已有子进程时排队而非丢弃（典型：首页自动刷新撞上用户点登录）；排队只存参数。
    if (m_busy) {
        m_queuedLoginArgs = args;
        setState(QStringLiteral("signing-in"));
        setHint(QString());
        qInfo("account: login queued behind purpose=%s", qPrintable(m_purpose));
        return;
    }
    setState(QStringLiteral("signing-in"));
    setHint(QString());
    run(args, QStringLiteral("login"));
}

void AccountBridge::refresh()
{
    if (m_busy || !signedIn())
        return;
    QStringList args;
    args << QStringLiteral("--account-devices");
    args << QStringLiteral("--identity") << identityFilePath();
    args << QStringLiteral("--json");
    run(args, QStringLiteral("devices"));
}

void AccountBridge::refreshIfStale(int minAgeMs)
{
    if (m_busy || !signedIn())
        return;
    if (m_lastRefreshTimer.isValid() && m_lastRefreshTimer.elapsed() < minAgeMs)
        return;
    refresh();
}

void AccountBridge::checkAuthConfig(const QString &server)
{
    const QString base = server.trimmed();
    if (base.isEmpty()) {
        setAuthNotice(tr("先填服务器地址，再检查是否开放注册。"));
        return;
    }
    run({QStringLiteral("--account-auth-config"), QStringLiteral("--server"), base,
         QStringLiteral("--json")},
        QStringLiteral("auth-config"));
}

void AccountBridge::registerAccount(const QString &server, const QString &email,
                                    const QString &password, const QString &inviteCode,
                                    const QString &emailChallengeId, const QString &emailCode)
{
    m_authServer = server.trimmed();
    m_authEmail = email.trimmed();
    QStringList args{QStringLiteral("--account-register"), QStringLiteral("--server"),
                     server.trimmed(), QStringLiteral("--email"), email.trimmed(),
                     QStringLiteral("--password"), password, QStringLiteral("--json")};
    if (!inviteCode.trimmed().isEmpty())
        args << QStringLiteral("--invite-code") << inviteCode.trimmed();
    if (!emailChallengeId.trimmed().isEmpty())
        args << QStringLiteral("--email-challenge") << emailChallengeId.trimmed();
    if (!emailCode.trimmed().isEmpty())
        args << QStringLiteral("--email-code") << emailCode.trimmed();
    run(args, QStringLiteral("register"));
}

void AccountBridge::requestRegistrationCode(const QString &server, const QString &email,
                                            const QString &inviteCode)
{
    QStringList args{QStringLiteral("--account-register-email-code"), QStringLiteral("--server"),
                     server.trimmed(), QStringLiteral("--email"), email.trimmed(),
                     QStringLiteral("--json")};
    if (!inviteCode.trimmed().isEmpty())
        args << QStringLiteral("--invite-code") << inviteCode.trimmed();
    run(args, QStringLiteral("register-code"));
}

void AccountBridge::requestPasswordReset(const QString &server, const QString &email)
{
    if (server.trimmed().isEmpty() || email.trimmed().isEmpty()) {
        setAuthNotice(tr("先填服务器地址和邮箱，再点忘记密码。"));
        return;
    }
    run({QStringLiteral("--account-password-request"), QStringLiteral("--server"),
         server.trimmed(), QStringLiteral("--email"), email.trimmed(), QStringLiteral("--json")},
        QStringLiteral("password-request"));
}

void AccountBridge::refreshAll()
{
    if (m_busy || !signedIn())
        return;
    m_tableAfterDevices = true;
    refresh();
}

void AccountBridge::revokeDevice(const QString &id)
{
    if (m_busy || !signedIn() || id.isEmpty()) return;
    run({QStringLiteral("--account-revoke-device"), QStringLiteral("--device-id"), id,
         QStringLiteral("--identity"), identityFilePath(), QStringLiteral("--json")},
        QStringLiteral("revoke"));
}

void AccountBridge::refreshAccountDevices()
{
    if (m_busy || !signedIn())
        return;
    QStringList args;
    args << QStringLiteral("--account-device-table");
    args << QStringLiteral("--identity") << identityFilePath();
    args << QStringLiteral("--json");
    run(args, QStringLiteral("table"));
}

void AccountBridge::importDevices(const QString &idsCsv)
{
    if (m_busy)
        return;
    if (!signedIn()) {
        setImportHint(tr("先登录再导入设备"));
        return;
    }
    // 勾选是界面的事，「能不能导入」是契约的事：已吊销的在这里再挡一次。
    QStringList ids;
    int skippedRevoked = 0;
    for (const QString &piece : idsCsv.split(QLatin1Char(','))) {
        const QString id = piece.trimmed();
        if (id.isEmpty() || ids.contains(id))
            continue;
        const QJsonObject row = rowById(id);
        if (row.isEmpty())
            continue; // 表里已经没有这台（刚刷新过）：静默跳过，别为一条过期选项报错
        if (row.value(QStringLiteral("revoked")).toBool(false)) {
            ++skippedRevoked;
            continue;
        }
        ids.append(id);
    }
    if (ids.isEmpty()) {
        setImportHint(skippedRevoked > 0 ? tr("勾选的设备都已吊销，不能导入：吊销后的设备不再上报地址")
                                         : tr("没有勾选可导入的设备"));
        emit importFinished(0, 0);
        return;
    }
    m_importIds = ids;
    m_importCursor = 0;
    m_importedOk = 0;
    m_importMissing = 0;
    setImportHint(skippedRevoked > 0
                      ? tr("已跳过 %1 台已吊销的设备").arg(skippedRevoked)
                      : QString());
    qInfo("account: import begin ids=%d revoked-skipped=%d", int(ids.size()), skippedRevoked);
    startNextImportChunk();
}

void AccountBridge::startNextImportChunk()
{
    if (m_importCursor >= m_importIds.size()) {
        finishImport(false);
        return;
    }
    const int end = qMin(m_importCursor + kMaxImportBatch, int(m_importIds.size()));
    QStringList args;
    args << QStringLiteral("--account-device-addr");
    for (int i = m_importCursor; i < end; ++i)
        args << QStringLiteral("--device-id") << m_importIds.at(i);
    args << QStringLiteral("--identity") << identityFilePath();
    args << QStringLiteral("--json");
    m_importCursor = end;
    run(args, QStringLiteral("import"));
}

void AccountBridge::finishImport(bool aborted)
{
    const int imported = m_importedOk;
    const int missing = m_importMissing;
    m_importIds.clear();
    m_importCursor = 0;
    m_importedOk = 0;
    m_importMissing = 0;
    setBusy(false);
    if (!aborted) {
        if (imported == 0 && missing == 0)
            setImportHint(tr("这次没有可导入的设备"));
        else if (missing == 0)
            setImportHint(tr("已导入 %1 台：它们现在在本机设备列表里").arg(imported));
        else
            setImportHint(tr("已导入 %1 台，另有 %2 台暂无可拨地址（行上已标注原因）")
                              .arg(imported)
                              .arg(missing));
    }
    qInfo("account: import finished ok=%d missing=%d aborted=%d", imported, missing, aborted ? 1 : 0);
    emit importFinished(imported, missing);
}

void AccountBridge::applyImportChunk(const QJsonObject &obj)
{
    setBusy(false);
    for (const QJsonValue &value : obj.value(QStringLiteral("devices")).toArray()) {
        const QJsonObject device = value.toObject();
        const QString id = device.value(QStringLiteral("id")).toString();
        if (id.isEmpty())
            continue;
        // 地址来源与 activateDevice 一致：先 addr，再 endpoints 第一条。
        QString address = device.value(QStringLiteral("addr")).toString().trimmed();
        if (address.isEmpty()) {
            for (const QJsonValue &ep : device.value(QStringLiteral("endpoints")).toArray()) {
                const QString candidate = ep.toString().trimmed();
                if (!candidate.isEmpty()) {
                    address = candidate;
                    break;
                }
            }
        }
        if (address.isEmpty()) {
            // /api/devices 有这台但没上报地址：如实标注，不用 id 或服务器地址凑目标。
            setRowAddress(id, QString(),
                          tr("服务端没有上报可拨地址：在它那台机器上打开「本机被控」并登录同一账号"));
            ++m_importMissing;
            continue;
        }
        setRowAddress(id, address, QString());
        ++m_importedOk;
        emit deviceImportable(id, address, device.value(QStringLiteral("name")).toString());
    }
    for (const QJsonValue &value : obj.value(QStringLiteral("missing")).toArray()) {
        const QJsonObject miss = value.toObject();
        const QString id = miss.value(QStringLiteral("id")).toString();
        if (id.isEmpty())
            continue;
        QString note = miss.value(QStringLiteral("error")).toString().trimmed();
        if (note.isEmpty())
            note = tr("服务端没有给出这台设备的地址");
        setRowAddress(id, QString(), note);
        ++m_importMissing;
    }
    publishAccountDevices();
    if (m_importCursor < m_importIds.size())
        startNextImportChunk();
    else
        finishImport(false);
}

QJsonObject AccountBridge::rowById(const QString &id) const
{
    for (const QJsonObject &row : m_accountDeviceRows) {
        if (row.value(QStringLiteral("id")).toString() == id)
            return row;
    }
    return {};
}

void AccountBridge::setRowAddress(const QString &id, const QString &address, const QString &note)
{
    for (int i = 0; i < m_accountDeviceRows.size(); ++i) {
        QJsonObject row = m_accountDeviceRows.at(i);
        if (row.value(QStringLiteral("id")).toString() != id)
            continue;
        row.insert(QStringLiteral("addr"), address);
        row.insert(QStringLiteral("addrNote"), note);
        m_accountDeviceRows[i] = row;
        return;
    }
}

void AccountBridge::publishAccountDevices()
{
    QJsonArray compact;
    for (const QJsonObject &row : m_accountDeviceRows)
        compact.append(row);
    const QString json = QString::fromUtf8(QJsonDocument(compact).toJson(QJsonDocument::Compact));
    const bool changed = (json != m_accountDevicesJson);
    m_accountDevicesJson = json;
    if (changed)
        emit accountDevicesChanged();
}

void AccountBridge::clearAccountDevices()
{
    const bool hadRows = !m_accountDeviceRows.isEmpty();
    m_accountDeviceRows.clear();
    m_accountDeviceTotal = 0;
    setImportHint(QString());
    if (hadRows || m_accountDevicesJson != QLatin1String("[]")) {
        m_accountDevicesJson = QStringLiteral("[]");
        emit accountDevicesChanged();
    }
}

void AccountBridge::applyAccountDevices(const QJsonArray &devices, int total)
{
    m_accountDeviceRows.clear();
    for (const QJsonValue &value : devices) {
        const QJsonObject item = value.toObject();
        const QString id = item.value(QStringLiteral("id")).toString();
        if (id.isEmpty())
            continue;
        QJsonObject row;
        row.insert(QStringLiteral("id"), id);
        row.insert(QStringLiteral("name"), item.value(QStringLiteral("name")).toString());
        // CLI 契约是 snake_case（account_cli.rs AccountDeviceRow），QML 统一用 camelCase。
        row.insert(QStringLiteral("pubkeyFingerprint"),
                   item.value(QStringLiteral("pubkey_fingerprint")).toString());
        row.insert(QStringLiteral("createdAt"),
                   item.value(QStringLiteral("created_at")).toDouble(0));
        const QJsonValue lastSeen = item.value(QStringLiteral("last_seen"));
        row.insert(QStringLiteral("lastSeen"), lastSeen.isDouble() ? lastSeen.toDouble() : 0);
        row.insert(QStringLiteral("online"), item.value(QStringLiteral("online")).toBool(false));
        const bool revoked = item.value(QStringLiteral("revoked")).toBool(false);
        row.insert(QStringLiteral("revoked"), revoked);
        const QJsonValue revokedAt = item.value(QStringLiteral("revoked_at"));
        row.insert(QStringLiteral("revokedAt"), revokedAt.isDouble() ? revokedAt.toDouble() : 0);
        row.insert(QStringLiteral("email"), item.value(QStringLiteral("email")).toString());
        row.insert(QStringLiteral("addr"), QString());
        // 已吊销设备不可勾选：原因挂在行上，界面不用再判断一次。
        row.insert(QStringLiteral("addrNote"),
                   revoked ? tr("已吊销：这台设备已被移出账号，不能再导入") : QString());
        m_accountDeviceRows.append(row);
    }
    m_accountDeviceTotal = total > 0 ? total : int(m_accountDeviceRows.size());
    publishAccountDevices();
    emit accountDevicesChanged();
    qInfo("account: table rows=%d total=%d", int(m_accountDeviceRows.size()), m_accountDeviceTotal);
}

void AccountBridge::setImportHint(const QString &text)
{
    if (m_importHint == text)
        return;
    m_importHint = text;
    emit importHintChanged();
}

void AccountBridge::logout()
{
    // 退出登录必须作废排队中的登录，否则旧凭据会被 startQueuedLogin() 送进去。
    m_queuedLoginArgs.clear();
    if (m_proc.state() != QProcess::NotRunning) {
        m_timeout->stop();
        m_purpose.clear();
        m_proc.kill();
        m_proc.waitForFinished(500);
    }
    setBusy(false);
    m_devices.clear();
    if (m_devicesJson != QLatin1String("[]")) {
        m_devicesJson = QStringLiteral("[]");
        emit devicesChanged();
    }
    // 本地登录态：外壳自己的记录。
    m_settings->setValue(QStringLiteral("account/saved"), false);
    m_settings->sync();
    setError(QString());
    setHint(QString());
    clearAccountDevices();
    // 真正退出还要删控制端按身份目录存的会话文件（<identity>.account.json，含 Cookie 与 CSRF）。
    // 契约里没有 --account-logout，但路径确定，直接删即可。
    const QString cookiePath = identityFilePath() + QStringLiteral(".account.json");
    if (!QFileInfo::exists(cookiePath)) {
        qInfo("account: logout cookie=absent");
    } else if (QFile::remove(cookiePath)) {
        qInfo("account: logout cookie=removed");
    } else {
        // 删不掉不阻断退出：登录态已清，这里只提醒手动收尾。
        qInfo("account: logout cookie=remove-failed");
        setHint(tr("已退出登录，但没能删除本机保存的登录凭据（%1）：请手动删除，"
                   "否则下次打开账号页仍会显示已登录。").arg(cookiePath));
    }
    setState(QStringLiteral("signed-out"));
    qInfo("account: logout local-state=cleared");
}

void AccountBridge::activateDevice(int index)
{
    if (!signedIn()) {
        setHint(tr("请先登录账号，再连接账号设备。"));
        return;
    }
    if (index < 0 || index >= m_devices.size()) {
        qWarning("account: activate index out of range index=%d count=%d", index, int(m_devices.size()));
        return;
    }
    const QJsonObject device = m_devices.at(index);
    // 地址来源：先 addr，再 endpoints 第一条；都没有就如实说「没上报」，不编目标。
    QString address = device.value(QStringLiteral("addr")).toString().trimmed();
    if (address.isEmpty()) {
        const QJsonArray endpoints = device.value(QStringLiteral("endpoints")).toArray();
        for (const QJsonValue &value : endpoints) {
            const QString candidate = value.toString().trimmed();
            if (!candidate.isEmpty()) {
                address = candidate;
                break;
            }
        }
    }
    const QString id = device.value(QStringLiteral("id")).toString().trimmed();
    const QString name = device.value(QStringLiteral("name")).toString().trimmed();
    if (id.isEmpty()) {
        setHint(tr("这台账号设备缺少设备 id，无法建立账号会话。"));
        qWarning("account: activate device has no id");
        return;
    }
    setHint(QString());
    // 账号设备的关键是 id：地址可能为空，由信令服务器给候选地址与服务端中继。
    qInfo("account: connect-session id8=%.8s has-addr=%d", qPrintable(id),
          address.isEmpty() ? 0 : 1);
    emit accountConnectRequested(id, name);
}

void AccountBridge::run(const QStringList &args, const QString &purpose)
{
    if (m_proc.state() != QProcess::NotRunning) {
        m_timeout->stop();
        m_proc.kill();
        m_proc.waitForFinished(500);
    }
    if (m_viewerPath.isEmpty() || !QFileInfo::exists(m_viewerPath)) {
        setBusy(false);
        // 与会话页同一句（viewer_launch.h）：两个入口不能各说一套下一步。
        finishWithError(viewerMissingMessage(), "no-viewer");
        if (purpose == QLatin1String("login")) {
            setState(QStringLiteral("signed-out"));
            emit loginFinished(false);
        }
        return;
    }
    m_out.clear();
    m_err.clear();
    m_purpose = purpose;
    setError(QString());
    setBusy(true);
    // 日志只说模式与服务器/邮箱；密码在 argv 里，任何一行日志都不能带它。
    qInfo("account: run=%s server=%s", qPrintable(purpose), qPrintable(m_server));
    m_proc.setProgram(m_viewerPath);
    m_proc.setArguments(args);
    m_proc.start();
    m_timeout->start(kRunTimeoutMs);
}

void AccountBridge::startQueuedLogin()
{
    if (m_queuedLoginArgs.isEmpty())
        return;
    const QStringList args = m_queuedLoginArgs;
    m_queuedLoginArgs.clear();
    // 等当前 onFinished/onTimeout 处理完再启动：run() 会清空 m_out，立刻启动会吃掉本次结果。
    QTimer::singleShot(0, this, [this, args]() { run(args, QStringLiteral("login")); });
}

void AccountBridge::onTimeout()
{
    if (m_proc.state() == QProcess::NotRunning)
        return;
    const QString purpose = m_purpose;
    m_purpose.clear();
    {
        const QSignalBlocker blocker(&m_proc);
        m_proc.kill();
        m_proc.waitForFinished(500);
    }
    setBusy(false);
    startQueuedLogin();
    finishWithError(tr("登录超时：服务器没有在 25 秒内应答，检查地址与网络"), "timeout");
    qInfo("account: run=%s failed kind=timeout", qPrintable(purpose));
    // 只有登录会把状态打回未登录：刷新设备超时不该撤掉「已登录」这个事实。
    if (purpose == QLatin1String("login")) {
        setState(QStringLiteral("signed-out"));
        emit loginFinished(false);
    }
}

bool AccountBridge::dropExpiredSession(const QJsonObject &reply)
{
    const QString error = reply.value(QStringLiteral("error")).toString();
    if (error != QLatin1String("未登录或会话已过期")
        && error != QLatin1String("未登录或会话已过期（会话文件版本不支持）"))
        return false;
    // 排队中的登录会立刻重试：先别把界面拉回表单，否则会闪一下。
    if (!m_queuedLoginArgs.isEmpty())
        return false;
    m_settings->setValue(QStringLiteral("account/saved"), false);
    m_settings->sync();
    clearAccountDevices();
    setState(QStringLiteral("signed-out"));
    qInfo("account: saved session rejected -> signed-out");
    return true;
}

void AccountBridge::finishWithError(const QString &message, const char *kind)
{
    setError(friendlyAccountError(message));
    // 原文只进日志；界面显示人话版本，排障要按原文查。
    qWarning().noquote() << "account raw error:" << message;
    qInfo("account: error kind=%s", kind ? kind : "unknown");
}

void AccountBridge::applyDevices(const QJsonArray &devices)
{
    m_devices.clear();
    QJsonArray compact;
    for (const QJsonValue &value : devices) {
        const QJsonObject item = value.toObject();
        if (item.isEmpty())
            continue;
        QJsonObject normalized;
        normalized.insert(QStringLiteral("id"), item.value(QStringLiteral("id")).toString());
        normalized.insert(QStringLiteral("name"), item.value(QStringLiteral("name")).toString());
        normalized.insert(QStringLiteral("online"), item.value(QStringLiteral("online")).toBool(false));
        // 契约是 last_seen（毫秒时间戳，可能为 null）；兼容 camelCase 的 lastSeen。
        const QJsonValue lastSeen = item.contains(QStringLiteral("last_seen"))
                                        ? item.value(QStringLiteral("last_seen"))
                                        : item.value(QStringLiteral("lastSeen"));
        normalized.insert(QStringLiteral("lastSeen"), lastSeen.isDouble() ? lastSeen.toDouble() : 0);
        normalized.insert(QStringLiteral("addr"), item.value(QStringLiteral("addr")).toString());
        QJsonArray endpoints;
        for (const QJsonValue &ep : item.value(QStringLiteral("endpoints")).toArray()) {
            const QString text = ep.toString().trimmed();
            if (!text.isEmpty())
                endpoints.append(text);
        }
        normalized.insert(QStringLiteral("endpoints"), endpoints);
        compact.append(normalized);
        m_devices.append(normalized);
    }
    const QString json = QString::fromUtf8(QJsonDocument(compact).toJson(QJsonDocument::Compact));
    const bool changed = (json != m_devicesJson);
    m_devicesJson = json;
    if (changed)
        emit devicesChanged();
}

void AccountBridge::onFinished(int exitCode, QProcess::ExitStatus status)
{
    m_timeout->stop();
    m_out.append(m_proc.readAllStandardOutput());
    m_err.append(m_proc.readAllStandardError());
    const QString purpose = m_purpose;
    m_purpose.clear();
    // 本次结果处理完之后再启动排队中的登录。
    startQueuedLogin();
    const bool normalExit = (status == QProcess::NormalExit);
    const QJsonObject obj = lastJsonObject(m_out);
    const bool okFlag = obj.value(QStringLiteral("ok")).toBool(false);

    if (normalExit && exitCode == 0 && okFlag) {
        if (purpose == QLatin1String("revoke")) {
            setBusy(false);
            setError(QString());
            if (!m_accountDeviceRows.isEmpty())
                QTimer::singleShot(0, this, [this]() { refreshAll(); });
            else
                QTimer::singleShot(0, this, [this]() { refresh(); });
            return;
        }
        if (purpose == QLatin1String("auth-config")) {
            m_registrationMode = obj.value(QStringLiteral("registration")).toString(QStringLiteral("unknown"));
            m_inviteCodes = obj.value(QStringLiteral("inviteCodes")).toBool(false);
            m_emailVerificationRequired =
                obj.value(QStringLiteral("emailVerificationRequired")).toBool(false);
            setBusy(false);
            setError(QString());
            setAuthNotice(QString());
            emit authConfigChanged();
            qInfo("account: auth-config mode=%s invite=%d email-code=%d",
                  qPrintable(m_registrationMode), m_inviteCodes ? 1 : 0,
                  m_emailVerificationRequired ? 1 : 0);
            return;
        }
        if (purpose == QLatin1String("register")) {
            const QJsonObject user = obj.value(QStringLiteral("user")).toObject();
            const QString registered = user.value(QStringLiteral("email")).toString().trimmed();
            // 注册成功顺手记住服务器与邮箱，用户只需再输一次密码。
            saveLogin(m_authServer, registered.isEmpty() ? m_authEmail : registered, false);
            if (!registered.isEmpty()) {
                m_email = registered;
                emit formChanged();
            }
            setBusy(false);
            setError(QString());
            m_registrationChallenge.clear();
            emit registrationChallengeChanged();
            setAuthNotice(tr("注册成功：请用刚才的邮箱和密码登录。"));
            qInfo("account: register ok");
            emit registerFinished(true);
            return;
        }
        if (purpose == QLatin1String("register-code")) {
            m_registrationChallenge = obj.value(QStringLiteral("challengeId")).toString();
            setBusy(false);
            setError(QString());
            emit registrationChallengeChanged();
            setAuthNotice(tr("验证码已发到邮箱，10 分钟内有效。"));
            qInfo("account: register code sent has-challenge=%d", m_registrationChallenge.isEmpty() ? 0 : 1);
            return;
        }
        if (purpose == QLatin1String("password-request")) {
            setBusy(false);
            setError(QString());
            setAuthNotice(tr("如果这个邮箱在服务器上存在，重置密码的邮件已经发出。"));
            qInfo("account: password reset requested");
            return;
        }
        // 设备表与导入是独立数据流，不能走「登录成功」那段（会 saveLogin + 置 signed-in）。
        if (purpose == QLatin1String("table")) {
            setError(QString());
            setBusy(false);
            setImportHint(QString());
            applyAccountDevices(obj.value(QStringLiteral("devices")).toArray(),
                                obj.value(QStringLiteral("total")).toInt(0));
            return;
        }
        if (purpose == QLatin1String("import")) {
            applyImportChunk(obj);
            return;
        }
        applyDevices(obj.value(QStringLiteral("devices")).toArray());
        saveLogin(m_server, m_email);
        m_lastRefreshTimer.restart();
        setError(QString());
        setBusy(false);
        setState(QStringLiteral("signed-in"));
        qInfo("account: run=%s ok devices=%d", qPrintable(purpose), int(m_devices.size()));
        if (purpose == QLatin1String("devices") && m_tableAfterDevices) {
            m_tableAfterDevices = false;
            QTimer::singleShot(0, this, [this]() { refreshAccountDevices(); });
        }
        if (purpose == QLatin1String("login")) {
            emit loginFinished(true);
            if (m_tableAfterDevices) {
                m_tableAfterDevices = false;
                QTimer::singleShot(0, this, [this]() { refreshAccountDevices(); });
            }
        }
        return;
    }

    // 失败原因优先级：JSON 的 error > stderr 尾巴 > 退出码。
    QString raw = obj.value(QStringLiteral("error")).toString().trimmed();
    if (raw.isEmpty()) {
        const QString tail = QString::fromUtf8(m_err.right(600)).trimmed();
        raw = tail;
    }
    if (raw.isEmpty())
        raw = tr("控制端退出，退出码 %1").arg(exitCode);
    if (purpose == QLatin1String("auth-config")) {
        setBusy(false);
        m_registrationMode = QStringLiteral("unknown");
        setError(tr("读取注册配置失败：%1").arg(friendlyAccountError(raw)));
        emit authConfigChanged();
        qInfo("account: auth-config failed exit=%d", exitCode);
        return;
    }
    if (purpose == QLatin1String("register") || purpose == QLatin1String("register-code")
        || purpose == QLatin1String("password-request")) {
        setBusy(false);
        finishWithError(raw, accountErrorKind(raw));
        if (purpose == QLatin1String("register"))
            emit registerFinished(false);
        qInfo("account: run=%s failed exit=%d", qPrintable(purpose), exitCode);
        return;
    }
    if (purpose == QLatin1String("table")) {
        const QString kind = QString::fromLatin1(accountErrorKind(raw));
        const bool expired = dropExpiredSession(obj);
        setBusy(false);
        if (expired) {
            qWarning().noquote() << "account raw error:" << raw;
            setError(tr("登录已过期：请在这页重新登录一次"));
            setImportHint(QString());
            qInfo("account: run=table failed exit=%d kind=%s -> signed-out", exitCode,
                  qPrintable(kind));
            return;
        }
        // 其它读表失败不影响已登录，只把原因写到导入区。
        setImportHint(friendlyTableError(raw));
        qInfo("account: run=table failed exit=%d", exitCode);
        return;
    }
    if (purpose == QLatin1String("import")) {
        // 一批失败就不再续跑：连不上时继续发请求只会让用户等更久。
        setBusy(false);
        setImportHint(tr("导入中断：%1").arg(friendlyTableError(raw)));
        m_importCursor = int(m_importIds.size());
        finishImport(true);
        qInfo("account: run=import failed exit=%d", exitCode);
        return;
    }
    if (purpose == QLatin1String("login")) {
        setBusy(false);
        setState(QStringLiteral("signed-out"));
        finishWithError(raw, accountErrorKind(raw));
        qInfo("account: run=login failed exit=%d", exitCode);
        emit loginFinished(false);
        return;
    }
    // 刷新失败不动登录态（已登录是事实）；但服务端明确说未登录/Cookie 失效时回登录表单重新认证。
    const QString kind = QString::fromLatin1(accountErrorKind(raw));
    const bool expired = dropExpiredSession(obj);
    setBusy(false);
    if (expired) {
        qWarning().noquote() << "account raw error:" << raw;
        setError(tr("登录已过期：请在这页重新登录一次"));
        qInfo("account: run=devices failed exit=%d kind=%s -> signed-out", exitCode,
              qPrintable(kind));
        return;
    }
    finishWithError(raw, accountErrorKind(raw));
    qInfo("account: run=devices failed exit=%d", exitCode);
}
