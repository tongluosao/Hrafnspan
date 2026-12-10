#include "host_bridge.h"
#include "relay_room.h"

#include <QBuffer>
#include <QClipboard>
#include <QCoreApplication>
#include <QDateTime>
#include <QDir>
#include <QElapsedTimer>
#include <QFileInfo>
#include <QFile>
#include <QSaveFile>
#include <QGuiApplication>
#include <QImage>
#include <QLocalSocket>
#include <QJsonDocument>
#include <QJsonObject>
#include <QPainter>
#include <QRegularExpression>
#include <QSettings>
#include <QTimer>

#include <memory>
#include <thread>

// 二维码编码用 Nayuki qrcodegen（MIT，third_party/qrcodegen/LICENCE.txt）；纠错等级 L：连接码 90+ 字符，L 级版本最低、模块最大，手机易对焦。
#include "qrcodegen.hpp"

#ifdef Q_OS_WIN
// NOMINMAX 必须写在 Qt 头之后、windows.h 之前，否则 min/max 宏会把 std::max 换掉。
#define NOMINMAX
// winsock2 必须在 windows.h 之前（否则会拉进 winsock1 报重定义）；ntohs 把 MIB_TCPROW 的端口转回主机序。
#include <winsock2.h>
#include <windows.h>
// ShellExecuteExW("runas") 只在本机设置里的按钮触发。
#include <shellapi.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#endif

// 崩溃自动重启上限 2 次：盖住「端口还没释放」「驱动刚复位」这类瞬时失败，又不至于配置真错时无限重启。
constexpr int kMaxRestarts = 2;

// 连接码过期后自动换码上限 3 次：agent 起来又立刻退出时，无上限会变成每 60 秒一次的静默重启循环。
constexpr int kMaxLinkCodeAutoRefreshes = 3;

// 监听地址只接受 host:port；校验放在桥里而不是 QML，手滑的 "9500" 会让 agent 起不来而界面只显示「开关没反应」。
bool isListenSpec(const QString &value)
{
    static const QRegularExpression re(
        QStringLiteral("^(?:\\[[0-9A-Za-z:.]+\\]|[0-9A-Za-z.\\-]+):\\d{1,5}$"));
    return re.match(value).hasMatch();
}

// "0.0.0.0:9500" → 9500；解析不出来返回 0（调用方按「没端口」处理）。
quint16 listenPort(const QString &listen)
{
    const int colon = listen.lastIndexOf(QLatin1Char(':'));
    if (colon < 0)
        return 0;
    bool ok = false;
    const uint port = listen.mid(colon + 1).toUInt(&ok);
    return (ok && port > 0 && port <= 65535) ? quint16(port) : 0;
}

#ifdef Q_OS_WIN
// 端口被谁占着：只查 LISTEN 态（TIME_WAIT 不算占用）；查不到返回空串，调用方保留原始错误文案。
// 由外壳查而不是 agent：agent 只看得到 AddrInUse，点不出占用者。
QString describePortOwner(quint16 port)
{
    DWORD size = 0;
    if (::GetExtendedTcpTable(nullptr, &size, FALSE, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0)
        != ERROR_INSUFFICIENT_BUFFER)
        return {};
    QByteArray buf(static_cast<int>(size), '\0');
    auto *table = reinterpret_cast<PMIB_TCPTABLE_OWNER_PID>(buf.data());
    if (::GetExtendedTcpTable(table, &size, FALSE, AF_INET, TCP_TABLE_OWNER_PID_LISTENER, 0)
        != NO_ERROR)
        return {};
    for (DWORD i = 0; i < table->dwNumEntries; ++i) {
        const MIB_TCPROW_OWNER_PID &row = table->table[i];
        if (::ntohs(static_cast<u_short>(row.dwLocalPort)) != port)
            continue;
        const DWORD pid = row.dwOwningPid;
        QString path;
        if (HANDLE h = ::OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid)) {
            wchar_t exe[MAX_PATH * 2] = {};
            DWORD n = static_cast<DWORD>(MAX_PATH * 2);
            if (::QueryFullProcessImageNameW(h, 0, exe, &n))
                path = QString::fromWCharArray(exe, static_cast<int>(n));
            ::CloseHandle(h);
        }
        if (path.isEmpty())
            return QStringLiteral("pid %1").arg(pid);
        return QStringLiteral("%1（pid %2，%3）")
            .arg(QFileInfo(path).fileName())
            .arg(pid)
            .arg(path);
    }
    return {};
}

// 被控端必须跟着外壳一起死：外壳被强杀/崩溃/注销时残留的 agent 会一直占着 9500；KILL_ON_JOB_CLOSE 让 Windows 收掉整棵子树，不依赖 QProcess 析构。
HANDLE killOnCloseJob()
{
    static HANDLE job = [] () -> HANDLE {
        HANDLE h = ::CreateJobObjectW(nullptr, nullptr);
        if (!h)
            return nullptr;
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION info{};
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if (!::SetInformationJobObject(h, JobObjectExtendedLimitInformation, &info, sizeof(info))) {
            qWarning("host: SetInformationJobObject failed err=%lu", ::GetLastError());
            ::CloseHandle(h);
            return nullptr;
        }
        return h;
    }();
    return job;
}
#endif

namespace {

// 中继设置必须与中继桥读同一份文件（QSettings(INI, UserScope, "Hrafnspan"/"Shell")）；「通过中继被控」用的就是「连接」组那一个地址。
// 读错文件会让两端各填各的地址，表现成「中继连上了却永远等不到对端」。
std::unique_ptr<QSettings> makeSettings()
{
    const QString override = qEnvironmentVariable("HRAFNSPAN_SETTINGS").trimmed();
    if (!override.isEmpty())
        return std::make_unique<QSettings>(override, QSettings::IniFormat);
    return std::make_unique<QSettings>(QSettings::IniFormat, QSettings::UserScope,
                                       QStringLiteral("Hrafnspan"), QStringLiteral("Shell"));
}

// 自动启动的注册表位置；验证脚本用 HRAFNSPAN_RUN_KEY 指到别处，避免污染真实自启项。
const char *kDefaultRunKey = "HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";
// 值名与旧面板的 HrafnspanAgent 分开：两个程序可能都被装过，共用一个值名会互相顶掉。
const char *kValueName = "HrafnspanHost";

// agent 日志行里能稳定取到的字段；中文只用于判断「发生了什么」，取值一律用 ASCII 键。
QString fieldValue(const QString &line, const char *key)
{
    const QRegularExpression re(QStringLiteral("(?:^|\\s)%1=(\\S+)").arg(QLatin1String(key)));
    const auto m = re.match(line);
    return m.hasMatch() ? m.captured(1) : QString();
}

// 编码后端只认这四个值：多写「hardware」之类的近义词只会在用户机上静默回退到 auto。
bool isKnownEncoder(const QString &v)
{
    return v == QStringLiteral("auto") || v == QStringLiteral("nvenc")
        || v == QStringLiteral("mft") || v == QStringLiteral("software");
}

// tracing 会带 ANSI 颜色码，颜色紧贴字段前时「字段前必须是空白」的正则匹配不到，解析前先剥掉。
QString stripAnsi(const QString &line)
{
    static const QRegularExpression ansi(QStringLiteral("\\x1b\\[[0-9;]*[A-Za-z]"));
    return QString(line).remove(ansi);
}

// 服务名与 hrafnspan-service / hrafnspan-setup 一致；刻意写死一处，不为一个不会变的字符串引入依赖。
#ifdef Q_OS_WIN
constexpr wchar_t kServiceName[] = L"HrafnspanService";
#endif

// 向 SCM 查服务状态，只用于界面置灰与日志；没装服务是绝大多数用户的正常状态，
// 查询失败（权限、服务管理器不可用）一律降级成 unknown + 一条日志，不影响外壳启动。
QString queryServiceState([[maybe_unused]] const wchar_t *name)
{
#ifdef Q_OS_WIN
    SC_HANDLE scm = ::OpenSCManagerW(nullptr, nullptr, SC_MANAGER_CONNECT);
    if (!scm) {
        qWarning("service: OpenSCManager failed err=%lu", ::GetLastError());
        return QStringLiteral("unknown");
    }
    SC_HANDLE service = ::OpenServiceW(scm, name, SERVICE_QUERY_STATUS);
    if (!service) {
        const DWORD err = ::GetLastError();
        ::CloseServiceHandle(scm);
        // 1060 = ERROR_SERVICE_DOES_NOT_EXIST：没装服务，属于正常情况，不该刷警告。
        if (err == 1060)
            return QStringLiteral("not-installed");
        qWarning("service: OpenService failed err=%lu", err);
        return QStringLiteral("unknown");
    }
    SERVICE_STATUS_PROCESS status{};
    DWORD needed = 0;
    const BOOL ok = ::QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO,
                                          reinterpret_cast<LPBYTE>(&status), sizeof(status),
                                          &needed);
    ::CloseServiceHandle(service);
    ::CloseServiceHandle(scm);
    if (!ok) {
        qWarning("service: QueryServiceStatusEx failed err=%lu", ::GetLastError());
        return QStringLiteral("unknown");
    }
    switch (status.dwCurrentState) {
    case SERVICE_RUNNING:
        return QStringLiteral("running");
    case SERVICE_START_PENDING:
        // 正在启动也算托管：它马上就会绑端口，此时再让外壳拉一个就是抢。
        return QStringLiteral("start-pending");
    case SERVICE_STOP_PENDING:
        // 正在停：等它停完用户自然会看到开关可用，不要在这一瞬把端口让出去。
        return QStringLiteral("stopped");
    default:
        return QStringLiteral("stopped");
    }
#else
    return QStringLiteral("unknown");
#endif
}

} // namespace

