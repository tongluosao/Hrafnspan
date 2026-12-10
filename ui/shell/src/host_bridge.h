#pragma once

#include <QByteArray>
#include <QObject>
#include <QProcess>
#include <QString>
#include <QTemporaryDir>
#include <QVariant>
#include <memory>

class QTimer;

// 本机被控桥：拉起 hrafnspan-agent，把 stdout/stderr 里的配对码、设备 id、状态、连过几次抬成 QML 属性（日志行是对外契约，解析不到就保留原值）。
// agent 仍是子进程；关闭主窗口后继续运行，托盘退出时收掉。
class HostBridge : public QObject
{
    Q_OBJECT
    Q_PROPERTY(QString state READ state NOTIFY stateChanged)
    Q_PROPERTY(QString pairCode READ pairCode NOTIFY pairCodeChanged)
    Q_PROPERTY(QString deviceId READ deviceId NOTIFY deviceIdChanged)
    Q_PROPERTY(QString listenAddress READ listenAddress NOTIFY listenAddressChanged)
    Q_PROPERTY(QString capture READ capture NOTIFY captureChanged)
    Q_PROPERTY(int connections READ connections NOTIFY connectionsChanged)
    Q_PROPERTY(bool running READ running NOTIFY runningChanged)
    Q_PROPERTY(bool autostartEnabled READ autostartEnabled NOTIFY autostartChanged)
    Q_PROPERTY(QString actionMessage READ actionMessage NOTIFY actionMessageChanged)
    // 连接码（OR1-…）：agent 启动时在 stdout 打一行 LINK_CODE=；它是「地址 + 对端公钥指纹 + 有效期」的合体，粘一串就能连。
    Q_PROPERTY(QString linkCode READ linkCode NOTIFY linkCodeChanged)
    Q_PROPERTY(bool offlinePairing READ offlinePairing NOTIFY offlineChanged)
    Q_PROPERTY(QString offlineCode READ offlineCode NOTIFY offlineChanged)
    // 剩余有效秒数（0 = 已过期或没有码）：不显示倒计时的话用户抄到一半失效只会以为自己抄错。
    Q_PROPERTY(int linkCodeRemaining READ linkCodeRemaining NOTIFY linkCodeRemainingChanged)
    // 这一枚码的有效期（秒，来自 agent 日志 ttl_secs，取不到退回 kLinkCodeFallbackTtlSecs）；界面文案一律拿它算，不写字面量。
    Q_PROPERTY(int linkCodeTtl READ linkCodeTtl NOTIFY linkCodeRemainingChanged)
    // 监听地址（host:port）：setHostListen 负责校验 + 持久化，下一次 begin 才生效。
    Q_PROPERTY(QString hostListen READ hostListen NOTIFY hostListenChanged)
    // 被控端是否由 Windows 服务托管：为 true 时开关必须置灰，否则会抢 9500，用户看到「开关打开了却没反应」。
    Q_PROPERTY(bool serviceManaged READ serviceManaged NOTIFY serviceManagedChanged)
    // SCM 结论原文（running / start-pending / stopped / not-installed / unknown），只用于显示与日志；判断一律用 serviceManaged。
    Q_PROPERTY(QString serviceState READ serviceState NOTIFY serviceManagedChanged)
    // 编码后端偏好（auto / nvenc / mft / software）：透传给 --encoder；「自动」在同时有核显/独显/软编的机器上不一定选对。
    Q_PROPERTY(QString encoderPreference READ encoderPreference NOTIFY encoderPreferenceChanged)
    // 被控端实际选中的后端（日志 encoder_effective backend=…）；显示实际值，选 nvenc 但驱动不认时界面必须可见。
    Q_PROPERTY(QString effectiveEncoder READ effectiveEncoder NOTIFY effectiveEncoderChanged)
    // 允许远端调整分辨率：透传 --display-mode on/off；agent 默认 off（改的是物理屏），外壳默认 on，agent 退出时自己恢复。
    Q_PROPERTY(bool displayModeEnabled READ displayModeEnabled NOTIFY displayModeChanged)
    // 虚拟屏：--virtual-display auto（装了外部 IDD 驱动就用，否则只切已有档位）/ off。
    Q_PROPERTY(bool virtualDisplayEnabled READ virtualDisplayEnabled NOTIFY virtualDisplayChanged)
    // 通过中继被控：--relay + --room 主动连出中继；中继地址与控制端共用 relay/addr，两端填不同地址本来就连不上。
    Q_PROPERTY(bool relayHostEnabled READ relayHostEnabled NOTIFY relayHostChanged)
    // 被控端将使用的中继房间：由中继地址派生（ui/shell/src/relay_room.h），算法必须与控制端一致才能碰头。
    Q_PROPERTY(QString relayRoom READ relayRoom NOTIFY relayRoomChanged)
    // 被控端最近一条 ERROR 日志（截断到 200 字符），面板直接显示。
    Q_PROPERTY(QString lastError READ lastError NOTIFY lastErrorChanged)
    // 直连端口缺防火墙规则：agent 监听成功后自检，缺规则且加不了时打 event="firewall_hint"（crates/hrafnspan-agent/src/firewall_hint.rs）。
    // 只在用户点「放行防火墙」时提权，成功后写标记（exe|port），不每次启动都弹 UAC。
    Q_PROPERTY(bool firewallBlocked READ firewallBlocked NOTIFY firewallChanged)
    Q_PROPERTY(int firewallPort READ firewallPort NOTIFY firewallChanged)
    Q_PROPERTY(bool firewallBusy READ firewallBusy NOTIFY firewallChanged)
    Q_PROPERTY(QString firewallHint READ firewallHint NOTIFY firewallChanged)
    Q_PROPERTY(QString elevationServiceState READ elevationServiceState NOTIFY elevationServiceStateChanged)
public:
    explicit HostBridge(QObject *parent = nullptr);
    ~HostBridge() override;

