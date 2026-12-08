#include "agent_bridge.h"

#include <QClipboard>
#include <QCoreApplication>
#include <QDateTime>
#include <QDir>
#include <QFileInfo>
#include <QGuiApplication>
#include <QLocalSocket>
#include <QRegularExpression>
#include <QSettings>
#include <QTimer>

namespace {

// 自动启动的注册表位置。验证脚本用 HRAFNSPAN_RUN_KEY 指到别处，避免污染真实自启项。
const char *kDefaultRunKey = "HKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const char *kValueName = "HrafnspanAgent";

// 日志字段解析：取值一律用 ASCII 键，中文只用于判断发生了什么。
QString fieldValue(const QString &line, const char *key)
{
    const QRegularExpression re(QStringLiteral("(?:^|\\s)%1=(\\S+)").arg(QLatin1String(key)));
    const auto m = re.match(line);
    return m.hasMatch() ? m.captured(1) : QString();
}

// tracing 的颜色码会贴在字段前，解析前先剥掉 ANSI 序列。
QString stripAnsi(const QString &line)
{
    static const QRegularExpression ansi(QStringLiteral("\\x1b\\[[0-9;]*[A-Za-z]"));
    return QString(line).remove(ansi);
}

} // namespace

AgentBridge::AgentBridge(QObject *parent)
    : QObject(parent)
{
    m_proc.setProcessChannelMode(QProcess::SeparateChannels);
    // agent 的日志走 stderr；stdout 留着给以后可能的结构化输出。
    connect(&m_proc, &QProcess::readyReadStandardError, this, &AgentBridge::onStderr);
    // 连接码走 stdout（LINK_CODE=OR1-…），与 stderr 的日志分开读。
    connect(&m_proc, &QProcess::readyReadStandardOutput, this, &AgentBridge::onStdout);
    connect(&m_proc, &QProcess::finished, this, &AgentBridge::onFinished);
    connect(&m_proc, &QProcess::errorOccurred, this, [this](QProcess::ProcessError err) {
        if (err == QProcess::FailedToStart) {
            setState(QStringLiteral("error"));
            setMessage(tr("被控端程序启动失败：%1").arg(m_agentPath));
        }
    });

    m_linkCodeTimer = new QTimer(this);
    m_linkCodeTimer->setInterval(1000);
    connect(m_linkCodeTimer, &QTimer::timeout, this, &AgentBridge::tickLinkCode);
}

AgentBridge::~AgentBridge()
{
    // 面板是 agent 的父进程：析构时必须结束它，否则端口仍被占用。
    if (m_proc.state() != QProcess::NotRunning) {
        m_proc.kill();
        m_proc.waitForFinished(1000);
    }
}

void AgentBridge::setAgentPath(const QString &path)
{
    m_agentPath = path;
}

void AgentBridge::setListen(const QString &listen)
{
    m_listen = listen;
    emit listenAddressChanged();
}

void AgentBridge::begin()
{
    if (running())
        return;
    if (m_agentPath.isEmpty()) {
        setState(QStringLiteral("error"));
        setMessage(tr("找不到 hrafnspan-agent.exe（用 --agent 指定）"));
        return;
    }
    setState(QStringLiteral("starting"));
    setMessage(QString());
    m_stopping = false;
    QStringList args;
    args << QStringLiteral("--listen") << m_listen;
    // 显式传参不依赖 agent 默认值：控制端断开后保持等待，而不是跟着退出。
    args << QStringLiteral("--single-session") << QStringLiteral("off");
    // 控制管道名带面板 pid，同机多面板不会互抢。
    m_controlPipe = QStringLiteral("hrafnspan-panel-%1").arg(QCoreApplication::applicationPid());
    args << QStringLiteral("--control-pipe") << m_controlPipe;
    // 面板拉起的被控端一律开连接码，用户不必去翻 agent 日志抄地址。
    args << QStringLiteral("--link-code") << QStringLiteral("on");
    // 旧码已作废，启动前清掉。
    setLinkCode(QString(), 0);
    m_proc.setProgram(m_agentPath);
    m_proc.setArguments(args);
    m_proc.start();
    emit runningChanged();
}

void AgentBridge::stop()
{
    if (!running())
        return;
    m_stopping = true;
    m_proc.terminate();
    if (!m_proc.waitForFinished(3000))
        m_proc.kill();
}

void AgentBridge::disconnectClient()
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
    // 本机管道 1 秒连不上即视为异常。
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

void AgentBridge::copyLinkCode()
{
    if (m_linkCode.isEmpty()) {
        setMessage(tr("还没有连接码：被控端还没启动完"));
        return;
    }
    QGuiApplication::clipboard()->setText(m_linkCode);
    if (m_linkCodeRemaining <= 0) {
        setMessage(tr("连接码已过期：已复制，但需要重启被控端换成新码"));
        qInfo("link code copied: expired");
        return;
    }
    setMessage(tr("连接码已复制（还剩 %1 秒）").arg(m_linkCodeRemaining));
    qInfo("link code copied");
}