HostBridge::HostBridge(QObject *parent)
    : QObject(parent)
{
    auto *offlinePoll = new QTimer(this);
    offlinePoll->setInterval(500);
    connect(offlinePoll, &QTimer::timeout, this, [this] {
        if (!m_offlineDir || !m_offlineCode.isEmpty() || !running()) return;
        QFile offer(m_offlineDir->filePath(QStringLiteral("offer.txt")));
        if (!offer.exists() || offer.size() > 1600 || !offer.open(QIODevice::ReadOnly)) return;
        const QByteArray data = offer.read(1601);
        if (!data.endsWith('\n') || !data.startsWith("ORP1-")) return;
        m_offlineCode = QString::fromLatin1(data).trimmed();
        emit offlineChanged();
        setMessage(tr("请用控制端扫码，并在下方粘贴回传码"));
    });
    offlinePoll->start();
    m_proc.setProcessChannelMode(QProcess::SeparateChannels);
    // agent 日志走 stderr；stdout 留给结构化输出。
    connect(&m_proc, &QProcess::readyReadStandardError, this, &HostBridge::onStderr);
    // 连接码走 stdout（LINK_CODE=OR1-…），与 stderr 的日志分开读。
    connect(&m_proc, &QProcess::readyReadStandardOutput, this, &HostBridge::onStdout);
    connect(&m_proc, &QProcess::finished, this, &HostBridge::onFinished);
    connect(&m_proc, &QProcess::errorOccurred, this, [this](QProcess::ProcessError err) {
        if (err == QProcess::FailedToStart) {
            setState(QStringLiteral("error"));
            setMessage(tr("被控端程序启动失败：%1").arg(m_agentPath));
        }
    });
#ifdef Q_OS_WIN
    // 一启动就塞进 job（见 killOnCloseJob）：外壳被强杀时子进程不能留下占端口；QProcess 不给句柄，按 pid 重开一个只够 assign 的句柄。
    connect(&m_proc, &QProcess::started, this, [this] {
        HANDLE job = killOnCloseJob();
        const qint64 pid = m_proc.processId();
        if (!job || pid <= 0)
            return;
        HANDLE child = ::OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, FALSE,
                                     static_cast<DWORD>(pid));
        if (!child) {
            qWarning("host: OpenProcess for job failed err=%lu", ::GetLastError());
            return;
        }
        if (!::AssignProcessToJobObject(job, child))
            qWarning("host: AssignProcessToJobObject failed err=%lu", ::GetLastError());
        ::CloseHandle(child);
    });
#endif

    // 编码偏好在这里加载：QSettings 的 org/app 与 [connection] mode 键名同一套写法。
    {
        QSettings s(QStringLiteral("Hrafnspan"), QStringLiteral("Hrafnspan"));
        const QString v = s.value(QStringLiteral("host/encoder"), QStringLiteral("auto")).toString();
        if (isKnownEncoder(v))
            m_encoderPreference = v;
        // 监听端口也要活过重启；读到不合法值退回默认 0.0.0.0:9500，不让一条坏配置把被控端锁死。
        const QString listen =
            s.value(QStringLiteral("host/listen"), m_listen).toString().trimmed();
        if (isListenSpec(listen))
            m_listen = listen;
        // 三个开关的默认值写在这里而不是只写 QML：headless（--host on 且不开界面）要拿到同一套默认。
        // 它们放在中继桥那份 INI 里，与 relay/addr 同文件：中继配置只有一处来源。
        auto relaySettings = makeSettings();
        m_displayMode = relaySettings->value(QStringLiteral("host/display_mode"), true).toBool();
        m_virtualDisplay =
            relaySettings->value(QStringLiteral("host/virtual_display"), true).toBool();
        m_relayHost = relaySettings->value(QStringLiteral("host/relay"), false).toBool();
        // 中继地址与控制端共用 relay/addr：读一次、派生一次；登录态下发的地址是运行期才有的，begin() 会再读一次。
        const QString relayAddr =
            relaySettings->value(QStringLiteral("relay/addr")).toString().trimmed();
        m_relayRoom = deriveRelayRoom(relayAddr);
    }

    // 到期经本机管道换码；活动串流继续，失败最多重试三次。
    m_linkCodeTimer = new QTimer(this);
    m_linkCodeTimer->setInterval(1000);
    connect(m_linkCodeTimer, &QTimer::timeout, this, &HostBridge::tickLinkCode);

    // 启动就查一次：服务模式下页面一打开就该置灰，而不是等用户点了开关被拒才知道。
    refreshServiceState();
}

HostBridge::~HostBridge()
{
    // 面板是 agent 的父进程：析构必须收干净，否则关窗口后端口还占着，下次启动看到「地址被占用」。
    if (m_proc.state() != QProcess::NotRunning) {
        m_proc.kill();
        m_proc.waitForFinished(1000);
    }
}

void HostBridge::setAgentPath(const QString &path)
{
    m_agentPath = path;
}

void HostBridge::setListen(const QString &listen)
{
    m_listen = listen;
    emit listenAddressChanged();
}

void HostBridge::setHostListen(const QString &listen)
{
    const QString value = listen.trimmed();
    if (!isListenSpec(value)) {
        setMessage(tr("监听地址要写成 host:port，例如 0.0.0.0:9500"));
        qInfo("host listen rejected: %d chars", int(value.size()));
        // 让界面把输入框回退到当前生效值（QML 侧 text 绑在 host.hostListen 上）。
        emit hostListenChanged();
        return;
    }
    if (value == m_listen) {
        emit hostListenChanged();
        return;
    }
    m_listen = value;
    QSettings s(QStringLiteral("Hrafnspan"), QStringLiteral("Hrafnspan"));
    s.setValue(QStringLiteral("host/listen"), m_listen);
    s.sync();
    emit hostListenChanged();
    qInfo("host listen: %s running=%d", qPrintable(m_listen), running() ? 1 : 0);
}

bool HostBridge::runTrustCommand(const QStringList &arguments, QByteArray *result)
{
    if (m_agentPath.isEmpty()) {
        setMessage(tr("找不到本机被控程序"));
        return false;
    }
    QProcess command;
    command.start(m_agentPath, arguments);
    if (!command.waitForFinished(1800)) {
        if (command.state() != QProcess::NotRunning) {
            command.kill();
            command.waitForFinished();
        }
        setMessage(tr("读取或修改本机授权超时"));
        return false;
    }
    if (command.exitStatus() != QProcess::NormalExit || command.exitCode() != 0) {
        setMessage(tr("无法读取或修改本机授权"));
        return false;
    }
    if (result) *result = command.readAllStandardOutput();
    setMessage(QString());
    return true;
}