    QString state() const { return m_state; }
    QString pairCode() const { return m_pairCode; }
    QString deviceId() const { return m_deviceId; }
    QString listenAddress() const { return m_listenAddress; }
    QString capture() const { return m_capture; }
    int connections() const { return m_connections; }
    bool running() const { return m_proc.state() != QProcess::NotRunning; }
    bool autostartEnabled() const;
    QString actionMessage() const { return m_actionMessage; }
    QString linkCode() const { return m_linkCode; }
    bool offlinePairing() const { return bool(m_offlineDir); }
    QString offlineCode() const { return m_offlineCode; }
    Q_INVOKABLE void startOfflinePairing();
    Q_INVOKABLE void endOfflinePairing();
    Q_INVOKABLE void copyOfflineCode();
    Q_INVOKABLE void submitOfflineReturn(const QString &text);
    Q_INVOKABLE QString offlineCodeQr(int size) const;
    int linkCodeRemaining() const { return m_linkCodeRemaining; }
    int linkCodeTtl() const { return m_linkCodeTtl; }
    QString hostListen() const { return m_listen; }
    bool serviceManaged() const { return m_serviceManaged; }
    QString serviceState() const { return m_serviceState; }
    QString encoderPreference() const { return m_encoderPreference; }
    QString effectiveEncoder() const { return m_effectiveEncoder; }
    bool displayModeEnabled() const { return m_displayMode; }
    bool virtualDisplayEnabled() const { return m_virtualDisplay; }
    bool relayHostEnabled() const { return m_relayHost; }
    QString relayRoom() const { return m_relayRoom; }
    QString lastError() const { return m_lastError; }
    bool firewallBlocked() const { return m_firewallBlocked; }
    int firewallPort() const { return m_firewallPort; }
    bool firewallBusy() const { return m_firewallBusy; }
    QString firewallHint() const;
    QString elevationServiceState() const { return m_elevationServiceState; }

