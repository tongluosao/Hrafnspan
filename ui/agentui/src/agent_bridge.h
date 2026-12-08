#pragma once

#include <QByteArray>
#include <QObject>
#include <QProcess>
#include <QString>

class QTimer;

// 被控端面板桥：拉起并监护 hrafnspan-agent，解析其日志暴露配对码/设备/状态。
// 日志行是对外契约，只做最小解析，解析不到就保留原值。
class AgentBridge : public QObject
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
    // 连接码（OR1-…）：地址 + 对端公钥指纹 + 有效期的合体，控制端粘贴即可连接。
    Q_PROPERTY(QString linkCode READ linkCode NOTIFY linkCodeChanged)
    // 剩余有效秒数（0 = 已过期）；码只在启动时生成、60 秒有效。
    Q_PROPERTY(int linkCodeRemaining READ linkCodeRemaining NOTIFY linkCodeRemainingChanged)
public:
    explicit AgentBridge(QObject *parent = nullptr);
    ~AgentBridge() override;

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
    int linkCodeRemaining() const { return m_linkCodeRemaining; }

    // --agent 显式指定 exe；为空时按 exe 同目录 / 开发机构建目录找。
    void setAgentPath(const QString &path);
    void setListen(const QString &listen);
    Q_INVOKABLE void begin();
    Q_INVOKABLE void stop();
    Q_INVOKABLE void copyPairCode();
    Q_INVOKABLE void copyLinkCode();
    // 断开只结束本次会话（走控制管道），不结束 agent 进程以保留审计与授权状态。
    Q_INVOKABLE void disconnectClient();
    Q_INVOKABLE void setAutostart(bool on);
    // 无人值守验证用：把当前配对码与状态打成一行 ASCII，脚本据此断言。
    Q_INVOKABLE void reportSnapshot();

signals:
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

private slots:
    void onStderr();
    // 连接码走 stdout 的 LINK_CODE= 行，与 stderr 日志分开读。
    void onStdout();
    void onFinished(int exitCode, QProcess::ExitStatus status);

private:
    void handleLine(const QString &line);
    void setLinkCode(const QString &code, int ttlSecs);
    void tickLinkCode();
    void setState(const QString &state);
    void setMessage(const QString &text);
    QString resolveAutostartKey() const;
    QString autostartCommand() const;

    QProcess m_proc;
    QByteArray m_pending;
    QByteArray m_outPending;
    // 连接码与毫秒级 deadline，倒计时每秒刷新。
    QString m_linkCode;
    int m_linkCodeTtl = 60;
    int m_linkCodeRemaining = 0;
    qint64 m_linkCodeStartMs = 0;
    QTimer *m_linkCodeTimer = nullptr;
    QString m_agentPath;
    QString m_listen = QStringLiteral("0.0.0.0:9500");
    QString m_state = QStringLiteral("idle");
    QString m_pairCode;
    QString m_deviceId;
    QString m_listenAddress;
    QString m_capture;
    // 本机控制管道名（agent 侧 --control-pipe）。每次 begin 重新生成，带上面板 pid 避免撞名。
    QString m_controlPipe;
    QString m_actionMessage;
    int m_connections = 0;
    // 主动停止时不要在 onFinished 里报"出错"：用户点停止不是故障。
    bool m_stopping = false;
};