QVariantList HostBridge::authorizedControllers()
{
    QByteArray output;
    if (!runTrustCommand({QStringLiteral("--list-trusted")}, &output)) return {};
    static const QRegularExpression entry(QStringLiteral("^\\s*client=([0-9a-f]{32})(?: |$)"));
    QVariantList devices;
    for (const auto &line : QString::fromUtf8(output).split(QLatin1Char('\n'))) {
        const auto item = entry.match(line);
        if (!item.hasMatch()) continue;
        const QString id = item.captured(1);
        devices.append(QVariantMap{{QStringLiteral("id"), id},
                                   {QStringLiteral("label"), id.left(8) + QStringLiteral("…") + id.right(8)}});
    }
    return devices;
}

bool HostBridge::forgetController(const QString &id)
{
    static const QRegularExpression controllerId(QStringLiteral("^[0-9a-f]{32}$"));
    if (!controllerId.match(id).hasMatch()) return false;
    return runTrustCommand({QStringLiteral("--forget-trusted"), id}, nullptr);
}

void HostBridge::refreshLinkCode()
{
    if (!running()) {
        begin();
        return;
    }
    // 优先走控制管道的 newcode（crates/hrafnspan-agent/src/main.rs:3457）：一条命令换码，不断流、不重建采集器、不占新端口；失败保留现有 host 与流。
    if (!m_controlPipe.isEmpty()) {
        QLocalSocket sock;
        sock.connectToServer(m_controlPipe);
        if (sock.waitForConnected(1000)) {
            sock.write("newcode\n");
            sock.waitForBytesWritten(1000);
            QString reply;
            QByteArray received;
            QElapsedTimer deadline;
            deadline.start();
            while (deadline.elapsed() < 1500 && received.size() <= 4096) {
                received += sock.readAll();
                if (sock.state() == QLocalSocket::UnconnectedState) break;
                sock.waitForReadyRead(100);
            }
            if (received.size() <= 4096) reply = QString::fromUtf8(received).trimmed();
            sock.disconnectFromServer();
            if (reply.startsWith(QStringLiteral("CODE="))) {
                QString code, pair;
                bool hasPair = false;
                for (const QString &line : reply.split(QLatin1Char('\n'))) {
                    if (line.startsWith(QStringLiteral("CODE="))) code = line.mid(5).trimmed();
                    if (line.startsWith(QStringLiteral("PAIR_CODE="))) { pair = line.mid(10).trimmed(); hasPair = true; }
                }
                if (!code.isEmpty()) {
                    if (hasPair && m_pairCode != pair) { m_pairCode = pair; emit pairCodeChanged(); }
                    m_linkCodeAutoRefreshes = 0;
                    // TTL 用日志报过的真实值（agent 的 DEFAULT_TTL_SECS）；还没收到日志时按 600 兜底，与 crates/hrafnspan-linkcode 一致。
                    setLinkCode(code, m_linkCodeTtl > 0 ? m_linkCodeTtl : 600);
                    m_linkCodeTimer->setInterval(1000);
                    setMessage(tr("已换新连接码"));
                    qInfo("link code refresh: newcode pipe ok (%d chars)", int(code.size()));
                    return;
                }
            }
            qWarning("link code refresh: invalid pipe reply (%d chars)", int(reply.size()));
        } else {
            qWarning("link code refresh: control pipe unavailable: %s",
                     qPrintable(sock.errorString()));
        }
    }
    // 换码失败不能重启正在跑的串流。
    setMessage(tr("连接码更新失败，请重试"));
}

void HostBridge::refreshServiceState()
{
#ifdef Q_OS_WIN
    const QString elevation = queryServiceState(L"HrafnspanElevation");
    if (elevation != m_elevationServiceState) {
        m_elevationServiceState = elevation;
        emit elevationServiceStateChanged();
    }
#endif
    if (m_fakeServiceState)
        return;
#ifdef Q_OS_WIN
    const QString state = queryServiceState(kServiceName);
#else
    const QString state = queryServiceState(nullptr);
#endif
    // unknown 不覆盖已有结论：SCM 刚重启时可能短暂打不开，一次查询失败就解开置灰会放两个 agent 抢同一个端口。
    if (state == QStringLiteral("unknown") && !m_serviceState.isEmpty())
        return;
    const bool managed =
        (state == QStringLiteral("running") || state == QStringLiteral("start-pending"));
    if (state == m_serviceState && managed == m_serviceManaged)
        return;
    m_serviceState = state;
    m_serviceManaged = managed;
    emit serviceManagedChanged();
    // 一行 ASCII：验证脚本据此断言「托管分支真的走了」，不必截图认字。
    qInfo("service: state=%s managed=%d", qPrintable(m_serviceState), m_serviceManaged ? 1 : 0);
}

void HostBridge::setFakeServiceState(const QString &state)
{
    m_fakeServiceState = true;
    m_serviceState = state;
    m_serviceManaged =
        (state == QStringLiteral("running") || state == QStringLiteral("start-pending"));
    emit serviceManagedChanged();
    qInfo("service: state=%s managed=%d source=fake", qPrintable(m_serviceState),
          m_serviceManaged ? 1 : 0);
}

