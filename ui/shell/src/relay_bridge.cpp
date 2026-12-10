#include "relay_bridge.h"

#include "viewer_bridge.h"

#include <QDateTime>
#include <QDebug>
#include <QHostAddress>
#include <QProcess>
#include <QRegularExpression>

#include <memory>

namespace {

// 与控制端桥读同一份设置文件：QSettings(INI, UserScope, "Hrafnspan"/"Shell")；设置落点是各桥实现细节，不搬进头文件。
std::unique_ptr<QSettings> makeSettings()
{
    const QString override = qEnvironmentVariable("HRAFNSPAN_SETTINGS").trimmed();
    if (!override.isEmpty())
        return std::make_unique<QSettings>(override, QSettings::IniFormat);
    return std::make_unique<QSettings>(QSettings::IniFormat, QSettings::UserScope,
                                       QStringLiteral("Hrafnspan"), QStringLiteral("Shell"));
}

// 打洞候选上限 6 条：再多超出控制端候选预算，设置页也会被地址撑开。
constexpr int kMaxPunchExtra = 6;

// 探测子进程放文件作用域：探测是「全应用至多一个」的资源，「检测中」以它为准，放成员会与真实状态不同步。


} // namespace

RelayBridge::RelayBridge(ViewerBridge *viewer, QObject *parent)
    : QObject(parent)
    , m_viewer(viewer)
    , m_settings(makeSettings())
{
    load();
}

void RelayBridge::load()
{
    m_relayAddr = m_settings->value(QStringLiteral("relay/addr")).toString().trimmed();
    m_relayRoom = m_settings->value(QStringLiteral("relay/room")).toString().trimmed();
    m_stunPrimary = m_settings->value(QStringLiteral("relay/stun")).toString().trimmed();
    m_stunAlt = m_settings->value(QStringLiteral("relay/stunAlt")).toString().trimmed();
    // 缺省 false：既有配置保持系统挑出口的行为，升级后不会突然把打洞限到某块网卡。
    m_physicalOnly = m_settings->value(QStringLiteral("relay/physical_only"), false).toBool();
    m_punchOnly = m_settings->value(QStringLiteral("punch/only"), false).toBool();
    // 默认 STUN 主 = B 站（国内延迟低）、备 = Cloudflare（主服务器抖动时兜底），只做地址发现不承载媒体。
    // 不用境外中继机器自带的 STUN（一次 100 ms 起，分类要连问两三次）；只在键不存在时写入，用户清空是明确要求不打洞。
    const QString kDefaultStun = QStringLiteral("stun.chat.bilibili.com:3478");
    const QString kDefaultStunAlt = QStringLiteral("stun.cloudflare.com:3478");
    if (!m_settings->contains(QStringLiteral("relay/stun"))) {
        m_stunPrimary = kDefaultStun;
        m_settings->setValue(QStringLiteral("relay/stun"), m_stunPrimary);
        m_settings->sync();
    }
    if (!m_settings->contains(QStringLiteral("relay/stunAlt"))) {
        m_stunAlt = kDefaultStunAlt;
        m_settings->setValue(QStringLiteral("relay/stunAlt"), m_stunAlt);
        m_settings->sync();
    }
    // 老默认值迁移：仅当主服务器仍是旧默认（stun.miwifi.com:3478）才整对迁移，用户手填过就一个字不动。
    if (m_stunPrimary == QStringLiteral("stun.miwifi.com:3478")) {
        m_stunPrimary = kDefaultStun;
        m_settings->setValue(QStringLiteral("relay/stun"), m_stunPrimary);
        if (m_stunAlt == QStringLiteral("stun.chat.bilibili.com:3478")) {
            m_stunAlt = kDefaultStunAlt;
            m_settings->setValue(QStringLiteral("relay/stunAlt"), m_stunAlt);
        }
        m_settings->sync();
        qInfo("stun defaults migrated: primary set=%d alt set=%d", 1,
              m_stunAlt.isEmpty() ? 0 : 1);
    }
    m_probeAddr = m_settings->value(QStringLiteral("punch/probeAddr")).toString().trimmed();
    m_probeAt = m_settings->value(QStringLiteral("punch/probeAt")).toLongLong();

    m_punchExtra = m_settings->value(QStringLiteral("punch/extra")).toStringList();
    // 加载时按同一套规则过一遍：丢空行、超 6 条截断、只收 IP（早先存 ip:port 会被控制端整条拒绝），并落盘对齐界面。
    int dropped = 0;
    QStringList cleaned;
    for (const QString &raw : m_punchExtra) {
        const QString trimmed = raw.trimmed();
        if (trimmed.isEmpty()) {
            ++dropped;
            continue;
        }
        QString normalized;
        QString why;
        if (normalizePunchAddr(trimmed, &normalized, &why))
            cleaned.append(normalized);
        else
            ++dropped;
    }
    while (cleaned.size() > kMaxPunchExtra)
        cleaned.removeLast();
    if (cleaned != m_punchExtra) {
        m_punchExtra = cleaned;
        persistExtra();
        qInfo("punch extra: cleaned dropped=%d kept=%d", dropped, int(m_punchExtra.size()));
    } else {
        m_punchExtra = cleaned;
    }
}