void AgentBridge::setLinkCode(const QString &code, int ttlSecs)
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
    // 只记长度不记内容：码是临时凭据；ASCII 便于脚本断言。
    qInfo("link code: %d chars ttl=%d", int(m_linkCode.size()),
          m_linkCode.isEmpty() ? 0 : m_linkCodeTtl);
}

void AgentBridge::tickLinkCode()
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
    }
}

void AgentBridge::copyPairCode()
{
    if (m_pairCode.isEmpty()) {
        setMessage(tr("还没有配对码：被控端还没启动完，或已关闭鉴权"));
        return;
    }
    QGuiApplication::clipboard()->setText(m_pairCode);
    setMessage(tr("配对码已复制"));
    qInfo("pair code copied");
}

QString AgentBridge::resolveAutostartKey() const
{
    const QString override = qEnvironmentVariable("HRAFNSPAN_RUN_KEY");
    return override.isEmpty() ? QString::fromLatin1(kDefaultRunKey) : override;
}

QString AgentBridge::autostartCommand() const
{
    // 自启动只拉起面板（面板再拉起 agent）：分两条自启项会让"关掉窗口"失去意义。
    return QStringLiteral("\"%1\" --autostart-minimized").arg(QCoreApplication::applicationFilePath());
}

bool AgentBridge::autostartEnabled() const
{
    QSettings run(resolveAutostartKey(), QSettings::NativeFormat);
    return run.contains(QString::fromLatin1(kValueName));
}

void AgentBridge::setAutostart(bool on)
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

void AgentBridge::reportSnapshot()
{
    // 一行 ASCII：脚本按正则取值，避免代码页把中文断言弄坏。
    qInfo("agent snapshot: state=%s pair_code=%s device=%s listen=%s connections=%d link_code_len=%d link_code_left=%d",
          qPrintable(m_state), qPrintable(m_pairCode), qPrintable(m_deviceId),
          qPrintable(m_listenAddress), m_connections, int(m_linkCode.size()),
          m_linkCodeRemaining);
}

void AgentBridge::onStderr()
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
    // 防止对端一直不换行把缓冲撑爆。
    if (m_pending.size() > 1 << 20)
        m_pending.clear();
}

void AgentBridge::onStdout()
{
    m_outPending += m_proc.readAllStandardOutput();
    int idx = m_outPending.indexOf('\n');
    while (idx >= 0) {
        QByteArray raw = m_outPending.left(idx);
        m_outPending.remove(0, idx + 1);
        if (raw.endsWith('\r'))
            raw.chop(1);
        const QString text = QString::fromUtf8(raw).trimmed();
        // 只认这一种格式（LINK_CODE=OR1-…）；stdout 将来若加别的行，这里不做猜测。
        static const QString kPrefix = QStringLiteral("LINK_CODE=");
        if (text.startsWith(kPrefix)) {
            const QString code = text.mid(kPrefix.size()).trimmed();
            if (!code.isEmpty())
                setLinkCode(code, m_linkCodeTtl);
        }
        idx = m_outPending.indexOf('\n');
    }
    // 防止对端一直不换行把缓冲撑爆。
    if (m_outPending.size() > 1 << 20)
        m_outPending.clear();
}

void AgentBridge::handleLine(const QString &raw)
{
    const QString line = stripAnsi(raw);

    // 优先用日志里的 ttl_secs，默认 60 仅兜底。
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
            qInfo("pair code: %s", qPrintable(m_pairCode));
        }
    }
    const QString device = fieldValue(line, "device");
    if (!device.isEmpty() && device != m_deviceId) {
        m_deviceId = device;
        emit deviceIdChanged();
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

    if (line.contains(QStringLiteral("agent 就绪"))) {
        setState(QStringLiteral("waiting"));
    } else if (line.contains(QStringLiteral("控制端已连接"))) {
        m_connections += 1;
        emit connectionsChanged();
        setState(QStringLiteral("connected"));
    } else if (line.contains(QStringLiteral("开始推流"))) {
        setState(QStringLiteral("streaming"));
    } else if (line.contains(QStringLiteral("会话已结束"))
               || line.contains(QStringLiteral("会话结束"))) {
        setState(QStringLiteral("waiting"));
    }
}

void AgentBridge::onFinished(int exitCode, QProcess::ExitStatus status)
{
    Q_UNUSED(status);
    emit runningChanged();
    if (m_stopping) {
        setState(QStringLiteral("stopped"));
    } else if (m_state == QStringLiteral("starting") || exitCode != 0) {
        setState(QStringLiteral("error"));
        setMessage(tr("被控端已退出（退出码 %1），详见日志").arg(exitCode));
    } else {
        setState(QStringLiteral("stopped"));
    }
    qInfo("agent exited: code=%d", exitCode);
}

void AgentBridge::setState(const QString &state)
{
    if (m_state == state)
        return;
    m_state = state;
    emit stateChanged();
    qInfo("state: %s", qPrintable(m_state));
}

void AgentBridge::setMessage(const QString &text)
{
    if (m_actionMessage == text)
        return;
    m_actionMessage = text;
    emit actionMessageChanged();
}