void HostBridge::begin()
{
    if (running())
        return;
    m_accountRestartPending = false;
    // 每次拉起前重查：用户可能在外壳开着时装了服务，而「装完服务后还能再拉起一个 agent」正是要防的抢端口。
    refreshServiceState();
    if (m_serviceManaged) {
        setMessage(tr("由系统服务托管，页面开关不可用"));
        qInfo("host: refused service-managed");
        return;
    }
    if (m_agentPath.isEmpty()) {
        setState(QStringLiteral("error"));
        setMessage(tr("找不到 hrafnspan-agent.exe（用 --agent 指定）"));
        return;
    }
    setState(QStringLiteral("starting"));
    setMessage(QString());
    // 上一轮的防火墙提示不能跨启动保留：新端口有没有放行由新 agent 自己说。
    if (m_firewallBlocked) {
        m_firewallBlocked = false;
        m_firewallPort = 0;
        emit firewallChanged();
    }
    if (!m_lastError.isEmpty()) {
        m_lastError.clear();
        emit lastErrorChanged();
    }
    m_stopping = false;
    m_wantHosting = true;
    // 中继地址每次拉起前重读（设置页改完不必重启外壳）；读的是中继桥那份 INI，不是 registry 的默认 QSettings。
    auto relaySettings = makeSettings();
    const QString relayAddr =
        relaySettings->value(QStringLiteral("relay/addr")).toString().trimmed();
    // 房间永远现算：必须与控制端 deriveRelayRoom(同一地址) 的结果逐字相同。
    const QString room = deriveRelayRoom(relayAddr);
    if (room != m_relayRoom) {
        m_relayRoom = room;
        emit relayRoomChanged();
    }
    const bool useRelay = !m_offlineDir && m_relayHost && !room.isEmpty();
    QStringList args;
    if (m_offlineDir) {
        QString stun = relaySettings->value(QStringLiteral("relay/stun")).toString().trimmed();
        if (stun.isEmpty()) stun = QStringLiteral("stun.miwifi.com:3478");
        args << QStringLiteral("--transport") << QStringLiteral("quic")
             << QStringLiteral("--offline-offer") << m_offlineDir->filePath(QStringLiteral("offer.txt"))
             << QStringLiteral("--offline-return") << m_offlineDir->filePath(QStringLiteral("return.txt"))
             << QStringLiteral("--offline-timeout-secs") << QStringLiteral("600")
             << QStringLiteral("--stun") << stun;
        const QStringList extra = relaySettings->value(QStringLiteral("punch/extra")).toStringList();
        if (!extra.isEmpty()) args << QStringLiteral("--punch-extra") << extra.join(QLatin1Char(','));
        const QString alternate = relaySettings->value(QStringLiteral("relay/stunAlt")).toString().trimmed();
        if (!alternate.isEmpty()) args << QStringLiteral("--stun-alt") << alternate;
        if (relaySettings->value(QStringLiteral("relay/physical_only"), false).toBool())
            args << QStringLiteral("--physical-only");
    }
    if (m_relayHost && room.isEmpty()) {
        // 开了中继却没填地址：不要静默退回监听（用户会以为「中继生效了」）。
        setMessage(tr("已启用「通过中继被控」，但中继地址为空：本次只在本机/局域网监听"));
        qWarning("host: relay requested but relay/addr is empty; falling back to --listen");
    }
    // 中继模式下 agent 没有对外监听端口（Acceptor::Relay），再传 --listen 只是噪音。
    if (!useRelay)
        args << QStringLiteral("--listen") << m_listen;
    if (useRelay) {
        args << QStringLiteral("--relay") << relayAddr;
        args << QStringLiteral("--room") << room;
        // STUN 只在有中继时有意义；与控制端共用 relay/stun、relay/stunAlt、relay/physical_only。
        const QString stun =
            relaySettings->value(QStringLiteral("relay/stun")).toString().trimmed();
        if (!stun.isEmpty()) {
            args << QStringLiteral("--stun") << stun;
            const QString stunAlt =
                relaySettings->value(QStringLiteral("relay/stunAlt")).toString().trimmed();
            if (!stunAlt.isEmpty())
                args << QStringLiteral("--stun-alt") << stunAlt;
            if (relaySettings->value(QStringLiteral("relay/physical_only"), false).toBool())
                args << QStringLiteral("--physical-only");
        }
    }
    args << QStringLiteral("--capture") << QStringLiteral("dxgi");
    // agent 侧分辨率开关默认关（改的是物理屏），外壳拉起的被控端必须显式写 on/off，否则控制端连模式表都拿不到（CAP_DISPLAY_MODE 不声明）。
    args << QStringLiteral("--display-mode") << (m_displayMode ? "on" : "off");
    // 虚拟屏 auto：有 IDD 驱动就加一块，没有就退化成只能切已有档位；不出 on 选项（缺驱动会直接启动失败）。
    args << QStringLiteral("--virtual-display") << (m_virtualDisplay ? "auto" : "off");
    // 显式透传编码器，连 auto 也写：日志里 preference=auto 与实际 backend 能对照着看。
    args << QStringLiteral("--encoder") << m_encoderPreference;
    // 显式写 --single-session off：控制端断开（换网、关机、自己重启）后这里继续等着，不跟着退出。
    args << QStringLiteral("--single-session") << QStringLiteral("off");
    // 控制管道让面板能「只断这一次会话」；名字带 pid，同一台机器开两个面板也不会互相抢。
    m_controlPipe = QStringLiteral("hrafnspan-panel-%1").arg(QCoreApplication::applicationPid());
    args << QStringLiteral("--control-pipe") << m_controlPipe;
    // 面板拉起的被控端一律带 --link-code on；码在启动时打印一次、有效期由 agent 决定（现在 10 分钟），
    // 过期后由 HostBridge 自动换新码（refreshLinkCode → 控制管道 newcode）。
    args << QStringLiteral("--link-code") << QStringLiteral("on");
    // 自动化/自连验证：HRAFNSPAN_HOST_INPUT_DRY 让被控端 dry-run 收键鼠、不注入本机（本机可能正被第三方远控连着）。
    if (qEnvironmentVariableIsSet("HRAFNSPAN_HOST_INPUT_DRY"))
        args << QStringLiteral("--input") << QStringLiteral("dry-run");
    const QString presence = relaySettings->value(QStringLiteral("presence/url")).toString().trimmed();
    if (!useRelay && !presence.isEmpty())
        args << QStringLiteral("--presence") << presence;
    if (!m_offlineDir && !useRelay && !m_accountSession.isEmpty()) {
        args << QStringLiteral("--account-base") << m_accountBase
             << QStringLiteral("--account-session-file") << m_accountSession;
        const QString stun = relaySettings->value(QStringLiteral("relay/stun")).toString().trimmed();
        const QString alternate = relaySettings->value(QStringLiteral("relay/stunAlt")).toString().trimmed();
        const QStringList extra = relaySettings->value(QStringLiteral("punch/extra")).toStringList();
        if (!stun.isEmpty()) args << QStringLiteral("--stun") << stun;
        if (!alternate.isEmpty()) args << QStringLiteral("--stun-alt") << alternate;
        if (!extra.isEmpty()) args << QStringLiteral("--punch-extra") << extra.join(QLatin1Char(','));
        if (relaySettings->value(QStringLiteral("relay/physical_only"), false).toBool())
            args << QStringLiteral("--physical-only");
    }
#ifdef Q_OS_WIN
    // 端口占用要在拉起之前说清楚：agent 起不来只会说「监听失败」，谁占着才是答案；
    // 只在本地监听模式下查，中继模式没有监听端口。
    if (!useRelay) {
        const quint16 port = listenPort(m_listen);
        const QString owner = port ? describePortOwner(port) : QString();
        if (!owner.isEmpty()) {
            setState(QStringLiteral("error"));
            setMessage(tr("监听端口 %1 已被 %2 占用：关掉那个程序，或在上面的「监听端口」换一个端口")
                           .arg(port)
                           .arg(owner));
            m_wantHosting = false;
            qWarning("host: listen port %u busy by %s", port, qPrintable(owner));
            return;
        }
    }
#endif
    // 上一次运行留下的码已作废：先清掉，免得面板上挂着一串连不上的码。
    setLinkCode(QString(), 0);
    if (!m_pairCode.isEmpty()) {
        m_pairCode.clear();
        emit pairCodeChanged();
    }
    m_appliedNetworkSettings.clear();
    m_proc.setProgram(m_agentPath);
    m_proc.setArguments(args);
    // 打一行实际命令行（截断 200 字符）：被控端起不来时第一个问题是「到底传了什么参数」，从日志倒推 QProcess 拼装不可靠。
    qInfo("host: spawn %s",
          qPrintable((m_agentPath + QLatin1Char(' ') + args.join(QLatin1Char(' '))).left(200)));
    // 命令行被截断时关键开关可能落在 200 字符外，单独一行 flag=value 给验收脚本断言。
    qInfo("host flags: display_mode=%s virtual_display=%s relay=%s room_len=%d",
          m_displayMode ? "on" : "off", m_virtualDisplay ? "auto" : "off",
          useRelay ? "on" : "off", int(m_relayRoom.size()));
    m_proc.start();
    emit runningChanged();
}

void HostBridge::stop()
{
    m_accountRestartPending = false;
    m_restartForAccount = false;
    m_wantHosting = false;
    if (!running())
        return;
    // 用户主动停：取消任何「换码重启」意图，否则 onFinished 会把刚停掉的被控又拉起来。
    m_restartAttempts = 0;
    m_stopping = true;
    m_proc.terminate();
    if (!m_proc.waitForFinished(3000))
        m_proc.kill();
    // 进程没了，「实际编码器」就不是当前事实，留着会让面板显示一个已经不在跑的后端。
    if (!m_effectiveEncoder.isEmpty()) {
        m_effectiveEncoder.clear();
        emit effectiveEncoderChanged();
    }
}