void RelayBridge::setString(QString &field, const QString &value, const QString &key, const char *label)
{
    const QString normalized = value.trimmed();
    if (normalized == field)
        return;
    field = normalized;
    m_settings->setValue(key, normalized);
    m_settings->sync();
    // 只打是否配置，不打值本身：房间名常常是设备 id，不必留在日志里。
    emit configurationChanged();
    qInfo("relay setting: %s set=%d", label, normalized.isEmpty() ? 0 : 1);
    emit changed();
}

void RelayBridge::setRelayAddr(const QString &value)
{
    setString(m_relayAddr, value, QStringLiteral("relay/addr"), "addr");
}

void RelayBridge::setRelayRoom(const QString &value)
{
    setString(m_relayRoom, value, QStringLiteral("relay/room"), "room");
}

void RelayBridge::setStunPrimary(const QString &value)
{
    setString(m_stunPrimary, value, QStringLiteral("relay/stun"), "stun");
}

void RelayBridge::setStunAlt(const QString &value)
{
    setString(m_stunAlt, value, QStringLiteral("relay/stunAlt"), "stun-alt");
}

void RelayBridge::setPhysicalOnly(bool value)
{
    if (value == m_physicalOnly)
        return;
    m_physicalOnly = value;
    m_settings->setValue(QStringLiteral("relay/physical_only"), value);
    m_settings->sync();
    // 只记开/关：排查「打洞为什么问不到出口」的第一条线索，且不含地址信息。
    emit configurationChanged();
    qInfo("relay setting: physical-only on=%d", value ? 1 : 0);
    emit changed();
}

void RelayBridge::setPunchOnly(bool value)
{
    if (value == m_punchOnly)
        return;
    m_punchOnly = value;
    m_settings->setValue(QStringLiteral("punch/only"), value);
    m_settings->sync();
    emit configurationChanged();
    emit changed();
}

void RelayBridge::setError(const QString &text)
{
    if (m_lastError == text)
        return;
    m_lastError = text;
    emit changed();
}

QString RelayBridge::normalizeNatTag(int natType)
{
    switch (natType) {
    case 1: return QStringLiteral("nat1");
    case 2: return QStringLiteral("nat2");
    case 3: return QStringLiteral("nat3");
    case 4: return QStringLiteral("nat4");
    // 端口保持：公网端口等于本机端口，对应 Rust NatKind::Preserve（落盘写 #preserve）。
    case 5: return QStringLiteral("preserve");
    default: return QString();
    }
}

QString RelayBridge::natLabelForTag(const QString &tag)
{
    if (tag == QLatin1String("nat1")) return tr("NAT1 全锥");
    if (tag == QLatin1String("nat2")) return tr("NAT2 地址限制锥");
    if (tag == QLatin1String("nat3")) return tr("NAT3 端口限制锥");
    if (tag == QLatin1String("nat4")) return tr("NAT4 对称型");
    // `5` 是契约允许的数字写法（手改 ini），文案按端口保持显示。
    if (tag == QLatin1String("preserve") || tag == QLatin1String("5"))
        return tr("端口保持");
    return QString();
}

QString RelayBridge::natBriefForTag(const QString &tag)
{
    // 六种类型的说明文案三端逐字一致，各写一句就会漂移。
    if (tag.isEmpty() || tag == QLatin1String("auto"))
        return tr("同时按本地端口与观测端口试");
    if (tag == QLatin1String("nat1") || tag == QLatin1String("nat2")
        || tag == QLatin1String("nat3"))
        return tr("映射与目的无关");
    if (tag == QLatin1String("nat4"))
        return tr("端口随目的变，只公布预测端口");
    if (tag == QLatin1String("preserve") || tag == QLatin1String("5"))
        return tr("公网端口等于本机端口（分流出口/静态映射）");
    return QString();
}

