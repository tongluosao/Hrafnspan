#include <utility>
#include "viewer_bridge.h"
#include "frame_item.h"
#include "relay_room.h"
#include "viewer_launch.h"
#include "qrcodegen.hpp"
#include <QBuffer>
#include <QPainter>
#include <QClipboard>
#include <QRegularExpression>

#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonValue>

#include "frame_provider.h"

#include <QCoreApplication>
#include <QDateTime>
#include <QDebug>
#include <QDesktopServices>
#include <QDir>
#include <QElapsedTimer>
#include <QFile>
#include <QFileInfo>
#include <QFutureWatcher>
#include <QGuiApplication>
#include <QHostAddress>
#include <QScreen>
#include <QSaveFile>
#include <QImage>
#include <QMutex>
#include <QStandardPaths>
#include <QStringList>
#include <QUrl>
#include <QVariantMap>
#include <QWindow>
#include <QtConcurrent/QtConcurrentRun>
#include <QtEndian>

#include <algorithm>
#include <atomic>
#include <cstring>

#ifdef Q_OS_WIN
#define NOMINMAX
#include <windows.h>
#endif

namespace {
// 决定设置文件放哪儿：测试可以指到一个临时文件，避免污染真实用户配置。
std::unique_ptr<QSettings> makeSettings()
{
    const QString override = qEnvironmentVariable("HRAFNSPAN_SETTINGS").trimmed();
    if (!override.isEmpty())
        return std::make_unique<QSettings>(override, QSettings::IniFormat);
    return std::make_unique<QSettings>(QSettings::IniFormat, QSettings::UserScope,
                                      QStringLiteral("Hrafnspan"), QStringLiteral("Shell"));
}

// Windows GUI 子系统进程不挂控制台，Qt 默认把 qInfo 交给 OutputDebugString，验证脚本重定向 stderr 只能拿到 0 字节；
// 设了 HRAFNSPAN_LOG_FILE 就把 Qt 日志同时追加进这个文件，不设则完全保持默认行为。状态放命名空间而不是 lambda 捕获：QtMessageHandler 是裸函数指针，带捕获的 lambda 转不过去。
QFile *g_logFile = nullptr;
QMutex g_logMutex;
QtMessageHandler g_previousHandler = nullptr;

void fileLogHandler(QtMsgType type, const QMessageLogContext &context, const QString &msg)
{
    // 先交给默认处理器：文件只是第二条出口，控制台/调试器那条不能被顶掉。
    if (g_previousHandler)
        g_previousHandler(type, context, msg);
    const QString line =
        QDateTime::currentDateTime().toString(Qt::ISODateWithMs) + QLatin1Char(' ') + msg + QLatin1Char('\n');
    QMutexLocker lock(&g_logMutex);
    if (!g_logFile)
        return;
    g_logFile->write(line.toUtf8());
    g_logFile->flush();
}

void installFileLogIfRequested()
{
    const QString path = qEnvironmentVariable("HRAFNSPAN_LOG_FILE").trimmed();
    if (path.isEmpty())
        return;
    g_logFile = new QFile(path);
    if (!g_logFile->open(QIODevice::WriteOnly | QIODevice::Append | QIODevice::Text)) {
        qWarning("log: 无法写入 HRAFNSPAN_LOG_FILE=%s，日志继续走默认出口", qPrintable(path));
        delete g_logFile;
        g_logFile = nullptr;
        return;
    }
    g_previousHandler = qInstallMessageHandler(fileLogHandler);
}

// 单块上限：协议上限 16 MiB 之外再留余量，超过就说明流错位了。
constexpr quint32 kMaxBlock = 64u * 1024u * 1024u;

// 设备卡缩略图 320x180：约为卡片槽（96x54）的三倍多，高 DPI 下不糊；再大只白占磁盘。
constexpr int kThumbWidth = 320;
constexpr int kThumbHeight = 180;
// 抓帧节奏：连上先抓一张（列表里立刻有图），之后每 30 秒换一张；更密没有意义，每次都是一次 PNG 编码 + 写盘。
constexpr qint64 kThumbIntervalMs = 30000;
// 首张等 1.2 秒：刚连上解码器可能才吐了第一张（黑场/预热帧），之后抓才认得出是哪台机器。
constexpr qint64 kThumbFirstDelayMs = 1200;

// 从 trust 清单（每行 "地址\t名字\tUnix秒\t指纹\t…"，见 reloadTrust）按地址取指纹；缩略图命名与 QML 按指纹去重必须同一份口径。
QString fingerprintOfAddress(const QString &trustedInfoList, const QString &address)
{
    const QStringList rows = trustedInfoList.split(QLatin1Char('\n'), Qt::SkipEmptyParts);
    for (const QString &row : rows) {
        const QStringList fields = row.split(QLatin1Char('\t'));
        if (fields.size() > 3 && fields.at(0) == address && !fields.at(3).isEmpty())
            return fields.at(3).trimmed();
    }
    return {};
}

bool isSyntheticTunnelHost(const QString &host)
{
    bool ipv4 = false;
    const quint32 address = QHostAddress(host).toIPv4Address(&ipv4);
    return ipv4 && (address & 0xfffe0000u) == 0xc6120000u;
}

// 自动刷新间隔默认 10 秒；HRAFNSPAN_SCAN_INTERVAL_MS 可覆盖（验证脚本不想等半分钟）。关键约束：间隔必须大于一轮扫描耗时才有意义，
// 扫描串行（m_scanning 挡重入），短于一轮的间隔会被抹平成「一轮一次」。
// 通道随之取：间隔 >= 7000 ms 走广播 + mDNS（一轮 6.4~6.8 s，慢但覆盖好，企业 AP/热点常掐广播）；
// 间隔 < 7000 ms 只开广播、超时 1 秒（一轮 1.2~1.7 s），高频轮询里 mDNS 没有额外价值却多花约 3 秒。
struct ScanCadence
{
    int intervalMs = 10000; // 0 表示关闭自动扫描
    bool fast = false;      // 是否走快速通道（见上）
    bool fromEnv = false;   // 是否来自环境变量（日志要写清来源）
};

ScanCadence scanCadence()
{
    ScanCadence out;
    const QString raw = qEnvironmentVariable("HRAFNSPAN_SCAN_INTERVAL_MS").trimmed();
    if (raw.isEmpty())
        return out;
    const QString folded = raw.toLower();
    // 关掉自动扫描（0/off）：验证脚本要证明「关掉后一次都不再自己扫」，光靠等很久没日志证明不了。
    if (folded == QLatin1String("off") || folded == QLatin1String("false")
        || folded == QLatin1String("no") || folded == QLatin1String("disabled")) {
        out.intervalMs = 0;
        out.fromEnv = true;
        return out;
    }
    bool ok = false;
    int ms = raw.toInt(&ok);
    if (!ok) {
        qWarning("scan: HRAFNSPAN_SCAN_INTERVAL_MS=%s 不是数字，按默认 %d ms 处理",
                 qPrintable(raw), out.intervalMs);
        return out;
    }
    out.fromEnv = true;
    if (ms <= 0) {
        out.intervalMs = 0; // 0 与负数都当成"关闭"，不猜用户意图
        return out;
    }
    // 低于 1 秒没有意义：一轮扫描最短也要约 1.35 秒（进程启动 + 一次广播往返）。
    if (ms < 1000) {
        qWarning("scan: HRAFNSPAN_SCAN_INTERVAL_MS=%d 太小，夹到 1000 ms", ms);
        ms = 1000;
    }
    out.intervalMs = ms;
    // 阈值 = 一轮标准扫描的耗时（6.4~6.8 s）：间隔比它短，标准通道永远排不下。
    out.fast = ms < 7000;
    return out;
}

// 把控制端/系统给的原始错误翻成用户能读懂的一句话。
// 原文有两种来源：协议层已写好的中文，以及 std::io/系统调用带出的英文（"Connection refused (os error 10061)"）；后者直接丢到界面上用户不知道该改什么。原文照样进日志。
QString friendlyViewerError(const QString &raw)
{
    const QString text = raw.trimmed();
    auto T = [](const char *s) { return QCoreApplication::translate("ViewerBridge", s); };
    if (text.isEmpty())
        return T("连接失败：控制端没有给出原因（详细原因见日志）");
    if (text.contains(QStringLiteral("已过期")))
        return T("连接码已过期：它只有 10 分钟有效期，请让对方重新生成一个");
    if (text.contains(QStringLiteral("身份不符")))
        return T("连接码与对方的实际身份不一致：可能连到了别的机器，或码在中途被替换，请核对后重新生成");
    if (text.contains(QStringLiteral("校验失败")) || text.contains(QStringLiteral("不完整"))
        || text.contains(QStringLiteral("非法字符")) || text.contains(QStringLiteral("不是连接码")))
        return T("连接码内容有误（可能少抄或多抄了一段），请重新复制完整的一串");
    if (text.contains(QStringLiteral("没有可用地址")))
        return T("这个连接码里没有可用地址：请让对方重新生成");
    if (text.contains(QStringLiteral("拒绝"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("refused"), Qt::CaseInsensitive))
        return T("对方拒绝连接：请确认被控端还在运行、端口没被别的程序占用");
    if (text.contains(QStringLiteral("超时"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("timed out"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("timeout"), Qt::CaseInsensitive))
        return T("连接超时：请确认两台机器在同一个网络里，连接码还是对方当前的地址");
    if (text.contains(QStringLiteral("证书")) || text.contains(QStringLiteral("fingerprint"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("TLS"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("handshake"), Qt::CaseInsensitive))
        return T("加密握手失败：对方的证书变了（可能换了机器或重装过），请用连接码重新配对");
    // 兜底：原文里没有一个汉字就说明是系统/英文错误，界面只给一句可操作的话。
    for (const QChar ch : text) {
        if (ch.unicode() >= 0x4E00 && ch.unicode() <= 0x9FFF)
            return text;
    }
    return T("连接失败：请检查对方是否在运行、连接码是否已过期（详细原因见日志）");
}

// 路线的中文短语；不认识的取值给空串（界面不显示），而不是把英文枚举丢给用户或猜一个最像的。
QString routeLabelOf(const QString &route)
{
    auto T = [](const char *s) { return QCoreApplication::translate("ViewerBridge", s); };
    if (route == QLatin1String("punch"))
        return T("公网打洞");
    if (route == QLatin1String("local"))
        return T("局域网直连");
    if (route == QLatin1String("linkcode"))
        return T("连接码");
    if (route == QLatin1String("account"))
        return T("账号信令");
    if (route == QLatin1String("presence"))
        return T("地址服务");
    if (route == QLatin1String("relay"))
        return T("中继");
    if (route == QLatin1String("relay-turn"))
        return T("TURN 中继");
    return {};
}

// 控制端 route_plan 的路线枚举（rendezvous::Route）与最终 route 不是一套：计划里是 lan/cached，IPC 只报 local
// （同网与「上次地址」对用户都是直连）；悬停提示要按计划里的枚举逐条说清楚，所以单独一张表。
QString planRouteLabelOf(const QString &route)
{
    auto T = [](const char *s) { return QCoreApplication::translate("ViewerBridge", s); };
    if (route == QLatin1String("punch"))
        return T("公网打洞");
    if (route == QLatin1String("lan"))
        return T("同网直连");
    if (route == QLatin1String("cached"))
        return T("上次地址");
    if (route == QLatin1String("account"))
        return T("账号信令");
    if (route == QLatin1String("linkcode"))
        return T("连接码");
    if (route == QLatin1String("presence"))
        return T("地址服务");
    if (route == QLatin1String("relay"))
        return T("中继");
    if (route == QLatin1String("relay-turn"))
        return T("TURN 中继");
    return {};
}

// 从 tracing 的一行里取 key="value" 的 value（支持反斜杠转义）；不用正则——只需找到 key=" 再读到下一个未转义引号，每行跑正则反而慢。
QString logField(const QString &line, const char *key)
{
    const QString k = QString::fromLatin1(key);
    const QString needle = k + QStringLiteral("=\"");
    const int at = line.indexOf(needle);
    if (at >= 0) {
        QString out;
        bool escaped = false;
        for (int i = at + needle.size(); i < line.size(); ++i) {
            const QChar ch = line.at(i);
            if (escaped) {
                out.append(ch);
                escaped = false;
                continue;
            }
            if (ch == QLatin1Char('\\')) {
                escaped = true;
                continue;
            }
            if (ch == QLatin1Char('"'))
                break;
            out.append(ch);
        }
        return out.trimmed();
    }
    // tracing 的 Display 字段不带引号（如 route_failed 的 error=连不上: … os error 10061），这类值总在行尾，按 " key=" 边界取到行尾；不认它失败原因会整条丢失。
    const QString bare = QLatin1Char(' ') + k + QLatin1Char('=');
    const int bareAt = line.indexOf(bare);
    if (bareAt < 0)
        return {};
    return line.mid(bareAt + bare.size()).trimmed();
}

// 失败后的「下一步」一句话：按错误分类给建议，返回 {分类, 一句中文}。分类在 C++ 而不是 QML，因为错因原文只在桥里，
// 分类要看 os error 10061 / "timed out" / 路线这些机器可读信息；分类 id 是 ASCII 只进日志，空分类表示这句没有额外建议。
struct ErrorHint
{
    const char *kind;
    QString text;
};

ErrorHint nextStepHint(const QString &raw, const QString &route)
{
    auto T = [](const char *s) { return QCoreApplication::translate("ViewerBridge", s); };
    const QString text = raw.trimmed();
    if (route == QLatin1String("punch"))
        return {"punch-only", T("检查两端的中继与 STUN 配置，以及网络的 UDP 连通性")};

    // 账号模式下「没有一台在线设备」与「服务器连不上」是两件事：前者去被控端登录，后者查服务端，混成一句用户会白折腾。
    if (route == QLatin1String("account")
        && (text.contains(QStringLiteral("不在线")) || text.contains(QStringLiteral("离线"))
            || text.contains(QStringLiteral("没有可用地址")) || text.contains(QStringLiteral("没有候选"))
            || text.contains(QStringLiteral("没有可用设备")))) {
        return {"account-offline", T("账号模式未找到在线设备：确认被控端已登录同一账号，并打开「本机被控」")};
    }
    // 中继不可用单独一条：此时直连/连接码也都不通，用户唯一能查的是服务端健康页。
    if (text.contains(QStringLiteral("中继")) || text.contains(QStringLiteral("relay"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("TURN"), Qt::CaseInsensitive)) {
        return {"relay", T("中继不可用：检查服务端 /healthz，或让对方用连接码直连")};
    }
    if (text.contains(QStringLiteral("已过期")))
        return {"linkcode-expired", T("让对方重新生成一个连接码（码只有 10 分钟有效期）")};
    if (text.contains(QStringLiteral("校验失败")) || text.contains(QStringLiteral("不完整"))
        || text.contains(QStringLiteral("非法字符")) || text.contains(QStringLiteral("不是连接码"))
        || text.contains(QStringLiteral("没有可用地址"))
        || text.contains(QStringLiteral("以 OR1- 开头"))) {
        return {"linkcode-format", T("从被控端面板重新复制完整的一串（含 OR1- 前缀，别漏中段）")};
    }
    if (text.contains(QStringLiteral("请先粘贴连接码")))
        return {"linkcode-empty", T("先复制被控端面板上那串 OR1- 开头的文本，再点连接")};
    if (text.contains(QStringLiteral("身份不符")) || text.contains(QStringLiteral("证书"))
        || text.contains(QStringLiteral("fingerprint"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("TLS"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("handshake"), Qt::CaseInsensitive)) {
        return {"identity", T("对方身份变了（换机或重装）：用对方当前的连接码重新配对一次")};
    }
    if (text.contains(QStringLiteral("拒绝"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("refused"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("10061"))) {
        // 与 friendlyViewerError 分工：那句说「对方拒绝」，这句只说「先查什么」；两句都说「确认被控端在运行」等于印两遍。
        return {"refused", T("对端未启动：在被控机器上打开 Hrafnspan 并开启「本机被控」")};
    }
    if (text.contains(QStringLiteral("超时"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("timed out"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("timeout"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("10060"))
        || text.contains(QStringLiteral("不可达"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("unreachable"), Qt::CaseInsensitive)) {
        return {"timeout", T("不在同一网络：试试连接码，或登录账号走信令")};
    }
    if (text.contains(QStringLiteral("配对码")) || text.contains(QStringLiteral("认证"))
        || text.contains(QStringLiteral("auth"), Qt::CaseInsensitive)
        || text.contains(QStringLiteral("401"))
        || text.contains(QStringLiteral("unauthorized"), Qt::CaseInsensitive)) {
        return {"auth", T("配对码不对：去被控端面板抄当前那 8 位数字（每次重装都会变）")};
    }
    if (text.contains(QStringLiteral("断开了本次会话")))
        return {"kicked", T("被控端结束了这次会话：问一下对方是否点了断开，稍后再试")};
    if (text.contains(QStringLiteral("找不到控制端程序")) || text.contains(QStringLiteral("无法启动控制端")))
        return {"no-viewer", T("重新安装 Hrafnspan，或用 --viewer 指定控制端程序的位置")};
    if (text.contains(QStringLiteral("所有候选都没连上")) || text.contains(QStringLiteral("所有路线都没连上"))) {
        if (route == QLatin1String("account"))
            return {"account-offline", T("账号模式未找到在线设备：确认被控端已登录同一账号，并打开「本机被控」")};
        return {"no-route", T("两条路都不通：确认被控端在运行；跨网请用连接码或登录账号")};
    }
    if (text.contains(QStringLiteral("控制端未运行")))
        return {};

    // 原文没命中任何一类：按路线给最相关的那条建议（路线是计划，也可能是失败时正在走的那条）。
    if (route == QLatin1String("relay") || route == QLatin1String("relay-turn"))
        return {"route-relay", T("中继不可用，稍后重试；也可以让对方用连接码直连")};
    if (route == QLatin1String("account"))
        return {"route-account", T("账号信令没连上：检查服务端 /healthz 与本机网络，再试一次登录")};
    if (route == QLatin1String("linkcode"))
        return {"route-linkcode", T("连接码可能已过期：让对方重新生成一个再试")};
    if (route == QLatin1String("local"))
        return {"route-local", T("确认两台机器在同一网络；跨网请改用连接码或登录账号")};
    return {};
}
} // namespace

// 共享内存帧通道的读取端，内存布局见 crates/hrafnspan-viewer/src/ipcshm.rs：头 64 字节（magic/version/seq/width/height/slotBytes/slot/slots），之后 3 个槽。
// 控制端每发布一帧就把 seq 加一（Release），这里按序号轮询，读到新值才拷像素。
#ifdef Q_OS_WIN
class FrameShmReader
{
public:
    ~FrameShmReader() { close(); }

    bool open(const QString &name)
    {
        close();
        m_map = ::OpenFileMappingW(FILE_MAP_READ, FALSE, reinterpret_cast<LPCWSTR>(name.utf16()));
        if (!m_map)
            return false;
        m_view = static_cast<const uchar *>(::MapViewOfFile(m_map, FILE_MAP_READ, 0, 0, 0));
        if (!m_view) {
            ::CloseHandle(m_map);
            m_map = nullptr;
            return false;
        }
        m_lastSeq = 0;
        return true;
    }

    void close()
    {
        if (m_view) {
            ::UnmapViewOfFile(m_view);
            m_view = nullptr;
        }
        if (m_map) {
            ::CloseHandle(m_map);
            m_map = nullptr;
        }
        m_lastSeq = 0;
    }

    bool valid() const { return m_view != nullptr; }
    quint64 frames() const { return m_frames; }
    // 每帧都要把整帧 BGRA 从命名共享内存拷进 QImage（4K 是 33 MB/帧）：单独计时，与 viewer 侧发布耗时分开看。
    quint64 copyLastUs() const { return m_copyLastUs; }
    quint64 copyAvgUs() const { return m_frames ? m_copyTotalUs / m_frames : 0; }
    // 直传路径：只把槽地址与尺寸交出去，不碰像素；调用方（渲染线程）负责在读完之前不让映射被解除（由映射锁保证）。
    const uchar *header() const { return m_view; }
    bool pollView(const uchar **outPixels, int *outWidth, int *outHeight, int *outStride)
    {
        if (!m_view || !outPixels || !outWidth || !outHeight || !outStride)
            return false;
        if (readU32(0) != 0x4F524648u)
            return false;
        const quint64 seq = readU64(8);
        if (seq == 0 || seq == m_lastSeq)
            return false;
        std::atomic_thread_fence(std::memory_order_acquire);
        const quint32 w = readU32(16);
        const quint32 h = readU32(20);
        const quint32 slotBytes = readU32(24);
        const quint32 slot = readU32(28);
        const quint32 slotCount = readU32(32);
        if (w == 0 || h == 0 || slotCount == 0 || slot >= slotCount)
            return false;
        const quint64 need = quint64(w) * quint64(h) * 4u;
        if (slotBytes < need)
            return false;
        *outPixels = m_view + 64 + qsizetype(slot) * qsizetype(slotBytes);
        *outWidth = int(w);
        *outHeight = int(h);
        *outStride = int(w) * 4;
        m_lastSeq = seq;
        return true;
    }

    // 把当前槽拷进 out 但不推进 m_lastSeq：给缩略图这类「搭便车」的读取用，推进序号会让直传路径把这一帧当旧帧丢掉。
    bool peek(QImage *out)
    {
        if (!m_view || !out)
            return false;
        if (readU32(0) != 0x4F524648u)
            return false;
        const quint64 seq = readU64(8);
        if (seq == 0)
            return false;
        std::atomic_thread_fence(std::memory_order_acquire);
        const quint32 w = readU32(16);
        const quint32 h = readU32(20);
        const quint32 slotBytes = readU32(24);
        const quint32 slot = readU32(28);
        const quint32 slotCount = readU32(32);
        if (w == 0 || h == 0 || slotCount == 0 || slot >= slotCount)
            return false;
        const quint64 need = quint64(w) * quint64(h) * 4u;
        if (slotBytes < need)
            return false;
        const uchar *src = m_view + 64 + qsizetype(slot) * qsizetype(slotBytes);
        QImage frame(int(w), int(h), QImage::Format_ARGB32);
        if (frame.isNull())
            return false;
        std::memcpy(frame.bits(), src, size_t(need));
        *out = std::move(frame);
        return true;
    }

    // 有新帧就拷进 out 并返回 true；没有新帧很常见（轮询比帧率快）。
    bool poll(QImage *out)
    {
        if (!m_view || !out)
            return false;
        if (readU32(0) != 0x4F524648u)
            return false;
        const quint64 seq = readU64(8);
        if (seq == 0 || seq == m_lastSeq)
            return false;
        std::atomic_thread_fence(std::memory_order_acquire);
        const quint32 w = readU32(16);
        const quint32 h = readU32(20);
        const quint32 slotBytes = readU32(24);
        const quint32 slot = readU32(28);
        // slots 在 Qt 里是宏（Q_SLOTS），不能拿来当变量名。
        const quint32 slotCount = readU32(32);
        if (w == 0 || h == 0 || slotCount == 0 || slot >= slotCount)
            return false;
        const quint64 need = quint64(w) * quint64(h) * 4u;
        if (slotBytes < need)
            return false;
        const uchar *src = m_view + 64 + qsizetype(slot) * qsizetype(slotBytes);
        QImage frame(int(w), int(h), QImage::Format_ARGB32);
        if (frame.isNull())
            return false;
        QElapsedTimer copyTimer;
        copyTimer.start();
        std::memcpy(frame.bits(), src, size_t(need));
        m_copyLastUs = quint64(copyTimer.nsecsElapsed() / 1000);
        m_copyTotalUs += m_copyLastUs;
        m_lastSeq = seq;
        ++m_frames;
        *out = std::move(frame);
        return true;
    }

private:
    quint32 readU32(int offset) const
    {
        quint32 value = 0;
        std::memcpy(&value, m_view + offset, sizeof(value));
        return value;
    }
    quint64 readU64(int offset) const
    {
        quint64 value = 0;
        std::memcpy(&value, m_view + offset, sizeof(value));
        return value;
    }

    HANDLE m_map = nullptr;
    const uchar *m_view = nullptr;
    quint64 m_lastSeq = 0;
    quint64 m_frames = 0;
    quint64 m_copyLastUs = 0;
    quint64 m_copyTotalUs = 0;
};
#else
class FrameShmReader
{
public:
    bool open(const QString &) { return false; }
    void close() {}
    bool valid() const { return false; }
    quint64 frames() const { return 0; }
    quint64 copyLastUs() const { return 0; }
    quint64 copyAvgUs() const { return 0; }
    const uchar *header() const { return nullptr; }
    bool pollView(const uchar **, int *, int *, int *) { return false; }
    bool peek(QImage *) { return false; }
    bool poll(QImage *) { return false; }
};
#endif
ViewerBridge::ViewerBridge(FrameImageProvider *provider, QString viewerPath, QObject *parent)
    : QObject(parent)
    , m_provider(provider)
    // 用 INI 而不是注册表：用户能直接打开看/改，出问题也好让人把文件贴回来。
    , m_settings(makeSettings())
    , m_viewerPath(std::move(viewerPath))
{
    installFileLogIfRequested();
    loadSettings();

    // 自动刷新：空闲时间隔扫一次；间隔可用环境变量覆盖（验证脚本不想等 10 秒），取值与通道见 scanCadence()。
    const ScanCadence scan = scanCadence();
    m_scanIntervalMs = scan.intervalMs;
    m_scanFast = scan.fast;
    m_scanTimer = new QTimer(this);
    m_scanTimer->setInterval(m_scanIntervalMs);
    // 一行日志确认环境变量是否生效、最终用的哪个值与通道，不用靠数次数反推。
    qInfo("scan: 自动刷新间隔 %d ms（%s），通道=%s",
          m_scanIntervalMs,
          scan.fromEnv ? "环境变量" : "默认值",
          m_scanIntervalMs == 0 ? "已关闭"
                                : (m_scanFast ? "快速：广播/1s/无mDNS" : "标准：广播+mDNS/3s"));
    connect(m_scanTimer, &QTimer::timeout, this, [this]() {
        // 上一轮还没退：记下这一拍，扫完立刻补（见 onScanFinished）；直接丢弃的话，间隔 < 一轮耗时时每一拍都会被吃掉。
        if (m_scanning) {
            m_scanPending = true;
            return;
        }
        if (!running())
            scanDevices();
    });

    // 帧就绪通知立即读取；精确定时器每 16 ms 补查，避免空闲时高频轮询。
    m_shm = std::make_unique<FrameShmReader>();
    m_shmTimer = new QTimer(this);
    m_shmTimer->setTimerType(Qt::PreciseTimer);
    m_shmTimer->setInterval(16);
    connect(m_shmTimer, &QTimer::timeout, this, &ViewerBridge::pollShm);

    // GPU 零拷贝的同步策略：默认只做 seq 严格递增（零延迟）；HRAFNSPAN_GPU_DOUBLE_GEN=1 再加一道「下一帧已到才放行上一帧」的代际确认，代价 +1 帧延迟。
    // 生产者提交即返回、没有 fence，代际确认保证放行的纹理至少已在写另一块槽，不是正在被写的那一块。
    {
        const QString doubleGen = qEnvironmentVariable("HRAFNSPAN_GPU_DOUBLE_GEN").trimmed();
        m_gpuDoubleGen = !doubleGen.isEmpty() && doubleGen != QLatin1String("0")
            && doubleGen.compare(QLatin1String("off"), Qt::CaseInsensitive) != 0;
    }

    // 帧只能从 stdout 走，日志必须分开，否则二进制流会被日志污染。
    m_proc.setProcessChannelMode(QProcess::SeparateChannels);
    connect(&m_proc, &QIODevice::bytesWritten, this, [this](qint64) {
        if (!m_pendingInputs.isEmpty())
            flushPendingInputs();
    });
    connect(&m_proc, &QProcess::readyReadStandardOutput, this, &ViewerBridge::onReadyRead);
    connect(&m_proc, &QProcess::readyReadStandardError, this, &ViewerBridge::onStderr);
    connect(&m_proc, QOverload<int, QProcess::ExitStatus>::of(&QProcess::finished), this,
            &ViewerBridge::onFinished);
    // 扫描进程只读 stdout，stderr 丢掉（日志已由主进程/验证脚本负责）。
    m_scan.setProcessChannelMode(QProcess::SeparateChannels);
    connect(&m_scan, QOverload<int, QProcess::ExitStatus>::of(&QProcess::finished), this,
            &ViewerBridge::onScanFinished);
    connect(&m_scan, &QProcess::errorOccurred, this, [this](QProcess::ProcessError err) {
        if (err == QProcess::FailedToStart) {
            setScanning(false);
            fail(QStringLiteral("扫描失败：找不到控制端程序"));
        }
    });

    connect(&m_proc, &QProcess::errorOccurred, this, [this](QProcess::ProcessError err) {
        if (err == QProcess::FailedToStart) {
            setState(QStringLiteral("error"));
            fail(tr("无法启动控制端：%1").arg(m_viewerPath));
        }
    });

    // 首页的「已信任设备」：启动时先读一次，之后在连上/刷新时再读。
    reloadTrust();

    // 后台写盘 finished 才发信号，QML 拿到的一定是已落盘的路径（早一步发，Image 只会留下一次加载失败且不重试）。
    m_thumbWatcher = new QFutureWatcher<QString>(this);
    connect(m_thumbWatcher, &QFutureWatcher<QString>::finished, this,
            &ViewerBridge::onThumbSaved);
}

ViewerBridge::~ViewerBridge()
{
    stop();
}

QString ViewerBridge::frameUrl() const
{
    // 帧号参与 URL，QML 才会重新请求图像；cache:false 防止旧帧被缓存。
    return QStringLiteral("image://hrafnspan/frame?t=%1").arg(m_frameCount);
}

bool ViewerBridge::running() const
{
    return m_proc.state() != QProcess::NotRunning;
}

void ViewerBridge::setState(const QString &state)
{
    if (m_state == state)
        return;
    m_state = state;
    if (state != QStringLiteral("connecting") && m_windowsSessionRequest != 0) {
        m_windowsSessionRequest = 0;
        m_windowsSessionsJson = QStringLiteral("[]");
        emit windowsSessionsChanged();
    }
    if (state != QStringLiteral("connecting") && !m_offlineReturn.isEmpty()) {
        m_offlineReturn.clear();
        emit offlineReturnChanged();
    }
    // ASCII 标记，验收脚本据此判断「连上了/断了」，不必去截图里认字。
    qInfo("state: %s", qPrintable(state));
    emit stateChanged();
    // 离开 connecting（连上/出错/断开）就不再是「重试中」。
    if (m_retrying && state != QStringLiteral("connecting")) {
        m_retrying = false;
        emit retryingChanged();
    }

    // 会话结束后不再有活动地址：首页卡片不能一直亮着「已连接」。
    if (state != QLatin1String("connected") && state != QLatin1String("connecting")
        && !m_activeAddress.isEmpty()) {
        m_activeAddress.clear();
        emit activeChanged();
    }

    // 会话结束后进度条必须收起来：状态行在 disconnected 之后不再带 upload，不清零会停在半格。
    const bool connected = state == QStringLiteral("connected");
    const bool uploading = connected;
    if (connected) {
        // 缩略图计时从「真的连上」起算：startInternal 早就跑过（等握手可能好几秒），拿那个时刻等于首张立刻抓，很可能是黑场。
        m_thumbArmed = false;
        m_thumbClock.restart();
        // 连接码会话：码里没有明文地址，连上后从 trust 清单补回地址，标题栏与「当前会话」高亮才有东西可显示。
        if (m_linkCodeMode && m_activeAddress.isEmpty())
            adoptLinkCodeAddress();
        // 控制端刚可能往清单里写了一条（新设备/新地址），界面卡片要跟着变。
        reloadTrust();
    }
    // 断开后录制必然已收尾：按钮必须回到「未录制」，否则下一次连接会显示成正在录。
    if (!connected && m_recording) {
        m_recording = false;
        emit recordingChanged();
    }
    if (!uploading && m_uploadActive) {
        m_uploadActive = false;
        m_uploadName.clear();
        m_uploadPercent = 0;
        m_uploadSent = 0;
        m_uploadTotal = 0;
        emit uploadChanged();
    }
}

void ViewerBridge::start(const QString &address, const QString &codec, int fps, int maxKbps,
                          const QString &pairCode)
{
    if (pairCode.isEmpty() && address.trimmed() == m_lastAddress && !m_sessionLinkCode.isEmpty()) {
        setDefaultQuality(fps, maxKbps);
        reconnectSession(codec);
        return;
    }
    startInternal(address, QString(), codec, fps, maxKbps, pairCode);
}

void ViewerBridge::disconnectSession()
{
    if (!running() || m_playMode || m_state != QStringLiteral("connected")) {
        stop();
        return;
    }
    m_sessionSuspended = true;
    sendCommand(QByteArrayLiteral("{\"cmd\":\"disconnect\"}"));
    setState(QStringLiteral("disconnected"));
}

void ViewerBridge::reconnectSession(const QString &codec)
{
    const QString requested = codec.isEmpty() ? m_lastCodec : codec;
    if (running()) {
        m_sessionSuspended = false;
        setDefaultCodec(requested);
        setFps(m_lastFps);
        setBitrate(m_lastMaxKbps);
        const QJsonObject command{{QStringLiteral("cmd"), QStringLiteral("reconnect")},
                                  {QStringLiteral("codec"), requested}};
        sendCommand(QJsonDocument(command).toJson(QJsonDocument::Compact));
        return;
    }
    const QString address = m_sessionAddress.isEmpty() && m_sessionLinkCode.isEmpty()
            && m_sessionAccountTarget.isEmpty() ? m_lastAddress : m_sessionAddress;
    startInternal(address, m_sessionLinkCode, requested, m_lastFps, m_lastMaxKbps,
                  m_sessionPairCode, m_sessionAccountTarget);
}

void ViewerBridge::startAccountSession(const QString &deviceId, const QString &codec, int fps,
                                         int maxKbps)
{
    const QString id = deviceId.trimmed();
    if (id.isEmpty()) {
        fail(tr("这台账号设备缺少设备 id，无法通过账号会话连接"));
        return;
    }
    startInternal(QStringLiteral("account:") + id, QString(), codec, fps, maxKbps, QString(), id);
}

void ViewerBridge::connectWithLinkCode(const QString &text)
{
    // 与 crates/hrafnspan-proto/src/linkcode.rs 的 decode 对齐：分隔符、空白、大小写都不敏感；用户复制时带换行很常见，「码少了一段」和「多了个换行」不该给同一条提示。
    QString compact;
    compact.reserve(text.size());
    for (const QChar ch : text) {
        if (ch.isSpace() || ch == QLatin1Char('-'))
            continue;
        compact.append(ch.toUpper());
    }
    if (compact.isEmpty()) {
        fail(tr("请先粘贴被控端的连接码"));
        return;
    }
    if (compact.size() > 1600 || (!compact.startsWith(QStringLiteral("OR1")) && !compact.startsWith(QStringLiteral("OR2")) && !compact.startsWith(QStringLiteral("OR3")) && !compact.startsWith(QStringLiteral("ORP1")))) {
        fail(tr("连接码格式不正确，请复制完整内容"));
        return;
    }
    qInfo("linkcode connect: %d chars", int(compact.size()));
    // 有效期与校验和交给控制端判断（错因文案已是给人看的）；帧率沿用默认 60，连接码与手填地址不该有不一样的画质。
    startInternal(QString(), compact, m_lastCodec, m_lastFps, m_lastMaxKbps, QString());
}

QString ViewerBridge::offlineReturnQr(int size) const
{
    if (m_offlineReturn.isEmpty()) return {};
    const auto qr = qrcodegen::QrCode::encodeText(m_offlineReturn.toLatin1().constData(), qrcodegen::QrCode::Ecc::LOW);
    const int modules = qr.getSize() + 8;
    const int scale = qMax(1, qBound(96, size, 1024) / modules);
    QImage image(modules * scale, modules * scale, QImage::Format_RGB32);
    image.fill(Qt::white);
    QPainter painter(&image);
    painter.setPen(Qt::NoPen); painter.setBrush(Qt::black);
    for (int y = 0; y < qr.getSize(); ++y)
        for (int x = 0; x < qr.getSize(); ++x)
            if (qr.getModule(x,y)) painter.drawRect((x+4)*scale,(y+4)*scale,scale,scale);
    painter.end();
    QByteArray png; QBuffer buffer(&png); buffer.open(QIODevice::WriteOnly); image.save(&buffer,"PNG");
    return QStringLiteral("data:image/png;base64,") + QString::fromLatin1(png.toBase64());
}

void ViewerBridge::copyOfflineReturn()
{
    if (!m_offlineReturn.isEmpty()) QGuiApplication::clipboard()->setText(m_offlineReturn);
}

void ViewerBridge::startInternal(const QString &address, const QString &linkCode,
                                 const QString &codec, int fps, int maxKbps,
                                 const QString &pairCode, const QString &accountTarget)
{
    const bool accountSession = !accountTarget.trimmed().isEmpty();
    // 手工连接意味着不再是回放模式：进度条要收起来。
    if (m_playMode) {
        m_playMode = false;
        m_playPositionMs = 0;
        m_playDurationMs = 0;
        emit playChanged();
    }

    if (running())
        stop();
    // Keep the original entry point in memory, including temporary pairing credentials.
    m_sessionSuspended = false;
    m_sessionAddress = address;
    m_sessionLinkCode = linkCode;
    m_sessionPairCode = pairCode;
    m_sessionAccountTarget = accountTarget;
    m_offlineDir.reset();
    m_offlineReturn.clear();
    emit offlineReturnChanged();

    // 上一次的错因、下一步建议与路线都属于上一场会话：不清掉新会话还挂着旧提示。
    if (!m_lastError.isEmpty() || !m_lastErrorHint.isEmpty()) {
        m_lastError.clear();
        m_lastErrorHint.clear();
        emit lastErrorChanged();
    }
    setRoute(QString());
    if (m_retrying) {
        m_retrying = false;
        emit retryingChanged();
    }
    // 上一场的计划和失败记录不能带进新会话：否则悬停看到的是另一台机器的排障过程。
    if (!m_routePlan.isEmpty() || !m_routeTrace.isEmpty() || !m_routeAttempts.isEmpty()) {
        m_routePlan.clear();
        m_routeTrace.clear();
        m_routeAttempts.clear();
        emit routeDetailChanged();
    }
    m_rejectedReasonShown = false;

    // 先落盘再校验：就算这次没连上，用户填的地址也值得记住；连接码会话 address 为空（saveSession 只更新参数、不清地址），
    // 账号会话的 address 是内部标记 account:<id>，绝不能写进设备列表/最近连接。
    if (!accountSession)
        saveSession(address, codec, fps, maxKbps);

    // 首页/会话页要知道「现在是哪一台」：断开后由 setState 清空；连接码会话连上后由 adoptLinkCodeAddress() 补。
    m_linkCodeMode = !linkCode.isEmpty();
    m_activeAddress = address.trimmed();
    emit activeChanged();
    rememberRecent(m_activeAddress);

    if (m_viewerPath.isEmpty() || !QFileInfo::exists(m_viewerPath)) {
        setState(QStringLiteral("error"));
        // 不只把路径甩给用户：给他两个能立刻做的动作（指定路径 / 先构建）。
        fail(viewerMissingMessage());
        return;
    }

    m_buffer.clear();
    m_stderrBuffer.clear();
    m_frameCount = 0;
    m_fps = 0;
    m_mbps = 0;
    m_gaps = 0;
    m_decodeErrors = 0;
    m_latency = QStringLiteral("—");
    m_fecRecovered = 0;
    m_remoteLocked = false;
    m_captureWaiting = false;
    m_history.clear();
    m_resolution = QStringLiteral("—");
    // 抖动、模式表、上一次的失败原因都属于上一场会话：新会话没收到新表之前不能拿旧表画出另一台机器的分辨率。
    m_jitterUs = 0;
    m_jitterLogged = false;
    // 缩略图跟着会话重来：否则上一场刚抓过的话，接上另一台机器还要再等 30 秒列表里才有图。
    m_thumbArmed = false;
    m_thumbClock.start();
    m_displayModesJson = QStringLiteral("[]");
    m_originalDisplayModesJson = QStringLiteral("[]");
    m_displayModeError.clear();
    m_displayProfileKey.clear();
    m_displayProfileRestored = false;
    m_savedScaleRequest = 0;
    m_restoreDisplayScale = 0;
    m_requestedDisplayMode.clear();
    m_displayScale.clear();
    m_revokeRequest = 0;
    emit displayModesChanged();
    m_frameWidth = 0;
    m_frameHeight = 0;
    m_haveFrameSize = false;
    m_inputSent = 0;
    m_textSent = 0;
    if (m_recording) {
        m_recording = false;
        emit recordingChanged();
    }
    // 上一次会话的映射与共享纹理句柄都随旧 viewer 消失：不能拿上一场的 seq 当基准，否则前几帧会被误判成乱序。
    if (m_videoItem)
        m_videoItem->clearGpuFrame();
    m_gpuActive = false;
    m_gpuQueued = 0;
    m_gpuLastSeq = 0;
    m_gpuDropped = 0;
    m_gpuAccepted = 0;
    m_gpuIgnoredLogged = false;
    closeShm();

    const QString code = pairCode.trimmed();
    QStringList args;
    const QVariantMap savedSession = m_settings->value(QStringLiteral("session/peers")).toMap().value(address.trimmed()).toMap();
    const bool broker = !accountSession
        && (m_sessionBroker || address.startsWith(QStringLiteral("session://")) || !savedSession.isEmpty());
    if (broker) {
        if (m_settings->value(QStringLiteral("punch/only"), false).toBool()) {
            setState(QStringLiteral("error")); fail(tr("Windows 会话选择暂不支持仅公网打洞，请先关闭该高级选项")); return;
        }
        args << QStringLiteral("--session-broker") << QStringLiteral("--tls") << QStringLiteral("on");
        const QJsonObject target = QJsonObject::fromVariantMap(savedSession.value(QStringLiteral("target")).toMap());
        if (!target.isEmpty()) args << QStringLiteral("--windows-session-target") << QString::fromUtf8(QJsonDocument(target).toJson(QJsonDocument::Compact));
    }
    if (accountSession) {
        // Relay selection stays server-owned; local STUN/egress settings apply to account UDP.
        args << QStringLiteral("--account-session")
             << QStringLiteral("--account-target") << accountTarget.trimmed();
        const QString stun = m_settings->value(QStringLiteral("relay/stun")).toString().trimmed();
        const QString alternate = m_settings->value(QStringLiteral("relay/stunAlt")).toString().trimmed();
        const QStringList extra = m_settings->value(QStringLiteral("punch/extra")).toStringList();
        if (!stun.isEmpty()) args << QStringLiteral("--stun") << stun;
        if (!alternate.isEmpty()) args << QStringLiteral("--stun-alt") << alternate;
        if (!extra.isEmpty()) args << QStringLiteral("--punch-extra") << extra.join(QLatin1Char(','));
        if (m_settings->value(QStringLiteral("relay/physical_only"), false).toBool())
            args << QStringLiteral("--physical-only");
    } else {
    const bool offline = linkCode.startsWith(QStringLiteral("ORP1"));
    if (offline) {
        m_offlineDir = std::make_unique<QTemporaryDir>(QDir::tempPath() + QStringLiteral("/hrafnspan-controller-XXXXXX"));
        if (!m_offlineDir->isValid()) { setState(QStringLiteral("error")); fail(tr("无法准备跨网配对，请重试")); return; }
        QFile offer(m_offlineDir->filePath(QStringLiteral("offer.txt")));
        const QByteArray text = QStringLiteral("ORP1-%1\n").arg(linkCode.mid(4)).toLatin1();
        if (!offer.open(QIODevice::WriteOnly | QIODevice::NewOnly) || offer.write(text) != text.size()) {
            setState(QStringLiteral("error")); fail(tr("无法准备跨网连接码")); return;
        }
        offer.close();
        QString stun = m_settings->value(QStringLiteral("relay/stun")).toString().trimmed();
        if (stun.isEmpty()) stun = QStringLiteral("stun.miwifi.com:3478");
        args << QStringLiteral("--offline-offer") << offer.fileName()
             << QStringLiteral("--offline-return") << m_offlineDir->filePath(QStringLiteral("return.txt"))
             << QStringLiteral("--stun") << stun;
        const QString alternate = m_settings->value(QStringLiteral("relay/stunAlt")).toString().trimmed();
        if (!alternate.isEmpty()) args << QStringLiteral("--stun-alt") << alternate;
        if (m_settings->value(QStringLiteral("relay/physical_only"), false).toBool())
            args << QStringLiteral("--physical-only");
    }
    // 连接码会话不传地址：控制端从码里展开候选地址；传空串反而会被当成地址去解析。
    if (!address.isEmpty())
        args << QStringLiteral("--connect") << address;
    if (!linkCode.isEmpty() && !offline)
        args << QStringLiteral("--link-code") << linkCode;
    // Auto probes QUIC each connection; cached successes must not disable TCP fallback.
    // 中继 / STUN / 打洞地址的优先级写死为：本地设置非空 > 服务端 /api/relay 下发 > 不传。
    // 空值必须一个参数都不传——传空串会被当成显式配置（--relay ""）直接拒绝启动，把默认路径也堵死。
    const QString relayAddr = m_settings->value(QStringLiteral("relay/addr")).toString().trimmed();
    const QString presence = presenceServiceUrl();
    if (m_settings->value(QStringLiteral("punch/only"), false).toBool())
        args << QStringLiteral("--punch-only");
    if (!presence.isEmpty() && relayAddr.isEmpty() && code.isEmpty() && linkCode.isEmpty()) {
        const auto peers = m_settings->value(QStringLiteral("presence/peers")).toMap();
        const QString device = peers.value(address.trimmed()).toString();
        if (!device.isEmpty())
            args << QStringLiteral("--presence") << presence << QStringLiteral("--presence-device") << device;
    }
    if (!relayAddr.isEmpty() && !offline) {
        args << QStringLiteral("--relay") << relayAddr;
        // --relay 必须配 --room（控制端会 bail）；房间名按中继地址派生（ui/shell/src/relay_room.h），两端用同一函数才算得同一个房间。
        // 刻意不读设置里的 relay/room：一端读旧值、一端派生就对不上，表现成「连上中继却永远等不到对端」。
        const QString room = deriveRelayRoom(relayAddr);
        if (!room.isEmpty()) {
            args << QStringLiteral("--room") << room;
            // 只记长度：房间名由地址派生，写全等于把中继地址再抄一遍进日志。
            qInfo("relay room: derived from relay addr (len=%d)", int(room.size()));
        }
        // STUN 只在中继模式下有意义，所以跟着 relayAddr 走；--stun-alt 又只在 --stun 存在时才生效。
        const QString stun = m_settings->value(QStringLiteral("relay/stun")).toString().trimmed();
        if (!stun.isEmpty() && !broker) {
            args << QStringLiteral("--stun") << stun;
            const QString stunAlt =
                m_settings->value(QStringLiteral("relay/stunAlt")).toString().trimmed();
            if (!stunAlt.isEmpty())
                args << QStringLiteral("--stun-alt") << stunAlt;
            // 打洞套接字默认按系统路由挑出口；本机开着代理 TUN 时会落在虚拟网卡上，STUN 问回的映射属于代理出口，两边候选对不上。
            // 开关打开时绑物理网卡；只在有 --stun 时才有东西可绑，所以放在这个分支里。
            if (m_settings->value(QStringLiteral("relay/physical_only"), false).toBool())
                args << QStringLiteral("--physical-only");
        }
    }
    // 打洞候选是「本机知道的 NAT 映射地址」，与中继地址是两件事：账号模式下中继由服务端下发，本机仍可能自己知道一条映射，
    // 所以不受 relayAddr 是否为空限制，非空就下发（控制端按逗号切分）。已知限制：控制端要求同时给 --stun 才收这份列表
    //（crates/hrafnspan-viewer/src/main.rs:5379），只填打洞地址没填中继+STUN 时会拒绝启动并在会话页显示原因；外壳仍按非空下发，等控制端放开后不用再改。
    {
        const QStringList stored = m_settings->value(QStringLiteral("punch/extra")).toStringList();
        QStringList candidates;
        for (const QString &item : stored) {
            const QString trimmed = item.trimmed();
            if (!trimmed.isEmpty())
                candidates.append(trimmed);
        }
        if (!candidates.isEmpty()) {
            args << QStringLiteral("--punch-extra") << candidates.join(QLatin1Char(','));
            // 只记条数：地址属于本机网络信息，日志里没必要留。
            qInfo("punch extra: count=%d", int(candidates.size()));
        }
    }

    }

    // Media, output and identity settings apply to every connection mode.
    args << QStringLiteral("--codec") << codec;
    args << QStringLiteral("--fps") << QString::number(fps);
    if (maxKbps > 0)
        args << QStringLiteral("--max-kbps") << QString::number(maxKbps);
    // 恢复上次用的显示器：与「会话中切输出」共用同一个设置项，否则重连又回到 0 号屏；只在非 0 时传。
    if (m_lastOutput > 0)
        args << QStringLiteral("--output") << QString::number(m_lastOutput);
    // 音量从设置里带过去：会话中途的变化走 stdin 命令，但首帧之前的声音也要对。
    args << QStringLiteral("--volume") << QString::number(m_volume);
    // 首次配对必须带码：没码时被控端回 Auth 错误，控制端当致命错误发 state=error。
    if (!code.isEmpty())
        args << QStringLiteral("--pair-code") << code;
    // 身份文件决定两件事：免码登录用的私钥，以及 TLS 指纹记录落在哪（身份同目录的 tls-pins）；自动化必须显式给，否则会撞上一轮的指纹记录。
    if (!m_identityPath.isEmpty())
        args << QStringLiteral("--identity") << m_identityPath;

    if (accountSession && m_settings->value(QStringLiteral("punch/only"), false).toBool())
        args << QStringLiteral("--punch-only");

    // 只走 IPC，不弹 viewer 自己的窗口。
    args << QStringLiteral("--ipc-stdout");
    // 同时打开 stdin 控制通道：会话中的码率/关键帧/发文件都从这里下发。
    args << QStringLiteral("--ipc-stdin") << QStringLiteral("--ipc-cursor");
    // 解码器侧共享纹理（零拷贝第一段）：只在开关打开时让 viewer 额外导出 NT 句柄；建不出来 viewer 自己回退并打日志，呈现照旧走共享内存，两段各自独立回退。
    if (m_gpuZeroCopy)
        args << QStringLiteral("--gpu-zerocopy");

    // 一行 ASCII 摘要：连接码是临时凭据，日志只记长度不记内容（日志会被复制来复制去）。
    qInfo("start: mode=%s codec=%s fps=%d maxKbps=%d",
          linkCode.isEmpty() ? "address" : "linkcode", qPrintable(codec), fps, maxKbps);

    setState(QStringLiteral("connecting"));
    m_proc.setProgram(m_viewerPath);
    m_proc.setArguments(args);
    m_proc.start();
    emit runningChanged();
    emit frameCountChanged();
    emit statsChanged();
}

void ViewerBridge::fail(const QString &message)
{
    const QString friendly = friendlyViewerError(message);
    m_lastError = friendly;
    // 下一步建议按原文分类：翻译后的中文已把 os error 10061 这类机器可读线索洗掉。
    const ErrorHint hint = nextStepHint(message, m_route);
    const QString hintText = hint.text;
    const bool hintChanged = (m_lastErrorHint != hintText);
    m_lastErrorHint = hintText;
    emit lastErrorChanged();
    emit failed(friendly);
    // 原文进日志：排障要按原文与错误码查，界面上只放给人看的那一句。
    if (friendly != message)
        qWarning("viewer failure raw: %s", qPrintable(message));
    // 分类 id 是 ASCII，验证脚本按它断言给的是哪一条下一步。
    if (hint.kind)
        qInfo("error hint: kind=%s route=%s", hint.kind, qPrintable(m_route));
    Q_UNUSED(hintChanged);
}

void ViewerBridge::setRoute(const QString &route)
{
    const QString normalized = route.trimmed().toLower();
    const QString label = routeLabelOf(normalized);
    if (normalized == m_route && label == m_routeLabel)
        return;
    m_route = normalized;
    m_routeLabel = label;
    // 只打 ASCII：日志会被重定向成文件再被脚本 grep，中文在 5.1 控制台代码页下不可靠。
    qInfo("route: %s label=%d", m_route.isEmpty() ? "(none)" : qPrintable(m_route),
          label.isEmpty() ? 0 : 1);
    emit routeChanged();
}

QString ViewerBridge::presenceServiceUrl() const
{
    return m_settings->value(QStringLiteral("presence/url")).toString();
}

bool ViewerBridge::setPresenceServiceUrl(const QString &value)
{
    const QString text = value.trimmed();
    const QUrl url(text, QUrl::StrictMode);
    if (!text.isEmpty()
        && (!url.isValid() || url.host().isEmpty()
            || (url.scheme() != QStringLiteral("https") && url.scheme() != QStringLiteral("http"))
            || url.authority().contains(QLatin1Char('@')) || url.hasQuery() || url.hasFragment()))
        return false;
    if (text != presenceServiceUrl()) {
        m_settings->setValue(QStringLiteral("presence/url"), text);
        m_settings->sync();
        emit settingsChanged();
    }
    return true;
}

void ViewerBridge::ingestRouteLogLine(const QString &line)
{
    if (!line.contains(QStringLiteral("event=")))
        return;
    bool changed = false;
    if (line.contains(QStringLiteral("event=\"route_plan\""))) {
        // 计划整段是控制端拼好的（「设备记录地址 … → 信令 …」），原样展示最准确；只去首尾空白，不做二次翻译，否则地址与顺序会被改写。
        const QString plan = logField(line, "plan");
        if (!plan.isEmpty() && plan != m_routePlan) {
            m_routePlan = plan;
            changed = true;
        }
    } else if (line.contains(QStringLiteral("event=\"route_attempt\""))) {
        const QString label = planRouteLabelOf(logField(line, "route"));
        const QString target = logField(line, "target");
        QString text = QStringLiteral("· ") + (label.isEmpty() ? QStringLiteral("尝试") : label);
        if (!target.isEmpty())
            text += QLatin1Char(' ') + target;
        if (!m_routeAttempts.contains(text)) {
            m_routeAttempts.append(text);
            while (m_routeAttempts.size() > 6)
                m_routeAttempts.removeFirst();
            changed = true;
        }
    } else if (line.contains(QStringLiteral("event=\"route_failed\""))) {
        const QString label = planRouteLabelOf(logField(line, "route"));
        const QString target = logField(line, "target");
        const QString error = logField(line, "error");
        QString text = QStringLiteral("· 失败：") + (label.isEmpty() ? QStringLiteral("路线") : label);
        if (!target.isEmpty())
            text += QLatin1Char(' ') + target;
        if (!error.isEmpty())
            text += QStringLiteral("：") + error;
        if (!m_routeTrace.contains(text)) {
            m_routeTrace += (m_routeTrace.isEmpty() ? QString() : QStringLiteral("\n")) + text;
            changed = true;
        }
        // 控制端失败会自己退避重试、不退出，IPC 也就不出现 state=error：光靠 fail() 的 error hint，界面在「永远连接中」里等不到下一步。
        // 这里在第一次 route_failed 时用同一套分类补一句，会话页在 connecting + retrying 时显示。
        if (running() && m_state == QStringLiteral("connecting")) {
            const ErrorHint hint = nextStepHint(error, m_route);
            if (hint.kind && !m_retrying) {
                m_retrying = true;
                qInfo("retry hint: kind=%s route=%s", hint.kind, qPrintable(m_route));
                emit retryingChanged();
            }
            if (!hint.text.isEmpty() && hint.text != m_lastErrorHint) {
                m_lastErrorHint = hint.text;
                emit lastErrorChanged();
            }
        }
    }
    if (changed) {
        // ASCII 摘要：验证脚本据此确认计划/尝试/失败真的从控制端日志进了界面模型，不用猜悬停浮层的像素。
        const int failures = m_routeTrace.isEmpty() ? 0 : int(m_routeTrace.count(QLatin1Char('\n'))) + 1;
        qInfo("route detail: plan=%d attempts=%d failures=%d",
              m_routePlan.isEmpty() ? 0 : 1, int(m_routeAttempts.size()), failures);
        emit routeDetailChanged();
    }
}

void ViewerBridge::rememberRouteForActive()
{
    const QString addr = m_activeAddress.trimmed();
    if (addr.isEmpty() || m_route.isEmpty())
        return;
    if (m_lastRoutes.value(addr) == m_route)
        return;
    m_lastRoutes.insert(addr, m_route);
    persistRoutes();
    emit devicesChanged();
}

void ViewerBridge::persistRoutes()
{
    // 按设备列表顺序写，配置文件看起来与界面一致；不在列表里的旧记录也保留。
    QStringList lines;
    for (const QString &addr : m_devices) {
        const QString route = m_lastRoutes.value(addr);
        if (!route.isEmpty())
            lines.append(addr + QLatin1Char('\t') + route);
    }
    for (auto it = m_lastRoutes.constBegin(); it != m_lastRoutes.constEnd(); ++it) {
        if (!m_devices.contains(it.key()))
            lines.append(it.key() + QLatin1Char('\t') + it.value());
    }
    m_settings->setValue(QStringLiteral("devices/routes"), lines);
    m_settings->sync();
}

QString ViewerBridge::trustStorePath() const
{
    // 与控制端共用同一份清单：身份文件旁边的 devices.json（见 viewer 里的 trust_path）。
    QString dir;
    if (!m_identityPath.isEmpty())
        dir = QFileInfo(m_identityPath).absolutePath();
    else if (const QString local = qEnvironmentVariable("LOCALAPPDATA"); !local.isEmpty())
        dir = local + QStringLiteral("/Hrafnspan");
    if (dir.isEmpty())
        return {};
    return dir + QStringLiteral("/devices.json");
}

void ViewerBridge::reloadTrust()
{
    QStringList lines;
    const QString path = trustStorePath();
    if (!path.isEmpty()) {
        QFile file(path);
        if (file.open(QIODevice::ReadOnly)) {
            const QJsonArray devices = QJsonDocument::fromJson(file.readAll())
                                           .object()
                                           .value(QStringLiteral("devices"))
                                           .toArray();
            // 按最后连接时间倒序：刚连过的排前面，与「最近连接」读法一致。
            QList<QPair<qint64, QString>> rows;
            rows.reserve(devices.size());
            for (const QJsonValue &value : devices) {
                const QJsonObject item = value.toObject();
                const QString addr = item.value(QStringLiteral("last_addr")).toString();
                if (addr.isEmpty())
                    continue;
                const qint64 seen = qint64(item.value(QStringLiteral("last_seen")).toDouble());
                // 控制端 remember() 在 name 为空时会拿地址补上，这里再补一次会在卡片上把同一个地址显示两行。
                QString name = item.value(QStringLiteral("name")).toString();
                if (name == addr)
                    name.clear();
                // 清单里没名字时用握手名字补：控制端只记了地址的那台，这次运行里已经报过自己的名字。
                if (name.isEmpty())
                    name = m_peerNames.value(addr);
                const QString fingerprint = item.value(QStringLiteral("fingerprint")).toString();
                // 第 6 列是缩略图路径（可能为空）：列数保持固定，QML 就不用区分新旧两份清单。
                rows.append({seen, addr + QLatin1Char('\t')
                                       + name
                                       + QLatin1Char('\t') + QString::number(seen)
                                       + QLatin1Char('\t') + fingerprint
                                       + QLatin1Char('\t')
                                       + routeLabelOf(m_lastRoutes.value(addr))
                                       + QLatin1Char('\t')
                                       + thumbPathForKey(thumbKeyFor(addr, fingerprint))});
            }
            std::sort(rows.begin(), rows.end(),
                      [](const QPair<qint64, QString> &a, const QPair<qint64, QString> &b) {
                          return a.first > b.first;
                      });
            for (const auto &row : rows)
                lines.append(row.second);
        } else if (QFileInfo::exists(path)) {
            // 读不了不影响连接：清单只是「上次连的是哪个地址」的备忘。
            qWarning("devices.json 打不开：%s", qPrintable(path));
        }
    }

    const QString next = lines.join(QLatin1Char('\n'));
    if (next == m_trustedInfoList)
        return;
    m_trustedInfoList = next;
    emit trustChanged();
}

void ViewerBridge::refreshTrust()
{
    reloadTrust();
}

void ViewerBridge::adoptLinkCodeAddress(const QString &reportedAddress)
{
    QString bestAddr = reportedAddress;
    if (bestAddr.isEmpty()) {
        // 老控制端只把刚连上的地址写到已信任设备清单。
        reloadTrust();
        const QString row = m_trustedInfoList.section(QLatin1Char('\n'), 0, 0);
        bestAddr = row.section(QLatin1Char('\t'), 0, 0);
    }
    if (bestAddr.isEmpty()) {
        // 清单写不进去（只读目录、换机器）不影响本次连接，只是标题栏没有地址可显示。
        qWarning("linkcode session: trust store has no address yet");
        return;
    }
    m_activeAddress = bestAddr;
    m_lastAddress = bestAddr;
    m_settings->setValue(QStringLiteral("session/address"), bestAddr);
    m_settings->sync();
    emit activeChanged();
    emit settingsChanged();
    // 日志里只报地址：连接码本身是临时凭据，不落日志。
    qInfo("linkcode session address: %s", qPrintable(bestAddr));
}

void ViewerBridge::selectWindowsSession(int index)
{
    const QJsonArray rows = QJsonDocument::fromJson(m_windowsSessionsJson.toUtf8()).array();
    qInfo("windows session choice: request=%u index=%d rows=%d", m_windowsSessionRequest, index, int(rows.size()));
    if (m_windowsSessionRequest == 0 || index < 0 || index >= rows.size()) return;
    const QJsonObject row = rows.at(index).toObject();
    if (!row.value(QStringLiteral("selectable")).toBool()) return;
    const QJsonObject command{{QStringLiteral("cmd"), QStringLiteral("select_windows_session")},
        {QStringLiteral("request"), qint64(m_windowsSessionRequest)},
        {QStringLiteral("target"), row.value(QStringLiteral("target"))}};
    sendCommand(QJsonDocument(command).toJson(QJsonDocument::Compact));
}

void ViewerBridge::sendCommand(const QByteArray &line)
{
    if (!running()) {
        fail(tr("控制端未运行，命令已忽略"));
        return;
    }
    // A command is an ordering barrier: prepend queued input before it.
    QByteArray payload;
    for (const QJsonObject &event : std::as_const(m_pendingInputs)) {
        const QJsonObject input{{QStringLiteral("cmd"), QStringLiteral("input")}, {QStringLiteral("event"), event}};
        payload.append(QJsonDocument(input).toJson(QJsonDocument::Compact));
        payload.append('\n');
    }
    m_pendingInputs.clear();
    payload.append(line);
    payload.append('\n');
    if (m_proc.write(payload) != payload.size()) {
        fail(tr("控制命令未能发送，请重新连接"));
        return;
    }
}

void ViewerBridge::setBitrate(int kbps)
{
    if (!running()) return;
    const int clamped = qBound(64, kbps, 100000);
    sendCommand(QStringLiteral("{\"cmd\":\"set_bitrate\",\"kbps\":%1}").arg(clamped).toUtf8());
    saveSession(m_lastAddress, m_lastCodec, m_lastFps, clamped);
}

void ViewerBridge::setFps(int fps)
{
    // 帧率只影响被控端的排帧节奏：夹到协议允许的 1..=120。
    const int clamped = qBound(1, fps, 120);
    if (!running()) return;
    sendCommand(QStringLiteral("{\"cmd\":\"set_fps\",\"fps\":%1}").arg(clamped).toUtf8());
    saveSession(m_lastAddress, m_lastCodec, clamped, m_lastMaxKbps);
}

bool ViewerBridge::showRemoteCursor() const
{
    return m_settings->value(QStringLiteral("session/showRemoteCursor"), true).toBool();
}

void ViewerBridge::setShowRemoteCursor(bool visible)
{
    if (showRemoteCursor() == visible) return;
    m_settings->setValue(QStringLiteral("session/showRemoteCursor"), visible);
    emit settingsChanged();
}

QVariantMap ViewerBridge::deviceQuality(const QString &address) const
{
    const QString key = QStringLiteral("quality/") + QString::fromLatin1(address.trimmed().toUtf8().toHex());
    return {{QStringLiteral("fps"), qBound(1, m_settings->value(key + QStringLiteral("/fps"), m_lastFps).toInt(), 120)},
            {QStringLiteral("kbps"), qBound(500, m_settings->value(key + QStringLiteral("/kbps"), m_lastMaxKbps).toInt(), 100000)}};
}

void ViewerBridge::setDefaultQuality(int fps, int kbps)
{
    m_lastFps = qBound(1, fps, 120);
    m_lastMaxKbps = qBound(500, kbps, 100000);
    m_settings->setValue(QStringLiteral("session/fps"), m_lastFps);
    m_settings->setValue(QStringLiteral("session/maxKbps"), m_lastMaxKbps);
    m_settings->sync();
    emit settingsChanged();
}

void ViewerBridge::setDefaultCodec(const QString &codec)
{
    QString normalized = codec.trimmed().toLower();
    if (normalized == QStringLiteral("h265")) normalized = QStringLiteral("hevc");
    if (normalized != QStringLiteral("h264") && normalized != QStringLiteral("hevc") && normalized != QStringLiteral("raw")) return;
    if (normalized == m_lastCodec) return;
    m_lastCodec = normalized;
    m_settings->setValue(QStringLiteral("session/codec"), m_lastCodec);
    m_settings->sync();
    emit settingsChanged();
}

void ViewerBridge::flushPendingInputs()
{
    m_inputFlushScheduled = false;
    if (!running() || m_pendingInputs.isEmpty()) {
        m_pendingInputs.clear();
        return;
    }
    // Already-submitted bytes cannot be coalesced. Wait for actual pipe drain,
    // keeping new moves and wheel events in the mutable queue in the meantime.
    if (m_proc.bytesToWrite() != 0) return;
    const QList<QJsonObject> pending = m_pendingInputs;
    m_pendingInputs.clear();
    QByteArray batch;
    batch.reserve(pending.size() * 64);
    for (const QJsonObject &event : pending) {
        QJsonObject obj;
        obj.insert(QStringLiteral("cmd"), QStringLiteral("input"));
        obj.insert(QStringLiteral("event"), event);
        batch.append(QJsonDocument(obj).toJson(QJsonDocument::Compact));
        batch.append('\n');
    }
    if (m_proc.write(batch) != batch.size()) {
        fail(tr("控制命令未能发送，请重新连接"));
    }
}

void ViewerBridge::sendInput(const QJsonObject &event)
{
    // 没有会话就没有可注入的目标：静默丢弃，每丢一条都弹提示会让界面无法使用。
    if (!running())
        return;
    const QString type = event.value(QStringLiteral("type")).toString();
    if (!m_pendingInputs.isEmpty()) {
        QJsonObject &last = m_pendingInputs.last();
        const QString lastType = last.value(QStringLiteral("type")).toString();
        if (type == QLatin1String("move") && lastType == QLatin1String("move")) {
            last = event;
        } else if (type == QLatin1String("wheel") && lastType == QLatin1String("wheel")
                   && last.value(QStringLiteral("x")).toInt() == event.value(QStringLiteral("x")).toInt()
                   && last.value(QStringLiteral("y")).toInt() == event.value(QStringLiteral("y")).toInt()) {
            const int sum = last.value(QStringLiteral("delta")).toInt() + event.value(QStringLiteral("delta")).toInt();
            if (sum != 0 && sum >= -32768 && sum <= 32767)
                last.insert(QStringLiteral("delta"), sum);
            else
                m_pendingInputs.append(event);
        } else {
            m_pendingInputs.append(event);
        }
    } else {
        m_pendingInputs.append(event);
    }

    if (m_proc.bytesToWrite() == 0) {
        flushPendingInputs();
    } else if (!m_inputFlushScheduled) {
        m_inputFlushScheduled = true;
        QTimer::singleShot(0, this, &ViewerBridge::flushPendingInputs);
    }

    ++m_inputSent;
    // 采样日志：一次拖动就有上千条 Move，全打会把有用的错误挤出日志文件。
    if (m_inputSent == 1 || m_inputSent % 50 == 0) {
        const QString line = QStringLiteral("input sent: %1 type=%2");
        qInfo("%s", qPrintable(line.arg(m_inputSent).arg(type)));
    }
}

void ViewerBridge::sendText(const QString &text)
{
    // 空串会被被控端拒（InputText 校验要求非空），不如在这里挡掉。
    if (text.isEmpty())
        return;
    if (!running()) {
        fail(tr("控制端未运行，文本未发送"));
        return;
    }
    QJsonObject obj;
    obj.insert(QStringLiteral("cmd"), QStringLiteral("text"));
    obj.insert(QStringLiteral("text"), text);
    sendCommand(QJsonDocument(obj).toJson(QJsonDocument::Compact));
    ++m_textSent;
    // 只记长度不记内容：用户打进来的常常是密码或聊天内容。
    const QString line = QStringLiteral("text sent: %1 chars=%2");
    qInfo("%s", qPrintable(line.arg(m_textSent).arg(text.size())));
}

void ViewerBridge::mouseMove(int x, int y)
{
    QJsonObject ev;
    ev.insert(QStringLiteral("type"), QStringLiteral("move"));
    ev.insert(QStringLiteral("x"), x);
    ev.insert(QStringLiteral("y"), y);
    sendInput(ev);
}

void ViewerBridge::mouseButton(int button, bool press, int x, int y)
{
    QJsonObject ev;
    ev.insert(QStringLiteral("type"), press ? QStringLiteral("down") : QStringLiteral("up"));
    ev.insert(QStringLiteral("button"), button);
    ev.insert(QStringLiteral("x"), x);
    ev.insert(QStringLiteral("y"), y);
    sendInput(ev);
}

void ViewerBridge::mouseWheel(int delta, int x, int y)
{
    QJsonObject ev;
    ev.insert(QStringLiteral("type"), QStringLiteral("wheel"));
    // 协议里 delta 是 i16：超出范围会被对端解码失败，先夹住。
    ev.insert(QStringLiteral("delta"), qBound(-32768, delta, 32767));
    ev.insert(QStringLiteral("x"), x);
    ev.insert(QStringLiteral("y"), y);
    sendInput(ev);
}

void ViewerBridge::keyEvent(int vk, int scan, bool extended, bool press)
{
    // vk/scan 都是 u16 字段：负数（Qt 未知键给 0 或 -1）直接不发，否则会被截断成 65535 注入一个不存在的键。
    if (vk < 0 || scan < 0 || vk > 0xFFFF || scan > 0xFFFF)
        return;
    QJsonObject ev;
    ev.insert(QStringLiteral("type"), press ? QStringLiteral("key_down") : QStringLiteral("key_up"));
    ev.insert(QStringLiteral("vk"), vk);
    ev.insert(QStringLiteral("scan"), scan);
    ev.insert(QStringLiteral("extended"), extended);
    sendInput(ev);
}

void ViewerBridge::requestKeyframe()
{
    sendCommand(QByteArrayLiteral("{\"cmd\":\"keyframe\"}"));
}

void ViewerBridge::sendFile(const QString &path)
{
    // 路径里可能有反斜杠与引号，必须按 JSON 转义后再拼。
    QJsonObject obj;
    obj.insert(QStringLiteral("cmd"), QStringLiteral("send_file"));
    obj.insert(QStringLiteral("path"), path);
    sendCommand(QJsonDocument(obj).toJson(QJsonDocument::Compact));
}

void ViewerBridge::sendTree(const QString &path)
{
    QJsonObject obj;
    obj.insert(QStringLiteral("cmd"), QStringLiteral("send_tree"));
    obj.insert(QStringLiteral("path"), path);
    sendCommand(QJsonDocument(obj).toJson(QJsonDocument::Compact));
}

void ViewerBridge::sendPath(const QString &path)
{
    // 目录要递归发（控制端用 tree 上传，保留相对目录结构）；判断放在 C++ 让 QML 只认一个入口，也避免 QML 里拼路径。
    const QFileInfo info(path);
    if (info.isDir())
        sendTree(path);
    else
        sendFile(path);
}

void ViewerBridge::cancelTransfer()
{
    QJsonObject obj;
    obj.insert(QStringLiteral("cmd"), QStringLiteral("cancel_transfer"));
    sendCommand(QJsonDocument(obj).toJson(QJsonDocument::Compact));
}

void ViewerBridge::revealPath(const QString &path)
{
    const QFileInfo info(path);
    const QString dir = info.isDir() ? info.absoluteFilePath() : info.absolutePath();
    if (dir.isEmpty())
        return;
    QDesktopServices::openUrl(QUrl::fromLocalFile(dir));
}

void ViewerBridge::setOutput(int index)
{
    if (index < 0)
        return;
    if (m_lastOutput != index) {
        m_lastOutput = index;
        m_settings->setValue(QStringLiteral("session/output"), index);
        m_settings->sync();
        emit settingsChanged();
    }
    sendCommand(QStringLiteral("{\"cmd\":\"set_output\",\"index\":%1}").arg(index).toUtf8());
}

void ViewerBridge::setDisplayMode(int output, int width, int height, int refreshHz, bool followController)
{
    m_requestedDisplayMode.clear();
    if (!followController && !m_displayProfileKey.isEmpty())
        m_requestedDisplayMode = {output, width, height, refreshHz};
    QJsonObject obj;
    obj.insert(QStringLiteral("cmd"), QStringLiteral("set_display_mode"));
    obj.insert(QStringLiteral("output"), qMax(0, output));
    obj.insert(QStringLiteral("width"), width);
    obj.insert(QStringLiteral("height"), height);
    obj.insert(QStringLiteral("refresh_hz"), refreshHz);
    obj.insert(QStringLiteral("follow_controller"), followController);
    // 先清掉上一轮的错误：否则用户改完再点看到的还是上一轮红字，会以为这次又被拒；新结果随后从状态行回来。
    if (!m_displayModeError.isEmpty()) {
        m_displayModeError.clear();
        emit displayModesChanged();
    }
    sendCommand(QJsonDocument(obj).toJson(QJsonDocument::Compact));
    qInfo("set_display_mode: output=%d %dx%d@%d", output, width, height, refreshHz);
}

void ViewerBridge::followHostDisplayMode(int output, int width, int height, int refreshHz)
{
    setDisplayMode(output, width, height, refreshHz);
    m_requestedDisplayMode.clear();
    if (!m_displayProfileKey.isEmpty())
        m_settings->remove(m_displayProfileKey + QStringLiteral("/mode"));
}

QVariantMap ViewerBridge::controllerResolution() const
{
    QWindow *window = QGuiApplication::focusWindow();
    QScreen *screen = window ? window->screen() : QGuiApplication::primaryScreen();
    if (!screen) return {};
    const QSize size = screen->size() * screen->devicePixelRatio();
    return {{QStringLiteral("width"), size.width()}, {QStringLiteral("height"), size.height()},
            {QStringLiteral("refresh"), qBound(0, qRound(screen->refreshRate()), 480)}};
}

void ViewerBridge::setDisplayScale(int output, int percent)
{
    const int id = ++m_managementSequence;
    if (percent > 0 && !m_displayProfileKey.isEmpty()) m_savedScaleRequest = id;
    if (!percent) { m_scaleQueryRequest = id; m_displayScale.clear(); emit displayModesChanged(); }
    const QJsonObject scale{{QStringLiteral("output"), qMax(0, output)},
                            {QStringLiteral("percent"), percent > 0 ? QJsonValue(percent) : QJsonValue(QJsonValue::Null)}};
    const QJsonObject request{{QStringLiteral("id"), id},
        {QStringLiteral("action"), QJsonObject{{QStringLiteral("DisplayScale"), scale}}}};
    sendCommand(QJsonDocument(QJsonObject{{QStringLiteral("cmd"), QStringLiteral("manage")},
        {QStringLiteral("request"), request}}).toJson(QJsonDocument::Compact));
}

void ViewerBridge::revokePairing()
{
    if (m_state != QStringLiteral("connected") || m_revokeRequest) return;
    m_revokeRequest = ++m_managementSequence;
    m_revokeAddress = m_lastAddress;
    const QJsonObject request{{QStringLiteral("id"), m_revokeRequest},
                             {QStringLiteral("action"), QStringLiteral("RevokePairing")}};
    sendCommand(QJsonDocument(QJsonObject{{QStringLiteral("cmd"), QStringLiteral("manage")},
        {QStringLiteral("request"), request}}).toJson(QJsonDocument::Compact));
    const int requestId = m_revokeRequest;
    QTimer::singleShot(12000, this, [this, requestId] {
        if (m_revokeRequest != requestId) return;
        m_revokeRequest = 0;
        m_displayModeError = tr("尚未收到撤销确认，设备保留在列表中，可稍后重试");
        emit displayModesChanged();
    });
}

void ViewerBridge::requestDisplayModes()
{
    sendCommand(QByteArrayLiteral("{\"cmd\":\"display_modes\"}"));
}

void ViewerBridge::setVolume(int level)
{
    level = qBound(0, level, 100);
    if (m_volume != level) {
        m_volume = level;
        m_settings->setValue(QStringLiteral("session/volume"), level);
        m_settings->sync();
        emit volumeChanged();
    }
    // 没在跑也发一次没坏处：sendCommand 只记日志；下次 start 会带 --volume。
    sendCommand(QStringLiteral("{\"cmd\":\"volume\",\"level\":%1}").arg(level).toUtf8());
}

void ViewerBridge::playFile(const QString &path)
{
    if (path.isEmpty())
        return;
    if (running())
        stop();
    if (!QFileInfo::exists(path)) {
        fail(tr("录像文件不存在：%1").arg(path));
        return;
    }
    m_sessionSuspended = false;
    m_playPath = path;
    m_playLoggedSec = -1;
    m_playPositionMs = 0;
    m_playDurationMs = 0;
    m_playPaused = false;
    m_playMode = true;
    emit playChanged();
    setState(QStringLiteral("playing"));
    // 回放不需要连接参数：给控制端明确的 --play，它会跳过握手直接解码。
    QStringList args;
    // 必须带 --ipc-stdin：拖动进度、暂停、单步都走 stdin 命令，少了它这些操作会静默失效。
    args << QStringLiteral("--play") << path << QStringLiteral("--ipc-stdout")
         << QStringLiteral("--ipc-stdin");
    m_proc.setProgram(m_viewerPath);
    m_proc.setArguments(args);
    m_proc.start();
    emit runningChanged();
    qInfo("playback started: %s", qPrintable(QFileInfo(path).fileName()));
}

void ViewerBridge::seekPlayback(int ms)
{
    // 回放结束、进程退出后不再发命令：否则会弹出「控制端未运行」的红条，而用户只是把进度拖到了末尾。
    if (!m_playMode || !running())
        return;
    const qint64 target = qMax<qint64>(0, ms);
    sendCommand(QStringLiteral("{\"cmd\":\"seek\",\"ms\":%1}").arg(target).toUtf8());
    qInfo("playback seek: %lld ms", static_cast<long long>(target));
}

void ViewerBridge::pausePlayback(bool on)
{
    if (!m_playMode || !running())
        return;
    sendCommand(QByteArrayLiteral("{\"cmd\":\"pause\",\"on\":") + (on ? "true" : "false")
                + QByteArrayLiteral("}"));
    qInfo("playback pause: %d", on ? 1 : 0);
}

void ViewerBridge::stepPlayback(int delta)
{
    if (!m_playMode || !running() || delta == 0)
        return;
    sendCommand(QByteArrayLiteral("{\"cmd\":\"step\",\"delta\":")
                + QByteArray::number(delta) + QByteArrayLiteral("}"));
    qInfo("playback step: %d", delta);
}

void ViewerBridge::startRecording()
{
    sendCommand(QByteArrayLiteral("{\"cmd\":\"record_start\"}"));
}

void ViewerBridge::stopRecording()
{
    sendCommand(QByteArrayLiteral("{\"cmd\":\"record_stop\"}"));
}

void ViewerBridge::stop()
{
    // Cancel before draining stdout: a queued connected status must not reopen
    // the session while the process is shutting down.
    m_sessionSuspended = true;
    m_pendingInputs.clear();
    m_inputFlushScheduled = false;
    if (m_playMode) {
        m_playMode = false;
        m_playPositionMs = 0;
        m_playDurationMs = 0;
        m_playLoggedSec = -1;
        emit playChanged();
    }
    if (!running()) {
        setState(QStringLiteral("disconnected"));
        return;
    }
    // 先让 viewer 关 QUIC 并发 Bye 再释放运行时：立刻 terminate 会让被控端一直占着，直到空闲超时。
    m_proc.write("{\"cmd\":\"stop\"}\n");
    m_proc.waitForBytesWritten(100);
    if (!m_proc.waitForFinished(1200)) {
        m_proc.terminate();
        if (!m_proc.waitForFinished(500)) {
            m_proc.kill();
            m_proc.waitForFinished(500);
        }
    }
    closeShm();
    setState(QStringLiteral("disconnected"));
    // 用户主动断开：路线与下一步建议都失去意义，留着只会在下次会话开始前短暂闪一下。
    setRoute(QString());
}

void ViewerBridge::onReadyRead()
{
    m_buffer.append(m_proc.readAllStandardOutput());
    consume();
}

void ViewerBridge::consume()
{
    while (m_buffer.size() >= 5) {
        const quint32 len = qFromBigEndian<quint32>(m_buffer.constData());
        if (len == 0 || len > kMaxBlock) {
            qWarning("IPC 块长度异常（%u），丢弃缓冲", len);
            m_buffer.clear();
    m_stderrBuffer.clear();
            setState(QStringLiteral("error"));
            return;
        }
        if (quint32(m_buffer.size()) < 5 + len)
            break;
        const quint8 kind = quint8(m_buffer.at(4));
        const QByteArray payload = m_buffer.mid(5, int(len));
        m_buffer.remove(0, int(5 + len));

        if (kind == 1)
            handleStatus(payload);
        else if (kind == 2)
            handleFrame(payload);
    }
}

void ViewerBridge::handleStatus(const QByteArray &json)
{
    const QJsonObject obj = QJsonDocument::fromJson(json).object();
    if (m_sessionSuspended)
        return;
    if (obj.value(QStringLiteral("frameReady")).toBool()) {
        pollShm();
        return;
    }
    if (obj.contains(QStringLiteral("windowsSessions"))) {
        const QJsonObject prompt = obj.value(QStringLiteral("windowsSessions")).toObject();
        const QJsonArray rows = prompt.value(QStringLiteral("sessions")).toArray();
        const double request = prompt.value(QStringLiteral("request")).toDouble();
        if (prompt.isEmpty()) {
            m_windowsSessionRequest = 0;
            m_windowsSessionsJson = QStringLiteral("[]");
        } else if (request > 0 && request <= 4294967295.0 && rows.size() <= 64) {
            m_windowsSessionRequest = quint32(request);
            m_windowsSessionsJson = QString::fromUtf8(QJsonDocument(rows).toJson(QJsonDocument::Compact));
        } else { return; }
        emit windowsSessionsChanged();
        return;
    }
    if (obj.contains(QStringLiteral("offlineReturn"))) {
        const QString code = obj.value(QStringLiteral("offlineReturn")).toString();
        if (m_offlineDir && code.size() <= 1600 &&
            QRegularExpression(QStringLiteral("^ORR1-[A-Z2-7]+$")).match(code).hasMatch()) {
            m_offlineReturn = code;
            emit offlineReturnChanged();
        }
        return;
    }
    if (obj.isEmpty()) {
        qWarning("IPC 状态不是 JSON：%s", json.constData());
        return;
    }

    // 文件传输事件与状态行共用 kind=1 块但字段完全不同：先按 event 前缀分流，别让状态解析把它们当成「空状态」。
    const QString eventName = obj.value(QStringLiteral("event")).toString();
    if (eventName == QStringLiteral("cursor")) {
        if (!obj.contains(QStringLiteral("x"))) {
            m_remoteCursor.clear();
        } else {
            m_remoteCursor.insert(QStringLiteral("x"), obj.value(QStringLiteral("x")).toInt());
            m_remoteCursor.insert(QStringLiteral("y"), obj.value(QStringLiteral("y")).toInt());
            m_remoteCursor.insert(QStringLiteral("visible"), obj.value(QStringLiteral("visible")).toBool());
            const QJsonObject shape = obj.value(QStringLiteral("shape")).toObject();
            const int width = shape.value(QStringLiteral("width")).toInt();
            const int height = shape.value(QStringLiteral("height")).toInt();
            if (!shape.isEmpty() && width > 0 && height > 0 && width <= 256 && height <= 256) {
                const QJsonArray bytes = shape.value(QStringLiteral("bgra")).toArray();
                if (bytes.size() == width * height * 4) {
                    QImage image(width, height, QImage::Format_ARGB32);
                    for (int y = 0; y < height; ++y) {
                        auto* line = reinterpret_cast<QRgb*>(image.scanLine(y));
                        for (int x = 0; x < width; ++x) {
                            const int i = (y * width + x) * 4;
                            line[x] = qRgba(bytes.at(i + 2).toInt(), bytes.at(i + 1).toInt(),
                                            bytes.at(i).toInt(), bytes.at(i + 3).toInt());
                        }
                    }
                    QBuffer png;
                    png.open(QIODevice::WriteOnly);
                    if (image.save(&png, "PNG")) {
                        m_remoteCursor.insert(QStringLiteral("source"), QStringLiteral("data:image/png;base64,")
                            + QString::fromLatin1(png.data().toBase64()));
                        m_remoteCursor.insert(QStringLiteral("width"), width);
                        m_remoteCursor.insert(QStringLiteral("height"), height);
                        m_remoteCursor.insert(QStringLiteral("hotX"), shape.value(QStringLiteral("hotspot_x")).toInt());
                        m_remoteCursor.insert(QStringLiteral("hotY"), shape.value(QStringLiteral("hotspot_y")).toInt());
                    }
                }
            }
        }
        emit remoteCursorChanged();
        return;
    }
    if (eventName == QStringLiteral("management")) {
        const int id = obj.value(QStringLiteral("id")).toInt();
        const QJsonValue result = obj.value(QStringLiteral("result"));
        if (result.toString() == QStringLiteral("PairingRevoked") && id == m_revokeRequest) {
            m_revokeRequest = 0;
            forgetDevice(m_revokeAddress);
            stop();
        } else if (result.isObject()) {
            const QJsonObject details = result.toObject();
            if (details.contains(QStringLiteral("DisplayScale"))) {
                if (id == m_savedScaleRequest && !m_displayProfileKey.isEmpty()) {
                    const int applied = details.value(QStringLiteral("DisplayScale")).toObject().value(QStringLiteral("current")).toInt();
                    if (applied >= 100 && applied <= 500)
                        m_settings->setValue(m_displayProfileKey + QStringLiteral("/scale"), applied);
                    m_savedScaleRequest = 0;
                }
                m_displayScale = details.value(QStringLiteral("DisplayScale")).toObject().toVariantMap();
                emit displayModesChanged();
            } else if (details.contains(QStringLiteral("Error")) && id != m_scaleQueryRequest) {
                if (id == m_revokeRequest) m_revokeRequest = 0;
                m_displayModeError = details.value(QStringLiteral("Error")).toString();
                emit displayModesChanged();
            }
        }
        return;
    }
    if (eventName.startsWith(QStringLiteral("file_"))) {
        // 原始 JSON 也打一行：界面上只有一根进度条，验证脚本与线上排障只能靠这行断言进度在动；file_progress 字段全是数字，file_done 的 path 可能带中文，按 UTF-8 读。
        qInfo("transfer event: %s", json.constData());
        emit transferEvent(obj.toVariantMap());
        return;
    }

    // 会话阶段事件先分流：它的 state 是 "session_stage" 而不是连接状态，落到下面的通用解析会把 fps/mbps/resolution 全刷成 0，表现为每次换阶段统计面板闪一下归零。
    if (obj.value(QStringLiteral("state")).toString() == QStringLiteral("session_stage")) {
        const QString stage = obj.value(QStringLiteral("stage")).toString();
        const QString stageText = obj.value(QStringLiteral("stage_text")).toString();
        const int stageCode = obj.value(QStringLiteral("stage_code")).toInt(-1);
        const int elapsedMs = obj.value(QStringLiteral("elapsed_ms")).toInt();
        if (stage != m_sessionStage || stageCode != m_sessionStageCode) {
            qInfo("session stage: %s (%d) %s", qPrintable(stage), stageCode, qPrintable(stageText));
            m_sessionStage = stage;
            m_sessionStageText = stageText;
            m_sessionStageCode = stageCode;
            m_sessionStageElapsedMs = elapsedMs;
            emit sessionStageChanged();
        } else if (elapsedMs != m_sessionStageElapsedMs) {
            m_sessionStageElapsedMs = elapsedMs;
            emit sessionStageChanged();
        }
        return;
    }

    // 路线先取：error 分支里的 fail() 要按「失败时正在走的那条路」给下一步建议。
    const QString routeValue = obj.value(QStringLiteral("route")).toString();
    if (!routeValue.isEmpty())
        setRoute(routeValue);

    const QString state = obj.value(QStringLiteral("state")).toString();
    if (!state.isEmpty()) {
        const QString address = obj.value(QStringLiteral("address")).toString();
        if (state == QStringLiteral("connected") && m_linkCodeMode && m_activeAddress.isEmpty()
            && !address.isEmpty())
            adoptLinkCodeAddress(address);
        setState(state);
        // 「上次走的哪条路」只在真正连上时记：失败时 route 是「正在尝试的那条」，记下来会把首页写成「上次走中继」而一次都没连通过。
        if (state == QStringLiteral("connected")) {
            rememberRouteForActive();
            const QJsonObject windowsSession = obj.value(QStringLiteral("windowsSession")).toObject();
            if (!address.isEmpty() && !windowsSession.isEmpty()) {
                auto peers = m_settings->value(QStringLiteral("session/peers")).toMap();
                peers.insert(address, QVariantMap{{QStringLiteral("target"), windowsSession.value(QStringLiteral("target")).toObject().toVariantMap()},
                    {QStringLiteral("deviceId"), obj.value(QStringLiteral("presenceDeviceId")).toString()}});
                m_settings->setValue(QStringLiteral("session/peers"), peers);
                m_settings->sync();
            }
            const QString transport = obj.value(QStringLiteral("transport")).toString();
            if (!address.isEmpty() && (transport == QStringLiteral("quic") || transport == QStringLiteral("tcp"))) {
                auto peers = m_settings->value(QStringLiteral("transport/peers")).toMap();
                peers.insert(address, transport);
                m_settings->setValue(QStringLiteral("transport/peers"), peers);
                m_settings->sync();
            }
            if (obj.contains(QStringLiteral("peerHost")) && !m_activeAddress.isEmpty()) {
                const QString host = obj.value(QStringLiteral("peerHost")).toString();
                QHostAddress parsed;
                if (host.isEmpty() || parsed.setAddress(host)) {
                    auto hosts = m_settings->value(QStringLiteral("devices/peerHosts")).toMap();
                    if (hosts.value(m_activeAddress).toString() != parsed.toString()) {
                        if (host.isEmpty()) hosts.remove(m_activeAddress);
                        else hosts.insert(m_activeAddress, parsed.toString());
                        m_settings->setValue(QStringLiteral("devices/peerHosts"), hosts);
                        m_settings->sync();
                        emit devicesChanged();
                    }
                }
            }
            const QString peerId = obj.value(QStringLiteral("presenceDeviceId")).toString();
            if (m_displayProfileKey.isEmpty()) {
                static const QRegularExpression deviceKey(QStringLiteral("^[0-9a-fA-F]{32}$"));
                const QString profileId = obj.value(QStringLiteral("displayProfileDeviceId")).toString(peerId);
                if (deviceKey.match(profileId).hasMatch())
                    m_displayProfileKey = QStringLiteral("devices/display/") + profileId.toLower();
            }
            if (!peerId.isEmpty() && !address.isEmpty() && address == m_activeAddress) {
                auto peers = m_settings->value(QStringLiteral("presence/peers")).toMap();
                if (peers.value(address).toString() != peerId) {
                    peers.insert(address, peerId);
                    m_settings->setValue(QStringLiteral("presence/peers"), peers);
                    m_settings->sync();
                }
            }
        }
    }

    // 致命错误（配对码不对、设备被拒、QUIC 握手失败）只带一条 message：不显示出来用户只看到「连不上」，不知道该改什么。
    if (state == QStringLiteral("error")) {
        QString reason = obj.value(QStringLiteral("message")).toString().trimmed();
        if (reason.isEmpty())
            reason = tr("控制端报告了未知错误");
        fail(reason);
        qWarning("viewer error: %s", qPrintable(reason));
        return;
    }

    // 对端设备名（HelloAck.device_name，随 state=connected 一起报）；空串表示对端没报（老控制端），这时回落地址、不编名字。
    // 放在 setState 之后：连接码会话要等 adoptLinkCodeAddress 把地址补回来，名字才有地方挂。
    {
        const QString peerName = obj.value(QStringLiteral("deviceName")).toString().trimmed();
        if (!peerName.isEmpty())
            setPeerDeviceName(peerName);
    }

    // 回放进度：控制端按采集时间轴推进，这里只做显示（含拖动后的跳转）。
    if (obj.contains(QStringLiteral("positionMs"))) {
        const int pos = obj.value(QStringLiteral("positionMs")).toInt();
        const int dur = obj.value(QStringLiteral("durationMs")).toInt();
        const bool paused = obj.value(QStringLiteral("paused")).toBool(false);
        const bool entered = !m_playMode;
        if (pos != m_playPositionMs || dur != m_playDurationMs || paused != m_playPaused
            || entered) {
            m_playPositionMs = pos;
            m_playDurationMs = dur;
            m_playPaused = paused;
            m_playMode = true;
            emit playChanged();
        }
        if (entered)
            qInfo("playback ready: durationMs=%d", dur);
        // 每秒一条进度：让脚本能断言确实在往前走，又不至于把日志刷爆。
        const int sec = pos / 1000;
        if (sec != m_playLoggedSec) {
            m_playLoggedSec = sec;
            qInfo("playback position: %d / %d ms", pos, dur);
        }
    }

    const int w = obj.value(QStringLiteral("width")).toInt();
    const int h = obj.value(QStringLiteral("height")).toInt();
    if (!m_haveFrameSize && w > 0 && h > 0) {
        m_resolution = QStringLiteral("%1 × %2").arg(w).arg(h);
        // 键鼠坐标换算要用原始尺寸：画面被拉伸显示时窗口坐标与它不等价。
        m_frameWidth = w;
        m_frameHeight = h;
    }
    m_fps = obj.value(QStringLiteral("fps")).toInt();
    const QJsonObject encoding = obj.value(QStringLiteral("encoderSettings")).toObject();
    if (!encoding.isEmpty()) {
        const int fps = encoding.value(QStringLiteral("appliedFps")).toInt();
        const int kbps = encoding.value(QStringLiteral("appliedKbps")).toInt();
        m_encoderSettingsText = tr("编码：%1 fps · %2 Mbps").arg(fps).arg(kbps / 1000.0, 0, 'f', 1);
        const int requestedKbps = encoding.value(QStringLiteral("requestedKbps")).toInt();
        if (requestedKbps > 0 && kbps != requestedKbps)
            m_encoderSettingsText += tr(" · 目标 %1 Mbps").arg(requestedKbps / 1000.0, 0, 'f', 1);
        if (fps != encoding.value(QStringLiteral("requestedFps")).toInt())
            m_encoderSettingsText += tr(" · 帧率调整未生效");
    } else {
        m_encoderSettingsText.clear();
    }
    m_mbps = obj.value(QStringLiteral("mbps")).toInt();
    m_gaps = obj.value(QStringLiteral("gaps")).toInt();
    m_decodeErrors = obj.value(QStringLiteral("decodeErrors")).toInt();
    m_fecRecovered = obj.value(QStringLiteral("fecRecovered")).toInt();
    // 抖动是微秒整数；控制端还没测到（或老控制端不报）时是 0，界面显示成 "—"。
    m_jitterUs = obj.value(QStringLiteral("jitterUs")).toInt();
    if (m_jitterUs > 0 && !m_jitterLogged) {
        m_jitterLogged = true;
        qInfo("jitter: %d us", m_jitterUs);
    }
    // 锁屏时画面不再更新，界面需要盖一条提示（否则用户以为网络卡了）。
    const bool captureWaiting = obj.value(QStringLiteral("captureWaiting")).toBool();
    if (captureWaiting != m_captureWaiting) { m_captureWaiting = captureWaiting; emit statsChanged(); }
    const bool locked = obj.value(QStringLiteral("remoteLocked")).toBool();
    if (locked != m_remoteLocked) {
        m_remoteLocked = locked;
        emit statsChanged();
        qInfo("remote locked: %d", locked ? 1 : 0);
    }
    // 被控端的解释性通告（画面停了、输入被丢弃…）：没有这条用户只能看到冻结画面，分不清网络卡了还是远端没画面。
    {
        const QJsonValue noticeVal = obj.value(QStringLiteral("notice"));
        QString text;
        bool warn = false;
        if (noticeVal.isObject()) {
            const QJsonObject n = noticeVal.toObject();
            text = n.value(QStringLiteral("text")).toString().trimmed();
            const QString level = n.value(QStringLiteral("level")).toString();
            warn = (level == QLatin1String("warn") || level == QLatin1String("error"));
        }
        if (text != m_remoteNotice || warn != m_remoteNoticeWarn) {
            m_remoteNotice = text;
            m_remoteNoticeWarn = warn;
            emit statsChanged();
            qInfo("remote notice: %s", text.isEmpty() ? "(cleared)" : qPrintable(text));
        }
    }
    // 录制状态以控制端为准：用户点了「录制」但磁盘写不进去时记录器会自己停，按钮不能一直亮着。
    const bool recording = obj.value(QStringLiteral("recording")).toBool();
    if (m_recording != recording) {
        m_recording = recording;
        qInfo("recording: %s", m_recording ? "on" : "off");
        emit recordingChanged();
    }
    // RTT 未测到时控制端给 0（不是「0 毫秒」）：显示成破折号，别让人以为链路零延迟。
    const double rttUs = obj.value(QStringLiteral("rttUs")).toDouble();
    const QString previousLatency = m_latency;
    if (rttUs <= 0.0) {
        m_latency = QStringLiteral("—");
    } else if (rttUs < 10000.0) {
        m_latency = QStringLiteral("%1 ms").arg(rttUs / 1000.0, 0, 'f', 1);
    } else {
        m_latency = QStringLiteral("%1 ms").arg(qRound(rttUs / 1000.0));
    }
    // 只在第一次测到 RTT 时记一条：回环真实值是 0.1~0.3 ms，几十毫秒说明测到的是握手/首帧排队，不是链路。
    if (previousLatency == QStringLiteral("—") && m_latency != QStringLiteral("—"))
        qInfo("latency: %s", qPrintable(m_latency));

    // 端到端 = net + decode + present：viewer 已算好每段分位数，外壳只做展示，不重新统计（否则与 --present 日志对不上）。
    {
        const QJsonObject lat = obj.value(QStringLiteral("latency")).toObject();
        m_latencySameHost = lat.value(QStringLiteral("sameHost")).toBool();
        const QJsonObject e2e = lat.value(QStringLiteral("e2e")).toObject();
        const double p50 = e2e.value(QStringLiteral("p50")).toDouble();
        const double p95 = e2e.value(QStringLiteral("p95")).toDouble();
        const int samples = e2e.value(QStringLiteral("samples")).toInt();
        // 微秒 → 人看的毫秒：小于 10 ms 保留一位小数（回环下差 0.5 ms 也有意义），超过 10 ms 取整（此时小数位没有信息量）。
        const auto toMs = [](double us) {
            return us < 10000.0 ? QStringLiteral("%1 ms").arg(us / 1000.0, 0, 'f', 1)
                                : QStringLiteral("%1 ms").arg(qRound(us / 1000.0));
        };
        QString text = QStringLiteral("—");
        QString detail;
        if (samples > 0 && p50 > 0.0) {
            text = toMs(p50);
            const double netP50 = lat.value(QStringLiteral("net")).toObject()
                                      .value(QStringLiteral("p50")).toDouble();
            const double decP50 = lat.value(QStringLiteral("decode")).toObject()
                                      .value(QStringLiteral("p50")).toDouble();
            const double presP50 = lat.value(QStringLiteral("present")).toObject()
                                       .value(QStringLiteral("p50")).toDouble();
            // 共享内存发布单列一段：它既不是网络也不是解码，4K 下能占几毫秒，混进「呈现」会让人以为是窗口合成的开销。
            const double shmP50 = lat.value(QStringLiteral("sharemem")).toObject()
                                      .value(QStringLiteral("p50")).toDouble();
            // 这段第一个是 net（网络传输）而不是 RTT：别和详情行的「链路」混成同一个词，否则用户以为两个数字该相等。
            detail = QStringLiteral("画面统计 %1 / p95 %2（网络 %3 · 解码 %4 · 共享内存 %5 · 呈现 %6；不含输入响应与显示器刷新）")
                         .arg(toMs(p50), toMs(p95), toMs(netP50), toMs(decP50), toMs(shmP50),
                              toMs(presP50));
            if (!m_e2eLogged) {
                m_e2eLogged = true;
                // 同一台机器时 net 段依赖时钟对齐，只能当参考：日志里说明白，免得有人拿回环数字评估真实网络。
                qInfo("e2e latency: p50=%.1f ms p95=%.1f ms net=%.1f decode=%.1f present=%.1f sameHost=%d",
                      p50 / 1000.0, p95 / 1000.0, netP50 / 1000.0, decP50 / 1000.0,
                      presP50 / 1000.0, m_latencySameHost ? 1 : 0);
            }
        }
        if (text != m_e2eText || detail != m_latencyDetail) {
            m_e2eText = text;
            m_latencyDetail = detail;
        }
    }
    // 每秒一条样本给状态条的折线图：帧率看「有没有掉」，RTT 看「链路顺不顺」。
    m_history.append(QStringLiteral("%1,%2").arg(m_fps).arg(qRound(rttUs)));
    while (m_history.size() > 60)
        m_history.removeFirst();
    // 只在 12 条与攒满一屏时各记一次：这条日志是给脚本断言用的，不需要每秒刷。
    if (m_history.size() == 12 || m_history.size() == 60)
        qInfo("stats history: %d samples", static_cast<int>(m_history.size()));

    emit statsChanged();

    // 显示器列表：控制端只在收到被控端推送后才给这个数组，空数组表示「还没收到」，QML 退回默认 1..4 编号；比较字符串而不是数组，QML 只认这个 JSON。
    const QJsonArray outputs = obj.value(QStringLiteral("outputs")).toArray();
    if (!outputs.isEmpty()) {
        QJsonArray compact;
        for (const QJsonValue &value : outputs) {
            const QJsonObject item = value.toObject();
            compact.append(QJsonObject{
                {QStringLiteral("index"), item.value(QStringLiteral("index"))},
                {QStringLiteral("label"), item.value(QStringLiteral("label"))},
            });
        }
        const QString json = QString::fromUtf8(
            QJsonDocument(compact).toJson(QJsonDocument::Compact));
        if (json != m_outputsJson) {
            m_outputsJson = json;
            qInfo("outputs: %s", qPrintable(json));
            emit outputsChanged();
        }
    }

    // 模式表是两层结构（屏 → 模式列表），压成紧凑 JSON 交给 QML；只在字符串变了时发信号，否则 QML 每秒重建下拉。
    const QJsonValue modesVal = obj.value(QStringLiteral("displayModes"));
    if (modesVal.isArray()) {
        QJsonArray compact;
        for (const QJsonValue &value : modesVal.toArray()) {
            const QJsonObject item = value.toObject();
            QJsonArray modes;
            for (const QJsonValue &entryVal : item.value(QStringLiteral("modes")).toArray()) {
                const QJsonObject entry = entryVal.toObject();
                modes.append(QJsonObject{
                    {QStringLiteral("width"), entry.value(QStringLiteral("width"))},
                    {QStringLiteral("height"), entry.value(QStringLiteral("height"))},
                    {QStringLiteral("refresh"), entry.value(QStringLiteral("refresh"))},
                    {QStringLiteral("label"), entry.value(QStringLiteral("label"))},
                });
            }
            compact.append(QJsonObject{
                {QStringLiteral("index"), item.value(QStringLiteral("index"))},
                {QStringLiteral("width"), item.value(QStringLiteral("width"))},
                {QStringLiteral("height"), item.value(QStringLiteral("height"))},
                {QStringLiteral("refresh"), item.value(QStringLiteral("refresh"))},
                {QStringLiteral("current"), item.value(QStringLiteral("current"))},
                {QStringLiteral("modes"), modes},
            });
        }
        const QString json =
            QString::fromUtf8(QJsonDocument(compact).toJson(QJsonDocument::Compact));
        if (!compact.isEmpty() && m_originalDisplayModesJson == QStringLiteral("[]"))
            m_originalDisplayModesJson = json;
        if (json != m_displayModesJson) {
            m_displayModesJson = json;
            qInfo("display modes: %s", qPrintable(json));
            emit displayModesChanged();
        }
        if (!compact.isEmpty() && !m_displayProfileRestored && !m_displayProfileKey.isEmpty()) {
            m_displayProfileRestored = true;
            const auto previous = m_settings->value(m_displayProfileKey + QStringLiteral("/mode")).toList();
            const int scale = m_settings->value(m_displayProfileKey + QStringLiteral("/scale")).toInt();
            if (previous.size() == 4 && previous[1].toInt() >= 2 && previous[2].toInt() >= 2) {
                m_restoreDisplayScale = scale;
                setDisplayMode(previous[0].toInt(), previous[1].toInt(), previous[2].toInt(), previous[3].toInt());
            } else if (scale >= 100 && scale <= 500) {
                setDisplayScale(qMax(0, m_lastOutput), scale);
            }
        }
    }

    // 最近一次切换结果：成功就清掉错误（否则改好之后红字还挂着），失败就留着原因。
    {
        const QJsonValue resultVal = obj.value(QStringLiteral("displayModeResult"));
        QString error;
        if (resultVal.isObject()) {
            const QJsonObject r = resultVal.toObject();
            if (!r.value(QStringLiteral("ok")).toBool()) {
                error = r.value(QStringLiteral("message")).toString().trimmed();
                m_requestedDisplayMode.clear();
                m_restoreDisplayScale = 0;
            } else if (m_requestedDisplayMode.size() == 4
                       && r.value(QStringLiteral("width")).toInt() == m_requestedDisplayMode[1].toInt()
                       && r.value(QStringLiteral("height")).toInt() == m_requestedDisplayMode[2].toInt()
                       && (m_requestedDisplayMode[3].toInt() == 0
                           || r.value(QStringLiteral("refresh")).toInt() == m_requestedDisplayMode[3].toInt())) {
                if (!m_displayProfileKey.isEmpty())
                    m_settings->setValue(m_displayProfileKey + QStringLiteral("/mode"), m_requestedDisplayMode);
                const int output = m_requestedDisplayMode.first().toInt();
                m_requestedDisplayMode.clear();
                const int scale = m_restoreDisplayScale;
                m_restoreDisplayScale = 0;
                if (scale >= 100 && scale <= 500) {
                    // Exclusive virtual displays are re-enumerated as output zero.
                    const auto active = QJsonDocument::fromJson(m_displayModesJson.toUtf8()).array();
                    setDisplayScale(active.size() == 1 ? active.first().toObject().value(QStringLiteral("index")).toInt() : output, scale);
                }
            }
        }
        if (error != m_displayModeError) {
            m_displayModeError = error;
            if (!error.isEmpty())
                qWarning("display mode rejected: %s", qPrintable(error));
            emit displayModesChanged();
        }
    }

    // 共享内存帧通道：控制端首帧或分辨率变化时发一次 {name,width,height,slotBytes,slots}；名字变了说明重建了映射，必须重新打开。
    const QJsonObject shm = obj.value(QStringLiteral("shm")).toObject();
    if (!shm.isEmpty()) {
        const QString name = shm.value(QStringLiteral("name")).toString();
        if (!name.isEmpty() && (!m_shm || name != m_shmName))
            openShm(name);
    }

    // GPU 零拷贝：解码器在 GPU 内把 NV12 转好并导出 NT 句柄后，每帧带 {pid,handle,width,height,format,seq}（crates/hrafnspan-viewer/src/main.rs）；
    // 这里只做校验与排序，真正 DuplicateHandle/OpenSharedResource1 发生在渲染线程。
    const QJsonObject gpu = obj.value(QStringLiteral("gpu")).toObject();
    if (!gpu.isEmpty())
        handleGpuStatus(gpu);

    // 上传进度是可选的：没有 upload 对象就表示当前没在发文件。
    const QJsonObject upload = obj.value(QStringLiteral("upload")).toObject();
    const bool active = !upload.isEmpty() && upload.value(QStringLiteral("total")).toDouble() > 0;
    const QString name = upload.value(QStringLiteral("name")).toString();
    const int percent = upload.value(QStringLiteral("percent")).toInt();
    const qint64 sent = qint64(upload.value(QStringLiteral("sent")).toDouble());
    const qint64 total = qint64(upload.value(QStringLiteral("total")).toDouble());
    if (active != m_uploadActive || name != m_uploadName || percent != m_uploadPercent
        || sent != m_uploadSent || total != m_uploadTotal) {
        m_uploadActive = active;
        m_uploadName = active ? name : QString();
        m_uploadPercent = active ? percent : 0;
        m_uploadSent = active ? sent : 0;
        m_uploadTotal = active ? total : 0;
        emit uploadChanged();
    }
}

QString ViewerBridge::uploadDetail() const
{
    if (!m_uploadActive)
        return QString();
    // 用 MiB 而不是 MB：1024 换算和资源管理器看到的口径一致。
    return QStringLiteral("%1 / %2 MiB")
        .arg(double(m_uploadSent) / (1024.0 * 1024.0), 0, 'f', 1)
        .arg(double(m_uploadTotal) / (1024.0 * 1024.0), 0, 'f', 1);
}

bool ViewerBridge::openShm(const QString &name)
{
    if (!m_shm)
        return false;
    m_shmName.clear();
    if (!m_shm->open(name)) {
        qWarning("共享内存帧通道打开失败：%s（退回管道）", qPrintable(name));
        m_shmTimer->stop();
        return false;
    }
    m_shmName = name;
    m_shmActive = true;
    emit zeroCopyChanged();
    m_shmTimer->start();
    qInfo("shm frame channel: %s (zero-copy=%d)", qPrintable(name), int(m_zeroCopy && m_videoItem));
    return true;
}

void ViewerBridge::closeShm()
{
    if (m_shmTimer)
        m_shmTimer->stop();
    if (m_shm) {
        if (m_shm->valid())
            qInfo("shm frames: %llu", static_cast<unsigned long long>(m_shm->frames()));
        if (m_videoItem) {
            // 先让渲染线程停手（它会等在途上传结束），再解除映射：顺序反了就是在已 unmap 的地址上读像素。
            m_videoItem->detachFrame();
            // 只在通道确实开着时打一次汇总；重复的 closeShm 不该再报一遍同样的数字。
            if (m_shmActive) {
                qInfo("shm zero-copy: uploaded=%llu dropped=%llu avg=%llu us",
                      static_cast<unsigned long long>(m_videoItem->uploaded()),
                      static_cast<unsigned long long>(m_videoItem->dropped()),
                      static_cast<unsigned long long>(m_videoItem->uploadAvgUs()));
            }
            // GPU 链路的收尾汇总：整场只出现一次，出问题时这是唯一能事后回看的数字。
            if (m_gpuZeroCopy || m_videoItem->gpuActive()
                || m_videoItem->gpuPresented() > 0) {
                qInfo("gpu zero-copy: state=%s presented=%llu skipped=%llu accepted=%llu dropped=%llu",
                      qPrintable(m_videoItem->gpuStatus()),
                      static_cast<unsigned long long>(m_videoItem->gpuPresented()),
                      static_cast<unsigned long long>(m_videoItem->gpuSkipped()),
                      static_cast<unsigned long long>(m_gpuAccepted),
                      static_cast<unsigned long long>(m_gpuDropped));
            }
            m_videoItem->clearGpuFrame();
        }
        m_shm->close();
    }
    if (m_shmActive) {
        m_shmActive = false;
        emit zeroCopyChanged();
    }
    m_shmName.clear();
}

// 窗口最小化/隐藏时没人看画面：继续读只会白烧 CPU（4K 每帧 33 MB 的读取与上传）。
bool ViewerBridge::windowsIdle()
{
    const QList<QWindow *> windows = QGuiApplication::topLevelWindows();
    if (windows.isEmpty())
        return false;
    for (QWindow *window : windows) {
        if (window->isVisible() && window->visibility() != QWindow::Minimized)
            return false;
    }
    return true;
}

void ViewerBridge::pollShm()
{
    if (!m_shm || !m_shm->valid() || !m_provider)
        return;
    if (windowsIdle())
        return;

    // 直传路径：只取槽地址，像素由渲染线程在 updatePaintNode 里读完直接上传纹理；没有渲染项时退回拷贝路径。
    if (m_zeroCopy && m_videoItem) {
        const uchar *pixels = nullptr;
        int width = 0;
        int height = 0;
        int stride = 0;
        if (!m_shm->pollView(&pixels, &width, &height, &stride))
            return;
        m_videoItem->submitFrame(m_shm->header(), pixels, width, height, stride);
        updateFrameSize(width, height);
        // 缩略图搭便车：直传路径平时一个像素都不拷，只有「该抓」的那一帧才整帧拷一次；peek 不推进序号，渲染项照常拿到这一帧。
        if (thumbDue()) {
            QImage snapshot;
            if (m_shm->peek(&snapshot))
                maybeCaptureThumb(snapshot);
        }
        ++m_frameCount;
        // 每 120 帧记一次「上传到 GPU」的耗时（Qt 会把像素拷进纹理），与关闭直传时的 memcpy 数字对照，才知道省掉的是哪一段。
        if (m_frameCount % 120 == 0) {
            qInfo("shm zero-copy: last=%llu us avg=%llu us uploaded=%llu dropped=%llu",
                  static_cast<unsigned long long>(m_videoItem->uploadLastUs()),
                  static_cast<unsigned long long>(m_videoItem->uploadAvgUs()),
                  static_cast<unsigned long long>(m_videoItem->uploaded()),
                  static_cast<unsigned long long>(m_videoItem->dropped()));
            // GPU 数字单独一行：accepted/dropped 是状态行层面（seq 判据），presented/skipped 是渲染线程层面（真的换了纹理），两者对不上说明提交到渲染项之间丢了帧。
            if (m_gpuZeroCopy || m_videoItem->gpuActive()) {
                qInfo("gpu zero-copy: state=%s presented=%llu skipped=%llu accepted=%llu dropped=%llu",
                      qPrintable(m_videoItem->gpuStatus()),
                      static_cast<unsigned long long>(m_videoItem->gpuPresented()),
                      static_cast<unsigned long long>(m_videoItem->gpuSkipped()),
                      static_cast<unsigned long long>(m_gpuAccepted),
                      static_cast<unsigned long long>(m_gpuDropped));
            }
        }
        emit frameCountChanged();
        return;
    }

    QImage frame;
    if (!m_shm->poll(&frame))
        return;
    m_provider->setImage(frame);
    updateFrameSize(frame.width(), frame.height());
    // 拷贝路径上这一帧本来就在内存里，直接拿去缩放，不再额外读一次共享内存。
    maybeCaptureThumb(frame);
    ++m_frameCount;
    // 每 120 帧记一次拷贝耗时：这条通道的瓶颈是「共享内存 → QImage」那次整帧 memcpy（4K 下 33 MB/帧）。
    if (m_frameCount % 120 == 0) {
        qInfo("shm copy: last=%llu us avg=%llu us frames=%llu",
              static_cast<unsigned long long>(m_shm->copyLastUs()),
              static_cast<unsigned long long>(m_shm->copyAvgUs()),
              static_cast<unsigned long long>(m_shm->frames()));
    }
    emit frameCountChanged();
}

void ViewerBridge::attachVideoItem(QObject *item)
{
    m_videoItem = qobject_cast<FrameItem *>(item);
    if (!m_videoItem) {
        qWarning("video surface: attach failed (unexpected type)");
        return;
    }
    m_videoItem->setMapMutex(&m_shmMapMutex);
    // QML 引擎退出时渲染项可能先被销毁：不置空就是悬空指针，closeShm 会往已释放的对象上写。
    connect(m_videoItem, &QObject::destroyed, this, [this] { m_videoItem = nullptr; });
    // 渲染线程发现共享纹理走不通：记一行（含原因）并停止把 gpu 帧往后送，渲染项自己退回读共享内存槽——回退是整体的，不留半条链。
    connect(m_videoItem, &FrameItem::gpuFailed, this, [this](const QString &reason) {
        m_gpuActive = false;
        m_gpuQueued = 0;
        qWarning("gpu zero-copy 已关闭：%s（回退共享内存路径）", qPrintable(reason));
        emit statsChanged();
    });
    qInfo("video surface: attached zero-copy=%d gpu=%d", int(m_zeroCopy), int(m_gpuZeroCopy));
}

void ViewerBridge::setZeroCopy(bool on)
{
    if (on == m_zeroCopy)
        return;
    m_zeroCopy = on;
    if (!on && m_videoItem) {
        // 关掉直传时立刻放手：不留下任何指向共享内存的待处理帧。
        m_videoItem->detachFrame();
    }
    emit zeroCopyChanged();
    qInfo("zero-copy: %s", on ? "on" : "off");
}

void ViewerBridge::setGpuZeroCopy(bool on)
{
    if (on == m_gpuZeroCopy)
        return;
    m_gpuZeroCopy = on;
    // GPU 帧要靠 QML 渲染项（VideoSurface）呈现，所以必须同时打开直传；两条路并存，GPU 不可用时渲染项自动退回读共享内存槽。
    if (on && !m_zeroCopy)
        setZeroCopy(true);
    if (!on && m_videoItem)
        m_videoItem->clearGpuFrame();
    m_gpuQueued = 0;
    m_gpuActive = false;
    emit zeroCopyChanged();
    qInfo("gpu zero-copy: %s (解码器共享纹理 -> RHI，不再上传像素)", on ? "on" : "off");
    if (on) {
        qInfo("gpu zero-copy sync: %s",
              m_gpuDoubleGen ? "双代际确认仅用于无锁纹理（+1 帧延迟）；keyed-mutex 帧不延迟"
                             : "优先 keyed-mutex（采样前加锁）；无锁纹理退回 seq 门");
    }
}

void ViewerBridge::handleGpuStatus(const QJsonObject &gpu)
{
    if (!m_gpuZeroCopy) {
        // 控制端在发句柄但外壳没开开关：说一次就够，逐帧刷会把日志淹掉。
        if (!m_gpuIgnoredLogged) {
            m_gpuIgnoredLogged = true;
            qInfo("gpu zero-copy: 控制端在发共享纹理，但外壳没开 --gpu-zerocopy，按共享内存呈现");
        }
        return;
    }

    GpuFrameInfo info;
    info.pid = quint32(gpu.value(QStringLiteral("pid")).toDouble());
    // handle 是内核对象号，JSON 数字经 double 来回不丢位；不用 toInt——句柄是 64 位类型，将来换 64 位值也不会被截断。
    info.handle = quint64(gpu.value(QStringLiteral("handle")).toDouble());
    info.width = gpu.value(QStringLiteral("width")).toInt();
    info.height = gpu.value(QStringLiteral("height")).toInt();
    info.seq = quint64(gpu.value(QStringLiteral("seq")).toDouble());
    info.format = gpu.value(QStringLiteral("format")).toString();
    // 同步协议：sync="keyed-mutex" 时 key 是采样前要 Acquire 的值；老控制端降级时没有这两个字段（或 key=0），走 seq 门。
    info.sync = gpu.value(QStringLiteral("sync")).toString();
    info.syncKey = quint64(gpu.value(QStringLiteral("key")).toDouble());

    const bool formatOk = info.format.compare(QLatin1String("bgra8"), Qt::CaseInsensitive) == 0;
    if (!info.isValid() || !formatOk) {
        ++m_gpuDropped;
        if (m_gpuDropped <= 3) {
            qWarning("gpu zero-copy: gpu 对象不合法，跳过（format=%s pid=%u handle=0x%llx %dx%d seq=%llu）",
                     qPrintable(info.format), info.pid,
                     static_cast<unsigned long long>(info.handle), info.width, info.height,
                     static_cast<unsigned long long>(info.seq));
        }
        return;
    }

    // 同步守门员：生产者提交即返回，消费端至少保证 seq 严格递增——重复、乱序、旧帧一律跳过，继续用上一张纹理。
    if (info.seq <= m_gpuLastSeq) {
        // seq 相等是常态：控制端的周期状态行也会带一份 gpu 对象（同一帧的副本），静默丢掉即可；只有倒退（乱序/旧帧）才算问题，计数 + 告警。
        if (info.seq < m_gpuLastSeq) {
            ++m_gpuDropped;
            if (m_gpuDropped <= 3) {
                qWarning("gpu zero-copy: seq 倒退，跳过该帧（seq=%llu last=%llu）",
                         static_cast<unsigned long long>(info.seq),
                         static_cast<unsigned long long>(m_gpuLastSeq));
            }
        }
        return;
    }
    m_gpuLastSeq = info.seq;
    ++m_gpuAccepted;

    // 同步方式变了才打一行：验收要看的是有没有加锁，不是每帧的噪音。
    const QString mode = info.keyedSync() ? QStringLiteral("keyed-mutex")
                                          : QStringLiteral("seq");
    if (mode != m_gpuSyncMode) {
        m_gpuSyncMode = mode;
        if (info.keyedSync()) {
            qInfo("gpu zero-copy sync: keyed-mutex（采样前 AcquireSync(%llu)，afterRendering 归还）",
                  static_cast<unsigned long long>(info.syncKey));
        } else {
            qWarning("gpu zero-copy sync: 无 keyed mutex，降级为 seq 门（生产端未加锁）");
        }
    }

    if (!m_videoItem) {
        if (m_gpuAccepted == 1) {
            qWarning("gpu zero-copy: 没有渲染项（QML 未挂 VideoSurface），回退共享内存呈现");
        }
        return;
    }

    if (m_gpuDoubleGen && !info.keyedSync()) {
        // 只留一帧：新帧到了才放行上一帧，说明上一帧那块槽已写完；keyed-mutex 帧不需要这一步，锁本身就是保证。
        m_gpuQueue[0] = m_gpuQueue[1];
        m_gpuQueue[1] = info;
        if (m_gpuQueued < 2) {
            ++m_gpuQueued;
            return;
        }
        m_videoItem->submitGpuFrame(m_gpuQueue[0]);
        updateFrameSize(m_gpuQueue[0].width, m_gpuQueue[0].height);
    } else {
        m_videoItem->submitGpuFrame(info);
        updateFrameSize(info.width, info.height);
    }

    if (!m_gpuActive) {
        m_gpuActive = true;
        qInfo("gpu zero-copy: 已开始向渲染项提交共享纹理帧（seq=%llu handle=0x%llx %dx%d）",
              static_cast<unsigned long long>(info.seq),
              static_cast<unsigned long long>(info.handle), info.width, info.height);
        emit statsChanged();
    }
}

void ViewerBridge::updateFrameSize(int width, int height)
{
    if (width <= 0 || height <= 0) return;
    m_haveFrameSize = true;
    if (width == m_frameWidth && height == m_frameHeight) return;
    m_frameWidth = width;
    m_frameHeight = height;
    m_resolution = QStringLiteral("%1 × %2").arg(width).arg(height);
    emit statsChanged();
}

void ViewerBridge::handleFrame(const QByteArray &payload)
{
    if (payload.size() < 8 || !m_provider)
        return;
    const quint32 w = qFromBigEndian<quint32>(payload.constData());
    const quint32 h = qFromBigEndian<quint32>(payload.constData() + 4);
    const QByteArray pixels = payload.mid(8);
    if (quint32(pixels.size()) < w * h * 4)
        return;

    m_provider->setFrame(int(w), int(h), pixels);
    updateFrameSize(int(w), int(h));
    // 管道通道（未开共享内存时）也喂一张给缩略图：这里只建 QImage 视图、不拷像素，真拷贝发生在缩放那一步且只在该抓的时刻。
    if (thumbDue()) {
        const QImage view(reinterpret_cast<const uchar *>(pixels.constData()), int(w), int(h),
                          int(w) * 4, QImage::Format_ARGB32);
        if (!view.isNull())
            maybeCaptureThumb(view);
    }
    ++m_frameCount;
    emit frameCountChanged();
}

void ViewerBridge::onStderr()
{
    const QByteArray data = m_proc.readAllStandardError();
    if (data.isEmpty())
        return;
    m_stderrBuffer += data;
    const int end = m_stderrBuffer.lastIndexOf('\n');
    if (end < 0) {
        if (m_stderrBuffer.size() > (1 << 20)) m_stderrBuffer.clear();
        return;
    }
    const auto lines = QString::fromUtf8(m_stderrBuffer.left(end + 1)).split(QLatin1Char('\n'), Qt::SkipEmptyParts);
    m_stderrBuffer.remove(0, end + 1);
    for (const QString &line : lines) {
        qInfo().noquote() << "[viewer]" << line;
        // route_plan/route_attempt/route_failed 只出现在控制端日志里，IPC 状态行只有最终 route；悬停提示的料就靠这里攒。
        ingestRouteLogLine(line);
        // 连接码被判无效（过期/校验失败/不完整）：同一串码重试多少次结果都一样，控制端的退避重连会一直转，界面永远停在「正在连接」。
        // 立刻收掉进程，把原因交给界面——用户需要的是换一个码。
        if (line.contains(QStringLiteral("linkcode_rejected")) && !m_rejectedReasonShown) {
            m_rejectedReasonShown = true;
            QString reason;
            const int at = line.indexOf(QStringLiteral("error="));
            if (at >= 0)
                reason = line.mid(at + 6).trimmed();
            qWarning("linkcode rejected: %s", qPrintable(reason));
            m_proc.kill();
            fail(reason.isEmpty() ? tr("连接码不可用，请让对方重新生成一个") : reason);
        }
    }
}

void ViewerBridge::onFinished(int exitCode, QProcess::ExitStatus status)
{
    Q_UNUSED(status);
    m_pendingInputs.clear();
    m_inputFlushScheduled = false;
    onReadyRead();
    onStderr();
    // 正常路径下 viewer 会先发 disconnected 再退出，这里只补齐偶尔漏掉的收尾。
    closeShm();
    if (m_state != QStringLiteral("disconnected"))
        setState(QStringLiteral("disconnected"));
    // 连接码被拒时是我们主动 kill 的，退出码没有信息量：真正的原因已经显示过。
    if (exitCode != 0 && !m_rejectedReasonShown && !m_sessionSuspended) {
        // 已有具体原因时不要再覆盖：退出码是结果，那句话才是用户能据以动手的原因；盖掉之后界面只剩「退出码 1」，下一步建议也随之丢掉。
        if (!m_lastError.isEmpty()) {
            qInfo("viewer exit: code=%d after-reason=shown", exitCode);
        } else {
            fail(tr("控制端退出，退出码 %1（详见日志）").arg(exitCode));
        }
    }
    emit runningChanged();
}

void ViewerBridge::loadSettings()
{
    m_lastAddress = m_settings->value(QStringLiteral("session/address"), m_lastAddress)
                        .toString()
                        .trimmed();
    if (m_lastAddress.isEmpty())
        m_lastAddress = QStringLiteral("127.0.0.1:9500");

    m_lastCodec = m_settings->value(QStringLiteral("session/codec"), m_lastCodec).toString().trimmed().toLower();
    if (m_lastCodec == QStringLiteral("h265")) m_lastCodec = QStringLiteral("hevc");
    if (m_lastCodec != QStringLiteral("raw") && m_lastCodec != QStringLiteral("hevc"))
        m_lastCodec = QStringLiteral("h264");

    m_lastMaxKbps = m_settings->value(QStringLiteral("session/maxKbps"), m_lastMaxKbps).toInt();
    m_lastFps = qBound(1, m_settings->value(QStringLiteral("session/fps"), 60).toInt(), 120);
    if (m_lastMaxKbps <= 0)
        m_lastMaxKbps = 8000;

    m_lastOutput = m_settings->value(QStringLiteral("session/output"), 0).toInt();
    if (m_lastOutput < 0)
        m_lastOutput = 0;

    m_volume = m_settings->value(QStringLiteral("session/volume"), 100).toInt();
    if (m_volume < 0 || m_volume > 100)
        m_volume = 100;

    // 设备名单独存（"地址\t名字"）：老配置没有这一项时列表仍只显示地址。
    m_names.clear();
    const QStringList storedNames = m_settings->value(QStringLiteral("devices/names")).toStringList();
    for (const QString &pair : storedNames) {
        const int tab = pair.indexOf(QLatin1Char('\t'));
        if (tab <= 0 || tab + 1 >= pair.size())
            continue;
        m_names.insert(pair.left(tab).trimmed(), pair.mid(tab + 1).trimmed());
    }

    // 对端自报的设备名（"地址\t名字"，键 devices/peerNames）：没有它，重启后卡片要等下次连上才长出名字。
    m_peerNames.clear();
    const QStringList peerNames = m_settings->value(QStringLiteral("devices/peerNames")).toStringList();
    for (const QString &pair : peerNames) {
        const int tab = pair.indexOf(QLatin1Char('\t'));
        if (tab <= 0 || tab + 1 >= pair.size())
            continue;
        m_peerNames.insert(pair.left(tab).trimmed(), pair.mid(tab + 1).trimmed());
    }

    // 最近连接（"地址\tUnix秒"）：首页「最近连接」按它排，时间戳缺失就丢掉这一条。
    m_recent.clear();
    const QStringList storedRecent = m_settings->value(QStringLiteral("recent/list")).toStringList();
    for (const QString &line : storedRecent) {
        const int tab = line.indexOf(QLatin1Char('\t'));
        if (tab <= 0)
            continue;
        const QString addr = line.left(tab).trimmed();
        const qint64 when = line.mid(tab + 1).toLongLong();
        if (!addr.isEmpty() && when > 0)
            m_recent.append({addr, when});
    }

    // 配置里可能有空串（手改过），读的时候统一清掉。
    const QStringList stored = m_settings->value(QStringLiteral("devices/list")).toStringList();
    m_devices.clear();
    for (const QString &item : stored) {
        const QString trimmed = item.trimmed();
        if (!trimmed.isEmpty() && !m_devices.contains(trimmed))
            m_devices.append(trimmed);
    }

    // 每台设备上次走的路由（"地址\troute"）与 devices/list 分开存：忘掉一台再加回来时不会牵连身份文件或最近连接时间。
    m_lastRoutes.clear();
    const QStringList storedRoutes = m_settings->value(QStringLiteral("devices/routes")).toStringList();
    for (const QString &line : storedRoutes) {
        const int tab = line.indexOf(QLatin1Char('\t'));
        if (tab <= 0)
            continue;
        const QString addr = line.left(tab).trimmed();
        const QString route = line.mid(tab + 1).trimmed().toLower();
        if (!addr.isEmpty() && !route.isEmpty())
            m_lastRoutes.insert(addr, route);
    }

    // 两行 ASCII 摘要：脚本靠它们断言重启后模式还在、设备还在，不用解析界面。
    qInfo("devices: n=%d routes=%d", int(m_devices.size()), int(m_lastRoutes.size()));
}

// ---- 设备名与缩略图 ----

QString ViewerBridge::deviceDisplayName(const QString &address) const
{
    const QString trimmed = address.trimmed();
    if (trimmed.isEmpty())
        return {};
    // 用户亲自改的名字最权威：对端自称常是安装时的主机名（甚至 VM 默认名），不能被下一次握手悄悄盖回去。
    const QString renamed = m_names.value(trimmed);
    if (!renamed.isEmpty())
        return renamed;
    return m_peerNames.value(trimmed);
}

QString ViewerBridge::deviceHost(const QString &address) const
{
    const QString endpoint = address.trimmed();
    const auto hosts = m_settings->value(QStringLiteral("devices/peerHosts")).toMap();
    const QString actual = hosts.value(endpoint).toString();
    if (!actual.isEmpty()) return actual;
    if (endpoint.startsWith(QStringLiteral("account:"))) return {};
    const qsizetype scheme = endpoint.indexOf(QStringLiteral("://"));
    QString host = scheme >= 0 ? endpoint.mid(scheme + 3) : endpoint;
    if (host.startsWith(QLatin1Char('[')))
        host = host.mid(1).section(QLatin1Char(']'), 0, 0);
    else if (host.count(QLatin1Char(':')) == 1)
        host = host.section(QLatin1Char(':'), 0, 0);
    return isSyntheticTunnelHost(host) ? QString() : host;
}

QString ViewerBridge::thumbsDir() const
{
    // HRAFNSPAN_THUMBS_DIR 可指到临时目录：否则每轮验收都会往真实用户的应用数据目录里留几张图（与 HRAFNSPAN_SETTINGS 同一套隔离思路）。
    const QString override = qEnvironmentVariable("HRAFNSPAN_THUMBS_DIR").trimmed();
    if (!override.isEmpty())
        return QDir::cleanPath(override);
    QString base = qEnvironmentVariable("LOCALAPPDATA").trimmed();
    if (base.isEmpty())
        base = QStandardPaths::writableLocation(QStandardPaths::AppLocalDataLocation);
    if (base.isEmpty())
        return {};
    // 与控制端的身份目录、日志同级（%LOCALAPPDATA%\Hrafnspan）：排障时只看一个目录。
    return QDir::cleanPath(base + QStringLiteral("/Hrafnspan/thumbs"));
}

QString ViewerBridge::thumbKeyFor(const QString &address, const QString &fingerprint) const
{
    const QString trimmed = address.trimmed();
    // 指纹优先：同一台机器换过地址/端口在首页是按指纹合并成一张卡的，缩略图跟着指纹走才不会换条地址就换张图。
    // 调用方已知指纹时直接传进来：那一刻 m_trustedInfoList 还是上一份快照，重新去查会查不到，于是写两份文件名不同的图。
    QString key = fingerprint.trimmed();
    if (key.isEmpty())
        key = fingerprintOfAddress(m_trustedInfoList, trimmed);
    if (key.isEmpty())
        key = trimmed;
    // 文件名安全化：指纹/地址里的 ':' 与 '/' 在 Windows 文件名里非法，统一折成 '-'，连续分隔符合并，首尾去掉。
    QString safe;
    safe.reserve(key.size());
    for (const QChar ch : key) {
        if (ch.isLetterOrNumber()) {
            safe.append(ch);
        } else if (!safe.isEmpty() && !safe.endsWith(QLatin1Char('-'))) {
            safe.append(QLatin1Char('-'));
        }
    }
    while (safe.endsWith(QLatin1Char('-')))
        safe.chop(1);
    // 兜底：地址全是标点时也不写出 ".png"（在 Windows 上那还是个隐藏文件）。
    return safe.isEmpty() ? QStringLiteral("device") : safe;
}

QString ViewerBridge::thumbPathForKey(const QString &key) const
{
    if (key.isEmpty())
        return {};
    const QString dir = thumbsDir();
    if (dir.isEmpty())
        return {};
    const QString path = dir + QLatin1Char('/') + key + QStringLiteral(".png");
    // 只报「文件确实在」的路径：QML 拿到路径就直接渲染，给早了只会闪一次加载失败。
    return QFileInfo::exists(path) ? path : QString();
}

QString ViewerBridge::deviceThumbPath(const QString &address) const
{
    if (address.trimmed().isEmpty())
        return {};
    return thumbPathForKey(thumbKeyFor(address));
}

void ViewerBridge::setPeerDeviceName(const QString &name)
{
    const QString addr = m_activeAddress.trimmed();
    const QString trimmed = name.trimmed();
    // 两个前提：有活动会话（名字属于「这一台」），名字非空（空串是「对端没报」）。
    if (addr.isEmpty() || trimmed.isEmpty())
        return;
    if (m_peerNames.value(addr) == trimmed)
        return;
    m_peerNames.insert(addr, trimmed);
    persistPeerNames();
    // 名字本身进日志：脚本要断言握手报来的名字真的进了设备模型，只打长度证明不了这件事。
    qInfo("peer device name: addr=%s name=%s", qPrintable(addr), qPrintable(trimmed));
    emit devicesChanged();
    // 已信任设备那一栏也要跟着变：清单里的名字可能是空的（控制端只记了地址），用刚拿到的名字补上。
    reloadTrust();
}

void ViewerBridge::persistPeerNames()
{
    // 与 devices/peerNames 一一对应（"地址\t名字"），写全量而不是只写设备表里的：连接码会话那台可能还没进「我的设备」
    // （地址是连上后从 trust 清单补的），只写设备表会把它第一次记住的名字丢掉。设备被忘掉时由 forgetDevice 显式清。
    QStringList lines;
    lines.reserve(m_peerNames.size());
    for (auto it = m_peerNames.constBegin(); it != m_peerNames.constEnd(); ++it) {
        if (!it.key().isEmpty() && !it.value().isEmpty())
            lines.append(it.key() + QLatin1Char('\t') + it.value());
    }
    m_settings->setValue(QStringLiteral("devices/peerNames"), lines);
    m_settings->sync();
}

bool ViewerBridge::thumbDue() const
{
    // 只有真的连着才有「最近画面」：connecting 阶段的帧不算，断开后也不再写盘。
    if (m_state != QStringLiteral("connected") || m_activeAddress.isEmpty())
        return false;
    // 上一张还在写：宁可少一张，也不要在后台排一队 PNG 编码（同一时刻只留一张）。
    if (m_thumbWatcher && m_thumbWatcher->isRunning())
        return false;
    const qint64 elapsed = m_thumbClock.isValid() ? m_thumbClock.elapsed() : kThumbIntervalMs;
    // 首张等 1.2 秒：刚连上那几帧常常是黑场/预热帧，抓下来是一张全黑图，比没有图更让人怀疑没连上。
    return elapsed >= (m_thumbArmed ? kThumbIntervalMs : kThumbFirstDelayMs);
}

void ViewerBridge::maybeCaptureThumb(const QImage &frame)
{
    if (frame.isNull() || !thumbDue())
        return;

    const QString dir = thumbsDir();
    if (dir.isEmpty())
        return;
    const QString path = dir + QLatin1Char('/') + thumbKeyFor(m_activeAddress) + QStringLiteral(".png");
    // 文件名键在「现在」这一帧定下：抓完再算一次可能已经换了地址（重连/换显示端），图会挂到另一张卡片上。

    // 缩放留在主线程：共享内存槽随时会被生产者改写，把裸像素交给后台线程等于把「读到半帧」搬进更难复现的地方；4K → 320x180 的代价远小于一次 PNG 编码。
    const QImage thumb = frame.scaled(kThumbWidth, kThumbHeight, Qt::KeepAspectRatio,
                                      Qt::SmoothTransformation)
                             .convertToFormat(QImage::Format_ARGB32);
    if (thumb.isNull())
        return;

    m_thumbArmed = true;
    m_thumbClock.restart();
    if (!m_thumbWatcher)
        return;
    // 编码 + 落盘在后台线程：PNG 压缩 320x180 约 1~3 ms，但磁盘写可能卡在杀毒/网络盘上几十毫秒，放 GUI 线程就是一次可见掉帧。
    m_thumbWatcher->setFuture(QtConcurrent::run([thumb, dir, path]() {
        if (!QDir().mkpath(dir))
            return QString();
        return thumb.save(path, "PNG") ? path : QString();
    }));
}

void ViewerBridge::onThumbSaved()
{
    const QString path = m_thumbWatcher ? m_thumbWatcher->result() : QString();
    // 失败静默：缩略图是锦上添花，写不进去不该让设备列表变成一串错误提示。
    if (path.isEmpty())
        return;
    // 只打文件名：完整路径带用户名，日志会被贴来贴去。
    qInfo("thumb saved: %s", qPrintable(QFileInfo(path).fileName()));
    // 设备卡数据源是整串「地址\t名字\t…\t缩略图」，文件真落盘之后才发信号。
    emit devicesChanged();
    // 「已信任设备」是另一份清单（trustedInfoList），也要带上新图。
    emit trustChanged();
}

QString ViewerBridge::deviceList() const
{
    QStringList lines;
    lines.reserve(m_devices.size());
    for (const QString &addr : m_devices) {
        const QString name = deviceDisplayName(addr);
        lines.append(name.isEmpty() ? addr : QStringLiteral("%1  %2").arg(name, addr));
    }
    return lines.join(QLatin1Char('\n'));
}

QString ViewerBridge::deviceAddress(int index) const
{
    if (index < 0 || index >= m_devices.size())
        return QString();
    return m_devices.at(index);
}

// 首页三栏的数据：每行一条、制表符分隔，QML 侧只做 split，不碰容器类型。
QString ViewerBridge::deviceInfoList() const
{
    QStringList lines;
    lines.reserve(m_devices.size());
    for (const QString &addr : m_devices) {
        // 在线 = 最近一次扫描看到过，或就是当前会话这台；一次都没扫描过时给 -1（未探测），把全部设备标成「离线」是错的。
        const bool online = m_lastSeen.contains(addr) || addr == m_activeAddress;
        const QString flag = m_lastSeen.isEmpty()
                                 ? QStringLiteral("-1")
                                 : (online ? QStringLiteral("1") : QStringLiteral("0"));
        // 第 4 列是最近一次连接的 Unix 秒（卡片显示「上次连接多久前」），第 5 列是上次成功走的路由中文短语（空串表示还没连成功过）。
        qint64 seen = 0;
        for (const auto &item : m_recent) {
            if (item.first == addr) {
                seen = item.second;
                break;
            }
        }
        // 名字按 deviceDisplayName 的优先级；第 6 列是缩略图路径，空串表示还没抓到过，卡片自己显示占位。
        lines.append(addr + QLatin1Char('\t') + deviceDisplayName(addr) + QLatin1Char('\t') + flag
                     + QLatin1Char('\t') + QString::number(seen) + QLatin1Char('\t')
                     + routeLabelOf(m_lastRoutes.value(addr)) + QLatin1Char('\t')
                     + deviceThumbPath(addr));
    }
    return lines.join(QLatin1Char('\n'));
}

QString ViewerBridge::discoveredInfoList() const
{
    QStringList lines;
    lines.reserve(m_discovered.size());
    for (const auto &item : m_discovered)
        lines.append(item.first + QLatin1Char('\t') + item.second);
    return lines.join(QLatin1Char('\n'));
}

QString ViewerBridge::recentInfoList() const
{
    QStringList lines;
    lines.reserve(m_recent.size());
    for (const auto &item : m_recent)
        // 与 deviceInfoList 同一套列约定，只是少了「在线」这一列（最近连接不探测在线状态）。
        lines.append(item.first + QLatin1Char('\t') + deviceDisplayName(item.first) + QLatin1Char('\t')
                     + QString::number(item.second) + QLatin1Char('\t')
                     + routeLabelOf(m_lastRoutes.value(item.first)) + QLatin1Char('\t')
                     + deviceThumbPath(item.first));
    return lines.join(QLatin1Char('\n'));
}

void ViewerBridge::rememberRecent(const QString &address)
{
    const QString trimmed = address.trimmed();
    if (trimmed.isEmpty())
        return;

    // 同一台只留最新的一条：重复连同一台不该把历史挤满。
    QList<QPair<QString, qint64>> next;
    next.append({trimmed, QDateTime::currentSecsSinceEpoch()});
    for (const auto &item : m_recent) {
        if (item.first != trimmed && next.size() < 8)
            next.append(item);
    }
    m_recent = next;

    QStringList lines;
    lines.reserve(m_recent.size());
    for (const auto &item : m_recent)
        lines.append(item.first + QLatin1Char('\t') + QString::number(item.second));
    m_settings->setValue(QStringLiteral("recent/list"), lines);
    m_settings->sync();
    emit devicesChanged();
}

void ViewerBridge::setAutoScan(bool on)
{
    if (m_autoScan == on)
        return;
    m_autoScan = on;
    if (on) {
        if (m_scanIntervalMs <= 0) {
            // 设成 0/off：开关状态照样记下来（界面不会自己跳回去），但既不定时也不立刻扫——脚本要证明「关掉后一次都不再自动扫」。
            qInfo("scan: 自动刷新已关闭（HRAFNSPAN_SCAN_INTERVAL_MS=0/off），不启动定时器");
            emit autoScanChanged();
            return;
        }
        m_scanTimer->start();
        scanDevices();
    } else {
        m_scanTimer->stop();
        m_scanPending = false;
    }
    emit autoScanChanged();
}

void ViewerBridge::saveSession(const QString &address, const QString &codec, int fps, int maxKbps)
{
    const QString trimmed = address.trimmed();
    if (!trimmed.isEmpty())
        m_lastAddress = trimmed;
    m_lastCodec = codec;
    m_lastFps = qBound(1, fps, 120);
    m_lastMaxKbps = maxKbps > 0 ? maxKbps : m_lastMaxKbps;

    m_settings->setValue(QStringLiteral("session/address"), m_lastAddress);
    m_settings->setValue(QStringLiteral("session/codec"), m_lastCodec);
    m_settings->setValue(QStringLiteral("session/fps"), fps);
    m_settings->setValue(QStringLiteral("session/maxKbps"), m_lastMaxKbps);
    if (!m_lastAddress.isEmpty()) {
        const QString key = QStringLiteral("quality/") + QString::fromLatin1(m_lastAddress.toUtf8().toHex());
        m_settings->setValue(key + QStringLiteral("/fps"), m_lastFps);
        m_settings->setValue(key + QStringLiteral("/kbps"), m_lastMaxKbps);
    }
    m_settings->sync();
    emit settingsChanged();

    rememberDevice(m_lastAddress);
}

void ViewerBridge::rememberDevice(const QString &address, const QString &name)
{
    const QString trimmed = address.trimmed();
    if (trimmed.isEmpty())
        return;

    // 最近用过的排最前：列表是有序的历史，不是集合。
    QStringList next = m_devices;
    next.removeAll(trimmed);
    next.prepend(trimmed);
    constexpr int kMaxDevices = 8;
    while (next.size() > kMaxDevices)
        next.removeLast();
    if (next == m_devices)
        return;

    m_devices = next;
    m_settings->setValue(QStringLiteral("devices/list"), m_devices);
    if (!name.isEmpty()) {
        m_names.insert(trimmed, name);
        // 名字跟地址一起落盘：下次启动即便不扫描也能看出这是哪台机器。
        QStringList pairs;
        for (const QString &addr : m_devices) {
            const QString n = m_names.value(addr);
            if (!n.isEmpty())
                pairs.append(addr + QLatin1Char('\t') + n);
        }
        m_settings->setValue(QStringLiteral("devices/names"), pairs);
    }
    m_settings->sync();
    emit devicesChanged();
}

void ViewerBridge::forgetDevice(const QString &address)
{
    const QString trimmed = address.trimmed();
    if (trimmed.isEmpty()) return;
    // Forget the local peer pin while preserving the controller identity.
    {
        QFile input(trustStorePath());
        if (input.exists()) {
            if (!input.open(QIODevice::ReadOnly)) {
                m_displayModeError = tr("本机配对记录无法读取，请重试");
                emit displayModesChanged();
                return;
            }
            auto document = QJsonDocument::fromJson(input.readAll());
            input.close();
            if (!document.isObject()) return;
            QJsonObject root = document.object();
            QJsonArray kept;
            for (const auto &value : root.value(QStringLiteral("devices")).toArray())
                if (value.toObject().value(QStringLiteral("last_addr")).toString() != trimmed) kept.append(value);
            root.insert(QStringLiteral("devices"), kept);
            QSaveFile output(trustStorePath());
            if (!output.open(QIODevice::WriteOnly) || output.write(QJsonDocument(root).toJson()) < 0 || !output.commit()) {
                m_displayModeError = tr("本机配对记录清理失败");
                emit displayModesChanged();
                return;
            }
        }
        auto pending = m_settings->value(QStringLiteral("pairing/pendingRevocations")).toStringList();
        pending.removeAll(trimmed);
        m_settings->setValue(QStringLiteral("pairing/pendingRevocations"), pending);
        reloadTrust();
    }
    m_devices.removeAll(trimmed);
    auto hosts = m_settings->value(QStringLiteral("devices/peerHosts")).toMap();
    if (hosts.remove(trimmed)) m_settings->setValue(QStringLiteral("devices/peerHosts"), hosts);
    auto sessions = m_settings->value(QStringLiteral("session/peers")).toMap();
    if (sessions.remove(trimmed)) m_settings->setValue(QStringLiteral("session/peers"), sessions);
    m_names.remove(trimmed);
    auto peers = m_settings->value(QStringLiteral("presence/peers")).toMap();
    if (peers.remove(trimmed))
        m_settings->setValue(QStringLiteral("presence/peers"), peers);
    // 握手名字跟着一起丢：设备被忘掉后再加回来应该重新从对端学，而不是翻出一个它可能早就不用的名字。
    if (m_peerNames.remove(trimmed))
        persistPeerNames();
    m_settings->setValue(QStringLiteral("devices/list"), m_devices);
    // 用户明确「忘掉这台」时，上次路线也一起丢：留着只会在重新添加时误导。
    if (m_lastRoutes.remove(trimmed))
        persistRoutes();
    m_settings->sync();
    emit devicesChanged();
}

// 改名只动名字：地址是连接的定位符，改名不改路由，也不把设备挪到列表最前。
bool ViewerBridge::renameDevice(const QString &address, const QString &name)
{
    const QString trimmed = address.trimmed();
    // 只改已经在「我的设备」里的条目：表里没有就返回 false，由 QML 提示先加入设备。
    if (trimmed.isEmpty() || !m_devices.contains(trimmed))
        return false;

    const QString next = name.trimmed();
    // 名字没变也返回成功：界面上点「保存」要有反馈，否则用户以为没生效又点一次。
    if (m_names.value(trimmed) == next)
        return true;

    if (next.isEmpty())
        m_names.remove(trimmed);
    else
        m_names.insert(trimmed, next);

    // 只写「有名字的那几条」：空名等价于没名字，落盘成空串会在下次启动时变成一条无主记录。
    QStringList pairs;
    pairs.reserve(m_devices.size());
    for (const QString &addr : m_devices) {
        const QString n = m_names.value(addr);
        if (!n.isEmpty())
            pairs.append(addr + QLatin1Char('\t') + n);
    }
    m_settings->setValue(QStringLiteral("devices/names"), pairs);
    m_settings->sync();
    qInfo("device renamed: %s name=%s", qPrintable(trimmed), qPrintable(next));
    emit devicesChanged();
    return true;
}

// 清空「我的设备」：列表、名字、上次路线一起删。不碰信任清单（devices.json）——那是免码登录的凭据，
// 删掉等于把配对也作废，不属于「清一下列表」。
int ViewerBridge::forgetAllDevices()
{
    const int count = int(m_devices.size());
    if (count == 0)
        return 0;

    m_devices.clear();
    m_names.clear();
    // 路线记忆跟着设备走：列表都空了还留着路线，重新加回同一台时会显示一条旧路线。
    m_lastRoutes.clear();
    // 握手名字同样只属于这些设备：清空后卡片回到只显示地址。
    m_peerNames.clear();
    m_settings->remove(QStringLiteral("devices/list"));
    m_settings->remove(QStringLiteral("devices/names"));
    m_settings->remove(QStringLiteral("devices/peerNames"));
    m_settings->remove(QStringLiteral("presence/peers"));
    persistRoutes();
    m_settings->sync();
    qInfo("devices cleared: n=%d", count);
    emit devicesChanged();
    return count;
}

bool ViewerBridge::addDevice(const QString &address, const QString &name)
{
    const QString trimmed = address.trimmed();
    if (trimmed.isEmpty())
        return false;

    const bool isNew = !m_devices.contains(trimmed);
    // 复用连接成功时那条记账路径（排最前、最多 8 条、名字与地址一起落盘），不另写一份以免两处规则跑偏。
    rememberDevice(trimmed, name.trimmed());
    qInfo("device added: %s name=%s new=%d", qPrintable(trimmed), qPrintable(name.trimmed()),
          int(isNew));
    return isNew;
}

void ViewerBridge::setScanning(bool value)
{
    if (m_scanning == value)
        return;
    m_scanning = value;
    emit scanningChanged();
}

// 扫描是「一次性动作 + 合并结果」而不是持续订阅：广播信标每 2 秒一次，但 UI 按一下就该有明确终态，扫满超时就退。
QString ViewerBridge::probeStun(const QString &server, QString *error)
{
    const auto fail = [error](const QString &why) {
        if (error)
            *error = why;
        return QString();
    };

    const QString target = server.trimmed();
    if (target.isEmpty())
        return fail(tr("要先填写 STUN 服务器地址"));
    if (m_viewerPath.isEmpty() || !QFileInfo::exists(m_viewerPath))
        return fail(viewerMissingMessage());

    // 用独立的 QProcess，不碰 m_proc：探测可能在会话进行中点到，抢主进程句柄等于把正在跑的会话搞断。
    QProcess probe;
    probe.setProcessChannelMode(QProcess::SeparateChannels);
    probe.setProgram(m_viewerPath);
    // 与探测入口同一条规矩：开关打开时探测也必须从物理网卡出去。
    QStringList probeArgs{QStringLiteral("--probe-stun"), target};
    if (m_settings && m_settings->value(QStringLiteral("relay/physical_only"), false).toBool())
        probeArgs << QStringLiteral("--physical-only");
    probe.setArguments(probeArgs);
    probe.start();
    if (!probe.waitForStarted(1500))
        return fail(tr("探测程序启动失败：%1").arg(m_viewerPath));
    if (!probe.waitForFinished(5000)) {
        // 超时必须收尸：留一个还在跑的进程，下次点探测会再起一个，端口越占越多。
        probe.kill();
        probe.waitForFinished(500);
        qWarning("probe-stun: timeout");
        return fail(tr("探测超时（5 秒没有回应），检查 STUN 服务器地址与 UDP 端口"));
    }

    const QString out = QString::fromUtf8(probe.readAllStandardOutput());
    const QString err = QString::fromUtf8(probe.readAllStandardError());
    const QString combined = out + QLatin1Char('\n') + err;

    // 老控制端不认识这个开关：clap 措辞 "unexpected argument" 或 "unknown argument" 都算版本不支持，不能报成「服务器没回应」——那会让用户一直换 STUN 服务器。
    if (combined.contains(QStringLiteral("unknown argument"), Qt::CaseInsensitive)
        || combined.contains(QStringLiteral("unexpected argument"), Qt::CaseInsensitive)) {
        qWarning("probe-stun: viewer does not support --probe-stun");
        return fail(tr("当前控制端版本不支持探测"));
    }
    // 形状不对的输出一律当没探到：半截字符串标到界面上只会让人以为探测成功了。
    const auto isHostPort = [](const QString &text) {
        const int colon = text.lastIndexOf(QLatin1Char(':'));
        if (colon <= 0 || colon == text.size() - 1)
            return false;
        bool ok = false;
        const int port = text.mid(colon + 1).toInt(&ok);
        return ok && port >= 1 && port <= 65535;
    };
    // 解析顺序与输出习惯一致：先找 mapped=ip:port，再兼容 JSON 的 "mapped":"ip:port"。
    QString mapped;
    for (const QString &rawLine : out.split(QLatin1Char('\n'))) {
        const QString line = rawLine.trimmed();
        const int key = line.indexOf(QStringLiteral("mapped"));
        if (key < 0)
            continue;
        QString rest = line.mid(key + 6);
        int start = 0;
        while (start < rest.size()
               && (rest.at(start) == QLatin1Char('=') || rest.at(start) == QLatin1Char(':')
                   || rest.at(start) == QLatin1Char('"') || rest.at(start).isSpace()))
            ++start;
        rest = rest.mid(start);
        int end = 0;
        while (end < rest.size() && !rest.at(end).isSpace() && rest.at(end) != QLatin1Char('"')
               && rest.at(end) != QLatin1Char(',') && rest.at(end) != QLatin1Char('}')
               && rest.at(end) != QLatin1Char(';'))
            ++end;
        const QString candidate = rest.left(end);
        if (isHostPort(candidate)) {
            mapped = candidate;
            break;
        }
    }
    if (mapped.isEmpty()) {
        // 控制端自己的诊断在 stderr：只打首行（tracing 一行就够判断，整段会把日志撑满）。
        const QString firstError = err.trimmed().section(QLatin1Char('\n'), 0, 0);
        qWarning("probe-stun: no mapped address (exit=%d%s%s)", int(probe.exitCode()),
                 firstError.isEmpty() ? "" : " ", firstError.isEmpty() ? "" : qPrintable(firstError));
        return fail(tr("探测失败：控制端没有返回出口地址（检查 STUN 服务器是否可达）"));
    }

    // 成功也留一行 ASCII：自动化要断言 --probe-stun 这条链真的跑通了，地址本身不打。
    qInfo("probe-stun: ok=1 len=%d", int(mapped.size()));
    return mapped;
}

void ViewerBridge::scanDevices()
{
    if (m_scanning)
        return;
    if (m_scan.state() != QProcess::NotRunning) {
        m_scan.kill();
        m_scan.waitForFinished(1000);
    }
    const QFileInfo viewerInfo(m_viewerPath);
    if (m_viewerPath.isEmpty() || !viewerInfo.exists()) {
        fail(viewerMissingMessage());
        return;
    }
    qInfo("scan: launching %s", qPrintable(m_viewerPath));

    m_scanBuffer.clear();
    setScanning(true);
    m_scanClock.start();
    // --discover-mdns：企业 AP 与手机热点常把广播连同客户端互访一起掐掉，那种网里 mDNS 仍可能通；控制端内部按地址去重，两条通道同时开不会出重复卡片。
    // 但它单独要多花约 3 秒（一轮 6.4 秒），高频轮询时收窄成「只广播 + 1 秒超时」（见 scanCadence），默认节奏仍走完整两条通道。
    QStringList scanArgs{QStringLiteral("--discover"), QStringLiteral("--discover-json"),
                         QStringLiteral("--discover-timeout"),
                         m_scanFast ? QStringLiteral("1") : QStringLiteral("3")};
    if (!m_scanFast)
        scanArgs.append(QStringLiteral("--discover-mdns"));
    m_scan.start(m_viewerPath, scanArgs);
    qInfo("scan: started=%d timeout=%s mdns=%d",
          m_scan.state() != QProcess::NotRunning ? 1 : 0,
          qPrintable(m_scanFast ? QStringLiteral("1") : QStringLiteral("3")),
          m_scanFast ? 0 : 1);
}

void ViewerBridge::onScanFinished(int exitCode, QProcess::ExitStatus status)
{
    Q_UNUSED(status)
    m_scanBuffer += m_scan.readAllStandardOutput();
    const QByteArray out = m_scanBuffer;
    m_scanBuffer.clear();
    setScanning(false);

    if (exitCode != 0) {
        fail(QStringLiteral("扫描失败（控制端退出码 %1）").arg(exitCode));
        return;
    }

    int found = 0;
    // 本轮扫描快照：首页「局域网发现」直接渲染它，在线状态也从这里推。
    m_discovered.clear();
    m_lastSeen.clear();
    const QList<QByteArray> lines = out.split('\n');
    for (const QByteArray &line : lines) {
        const QByteArray trimmed = line.trimmed();
        if (trimmed.isEmpty())
            continue;
        const QJsonObject obj = QJsonDocument::fromJson(trimmed).object();
        const QString addr = obj.value(QStringLiteral("addr")).toString().trimmed();
        if (addr.isEmpty())
            continue;
        // 两条发现通道（广播 + mDNS）可能报同一台设备：控制端已去重一次，这里按地址再滤一遍，去重逻辑只有一份迟早漂移。
        if (m_lastSeen.contains(addr))
            continue;
        ++found;
        const QString name = obj.value(QStringLiteral("name")).toString();
        m_discovered.append({addr, name});
        m_lastSeen.insert(addr);
        // 一行 ASCII：验证「某台只开 mDNS 的 agent 真的进了列表」，不必截图认卡片。
        qInfo("scan device: %s", qPrintable(addr));
        // 刻意不 rememberDevice：一次扫描常带出多张网卡、虚拟适配器、临时地址（一台机器能报 6 个），全收会把首页顶成一片同名卡片。
        // 想留下的由用户点「加入我的设备」（viewer.addDevice）后再落盘。
    }
    // 一轮扫描花多久必须能直接从日志读到：这正是「间隔看起来不生效」的根因（间隔 2 秒、一轮却要 6.4 秒）。
    const long long elapsedMs = m_scanClock.elapsed();
    qInfo("scan finished: %d devices in %lld ms", found, elapsedMs);
    // 间隔比一轮还短时实际节奏只能等于一轮耗时（扫描不能重叠）：喊一声，免得又被当成环境变量没生效。
    if (m_scanIntervalMs > 0 && elapsedMs > m_scanIntervalMs)
        qInfo("scan: 本轮 %lld ms 超过刷新间隔 %d ms，实际节奏 = 一轮耗时（想要更快只能减超时/关 mDNS）",
              elapsedMs, m_scanIntervalMs);
    // 扫到 0 台也要发一次：首页要把「还没扫过」和「扫过但没有」区分开。
    emit devicesChanged();
    emit scanFinished(found);

    // 定时器在扫描期间到期的那一拍在这里补上：从「扫完」重算会白等一个整间隔，而这一拍本来就该在扫描进行中发生。
    if (m_scanPending) {
        m_scanPending = false;
        if (m_autoScan && m_scanIntervalMs > 0)
            QTimer::singleShot(0, this, [this]() { scanDevices(); });
    }
}