void HostBridge::refreshNetworkSettings()
{
    // Account rendezvous takes a fresh snapshot for each attempt. Reconfigure
    // only the control plane: no process restart or active-stream teardown.
    if (!running() || m_controlPipe.isEmpty() || m_accountSession.isEmpty() || m_offlineDir)
        return;
    if (m_networkUpdateBusy) {
        m_networkUpdatePending = true;
        return;
    }
    auto settings = makeSettings();
    settings->sync();
    const QJsonObject config {
        {QStringLiteral("stun"), settings->value(QStringLiteral("relay/stun")).toString().trimmed()},
        {QStringLiteral("stun_alt"), settings->value(QStringLiteral("relay/stunAlt")).toString().trimmed()},
        {QStringLiteral("physical_only"), settings->value(QStringLiteral("relay/physical_only"), false).toBool()},
        {QStringLiteral("extra"), settings->value(QStringLiteral("punch/extra")).toStringList().join(QLatin1Char(','))}
    };
    const QByteArray payload = QJsonDocument(config).toJson(QJsonDocument::Compact);
    if (payload == m_appliedNetworkSettings)
        return;
    m_networkUpdateBusy = true;
    auto *socket = new QLocalSocket(this);
    auto *timeout = new QTimer(socket);
    timeout->setSingleShot(true);
    const auto finish = [this, socket, payload](bool ok, const QString &reason) {
        if (socket->property("finished").toBool()) return;
        socket->setProperty("finished", true);
        m_networkUpdateBusy = false;
        if (ok) {
            m_appliedNetworkSettings = payload;
            setMessage(tr("网络配置已保存并生效，当前串流保持连接"));
            qInfo("host network settings applied");
        } else {
            setMessage(tr("网络配置已保存，但应用失败：%1").arg(reason));
            qWarning("host network settings rejected: %s", qPrintable(reason));
        }
        socket->abort();
        socket->deleteLater();
        if (m_networkUpdatePending) {
            m_networkUpdatePending = false;
            QTimer::singleShot(0, this, &HostBridge::refreshNetworkSettings);
        }
    };
    connect(socket, &QLocalSocket::connected, this, [socket, payload] {
        socket->write("network " + payload + '\n');
    });
    connect(socket, &QLocalSocket::readyRead, this, [socket, finish] {
        if (!socket->canReadLine()) return;
        const QString reply = QString::fromUtf8(socket->readLine()).trimmed();
        finish(reply == QStringLiteral("ok"), reply);
    });
    connect(socket, &QLocalSocket::errorOccurred, this, [socket, finish](QLocalSocket::LocalSocketError) {
        finish(false, socket->errorString());
    });
    connect(timeout, &QTimer::timeout, this, [finish] { finish(false, tr("被控端未确认配置更新")); });
    timeout->start(2000);
    socket->connectToServer(m_controlPipe);
}

void HostBridge::setAccountSession(const QString &base, const QString &path)
{
    if (m_accountBase == base && m_accountSession == path)
        return;
    m_accountBase = base;
    m_accountSession = path;
    if (!running() || m_offlineDir || m_serviceManaged)
        return;
    m_accountRestartPending = true;
    QTimer::singleShot(0, this, &HostBridge::restartForAccountWhenIdle);
}

void HostBridge::restartForAccountWhenIdle()
{
    if (!m_accountRestartPending || !running()
        || (m_state != QStringLiteral("waiting") && m_state != QStringLiteral("starting")))
        return;
    m_accountRestartPending = false;
    m_restartAttempts = 0;
    m_restartForAccount = true;
    m_proc.terminate();
    QTimer::singleShot(3000, this, [this] {
        if (m_restartForAccount && running())
            m_proc.kill();
    });
}

void HostBridge::startOfflinePairing()
{
    refreshServiceState();
    if (m_serviceManaged || m_connections > 0) {
        setMessage(tr("请先结束当前会话；系统服务托管时请使用服务提供的连接方式"));
        return;
    }
    stop();
    if (running() && !m_proc.waitForFinished(1000)) {
        setMessage(tr("正在停止被控端，请稍后再试"));
        return;
    }
    m_offlineCode.clear();
    m_offlineDir = std::make_unique<QTemporaryDir>(QDir::tempPath() + QStringLiteral("/hrafnspan-offline-XXXXXX"));
    if (!m_offlineDir->isValid()) {
        m_offlineDir.reset();
        setMessage(tr("无法创建跨网配对临时文件"));
        emit offlineChanged();
        return;
    }
    emit offlineChanged();
    begin();
}

void HostBridge::endOfflinePairing()
{
    if (m_connections > 0) { setMessage(tr("请先断开当前会话")); return; }
    stop();
    if (running() && !m_proc.waitForFinished(1000)) return;
    m_offlineDir.reset();
    m_offlineCode.clear();
    emit offlineChanged();
    begin();
}

void HostBridge::copyOfflineCode()
{
    if (m_offlineCode.isEmpty() || !running()) return;
    QGuiApplication::clipboard()->setText(m_offlineCode);
    setMessage(tr("已复制跨网连接码"));
}

QString HostBridge::offlineCodeQr(int size) const
{
    return m_offlineCode.isEmpty() ? QString() : qrForText(m_offlineCode, size);
}

void HostBridge::submitOfflineReturn(const QString &raw)
{
    QString code = raw.trimmed().toUpper();
    code.remove(QRegularExpression(QStringLiteral("\\s+")));
    if (!m_offlineDir || !running() || code.size() > 1600 ||
        !QRegularExpression(QStringLiteral("^ORR1-[A-Z2-7-]+$")).match(code).hasMatch()) {
        setMessage(tr("请粘贴控制端生成的完整回传码"));
        return;
    }
    const QString path = m_offlineDir->filePath(QStringLiteral("return.txt"));
    if (QFileInfo::exists(path)) { setMessage(tr("回传码已提交，正在连接")); return; }
    QSaveFile file(path);
    const QByteArray bytes = code.toLatin1() + '\n';
    if (!file.open(QIODevice::WriteOnly) || file.write(bytes) != bytes.size() || !file.commit()) {
        setMessage(tr("回传码保存失败，请重试"));
        return;
    }
    setMessage(tr("正在建立跨网连接…"));
}

void HostBridge::disconnectClient()
{
    if (!running()) {
        setMessage(tr("被控端没有在运行"));
        return;
    }
    if (m_controlPipe.isEmpty()) {
        setMessage(tr("控制管道还没准备好，稍后再试"));
        return;
    }
    QLocalSocket sock;
    // 本机管道 1 秒还连不上就是真有问题，没必要让界面卡住。
    sock.connectToServer(m_controlPipe);
    if (!sock.waitForConnected(1000)) {
        setMessage(tr("连不上被控端控制管道：%1").arg(sock.errorString()));
        qInfo("disconnect failed: %s", qPrintable(sock.errorString()));
        return;
    }
    sock.write("disconnect\n");
    sock.waitForBytesWritten(1000);
    QString reply;
    if (sock.waitForReadyRead(1000))
        reply = QString::fromUtf8(sock.readAll()).trimmed();
    sock.disconnectFromServer();
    setMessage(reply == QStringLiteral("ok") ? tr("已要求被控端断开当前会话")
                                              : tr("断开请求没有被确认：%1").arg(reply));
    qInfo("disconnect sent: %s", qPrintable(reply.isEmpty() ? QStringLiteral("no-reply") : reply));
}

void HostBridge::copyLinkCode()
{
    if (m_linkCode.isEmpty()) {
        setMessage(tr("还没有连接码：被控端还没启动完"));
        return;
    }
    QGuiApplication::clipboard()->setText(m_linkCode);
    if (m_linkCodeRemaining <= 0) {
        // 过期了仍然复制：用户可能只是想留档，但必须告诉他现在粘过去连不上。
        setMessage(tr("连接码已过期：已复制，但需要重启被控端换成新码"));
        qInfo("link code copied: expired");
        return;
    }
    setMessage(tr("连接码已复制（还剩 %1 秒）").arg(m_linkCodeRemaining));
    qInfo("link code copied");
}

QString HostBridge::linkCodeQr(int size, const QString &pairCode) const
{
    if (m_linkCode.isEmpty())
        return QString();
    static const QRegularExpression pairFormat(QStringLiteral("^[0-9]{8}$"));
    const QString code = !m_linkCode.startsWith(QStringLiteral("OR2")) && !m_linkCode.startsWith(QStringLiteral("OR3")) && pairFormat.match(pairCode).hasMatch()
        ? QStringLiteral("ORQR1:%1:%2").arg(m_linkCode, pairCode)
        : m_linkCode;
    return qrForText(code, size);
}