    // --agent 显式指定 exe；为空时按 exe 同目录 / 开发机构建目录找。
    void setAgentPath(const QString &path);
    void setAccountSession(const QString &base, const QString &path);
    void refreshNetworkSettings();
    void setListen(const QString &listen);
    // 查一次 SCM：启动时与每次 begin 前（用户可能在开着外壳时装了服务）；查询失败只留日志、不改既有结论。
    Q_INVOKABLE void refreshServiceState();
    // 无人值守验证入口：--fake-service-state running 伪造「服务在跑」，没管理员权限跑不出真实托管场景。
    void setFakeServiceState(const QString &state);
    Q_INVOKABLE void begin();
    Q_INVOKABLE void stop();
    Q_INVOKABLE void copyPairCode();
    Q_INVOKABLE QVariantList authorizedControllers();
    Q_INVOKABLE bool forgetController(const QString &id);
    // 复制连接码全文（含 OR1- 前缀与分组横线，与 stdout 上那行完全一致）。
    Q_INVOKABLE void copyLinkCode();
    // 把当前连接码画成二维码，返回 data:image/png;base64,… 直接给 Image.source；data URL 自带缓存键，不用管 provider id 失效。
    Q_INVOKABLE QString linkCodeQr(int size, const QString &pairCode) const;
    // 点「断开当前连接」：走本机命名管道要求 agent 结束会话，不结束进程（审计记录、未完成的 .part、已建立的授权都还在）。
    Q_INVOKABLE void disconnectClient();
    Q_INVOKABLE void setAutostart(bool on);
    // 改编码偏好：只接受 auto / nvenc / mft / software，写 QSettings，下一次 begin 生效（热换要重建管线）。
    Q_INVOKABLE void setEncoderPreference(const QString &value);
    // 三个开关都只落盘、下一次 begin 生效：热改要么重建采集器、要么改物理屏。
    Q_INVOKABLE void setDisplayModeEnabled(bool on);
    Q_INVOKABLE void setVirtualDisplayEnabled(bool on);
    Q_INVOKABLE void setRelayHostEnabled(bool on);
    // 改监听地址：空串或格式不对一律拒绝并保留原值，手滑的 "9500" 会让 agent 起不来。
    Q_INVOKABLE void setHostListen(const QString &listen);
    // 立刻换新码：重新拉起 agent（码在启动时生成，进程内没有换码命令）；会话进行中只提示，不掐断画面。
    Q_INVOKABLE void refreshLinkCode();
    // 无人值守验证用：把当前配对码与状态打成一行 ASCII，脚本据此断言。
    Q_INVOKABLE void reportSnapshot();
    // 点「放行防火墙」：UAC 提权跑一次 scripts/allow-firewall.ps1 -Apply，成功后写标记；只在点按钮时提权。
    Q_INVOKABLE void allowFirewall();

signals:
    void offlineChanged();
    void stateChanged();
    void pairCodeChanged();
    void deviceIdChanged();
    void listenAddressChanged();
    void captureChanged();
    void connectionsChanged();
    void runningChanged();
    void autostartChanged();
    void actionMessageChanged();
    void linkCodeChanged();
    void linkCodeRemainingChanged();
    void hostListenChanged();
    void serviceManagedChanged();
    void encoderPreferenceChanged();
    void effectiveEncoderChanged();
    void displayModeChanged();
    void virtualDisplayChanged();
    void relayHostChanged();
    void relayRoomChanged();
    void lastErrorChanged();
    void firewallChanged();
    void elevationServiceStateChanged();

private slots:
    void onStderr();
    // 码打在 stdout（LINK_CODE=OR1-…），日志在 stderr：分开读，日志格式微调不会解析不到码。
    void onStdout();
    void onFinished(int exitCode, QProcess::ExitStatus status);

private:
    bool runTrustCommand(const QStringList &arguments, QByteArray *result);
    QString qrForText(const QString &text, int size) const;
    std::unique_ptr<QTemporaryDir> m_offlineDir;
    QString m_offlineCode;
    void handleLine(const QString &line);
    void setLinkCode(const QString &code, int ttlSecs);
    void tickLinkCode();
    // 停一下再重启：不在 timeout 回调里同步 terminate（会卡界面），交给 0ms 单次定时器。
    void setState(const QString &state);
    void setMessage(const QString &text);
    // 找 scripts/allow-firewall.ps1：环境变量 > agent 同目录 > 外壳同目录 > 仓库根（开发机与安装版布局不同）。
    QString resolveFirewallScript() const;
    QString resolveAutostartKey() const;
    QString autostartCommand() const;

