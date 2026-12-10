#pragma once

#include <QObject>
#include <QSettings>
#include <QString>
#include <QStringList>

#include <memory>

class QProcess;
class ViewerBridge;

// 中继 + 打洞地址设置桥（QML 名 relaySettings）：只把本地非空值写进控制端参数（本地设置 > 服务端 /api/relay > 不传）。
// STUN 探测借控制端 --probe-stun，不在外壳重复实现。
class RelayBridge : public QObject
{
    Q_OBJECT
    // 修改立即落盘；configurationChanged 通知账号被控端热更新，新连接使用新值。
    Q_PROPERTY(QString relayAddr READ relayAddr WRITE setRelayAddr NOTIFY changed)
    Q_PROPERTY(QString relayRoom READ relayRoom WRITE setRelayRoom NOTIFY changed)
    Q_PROPERTY(QString stunPrimary READ stunPrimary WRITE setStunPrimary NOTIFY changed)
    Q_PROPERTY(QString stunAlt READ stunAlt WRITE setStunAlt NOTIFY changed)
    // 打洞只走物理网卡（默认 false：多数机器没有 TUN，打开会排除用户想用的链路）；与 viewer_bridge.cpp 共用 relay/physical_only，sync() 即生效。
    Q_PROPERTY(bool physicalOnly READ physicalOnly WRITE setPhysicalOnly NOTIFY changed)
    Q_PROPERTY(bool punchOnly READ punchOnly WRITE setPunchOnly NOTIFY changed)
    // 打洞地址只读：增删必须走 addPunchExtra/removePunchExtra 才能校验与限条数。
    // QML 不要直接读这个 QStringList（Qt 6.8 读 QStringList 属性会 RangeError/访问违例），界面用 punchExtraText 自己 split。
    Q_PROPERTY(QStringList punchExtra READ punchExtra NOTIFY changed)
    Q_PROPERTY(QString punchExtraText READ punchExtraText NOTIFY changed)
    Q_PROPERTY(int punchExtraCount READ punchExtraCount NOTIFY changed)
    // 探测结果：出口 ip:port 与探测时刻（epoch ms）；空串 / 0 表示还没成功过。
    Q_PROPERTY(QString probeAddr READ probeAddr NOTIFY changed)
    Q_PROPERTY(qint64 probeAt READ probeAt NOTIFY changed)
    // 最近一次校验/探测失败的原因（中文，直接显示）；空串表示没有错误。
    Q_PROPERTY(QString lastError READ lastError NOTIFY changed)
    // 探测进行中：后台线程在跑，界面据此显示「检测中…」。
    Q_PROPERTY(bool probing READ probing NOTIFY changed)

public:
    explicit RelayBridge(ViewerBridge *viewer, QObject *parent = nullptr);

    QString relayAddr() const { return m_relayAddr; }
    QString relayRoom() const { return m_relayRoom; }
    QString stunPrimary() const { return m_stunPrimary; }
    QString stunAlt() const { return m_stunAlt; }
    bool physicalOnly() const { return m_physicalOnly; }
    bool punchOnly() const { return m_punchOnly; }
    QStringList punchExtra() const { return m_punchExtra; }
    QString punchExtraText() const { return m_punchExtra.join(QLatin1Char('\n')); }
    int punchExtraCount() const { return int(m_punchExtra.size()); }
    QString probeAddr() const { return m_probeAddr; }
    qint64 probeAt() const { return m_probeAt; }
    QString lastError() const { return m_lastError; }
    bool probing() const { return m_probeProc != nullptr; }

public slots:
    void setRelayAddr(const QString &value);
    void setRelayRoom(const QString &value);
    void setStunPrimary(const QString &value);
    void setStunAlt(const QString &value);
    void setPhysicalOnly(bool value);
    void setPunchOnly(bool value);

    // 校验「IP + 可选 NAT 类型」、去重、最多 6 条；natType：0=自动，1..4=NAT1..4，5=端口保持（preserve）。
    // 失败返回 false 并写 lastError，界面显示在添加行下面，比按钮没反应更容易看出原因。
    Q_INVOKABLE bool addPunchExtra(QString addr, int natType = 0);
    // 第 index 条的展示文案：`203.0.113.7（NAT4 对称型）`，auto 只显示 IP。
    Q_INVOKABLE QString punchExtraLabelAt(int index) const;
    // 第 index 条的 natType（0..5）：打开「改类型」时标出已选。
    Q_INVOKABLE int punchExtraNatAt(int index) const;
    // 就地改第 index 条类型：只换 # 后缀；越界/未知类型返回 false 并写 lastError。
    Q_INVOKABLE bool setPunchExtraNat(int index, int natType);
    // 类型文案：label 短名、brief 说明；集中在 C++，避免下拉/单选/条目行各写一份。
    Q_INVOKABLE QString punchNatLabel(int natType) const;
    Q_INVOKABLE QString punchNatBrief(int natType) const;
    Q_INVOKABLE void removePunchExtra(int index);
    // 异步探测 STUN 出口：起子进程后台跑，结果回来才更新属性；探测期间重复调用直接返回。
    Q_INVOKABLE void probeStun();

signals:
    // Persisted connection settings only; probe/error UI changes must not reload the host.
    void configurationChanged();
    // ok=false 时 addr 为空，失败原因在 lastError。
    void probeFinished(bool ok, QString addr);
    // 任一属性变化（QML 文本、列表与错误行都绑这个）。
    void changed();

private:
    void load();
    void persistExtra();
    // 只写差异：QML 每次 onEditingFinished 都赋值，无变化不刷盘、不发信号。
    void setError(const QString &text);
    // 校验并归一化一条「额外出口 IP」；why 非空时写入给用户看的原因。
    bool normalizePunchAddr(const QString &raw, QString *out, QString *why) const;
    // 0/1..5 与 `#natN` / `#preserve` 后缀、文案之间的唯一换算点，避免 QML 与 C++ 各写一遍。
    static QString normalizeNatTag(int natType);
    static QString natLabelForTag(const QString &tag);
    static QString natBriefForTag(const QString &tag);
    // 后台探测完成后的收尾（主线程执行）：落盘、清/写错误、发信号。
    void finishProbe(const QString &mapped, const QString &reason);
    // 先摘「检测中」再报结果，界面不会停在中间态。
    void closeProbe();
    void setString(QString &field, const QString &value, const QString &key, const char *label);

    ViewerBridge *m_viewer = nullptr;
    // 与控制端桥同一份设置文件；验证脚本用 HRAFNSPAN_SETTINGS 指到临时 INI 隔离。
    std::unique_ptr<QSettings> m_settings;
    QString m_relayAddr;
    QString m_relayRoom;
    QString m_stunPrimary;
    QString m_stunAlt;
    bool m_physicalOnly = false;
    bool m_punchOnly = false;
    QStringList m_punchExtra;
    QString m_probeAddr;
    qint64 m_probeAt = 0;
    QString m_lastError;
    // 探测是否在跑直接看子进程在不在：单独 bool 迟早与真实状态不同步，界面会永久停在「检测中」。
    QProcess *m_probeProc = nullptr;
};