QString HostBridge::qrForText(const QString &code, int size) const
{
    const int px = qBound(96, size, 1024);
    const QString key = code + QLatin1Char('@') + QString::number(px);
    if (key == m_qrCacheKey && !m_qrCache.isEmpty())
        return m_qrCache;

    using qrcodegen::QrCode;
    const QByteArray text = code.toUtf8();
    const QrCode qr = QrCode::encodeText(text.constData(), QrCode::Ecc::LOW);
    // quiet zone 按规范留 4 个模块：贴边画的码手机上经常解不出来。
    const int border = 4;
    const int modules = qr.getSize() + border * 2;
    const int scale = qMax(1, px / modules);
    QImage img(modules * scale, modules * scale, QImage::Format_RGB32);
    img.fill(Qt::white);
    {
        QPainter p(&img);
        p.setPen(Qt::NoPen);
        p.setBrush(Qt::black);
        for (int y = 0; y < qr.getSize(); ++y) {
            for (int x = 0; x < qr.getSize(); ++x) {
                if (qr.getModule(x, y))
                    p.drawRect(QRect((x + border) * scale, (y + border) * scale, scale, scale));
            }
        }
    }
    QByteArray png;
    QBuffer buf(&png);
    buf.open(QIODevice::WriteOnly);
    img.save(&buf, "PNG");
    m_qrCache = QStringLiteral("data:image/png;base64,") + QString::fromLatin1(png.toBase64());
    m_qrCacheKey = key;
    return m_qrCache;
}

void HostBridge::setLinkCode(const QString &code, int ttlSecs)
{
    const bool changed = code != m_linkCode;
    m_linkCode = code;
    if (code.isEmpty()) {
        m_linkCodeStartMs = 0;
        m_linkCodeRemaining = 0;
        if (m_linkCodeTimer)
            m_linkCodeTimer->stop();
    } else {
        m_linkCodeTtl = ttlSecs > 0 ? ttlSecs : 60;
        m_linkCodeStartMs = QDateTime::currentMSecsSinceEpoch();
        m_linkCodeRemaining = m_linkCodeTtl;
        if (m_linkCodeTimer)
            m_linkCodeTimer->start();
    }
    if (changed)
        emit linkCodeChanged();
    emit linkCodeRemainingChanged();
    // 一行 ASCII 供脚本断言；只记长度不记内容：码是临时凭据，日志会被复制来复制去。
    qInfo("link code: %d chars ttl=%d", int(m_linkCode.size()),
          m_linkCode.isEmpty() ? 0 : m_linkCodeTtl);
}

void HostBridge::tickLinkCode()
{
    if (m_linkCode.isEmpty() || m_linkCodeStartMs <= 0) {
        if (m_linkCodeTimer)
            m_linkCodeTimer->stop();
        return;
    }
    const qint64 elapsedMs = QDateTime::currentMSecsSinceEpoch() - m_linkCodeStartMs;
    const qint64 leftMs = qint64(m_linkCodeTtl) * 1000 - elapsedMs;
    const int left = int(leftMs > 0 ? (leftMs + 999) / 1000 : 0);
    if (left != m_linkCodeRemaining) {
        m_linkCodeRemaining = left;
        emit linkCodeRemainingChanged();
    }
    if (left <= 0) {
        m_linkCodeTimer->stop();
        qInfo("link code expired");
        // 过期自动换新码：等着被连的机器上，一枚废码挂着只会让人白抄一次。
        // 控制管道只更换邀请码，已认证会话与持久信任必须活过自动换码与手动换码。
        if (m_linkCodeAutoRefresh && running()
            && m_linkCodeAutoRefreshes < kMaxLinkCodeAutoRefreshes) {
            ++m_linkCodeAutoRefreshes;
            setMessage(tr("连接码已过期，正在自动换新码…"));
            refreshLinkCode();
            if (m_linkCodeRemaining <= 0 && m_linkCodeAutoRefreshes < kMaxLinkCodeAutoRefreshes) {
                m_linkCodeTimer->start(3000);
            }
        }
    }
}

void HostBridge::copyPairCode()
{
    if (m_pairCode.isEmpty()) {
        setMessage(tr("还没有配对码：被控端还没启动完，或已关闭鉴权"));
        return;
    }
    QGuiApplication::clipboard()->setText(m_pairCode);
    setMessage(tr("配对码已复制"));
    qInfo("pair code copied");
}

QString HostBridge::resolveAutostartKey() const
{
    const QString override = qEnvironmentVariable("HRAFNSPAN_RUN_KEY");
    return override.isEmpty() ? QString::fromLatin1(kDefaultRunKey) : override;
}

QString HostBridge::autostartCommand() const
{
    // 自启动只拉起面板（面板再拉起 agent），分两条自启项会让「关掉窗口」失去意义。
    // --host on 省掉开机点开关；--autostart-minimized 直接缩到托盘，免得每次开机弹窗挡人。
    return QStringLiteral("\"%1\" --host on --autostart-minimized").arg(QCoreApplication::applicationFilePath());
}

bool HostBridge::autostartEnabled() const
{
    QSettings run(resolveAutostartKey(), QSettings::NativeFormat);
    return run.contains(QString::fromLatin1(kValueName));
}

void HostBridge::setEncoderPreference(const QString &value)
{
    const QString v = value.trimmed().toLower();
    if (!isKnownEncoder(v)) {
        qWarning("host encoder: 忽略未知取值 %s（只认 auto/nvenc/mft/software）",
                 qPrintable(value));
        return;
    }
    if (v == m_encoderPreference)
        return;
    m_encoderPreference = v;
    QSettings s(QStringLiteral("Hrafnspan"), QStringLiteral("Hrafnspan"));
    s.setValue(QStringLiteral("host/encoder"), m_encoderPreference);
    emit encoderPreferenceChanged();
    // 一行 ASCII：截图断言之外，验证脚本也能只靠日志确认开关传到了桥里。
    qInfo("host encoder: %s running=%d", qPrintable(m_encoderPreference), running() ? 1 : 0);
}

void HostBridge::setDisplayModeEnabled(bool on)
{
    if (on == m_displayMode)
        return;
    m_displayMode = on;
    auto s = makeSettings();
    s->setValue(QStringLiteral("host/display_mode"), on);
    s->sync();
    emit displayModeChanged();
    qInfo("host display mode: %s running=%d", on ? "on" : "off", running() ? 1 : 0);
    if (running())
        setMessage(tr("下次启动被控端后生效"));
}

void HostBridge::setVirtualDisplayEnabled(bool on)
{
    if (on == m_virtualDisplay)
        return;
    m_virtualDisplay = on;
    auto s = makeSettings();
    s->setValue(QStringLiteral("host/virtual_display"), on);
    s->sync();
    emit virtualDisplayChanged();
    qInfo("host virtual display: %s running=%d", on ? "auto" : "off", running() ? 1 : 0);
    if (running())
        setMessage(tr("下次启动被控端后生效"));
}

void HostBridge::setRelayHostEnabled(bool on)
{
    if (on == m_relayHost)
        return;
    m_relayHost = on;
    auto s = makeSettings();
    s->setValue(QStringLiteral("host/relay"), on);
    s->sync();
    // 房间值随开关重算一次：中继地址可能刚在「连接」组里填过。
    const QString room =
        deriveRelayRoom(s->value(QStringLiteral("relay/addr")).toString().trimmed());
    if (room != m_relayRoom) {
        m_relayRoom = room;
        emit relayRoomChanged();
    }
    emit relayHostChanged();
    qInfo("host relay: %s addr_set=%d room_len=%d running=%d", on ? "on" : "off",
          !room.isEmpty() ? 1 : 0, int(room.size()), running() ? 1 : 0);
    if (running())
        setMessage(tr("下次启动被控端后生效"));
}

void HostBridge::setAutostart(bool on)
{
    QSettings run(resolveAutostartKey(), QSettings::NativeFormat);
    if (on)
        run.setValue(QString::fromLatin1(kValueName), autostartCommand());
    else
        run.remove(QString::fromLatin1(kValueName));
    run.sync();
    // 同步失败（权限/组策略）时按实际落盘结果回读，别让界面显示成功。
    const bool actual = autostartEnabled();
    emit autostartChanged();
    setMessage(on == actual ? tr(on ? "已设置为开机启动" : "已取消开机启动")
                            : tr("开机启动设置未生效（可能被组策略限制）"));
    qInfo("autostart set: %s -> %s", on ? "on" : "off", actual ? "on" : "off");
}