QString RelayBridge::punchExtraLabelAt(int index) const
{
    if (index < 0 || index >= m_punchExtra.size())
        return QString();
    const QString entry = m_punchExtra.at(index);
    const int hash = entry.indexOf(QLatin1Char('#'));
    if (hash < 0)
        return entry;
    const QString label = natLabelForTag(entry.mid(hash + 1));
    if (label.isEmpty())
        return entry.left(hash);
    return entry.left(hash) + QStringLiteral("（") + label + QStringLiteral("）");
}

int RelayBridge::punchExtraNatAt(int index) const
{
    if (index < 0 || index >= int(m_punchExtra.size()))
        return 0;
    const QString entry = m_punchExtra.at(index);
    const int hash = entry.indexOf(QLatin1Char('#'));
    if (hash < 0)
        return 0;
    const QString tag = entry.mid(hash + 1).trimmed().toLower();
    // 0=自动，1..5 与 normalizeNatTag 顺序一致；非法后缀加载时已被丢弃。
    if (tag == QLatin1String("nat1")) return 1;
    if (tag == QLatin1String("nat2")) return 2;
    if (tag == QLatin1String("nat3")) return 3;
    if (tag == QLatin1String("nat4")) return 4;
    if (tag == QLatin1String("preserve") || tag == QLatin1String("5")) return 5;
    return 0;
}

QString RelayBridge::punchNatLabel(int natType) const
{
    if (natType < 0 || natType > 5)
        return QString();
    if (natType == 0)
        return tr("自动");
    return natLabelForTag(normalizeNatTag(natType));
}

QString RelayBridge::punchNatBrief(int natType) const
{
    if (natType < 0 || natType > 5)
        return QString();
    return natBriefForTag(natType == 0 ? QStringLiteral("auto") : normalizeNatTag(natType));
}

bool RelayBridge::normalizePunchAddr(const QString &raw, QString *out, QString *why) const
{
    QString text = raw.trimmed();
    if (text.isEmpty()) {
        *why = tr("先填一个 IP，例如 203.0.113.7 或 2001:db8::1");
        return false;
    }
    // 可选后缀 `#natN` / `#preserve`：NAT4 出口端口随目的变化，不能当候选；端口保持出口的公网端口等于本机端口。
    // `#5` 是 preserve 的数字写法（手改 ini），这里归一成 `#preserve`，落盘只有一种形态。
    QString natTag;
    const int hash = text.indexOf(QLatin1Char('#'));
    if (hash >= 0) {
        natTag = text.mid(hash + 1).trimmed().toLower();
        text = text.left(hash).trimmed();
        if (natTag == QLatin1String("5"))
            natTag = QStringLiteral("preserve");
        if (natTag != QLatin1String("nat1") && natTag != QLatin1String("nat2")
            && natTag != QLatin1String("nat3") && natTag != QLatin1String("nat4")
            && natTag != QLatin1String("preserve")) {
            *why = tr("未知的 NAT 类型 %1（可用 自动 / NAT1 / NAT2 / NAT3 / NAT4 / 端口保持）")
                       .arg(natTag);
            return false;
        }
    }
    // 方括号是 URL 习惯的 IPv6 写法，收下；[v6]:端口 说明还在按老格式填。
    if (text.startsWith(QLatin1Char('['))) {
        const int close = text.indexOf(QLatin1Char(']'));
        if (close <= 1) {
            *why = tr("方括号里要写 IPv6 地址，例如 [2001:db8::1]");
            return false;
        }
        const QString host = text.mid(1, close - 1).trimmed();
        const QString rest = text.mid(close + 1).trimmed();
        if (!rest.isEmpty()) {
            *why = tr("只填 IP，不要端口：端口由程序在连接时按 STUN 观测到的映射补齐");
            return false;
        }
        text = host;
    }
    // 带端口一律拒绝并说明原因：端口由 NAT 分配、用户猜不到，静默丢掉会让人以为填的端口生效了。
    if (text.contains(QLatin1Char(':'))) {
        QHostAddress address;
        if (!address.setAddress(text) || address.protocol() != QAbstractSocket::IPv6Protocol) {
            if (text.count(QLatin1Char(':')) == 1)
                *why = tr("只填 IP，不要端口：端口由程序在连接时按 STUN 观测到的映射补齐");
            else
                *why = tr("IPv6 地址格式不对");
            return false;
        }
        // 交给 QHostAddress 归一化（压缩零段、小写），否则同一地址多种写法会各占一条。
        *out = address.toString().toLower();
        if (!natTag.isEmpty())
            *out += QLatin1Char('#') + natTag;
        return true;
    }
    if (text.contains(QRegularExpression(QStringLiteral("[A-Za-z]")))) {
        *why = tr("只能填 IP，不能填域名：这里要的是本机出口的公网地址");
        return false;
    }
    const QStringList octets = text.split(QLatin1Char('.'));
    if (octets.size() != 4) {
        *why = tr("IPv4 要四段十进制，例如 203.0.113.7");
        return false;
    }
    QStringList normalized;
    normalized.reserve(4);
    for (const QString &part : octets) {
        bool ok = false;
        const int value = part.toInt(&ok);
        if (!ok || part.isEmpty() || part.size() > 3 || value < 0 || value > 255) {
            *why = tr("IPv4 要四段十进制，例如 203.0.113.7");
            return false;
        }
        normalized << QString::number(value);
    }
    *out = normalized.join(QLatin1Char('.'));
    if (!natTag.isEmpty())
        *out += QLatin1Char('#') + natTag;
    return true;
}