    QProcess m_proc;
    QString m_elevationServiceState;
    QByteArray m_pending;
    QByteArray m_outPending;
    bool m_networkUpdateBusy = false;
    bool m_networkUpdatePending = false;
    QByteArray m_appliedNetworkSettings;
    // 连接码与它的有效期：deadline 用毫秒时间戳算，倒计时每秒刷新一次界面。
    QString m_linkCode;
    int m_linkCodeTtl = 60;
    // 过期自动换新码：只在本机没有被控制端连着时重启，连着就算了。
    bool m_linkCodeAutoRefresh = true;
    // 连续自动换码次数：agent 起来又立刻退出时，别变成每秒重启的循环。
    int m_linkCodeAutoRefreshes = 0;
    int m_linkCodeRemaining = 0;
    qint64 m_linkCodeStartMs = 0;
    // 二维码缓存：码不变就不重画（Image.source 是 data URL，值相同就不重载）。
    mutable QString m_qrCache;
    mutable QString m_qrCacheKey;
    QTimer *m_linkCodeTimer = nullptr;
    QString m_agentPath;
    QString m_accountBase;
    QString m_accountSession;
    bool m_accountRestartPending = false;
    bool m_restartForAccount = false;
    void restartForAccountWhenIdle();
    QString m_listen = QStringLiteral("0.0.0.0:9500");
    QString m_state = QStringLiteral("idle");
    QString m_pairCode;
    QString m_deviceId;
    QString m_listenAddress;
    QString m_capture;
    // 本机控制管道名（agent 侧 --control-pipe）：每次 begin 重新生成，带面板 pid 避免撞名。
    QString m_controlPipe;
    QString m_actionMessage;
    int m_connections = 0;
    // 服务托管结论：m_serviceState 保留 SCM 原文，便于日志与排障定位是哪一步失败。
    QString m_serviceState;
    bool m_serviceManaged = false;
    // 编码后端：偏好来自 QSettings（默认 auto），实际值来自被控端日志。
    QString m_encoderPreference = QStringLiteral("auto");
    bool m_displayMode = true;
    bool m_virtualDisplay = true;
    bool m_relayHost = false;
    // 由 relay/addr 派生，begin() 时重算（设置页可能刚改过中继地址）。
    QString m_relayRoom;
    QString m_effectiveEncoder;
    QString m_lastError;
    // 直连端口的防火墙提示：端口来自 agent 的 firewall_hint，0 表示还没收到。
    bool m_firewallBlocked = false;
    int m_firewallPort = 0;
    bool m_firewallBusy = false;
    // --fake-service-state 打开后不再查真实 SCM，否则 begin() 里的二次查询会把它盖掉。
    bool m_fakeServiceState = false;
    // 主动停止时不要在 onFinished 里报「出错」：用户点停止不是故障。
    bool m_stopping = false;
    // 用户是否想让本机处于被控状态：进程异常退出时靠它判断该不该自动重启。
    bool m_wantHosting = false;
    // 自动重启次数：只在「就绪」或用户重新打开时清零，避免崩溃循环。
    int m_restartAttempts = 0;
};