void HostBridge::reportSnapshot()
{
    // 一行 ASCII：脚本按正则取值，避免代码页把中文断言弄坏。
    qInfo("agent snapshot: state=%s pair_ready=%d device=%s listen=%s connections=%d link_code_len=%d link_code_left=%d",
          qPrintable(m_state), int(!m_pairCode.isEmpty()), qPrintable(m_deviceId),
          qPrintable(m_listenAddress), m_connections, int(m_linkCode.size()),
          m_linkCodeRemaining);
}

QString HostBridge::firewallHint() const
{
    if (m_firewallPort <= 0)
        return tr("直连端口未放行，其它设备会一直超时。");
    // 文案要短：与「放行防火墙」按钮同屏，长一句会把按钮挤到折叠线以下。
    return tr("直连端口 %1 未放行，其它设备会一直超时（本机自连不受影响）。")
        .arg(m_firewallPort);
}

QString HostBridge::resolveFirewallScript() const
{
    const QByteArray override = qgetenv("HRAFNSPAN_FIREWALL_SCRIPT");
    if (!override.isEmpty()) {
        const QString path = QString::fromLocal8Bit(override);
        if (QFileInfo::exists(path))
            return path;
    }
    // agent 同目录优先（发布包把 scripts/ 摆在被控端旁边），安装版用外壳目录，开发机再退到仓库根（CMake 注入 HRAFNSPAN_REPO_ROOT）。
    QStringList candidates;
    if (!m_agentPath.isEmpty())
        candidates << QFileInfo(m_agentPath).absolutePath()
                          + QStringLiteral("/scripts/allow-firewall.ps1");
    candidates << QCoreApplication::applicationDirPath()
                      + QStringLiteral("/scripts/allow-firewall.ps1");
#ifdef HRAFNSPAN_REPO_ROOT
    candidates << QStringLiteral(HRAFNSPAN_REPO_ROOT)
                      + QStringLiteral("/scripts/allow-firewall.ps1");
#endif
    for (const QString &candidate : candidates) {
        if (QFileInfo::exists(candidate))
            return candidate;
    }
    return QString();
}

void HostBridge::allowFirewall()
{
    if (m_firewallBusy)
        return;
#if !defined(Q_OS_WIN)
    setMessage(tr("当前平台不需要放行防火墙"));
#else
    const quint16 port = m_firewallPort > 0 ? quint16(m_firewallPort) : listenPort(m_listen);
    if (!port) {
        setMessage(tr("还不知道要放行哪个端口：先打开被控端"));
        return;
    }
    if (m_agentPath.isEmpty()) {
        setMessage(tr("找不到 hrafnspan-agent.exe（用 --agent 指定）"));
        return;
    }
    const QString script = resolveFirewallScript();
    if (script.isEmpty()) {
        setMessage(tr("找不到 scripts\allow-firewall.ps1：安装不完整，请重新安装"));
        qWarning("host: allow-firewall.ps1 not found");
        return;
    }
    // 规则是「程序 + 端口」的：脚本按这两个值建，规则名要与 agent 自检时逐字一致，否则会「点了放行、下次启动又说没放行」。
    const QString parameters =
        QStringLiteral("-NoProfile -ExecutionPolicy Bypass -File \"%1\" -Apply -Port %2 -Exe \"%3\"")
            .arg(script)
            .arg(port)
            .arg(m_agentPath);
    SHELLEXECUTEINFOW info{};
    info.cbSize = sizeof(info);
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
    info.lpVerb = L"runas";
    info.lpFile = L"powershell.exe";
    const std::wstring wideParameters = parameters.toStdWString();
    info.lpParameters = wideParameters.c_str();
    info.nShow = SW_HIDE;
    m_firewallBusy = true;
    emit firewallChanged();
    if (!ShellExecuteExW(&info) || !info.hProcess) {
        const DWORD error = GetLastError();
        m_firewallBusy = false;
        emit firewallChanged();
        if (error == ERROR_CANCELLED)
            setMessage(tr("已取消提权：直连端口 %1 仍未放行").arg(port));
        else
            setMessage(tr("放行防火墙失败：无法发起提权（错误 %1）").arg(error));
        qWarning("host: ShellExecuteExW runas failed error=%lu", error);
        return;
    }
    // UAC 提示可能停留很久：等待与取退出码放到后台线程，界面不能卡住。
    const HANDLE process = info.hProcess;
    const QString exe = m_agentPath;
    std::thread([this, process, port, exe]() {
        DWORD code = 1;
        WaitForSingleObject(process, INFINITE);
        if (!GetExitCodeProcess(process, &code))
            code = 0xFFFFFFFFu;
        CloseHandle(process);
        QMetaObject::invokeMethod(
            this,
            [this, port, exe, code]() {
                m_firewallBusy = false;
                if (code == 0) {
                    QSettings(QStringLiteral("Hrafnspan"), QStringLiteral("Hrafnspan")).setValue(QStringLiteral("firewall/allowed"),
                                         QStringLiteral("%1|%2").arg(exe).arg(port));
                    m_firewallBlocked = false;
                    setMessage(tr("已放行防火墙：直连端口 %1 现在可以被其它设备连上").arg(port));
                    qInfo("host: firewall rule applied port=%u", port);
                } else if (code == 2) {
                    setMessage(tr("放行需要管理员权限：请允许 UAC 提示后重试"));
                } else {
                    setMessage(tr("放行防火墙失败（脚本退出码 %1）").arg(code));
                }
                emit firewallChanged();
            },
            Qt::QueuedConnection);
    }).detach();
#endif
}

void HostBridge::onStderr()
{
    m_pending += m_proc.readAllStandardError();
    int idx = m_pending.indexOf('\n');
    while (idx >= 0) {
        QByteArray line = m_pending.left(idx);
        m_pending.remove(0, idx + 1);
        if (line.endsWith('\r'))
            line.chop(1);
        handleLine(QString::fromUtf8(line));
        idx = m_pending.indexOf('\n');
    }
    // 防止对端一直不换行把缓冲撑爆（1 MiB）。
    if (m_pending.size() > 1 << 20)
        m_pending.clear();
}

void HostBridge::onStdout()
{
    m_outPending += m_proc.readAllStandardOutput();
    int idx = m_outPending.indexOf('\n');
    while (idx >= 0) {
        QByteArray raw = m_outPending.left(idx);
        m_outPending.remove(0, idx + 1);
        if (raw.endsWith('\r'))
            raw.chop(1);
        const QString text = QString::fromUtf8(raw).trimmed();
        // 只认 LINK_CODE=OR1-… 这一种格式；stdout 将来若加别的行，这里不做猜测。
        static const QString kPrefix = QStringLiteral("LINK_CODE=");
        if (text.startsWith(kPrefix)) {
            const QString code = text.mid(kPrefix.size()).trimmed();
            if (!code.isEmpty())
                setLinkCode(code, m_linkCodeTtl);
        }
        idx = m_outPending.indexOf('\n');
    }
    // 防止对端一直不换行把缓冲撑爆（1 MiB）。
    if (m_outPending.size() > 1 << 20)
        m_outPending.clear();
}