bool RelayBridge::addPunchExtra(QString addr, int natType)
{
    const QString tag = normalizeNatTag(natType);
    if (!tag.isEmpty() && !addr.contains(QLatin1Char('#')))
        addr = addr.trimmed() + QLatin1Char('#') + tag;
    QString normalized;
    QString why;
    if (!normalizePunchAddr(addr, &normalized, &why)) {
        setError(why);
        qInfo("punch extra: rejected invalid=%d", int(addr.length()));
        return false;
    }
    // 同一个 IP 只留一条：类型不同也不该占两个名额。
    const QString ipPart = normalized.section(QLatin1Char('#'), 0, 0);
    for (const QString &seen : m_punchExtra) {
        if (seen.section(QLatin1Char('#'), 0, 0).compare(ipPart, Qt::CaseInsensitive) == 0) {
            setError(tr("这条地址已经在列表里了"));
            return false;
        }
    }
    if (m_punchExtra.size() >= kMaxPunchExtra) {
        setError(tr("最多 6 条打洞地址，先删一条再添加"));
        return false;
    }
    m_punchExtra.append(normalized);
    persistExtra();
    if (!m_lastError.isEmpty())
        m_lastError.clear();
    // 地址不是凭据，日志只留条数；条数才是自动化要断言的东西。
    qInfo("punch extra: count=%d", int(m_punchExtra.size()));
    emit changed();
    return true;
}

bool RelayBridge::setPunchExtraNat(int index, int natType)
{
    if (index < 0 || index >= int(m_punchExtra.size())) {
        setError(tr("这条地址不在列表里了"));
        return false;
    }
    if (natType < 0 || natType > 5) {
        setError(tr("未知的 NAT 类型"));
        return false;
    }
    const QString entry = m_punchExtra.at(index);
    // 只取 IP 部分重新拼后缀：条目在加载/添加时已归一化，这里不再校验。
    const QString ip = entry.section(QLatin1Char('#'), 0, 0);
    const QString tag = normalizeNatTag(natType);
    const QString updated = tag.isEmpty() ? ip : ip + QLatin1Char('#') + tag;
    if (updated != entry) {
        // 就地换这一格：位置、其它条目、条数都不动（删除重加会挪到末尾）。
        m_punchExtra[index] = updated;
        persistExtra();
        // 地址不是凭据，日志只留「第几条改成哪种类型」。
        qInfo("punch extra: type changed index=%d nat=%d count=%d",
              index, natType, int(m_punchExtra.size()));
    }
    if (!m_lastError.isEmpty())
        m_lastError.clear();
    emit changed();
    return true;
}

void RelayBridge::removePunchExtra(int index)
{
    if (index < 0 || index >= m_punchExtra.size())
        return;
    m_punchExtra.removeAt(index);
    persistExtra();
    if (!m_lastError.isEmpty())
        m_lastError.clear();
    qInfo("punch extra: removed index=%d count=%d", index, int(m_punchExtra.size()));
    emit changed();
}

void RelayBridge::persistExtra()
{
    m_settings->setValue(QStringLiteral("punch/extra"), m_punchExtra);
    m_settings->sync();
    emit configurationChanged();
}

void RelayBridge::probeStun()
{
    // 自动探测：进设置页、改完 STUN 都会调；探测期间重复调用直接丢弃，连点会排出一串无关子进程。
    if (m_probeProc)
        return;
    if (!m_viewer) {
        setError(tr("设置桥没接上控制端，无法探测"));
        return;
    }
    const QString server = m_stunPrimary.trimmed();
    if (server.isEmpty()) {
        setError(tr("没填 STUN 服务器，无法自动探测出口地址"));
        return;
    }

    // 全异步：起子进程后立刻返回，结果由 finished/errorOccurred 收；在无事件循环的线程里阻塞等 I/O 会把「检测中」挂死。
    auto *proc = new QProcess(this);
    m_probeProc = proc;
    proc->setProgram(m_viewer->viewerPath());
    // 探测也要走同一条出口：开着「仅物理网卡」却从 TUN 探测，显示的是代理出口，用户照填永远对不上。
    QStringList probeArgs{QStringLiteral("--probe-stun"), server};
    if (m_settings && m_settings->value(QStringLiteral("relay/physical_only"), false).toBool())
        probeArgs << QStringLiteral("--physical-only");
    proc->setArguments(probeArgs);
    proc->setProcessChannelMode(QProcess::SeparateChannels);
    emit changed();

    connect(proc, &QProcess::errorOccurred, this, [this, proc](QProcess::ProcessError error) {
        if (error != QProcess::FailedToStart)
            return;
        const QString reason = tr("探测程序启动失败：%1").arg(proc->program());
        closeProbe();
        finishProbe(QString(), reason);
    });
    connect(proc, &QProcess::finished, this,
            [this, proc](int code, QProcess::ExitStatus status) {
                const QString out = QString::fromUtf8(proc->readAllStandardOutput());
                const QString err = QString::fromUtf8(proc->readAllStandardError());
                closeProbe();
                if (status != QProcess::NormalExit || code != 0) {
                    finishProbe(QString(), tr("探测程序异常退出（%1），检查控制端是否可运行")
                                                 .arg(static_cast<int>(code)));
                    return;
                }
                // 控制端 --probe-stun 以 mapped=<地址> / error=<原因> 两行之一作答。
                QString mapped;
                QString reason;
                for (const QString &line : (out + QLatin1Char('\n') + err).split(QLatin1Char('\n'))) {
                    const QString text = line.trimmed();
                    if (text.startsWith(QStringLiteral("mapped=")))
                        mapped = text.mid(7).trimmed();
                    else if (text.startsWith(QStringLiteral("error=")))
                        reason = text.mid(6).trimmed();
                }
                if (mapped.isEmpty())
                    reason = reason.isEmpty() ? tr("STUN 服务器没有回应") : reason;
                finishProbe(mapped, reason);
            });
    proc->start();

    // 兜底超时 8 秒（控制端自己 5 秒放弃）；到点必须收尸，否则 m_probeProc 不空，界面卡在「检测中」。
    QTimer::singleShot(8000, this, [this, proc] {
        if (m_probeProc != proc)
            return;
        proc->kill();
        closeProbe();
        finishProbe(QString(), tr("探测超时：8 秒没有回应"));
    });
}

void RelayBridge::closeProbe()
{
    if (!m_probeProc)
        return;
    QProcess *proc = m_probeProc;
    m_probeProc = nullptr;
    proc->deleteLater();
    emit changed();
}

void RelayBridge::finishProbe(const QString &mapped, const QString &reason)
{
    // 有结论了，成功失败都要摘掉「检测中」。
    if (mapped.isEmpty()) {
        setError(reason.isEmpty() ? tr("没有拿到出口地址：STUN 服务器没有回应") : reason);
        qInfo("probe stun: ok=0 reason=%s", qPrintable(reason));
        emit changed();
        emit probeFinished(false, QString());
        return;
    }

    m_probeAddr = mapped;
    m_probeAt = QDateTime::currentMSecsSinceEpoch();
    m_settings->setValue(QStringLiteral("punch/probeAddr"), m_probeAddr);
    m_settings->setValue(QStringLiteral("punch/probeAt"), m_probeAt);
    m_settings->sync();
    if (!m_lastError.isEmpty())
        m_lastError.clear();
    // 只打「成功 + 时间」，不打出口地址。
    qInfo("probe stun: ok=1");
    emit changed();
    emit probeFinished(true, mapped);
}