void HostBridge::handleLine(const QString &raw)
{
    // 先剥 ANSI：颜色序列会贴在字段前面，"\s字段=" 的正则匹配不到。
    const QString line = stripAnsi(raw);

    // 留住最近一条 ERROR（两种形状：tracing 的 " ERROR " 带线程号，与 Rust 顶层 "Error:"），面板要能说清为什么失败。
    // 截断尾巴：日志正文在前面，时间戳/线程号没有诊断价值。
    if (line.contains(QStringLiteral(" ERROR ")) || line.startsWith(QStringLiteral("Error:"))) {
        QString text = line.trimmed();
        // agent 只报 "Error: 监听失败" 时补一句谁占着；重新查表而不是复用 begin() 的结果，占用者可能刚换人。
#ifdef Q_OS_WIN
        if (text.contains(QStringLiteral("监听失败"))) {
            const quint16 port = listenPort(m_listen);
            const QString owner = port ? describePortOwner(port) : QString();
            if (!owner.isEmpty()) {
                text = tr("监听失败：端口 %1 已被 %2 占用（关掉它，或在设置里换监听端口）")
                           .arg(port)
                           .arg(owner);
            }
        }
#endif
        if (text.size() > 200)
            text = text.right(200);
        if (text != m_lastError) {
            m_lastError = text;
            emit lastErrorChanged();
        }
    }

    // 连接码日志带 ttl_secs（stdout 的 LINK_CODE 行没有）：拿到真实 TTL 再算倒计时，默认 60 只是兜底。
    if (line.contains(QStringLiteral("link_code"))) {
        const int ttl = fieldValue(line, "ttl_secs").toInt();
        if (ttl > 0) {
            m_linkCodeTtl = ttl;
            if (!m_linkCode.isEmpty())
                setLinkCode(m_linkCode, ttl);
        }
    }

    if (line.contains(QStringLiteral("配对码"))) {
        const QString code = fieldValue(line, "code");
        if (!code.isEmpty() && code != m_pairCode) {
            m_pairCode = code;
            emit pairCodeChanged();
            qInfo("pair code ready");
        }
    }
    const QString device = fieldValue(line, "device");
    if (!device.isEmpty() && device != m_deviceId) {
        m_deviceId = device;
        emit deviceIdChanged();
    }
    // 直连端口未被防火墙放行：agent 自检后打的一行；只收结论，提权留给用户点按钮。
    // tracing 的 fmt 层会给字符串字段加引号，必须按 event="firewall_hint" 匹配。
    if (line.contains(QStringLiteral("event=\"firewall_hint\""))) {
        const int port = fieldValue(line, "port").toInt();
        // 用户上次已放行成功（标记 = exe|port）：不再打扰，静默跳过。
        const QString marker =
            QSettings(QStringLiteral("Hrafnspan"), QStringLiteral("Hrafnspan")).value(QStringLiteral("firewall/allowed")).toString();
        const bool allowedBefore = port > 0 && !m_agentPath.isEmpty()
            && marker == QStringLiteral("%1|%2").arg(m_agentPath).arg(port);
        if (port > 0 && !allowedBefore) {
            m_firewallPort = port;
            if (!m_firewallBlocked) {
                m_firewallBlocked = true;
                emit firewallChanged();
            }
            qInfo("host: firewall hint port=%d", port);
        }
    } else if (line.contains(QStringLiteral("event=\"firewall_ok\""))
               || line.contains(QStringLiteral("event=\"firewall_added\""))) {
        if (m_firewallBlocked) {
            m_firewallBlocked = false;
            emit firewallChanged();
            qInfo("host: firewall hint cleared");
        }
    }

    const QString addr = fieldValue(line, "addr");
    if (!addr.isEmpty() && addr != m_listenAddress) {
        m_listenAddress = addr;
        emit listenAddressChanged();
    }
    const QString capture = fieldValue(line, "capture");
    if (!capture.isEmpty() && capture != m_capture) {
        m_capture = capture;
        emit captureChanged();
    }

    // 只认 encoder_effective，否则 --input 的 backend="sendinput" 也会被当成编码器。
    if (line.contains(QStringLiteral("encoder_effective"))
        || line.contains(QStringLiteral("encoder_selected"))) {
        QString backend = fieldValue(line, "backend");
        if (backend.startsWith(QLatin1Char('"')) && backend.endsWith(QLatin1Char('"'))
            && backend.size() >= 2) {
            backend = backend.mid(1, backend.size() - 2);
        }
        if (!backend.isEmpty() && backend != m_effectiveEncoder) {
            m_effectiveEncoder = backend;
            emit effectiveEncoderChanged();
            qInfo("host encoder effective: %s", qPrintable(m_effectiveEncoder));
        }
    }

    const QString event = fieldValue(line, "event").remove(QLatin1Char('"'));
    if (line.contains(QStringLiteral("agent 就绪")) || event == QStringLiteral("host_waiting")) {
        if (m_connections != 0) {
            m_connections = 0;
            emit connectionsChanged();
        }
        setState(QStringLiteral("waiting"));
        // Catch edits made while the child was still starting its control pipe.
        QTimer::singleShot(100, this, &HostBridge::refreshNetworkSettings);
        if (m_accountRestartPending)
            QTimer::singleShot(0, this, &HostBridge::restartForAccountWhenIdle);
    } else if (event == QStringLiteral("host_connecting") || event == QStringLiteral("session_takeover")) {
        if (m_connections == 0) {
            m_connections = 1;
            emit connectionsChanged();
        }
        m_linkCodeAutoRefreshes = 0;
        setState(QStringLiteral("connecting"));
    } else if (event == QStringLiteral("first_frame")) {
        m_restartAttempts = 0;
        setState(QStringLiteral("streaming"));
    }
}

void HostBridge::onFinished(int exitCode, QProcess::ExitStatus status)
{
    Q_UNUSED(status);
    onStderr();
    if (!m_pending.isEmpty()) {
        handleLine(QString::fromUtf8(m_pending));
        m_pending.clear();
    }
    // 进程不在了：实际编码后端必须跟着清掉。
    if (!m_effectiveEncoder.isEmpty()) {
        m_effectiveEncoder.clear();
        emit effectiveEncoderChanged();
    }
    emit runningChanged();
    if (m_restartForAccount) {
        m_restartForAccount = false;
        QTimer::singleShot(0, this, [this] {
            if (m_wantHosting && !running())
                begin();
        });
        return;
    }
    if (m_connections != 0) {
        m_connections = 0;
        emit connectionsChanged();
    }

    if (m_offlineDir) {
        m_wantHosting = false;
        setState(m_stopping ? QStringLiteral("stopped") : QStringLiteral("error"));
        if (!m_stopping) {
            setMessage(m_lastError.isEmpty() ? tr("跨网配对已结束，请重新生成连接码") : m_lastError);
            qWarning("offline pairing ended: exit=%d reason=%s", exitCode, qPrintable(m_lastError));
        }
        emit offlineChanged();
        return;
    }
    if (m_stopping || !m_wantHosting) {
        setState(QStringLiteral("stopped"));
    } else if (m_restartAttempts < kMaxRestarts) {
        // 无人值守的机器最怕崩了没人点开关：异常退出后再拉两次，间隔逐次拉长，给端口释放/驱动复位留时间。
        ++m_restartAttempts;
        const int delayMs = 1500 * m_restartAttempts;
        setState(QStringLiteral("error"));
        setMessage(tr("被控端异常退出（退出码 %1），%2 秒后自动重启（第 %3 次）%4")
                       .arg(exitCode)
                       .arg(delayMs / 1000.0)
                       .arg(m_restartAttempts)
                       .arg(m_lastError.isEmpty() ? QString()
                                                  : tr("；最近错误：%1").arg(m_lastError)));
        qWarning("host: agent exited code=%d, restart in %d ms attempt=%d",
                 exitCode, delayMs, m_restartAttempts);
        QTimer::singleShot(delayMs, this, [this]() {
            if (!m_wantHosting || running())
                return;
            qInfo("host: auto-restart attempt %d", m_restartAttempts);
            begin();
        });
    } else {
        setState(QStringLiteral("error"));
        setMessage(tr("被控端连续 %1 次异常退出，已停止自动重启；请查看日志后手动打开开关%2")
                       .arg(kMaxRestarts)
                       .arg(m_lastError.isEmpty() ? QString()
                                                  : tr("。最近错误：%1").arg(m_lastError)));
    }
    qInfo("agent exited: code=%d", exitCode);
}

void HostBridge::setState(const QString &state)
{
    if (m_state == state)
        return;
    m_state = state;
    emit stateChanged();
    qInfo("state: %s", qPrintable(m_state));
}

void HostBridge::setMessage(const QString &text)
{
    if (m_actionMessage == text)
        return;
    m_actionMessage = text;
    emit actionMessageChanged();
}
