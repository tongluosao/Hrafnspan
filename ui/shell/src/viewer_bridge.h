#pragma once

#include <QByteArray>
#include <QElapsedTimer>
#include <QObject>
#include <QProcess>
#include <QSettings>
#include <QString>
#include <QHash>
#include <QList>
#include <QMutex>
#include <QPair>
#include <QSet>
#include <QStringList>
#include <QTimer>
#include <QTemporaryDir>
#include <QVariantMap>

#include <memory>

#include "gpu_frame.h"

class QJsonObject;
class FrameImageProvider;
class FrameItem;
// 缩略图抓帧只在 .cpp 里碰完整类型：QImage 按 const 引用传、QFutureWatcher 只用指针，头文件不必拖进这两个 Qt 头。
class QImage;
template <typename T> class QFutureWatcher;

// 共享内存帧通道的读取端（定义在 .cpp 里，头文件不引 windows.h）。
class FrameShmReader;

// 外壳与控制端进程之间的桥：把 hrafnspan-viewer 当子进程拉起，读 --ipc-stdout 的二进制帧（4 字节大端长度 + 1 字节类型 + 载荷），Qt 自己不解码视频。
// 好处是解码/驱动崩溃不带走 UI；代价是每帧一次内存拷贝。
class ViewerBridge : public QObject
{
    Q_OBJECT
    Q_PROPERTY(QString state READ state NOTIFY stateChanged)
    Q_PROPERTY(bool showRemoteCursor READ showRemoteCursor WRITE setShowRemoteCursor NOTIFY settingsChanged)
    Q_PROPERTY(QVariantMap remoteCursor READ remoteCursor NOTIFY remoteCursorChanged)
    // 会话阶段（crates/hrafnspan-client/src/lib.rs:536 的 SessionStage）：viewer 每步发 {"state":"session_stage",...}，
    // stage 是稳定标识（resolving/tcp/tls/handshake/start_stream/first_frame/streaming/restarting），stageText 是给用户的一句话，stageCode 是 0..7。
    Q_PROPERTY(QString sessionStage READ sessionStage NOTIFY sessionStageChanged)
    Q_PROPERTY(QString sessionStageText READ sessionStageText NOTIFY sessionStageChanged)
    Q_PROPERTY(int sessionStageCode READ sessionStageCode NOTIFY sessionStageChanged)
    Q_PROPERTY(int sessionStageElapsedMs READ sessionStageElapsedMs NOTIFY sessionStageChanged)
    Q_PROPERTY(int fps READ fps NOTIFY statsChanged)
    Q_PROPERTY(int mbps READ mbps NOTIFY statsChanged)
    Q_PROPERTY(int gaps READ gaps NOTIFY statsChanged)
    Q_PROPERTY(int decodeErrors READ decodeErrors NOTIFY statsChanged)
    Q_PROPERTY(QString resolution READ resolution NOTIFY statsChanged)
    // 链路往返（毫秒，未测到是 "-"）与 FEC 救回的片数：前者是链路顺不顺，后者说明丢包已被前向纠错兜住。
    Q_PROPERTY(QString latency READ latency NOTIFY statsChanged)
    // 端到端延迟（链路 + 解码 + 呈现的 p50，字符串带单位，"—" 表示还没测到）。
    // 与 latency（纯 RTT）分开：混成一个数字会让用户误判「网络很好但画面还是慢」。
    Q_PROPERTY(QString e2eText READ e2eText NOTIFY statsChanged)
    // 展开详情用的一行拆解：p50/p95 + 链路/解码/呈现三段各自的 p50。
    Q_PROPERTY(QString latencyDetail READ latencyDetail NOTIFY statsChanged)
    // 被控端与本节在同一台机器时为 true：时钟偏移不可信，net 段仅供参考。
    Q_PROPERTY(bool latencySameHost READ latencySameHost NOTIFY statsChanged)
    /// 被控端推来的显示器列表（JSON：[{index,label}]）；用字符串而不是 QStringList——Qt 6.8 里 QML 读 QStringList 属性会抛 RangeError 并访问违例。
    Q_PROPERTY(QString outputsJson READ outputsJson NOTIFY outputsChanged)
    /// 每块显示器的真实模式表（JSON：index/width/height/refresh/current/modes[]）；紧凑 JSON 比行内制表符更适合两层结构，QML 直接 JSON.parse。
    Q_PROPERTY(QString displayModesJson READ displayModesJson NOTIFY displayModesChanged)
    Q_PROPERTY(QString originalDisplayModesJson READ originalDisplayModesJson NOTIFY displayModesChanged)
    /// 最近一次切换模式的失败原因；被控端的拒绝理由很具体（"只能修改正在采集的显示器"），不显示出来用户只会觉得按钮失灵。
    Q_PROPERTY(QString displayModeError READ displayModeError NOTIFY displayModesChanged)
    Q_PROPERTY(QVariantMap displayScale READ displayScale NOTIFY displayModesChanged)
    /// 帧间隔抖动（微秒）：FPS 平均下来可能是 60，但间隔忽长忽短时用户看到的仍然是顿挫。
    Q_PROPERTY(int jitterUs READ jitterUs NOTIFY statsChanged)
    Q_PROPERTY(QString encoderSettingsText READ encoderSettingsText NOTIFY statsChanged)
    Q_PROPERTY(int fecRecovered READ fecRecovered NOTIFY statsChanged)
    // 远端是否锁屏：锁屏后画面会冻结（采集读不到安全桌面），界面必须说清原因。
    Q_PROPERTY(bool remoteLocked READ remoteLocked NOTIFY statsChanged)
    Q_PROPERTY(bool captureWaiting READ captureWaiting NOTIFY statsChanged)
    // 被控端的解释性通告（"画面已经 N 秒没有更新…"）：覆盖显示器关闭/无活动输出这类「没锁屏但没画面」；空串表示没有通告。
    Q_PROPERTY(QString remoteNotice READ remoteNotice NOTIFY statsChanged)
    // true = 警告级（黄），false = 提示级（灰），QML 据此选色。
    Q_PROPERTY(bool remoteNoticeWarn READ remoteNoticeWarn NOTIFY statsChanged)
    /// 最近 60 秒曲线（每行 "fps,rttUs"）给状态条的折线图；用字符串避开 QML 读复杂容器的序列化坑（见 deviceList 注释）。
    Q_PROPERTY(QString statsHistory READ statsHistory NOTIFY statsChanged)
    Q_PROPERTY(quint64 frameCount READ frameCount NOTIFY frameCountChanged)
    Q_PROPERTY(QString frameUrl READ frameUrl NOTIFY frameCountChanged)
    // 共享内存帧直传：true 时把槽里的裸像素交给渲染项上传纹理，不再每帧 memcpy 进 QImage（4K 每帧 33 MB）。
    // 默认 false：createTextureFromImage 自己也要把像素拷进上传缓冲区，两段拷贝一省一添正好抵消，留作对照与真零拷贝的地基。
    Q_PROPERTY(bool zeroCopy READ zeroCopy NOTIFY zeroCopyChanged)
    // 共享内存通道是否在跑：false 时即使开了直传也只能用管道帧，QML 要显示 Image 而不是渲染项。
    Q_PROPERTY(bool shmFrame READ shmFrame NOTIFY zeroCopyChanged)
    // GPU 零拷贝：控制端解码器在 GPU 内转出带 NT 句柄的 BGRA 纹理，外壳按 {pid,handle} 直接打开采样，一个像素不过 CPU。
    // 与 zeroCopy 的区别是后者 Qt 仍要上传一次；开启时会连带打开 zeroCopy（QML 只有挂了渲染项才能呈现）。
    Q_PROPERTY(bool gpuZeroCopy READ gpuZeroCopy NOTIFY zeroCopyChanged)
    Q_PROPERTY(bool running READ running NOTIFY runningChanged)
    Q_PROPERTY(QString viewerPath READ viewerPath CONSTANT)
    // 上次会话的参数与常用设备存 QSettings，下次启动直接回填（远程控制里地址是最容易打错的一项）。
    Q_PROPERTY(QString lastAddress READ lastAddress NOTIFY settingsChanged)
    Q_PROPERTY(QString presenceServiceUrl READ presenceServiceUrl NOTIFY settingsChanged)
    Q_PROPERTY(QString lastCodec READ lastCodec NOTIFY settingsChanged)
    Q_PROPERTY(int lastMaxKbps READ lastMaxKbps NOTIFY settingsChanged)
    Q_PROPERTY(int lastFps READ lastFps NOTIFY settingsChanged)
    Q_PROPERTY(int lastOutput READ lastOutput NOTIFY settingsChanged)
    // 常用设备给 QML 的是「换行拼接字符串 + 计数」，不是 QStringList：Qt 6.8 里 QML 读 QStringList 属性会抛 RangeError: Sequence length out of range，随后访问违例。
    Q_PROPERTY(QString deviceList READ deviceList NOTIFY devicesChanged)
    Q_PROPERTY(int deviceCount READ deviceCount NOTIFY devicesChanged)
    // 局域网扫描是否进行中（按钮据此变灰，避免连点起一堆 viewer 进程）。
    Q_PROPERTY(bool scanning READ scanning NOTIFY scanningChanged)
    // 文件发送进度：进度按「已发出」算（协议没有逐块确认），100% 只是本地发完，最终成败仍看 FileResult。
    Q_PROPERTY(bool uploadActive READ uploadActive NOTIFY uploadChanged)
    Q_PROPERTY(QString uploadName READ uploadName NOTIFY uploadChanged)
    Q_PROPERTY(int uploadPercent READ uploadPercent NOTIFY uploadChanged)
    Q_PROPERTY(QString uploadDetail READ uploadDetail NOTIFY uploadChanged)
    // 画面原始像素尺寸：鼠标坐标必须按它换算，直接拿窗口坐标注入会整体偏移（越靠边越明显）。
    Q_PROPERTY(int frameWidth READ frameWidth NOTIFY statsChanged)
    Q_PROPERTY(int frameHeight READ frameHeight NOTIFY statsChanged)
    // 本地播放音量（0..=100）：只影响本端，不改被控端码流；持久化到设置，否则每次启动都要重调。
    Q_PROPERTY(int volume READ volume NOTIFY volumeChanged)
    // 正在录制：状态来自控制端回报的真实记录器（磁盘写失败时记录器会自停，按钮必须跟着回到未录制）。
    Q_PROPERTY(bool recording READ recording NOTIFY recordingChanged)
    // 回放进度来自控制端状态行（positionMs/durationMs）：「播放到哪儿」只有一份真相，外壳不自己数帧。
    Q_PROPERTY(bool playMode READ playMode NOTIFY playChanged)
    Q_PROPERTY(int playPositionMs READ playPositionMs NOTIFY playChanged)
    Q_PROPERTY(int playDurationMs READ playDurationMs NOTIFY playChanged)
    Q_PROPERTY(bool playPaused READ playPaused NOTIFY playChanged)
    // ---- 首页三栏（我的设备 / 局域网发现 / 最近连接）需要的最小暴露 ---- 每行一条、字段用制表符分隔，QML split("\t") 就能用（原因见 deviceList）。
    Q_PROPERTY(QString deviceInfoList READ deviceInfoList NOTIFY devicesChanged)
    /// 局域网发现：最近一次扫描到的 地址 \t 名字。
    Q_PROPERTY(QString discoveredInfoList READ discoveredInfoList NOTIFY devicesChanged)
    /// 最近连接：地址 \t 名字 \t Unix 秒（最近的在前）。
    Q_PROPERTY(QString recentInfoList READ recentInfoList NOTIFY devicesChanged)
    /// 当前会话的地址；空串表示没有活动会话（首页据此高亮卡片）。
    Q_PROPERTY(QString activeAddress READ activeAddress NOTIFY activeChanged)
    /// 最近一次失败的给用户看的原因（中文、已翻译）；只写「出错」用户不知道该改什么。
    Q_PROPERTY(QString lastError READ lastError NOTIFY lastErrorChanged)
    Q_PROPERTY(QString offlineReturn READ offlineReturn NOTIFY offlineReturnChanged)
    Q_PROPERTY(QString windowsSessionsJson READ windowsSessionsJson NOTIFY windowsSessionsChanged)
    Q_PROPERTY(bool windowsSessionPending READ windowsSessionPending NOTIFY windowsSessionsChanged)
    /// 本次会话怎么连上的（状态行的 route）：local / linkcode / account / relay / relay-turn；空串表示还没报，界面此时不该猜路线。
    Q_PROPERTY(QString route READ route NOTIFY routeChanged)
    /// route 的中文短语（局域网直连 / 连接码 / 账号信令 / 中继 / TURN 中继）；未知取值给空串，不显示 "unknown" 这种给开发者看的词。
    Q_PROPERTY(QString routeLabel READ routeLabel NOTIFY routeChanged)
    /// 失败后的「下一步做什么」一句话，按错误分类给出；与 lastError 分开：前者说发生了什么，这句说现在该做什么。
    Q_PROPERTY(QString lastErrorHint READ lastErrorHint NOTIFY lastErrorChanged)
    /// 控制端连不上、正在按退避重试：状态仍是 connecting，但界面必须摆出原因/下一步并标注「正在重试」，否则就是一个永远转圈的「连接中」。
    Q_PROPERTY(bool retrying READ retrying NOTIFY retryingChanged)
    /// 连接模式：pair（手输地址/连接码）或 account（登录账号选设备），存 QSettings 的 connection/mode；切换不动身份文件与设备列表。
    Q_PROPERTY(QString connectionMode READ connectionMode NOTIFY connectionModeChanged)
    /// 会话进行中禁止切换：控制端进程在跑（连接中/已连接/回放）就锁住，判断直接绑 runningChanged。
    Q_PROPERTY(bool connectionModeLocked READ connectionModeLocked NOTIFY runningChanged)
    /// 最近一次连接的完整计划（控制端 stderr 的 route_plan）与逐条尝试/失败摘要；IPC 状态行只有最终 route，没有这些过程。
    Q_PROPERTY(QString routePlanText READ routePlanText NOTIFY routeDetailChanged)
    Q_PROPERTY(QString routeTraceText READ routeTraceText NOTIFY routeDetailChanged)
    /// 已信任设备（控制端身份目录下的 devices.json，字段见 crates/hrafnspan-linkcode/src/trust.rs）：地址 \t 名字 \t 最后连接 Unix 秒 \t 指纹。
    /// 首页「已信任设备」按它出卡片，点卡片用 last_addr 直连（连接码只有 10 分钟，卡片要能一直点）。
    Q_PROPERTY(QString trustedInfoList READ trustedInfoList NOTIFY trustChanged)

public:
    explicit ViewerBridge(FrameImageProvider *provider, QString viewerPath, QObject *parent = nullptr);
    ~ViewerBridge() override;

    QString state() const { return m_state; }
    bool showRemoteCursor() const;
    void setShowRemoteCursor(bool visible);
    QVariantMap remoteCursor() const { return m_remoteCursor; }
    QString sessionStage() const { return m_sessionStage; }
    QString sessionStageText() const { return m_sessionStageText; }
    int sessionStageCode() const { return m_sessionStageCode; }
    int sessionStageElapsedMs() const { return m_sessionStageElapsedMs; }
    int fps() const { return m_fps; }
    int mbps() const { return m_mbps; }
    int gaps() const { return m_gaps; }
    int decodeErrors() const { return m_decodeErrors; }
    QString resolution() const { return m_resolution; }
    QString latency() const { return m_latency; }
    QString e2eText() const { return m_e2eText; }
    QString latencyDetail() const { return m_latencyDetail; }
    bool latencySameHost() const { return m_latencySameHost; }
    int fecRecovered() const { return m_fecRecovered; }
    bool remoteLocked() const { return m_remoteLocked; }
    bool captureWaiting() const { return m_captureWaiting; }
    QString remoteNotice() const { return m_remoteNotice; }
    bool remoteNoticeWarn() const { return m_remoteNoticeWarn; }
    QString statsHistory() const { return m_history.join(QLatin1Char(10)); }
    QString outputsJson() const { return m_outputsJson; }
    QString displayModesJson() const { return m_displayModesJson; }
    QString originalDisplayModesJson() const { return m_originalDisplayModesJson; }
    QString displayModeError() const { return m_displayModeError; }
    QVariantMap displayScale() const { return m_displayScale; }
    int jitterUs() const { return m_jitterUs; }
    quint64 frameCount() const { return m_frameCount; }
    bool zeroCopy() const { return m_zeroCopy; }
    bool shmFrame() const { return m_shmActive; }
    bool gpuZeroCopy() const { return m_gpuZeroCopy; }
    // 已经真的用共享纹理上屏过（不是「发过 gpu 对象」）：验收脚本据此断言第二段生效。
    bool gpuFrameActive() const { return m_gpuActive; }
    QString frameUrl() const;
    bool running() const;
    QString viewerPath() const { return m_viewerPath; }
    QString lastAddress() const { return m_lastAddress; }
    QString presenceServiceUrl() const;
    QString lastCodec() const { return m_lastCodec; }
    int lastMaxKbps() const { return m_lastMaxKbps; }
    int lastFps() const { return m_lastFps; }
    QString encoderSettingsText() const { return m_encoderSettingsText; }
    int lastOutput() const { return m_lastOutput; }
    QStringList devices() const { return m_devices; }
    // 显示用：有设备名就显示「名字 地址」，没有就只显示地址；QML 只看到换行拼接的字符串。
    QString deviceList() const;
    // 第 index 条设备真正的连接地址：显示文本里可能带名字，所以由 C++ 给出。
    Q_INVOKABLE QString deviceAddress(int index) const;
    // 首页三栏的原始数据（每行一条、字段用制表符分隔，见上面的 Q_PROPERTY 注释）。
    QString deviceInfoList() const;
    QString discoveredInfoList() const;
    QString recentInfoList() const;
    QString activeAddress() const { return m_activeAddress; }
    QString lastError() const { return m_lastError; }
    QString offlineReturn() const { return m_offlineReturn; }
    QString windowsSessionsJson() const { return m_windowsSessionsJson; }
    bool windowsSessionPending() const { return m_windowsSessionRequest != 0; }
    void setSessionBroker(bool enabled) { m_sessionBroker = enabled; }
    QString route() const { return m_route; }
    QString routeLabel() const { return m_routeLabel; }
    QString lastErrorHint() const { return m_lastErrorHint; }
    bool retrying() const { return m_retrying; }
    QString connectionMode() const { return m_connectionMode; }
    bool connectionModeLocked() const { return running(); }
    QString routePlanText() const { return m_routePlan; }
    QString routeTraceText() const { return m_routeTrace; }
    // 只给 --print-connection-mode 的断言行用：已保存设备数、已记住路线的设备数。
    int savedDeviceCount() const { return int(m_devices.size()); }
    int savedRouteCount() const { return int(m_lastRoutes.size()); }
    QString trustedInfoList() const { return m_trustedInfoList; }
    /// 设备卡标题的名字优先级：用户改名 > 控制端握手报来的名字 > 空串（QML 回落到地址）；四份清单共用一处，免得漂成四种说法。
    QString deviceDisplayName(const QString &address) const;
    Q_INVOKABLE QString deviceHost(const QString &address) const;
    /// 缩略图路径（%LOCALAPPDATA%\Hrafnspan\thumbs\<键>.png）；只返回确实存在的文件，给早了 QML 只会闪一下加载失败。
    QString deviceThumbPath(const QString &address) const;
    // 自动刷新发现结果：空闲时按固定间隔重扫（10 秒一次，够发现刚启动的被控端）。
    Q_PROPERTY(bool autoScan READ autoScan NOTIFY autoScanChanged)
    int deviceCount() const { return int(m_devices.size()); }
    bool scanning() const { return m_scanning; }
    bool autoScan() const { return m_autoScan; }
    Q_INVOKABLE void setAutoScan(bool on);
    // 切换连接模式（pair|account）；返回 false 表示取值非法或会话进行中（自动化入口也走同一个方法）。
    Q_INVOKABLE bool setConnectionMode(const QString &mode);
    Q_INVOKABLE bool setPresenceServiceUrl(const QString &value);
    bool uploadActive() const { return m_uploadActive; }
    QString uploadName() const { return m_uploadName; }
    int uploadPercent() const { return m_uploadPercent; }
    QString uploadDetail() const;
    int frameWidth() const { return m_frameWidth; }
    int frameHeight() const { return m_frameHeight; }
    int volume() const { return m_volume; }
    bool recording() const { return m_recording; }
    bool playMode() const { return m_playMode; }
    int playPositionMs() const { return m_playPositionMs; }
    int playDurationMs() const { return m_playDurationMs; }
    bool playPaused() const { return m_playPaused; }
    // 客户端身份文件（--identity）：自动化指到本轮临时目录，旁边的 tls-pins 一起隔离，不会被上一轮旧指纹卡住。
    void setIdentityPath(const QString &path) { m_identityPath = path; }
    QString identityPath() const { return m_identityPath; }

    // 探测 STUN 出口地址：跑一次 --probe-stun <server>，从 stdout 的 mapped=ip:port 取结果；同步等待最多 5 秒，超时杀掉进程返回空串。
    // 不自己实现 STUN：候选地址生成规则在 Rust 侧（hrafnspan-relay 的 PunchConfig），外壳再写一份只会两边漂移；error 非空时写入中文失败原因。
    QString probeStun(const QString &server, QString *error = nullptr);

public slots:
    // 拉起控制端；pairCode 只在首次配对时用（被控端日志里那 8 位数字），空表示用已保存身份免码登录；参数不给默认值，moc 按参数个数匹配。
    Q_INVOKABLE void start(const QString &address, const QString &codec, int fps, int maxKbps,
                           const QString &pairCode);
    // 账号设备直连：只给设备 id，控制端用已保存账号会话建信令会话、取服务端中继与短期 token；外壳不碰密码、不自己发 HTTP。
    Q_INVOKABLE void startAccountSession(const QString &deviceId, const QString &codec, int fps,
                                         int maxKbps);
    // 连接码连接（OR1-…）：码里已带候选地址与对端公钥指纹，不再填地址；控制端先核对指纹、不符就断开——这是连接码唯一的安全价值。
    Q_INVOKABLE void connectWithLinkCode(const QString &text);
    Q_INVOKABLE QString offlineReturnQr(int size = 480) const;
    Q_INVOKABLE void copyOfflineReturn();
    Q_INVOKABLE void selectWindowsSession(int index);
    // 重读 trust 清单（首页「已信任设备」用；连上之后清单会变，QML 打开页面时刷一次）。
    Q_INVOKABLE void refreshTrust();
    Q_INVOKABLE void stop();
    Q_INVOKABLE void disconnectSession();
    Q_INVOKABLE void reconnectSession(const QString &codec = QString());

    // 会话中的控制命令统一走控制端 stdin（每行一条 JSON）：管道随进程生命周期关闭，也没有防火墙/鉴权问题。
    Q_INVOKABLE void setBitrate(int kbps);
    /// 会话内调整采集帧率（1..=120）：被控端只重排节奏，不重建采集器。
    Q_INVOKABLE void setFps(int fps);
    Q_INVOKABLE QVariantMap deviceQuality(const QString &address) const;
    Q_INVOKABLE void setDefaultQuality(int fps, int kbps);
    Q_INVOKABLE void setDefaultCodec(const QString &codec);
    Q_INVOKABLE void requestKeyframe();
    // 发送单个文件或整个目录（控制端内部串行排队，不会同时抢通道）。
    Q_INVOKABLE void sendFile(const QString &path);
    Q_INVOKABLE void sendTree(const QString &path);
    // 按路径判断文件/目录再发：QML 拖放只需要调这一个入口。
    Q_INVOKABLE void sendPath(const QString &path);
    // 取消当前发送项并清空后续队列（发送端没有取消帧，在途字节可能仍会落盘）。
    Q_INVOKABLE void cancelTransfer();
    // 在资源管理器里打开本地文件所在目录（会话页「已发送」卡片用）。
    Q_INVOKABLE void revealPath(const QString &path);
    // 切换被控端采集的显示器（0 起）；被控端不声明该能力时会被忽略并回日志。
    Q_INVOKABLE void setOutput(int index);
    // 按显示器序号切分辨率/刷新率（刷新率 0 = 沿用当前）；只发请求，结果由状态行 displayModeResult 回来（成功与拒绝都有）。
    Q_INVOKABLE void setDisplayMode(int output, int width, int height, int refreshHz, bool followController = false);
    Q_INVOKABLE void followHostDisplayMode(int output, int width, int height, int refreshHz);
    // 重新请求模式表：打开画质抽屉时刷新一次，避免显示上一次会话的旧列表。
    Q_INVOKABLE void requestDisplayModes();
    Q_INVOKABLE void setDisplayScale(int output, int percent = 0);
    Q_INVOKABLE QVariantMap controllerResolution() const;
    Q_INVOKABLE void revokePairing();
    // 调整本地音量（0..=100）：会话中走控制端 stdin，会话前只记下来当启动参数。
    Q_INVOKABLE void setVolume(int level);
    // 会话中随时开始/停止录制；路径由控制端决定（默认落在用户 LOCALAPPDATA），外壳只需要知道「现在是否在录」。回放会先停掉当前会话。
    Q_INVOKABLE void playFile(const QString &path);
    // 拖动进度（毫秒）：控制端会退到该时间点之前最近的关键帧。
    Q_INVOKABLE void seekPlayback(int ms);
    /// 回放暂停/继续（只对 --play 模式有效）。
    Q_INVOKABLE void pausePlayback(bool on);
    /// 回放单步：+1 下一帧，-1 上一帧；会顺带进入暂停。
    Q_INVOKABLE void stepPlayback(int delta);
    Q_INVOKABLE void startRecording();
    Q_INVOKABLE void stopRecording();
    // 坐标是画面像素坐标（QML 用画面矩形换算好再送进来），不是窗口坐标：缩放后错用会让光标整体偏移。
    Q_INVOKABLE void mouseMove(int x, int y);
    Q_INVOKABLE void mouseButton(int button, bool press, int x, int y);
    Q_INVOKABLE void mouseWheel(int delta, int x, int y);
    // vk/scan 是 Windows 虚拟键码与扫描码，Qt 的 nativeVirtualKey/nativeScanCode 直接对应。
    Q_INVOKABLE void keyEvent(int vk, int scan, bool extended, bool press);
    // 文本注入：IME 上屏、粘贴、emoji 都走这条，不经过键盘布局；与 keyEvent 分开是必要的，中文没有对应按键。
    Q_INVOKABLE void sendText(const QString &text);
    // 把 QML 渲染项（VideoSurface）接上：直传路径把槽地址交给它，渲染线程在 updatePaintNode 里上传纹理；QML 组件完成时调一次。
    Q_INVOKABLE void attachVideoItem(QObject *item);
    // 直传开关（--zero-copy on|off）；关闭时走原来的 QImage 拷贝路径。
    Q_INVOKABLE void setZeroCopy(bool on);
    // GPU 零拷贝开关（--gpu-zerocopy on|off）：会一起打开 setZeroCopy，因为 GPU 帧也要靠 QML 渲染项才能呈现。
    void setGpuZeroCopy(bool on);

    // 从常用设备里删掉一条（地址写错了、或者机器已经不用了）。
    Q_INVOKABLE void forgetDevice(const QString &address);
    // 收进「我的设备」（发现卡片、账号页设备卡都走这条）；返回 true 表示新加入，已在表里只更新名字并返回 false。
    Q_INVOKABLE bool addDevice(const QString &address, const QString &name = QString());
    // 改名存 QSettings 的 devices/names；地址不在表里返回 false，不猜用户想改哪台；空串等于清掉名字。
    Q_INVOKABLE bool renameDevice(const QString &address, const QString &name);
    // 清空「我的设备」（列表、名字、上次路线），返回删掉的条数；不碰控制端身份目录里的 devices.json——删它等于把免码登录凭据一起作废。
    Q_INVOKABLE int forgetAllDevices();
    // 异步扫描（控制端 --discover），扫到的地址并入常用设备；必须异步，等满超时会卡死 UI 线程。
    Q_INVOKABLE void scanDevices();

signals:
    void offlineReturnChanged();
    void windowsSessionsChanged();
    void stateChanged();
    void sessionStageChanged();
    // 连接模式变了（设置页开关、或 --set-connection-mode 自动化入口）。
    void connectionModeChanged();
    void statsChanged();
    void frameCountChanged();
    void runningChanged();
    void settingsChanged();
    void remoteCursorChanged();
    void devicesChanged();
    // 活动会话地址变化（首页卡片高亮、会话页标题用）。
    void activeChanged();
    void scanningChanged();
    void autoScanChanged();
    void uploadChanged();
    // 文件传输事件（file_begin/file_progress/file_done）独立成信号：状态行每秒一次，拖放进度需要 200 ms 级。
    void transferEvent(const QVariantMap &event);
    void volumeChanged();
    void recordingChanged();
    void playChanged();
    // 显示器列表更新（JSON 变了才发，避免每秒刷 QML）。
    void outputsChanged();
    // 模式表或最近一次切换结果变化（同样是变了才发）。
    void displayModesChanged();
    // 扫描结束（无论有没有新设备），供 QML 恢复按钮状态、提示结果。
    void scanFinished(int found);
    // 供 QML 直接显示的错误文案（进程异常退出、viewer 不存在等）。
    void failed(const QString &message);
    void lastErrorChanged();
    void retryingChanged();
    // 连接路线变了（connecting 先报计划、connected 再报事实，掉线重连可能换一条路）。
    void routeChanged();
    // 连接计划/尝试记录变了（与 routeChanged 分开：这些是过程信息，掉线后仍值得留着）。
    void routeDetailChanged();
    // 直传开关或共享内存通道状态变了（QML 据此切换渲染项与 Image）。
    void zeroCopyChanged();
    // trust 清单内容变了（连上新设备、或用户手动刷新）。
    void trustChanged();

private slots:
    void onReadyRead();
    // 共享内存没有消息通知，只能按帧率轮询序号（8 ms 一次，代价是读 8 字节）。
    void pollShm();
    void onStderr();
    void onFinished(int exitCode, QProcess::ExitStatus status);
    void onScanFinished(int exitCode, QProcess::ExitStatus status);

private:
    // start / connectWithLinkCode 的共同实现：两者只在「地址还是连接码」上不同，其余参数（编码/帧率/码率/身份/音量/IPC 开关）必须完全一致，否则两条路径会悄悄漂移。
    void startInternal(const QString &address, const QString &linkCode, const QString &codec,
                       int fps, int maxKbps, const QString &pairCode,
                       const QString &accountTarget = QString());
    // 统一的失败出口：记录「给用户看的原因」、发信号、打一行日志。
    void fail(const QString &message);
    // 连接码会话连上之后，从 trust 清单取回对端真实地址（码里没有明文地址）。
    void adoptLinkCodeAddress(const QString &reportedAddress = {});
    void reloadTrust();
    QString trustStorePath() const;
    // 把一条命令写成 JSON 行送进子进程；没在跑就只是记日志。
    void sendCommand(const QByteArray &line);
    // 键鼠事件统一从这里出去：计数 + 采样日志，避免逐条打印把日志撑爆。
    void sendInput(const QJsonObject &event);
    void consume();
    void handleStatus(const QByteArray &json);
    void handleFrame(const QByteArray &payload);
    void updateFrameSize(int width, int height);
    // 控制端状态行里的 gpu 对象（解码器导出的共享纹理描述）。
    void handleGpuStatus(const QJsonObject &gpu);
    // 打开/关闭共享内存通道；名字来自控制端状态行里的 shm 对象。
    bool openShm(const QString &name);
    void closeShm();
    void setState(const QString &state);
    // 写入路线（只在变化时发信号）：route 由状态行每秒带一次，无条件发会刷 QML。
    void setRoute(const QString &route);
    // 从控制端 stderr 的一行里提取 route_plan / route_attempt / route_failed；tracing 是 key="value" 格式，值里可能有空格与中文，所以按引号切。
    void ingestRouteLogLine(const QString &line);
    // 连接成功后把这一台的上次路线记进 devices/routes（首页卡片显示「上次走的哪条路」）。
    void rememberRouteForActive();
    void persistRoutes();
    void loadSettings();
    // 把这次用的参数写回磁盘；地址同时进常用设备列表（去重、最近优先）。
    void saveSession(const QString &address, const QString &codec, int fps, int maxKbps);
    void rememberDevice(const QString &address, const QString &name = QString());
    // ---- 设备名与缩略图 ---- 对端握手报来的名字单独记账，不写进 m_names：用户改过的名字不能被握手覆盖，握手名也不该冒充用户输入。
    void setPeerDeviceName(const QString &name);
    void persistPeerNames();
    // 缩略图键：能拿到指纹就用指纹（同一台机器换地址/端口还是同一张图），否则退回地址；冒号等非文件名字符一律换掉（Windows 文件名不许有 ':'）。
    QString thumbKeyFor(const QString &address, const QString &fingerprint = QString()) const;
    // 键 → 已存在的缩略图路径（文件不在时返回空串）。
    QString thumbPathForKey(const QString &key) const;
    QString thumbsDir() const;
    // 连上后抓一张、之后每 30 秒一张；缩放留在主线程（像素只在那一瞬间有效），PNG 编码与写盘交给 QtConcurrent，主线程做磁盘 IO 会掉帧。
    void maybeCaptureThumb(const QImage &frame);
    // 现在该不该抓一张（节流 + 上一张还在写 + 是否真的连着）；单拎出来是因为直传路径要先问一句再决定是否整帧拷贝，否则每帧白花 33 MB。
    bool thumbDue() const;
    void onThumbSaved();
    // 记一条「最近连接」（时间戳进 QSettings，首页按它显示相对时间）。
    void rememberRecent(const QString &address);
    void setScanning(bool value);
    // 所有顶层窗口都不可见/最小化时为 true：这时候读帧没有意义（见 pollShm）。
    static bool windowsIdle();

    FrameImageProvider *m_provider = nullptr;
    // 设置落点：默认 %APPDATA%\Hrafnspan\Shell.ini；设了 HRAFNSPAN_SETTINGS 就用它（验证脚本靠它隔离，不动真实用户配置）。
    std::unique_ptr<QSettings> m_settings;
    QVariantMap m_remoteCursor;
    QProcess m_proc;
    std::unique_ptr<QTemporaryDir> m_offlineDir;
    QString m_offlineReturn;
    QString m_sessionAddress;
    QString m_sessionLinkCode;
    QString m_sessionPairCode;
    QString m_sessionAccountTarget;
    bool m_sessionSuspended = false;
    QString m_windowsSessionsJson = QStringLiteral("[]");
    quint32 m_windowsSessionRequest = 0;
    bool m_sessionBroker = false;
    QByteArray m_buffer;
    QByteArray m_stderrBuffer;
    QString m_viewerPath;
    // 空表示用控制端自己的默认身份（%LOCALAPPDATA%\Hrafnspan\client.bin）。
    QString m_identityPath;
    QString m_state = QStringLiteral("disconnected");
    QString m_resolution = QStringLiteral("—");
    // 会话阶段（见 Q_PROPERTY 注释）；空串 = 老控制端没发过这类事件。
    QString m_sessionStage;
    QString m_sessionStageText;
    int m_sessionStageCode = -1;
    int m_sessionStageElapsedMs = 0;
    int m_fps = 0;
    int m_mbps = 0;
    int m_gaps = 0;
    int m_decodeErrors = 0;
    QString m_latency = QStringLiteral("—");
    QString m_e2eText = QStringLiteral("—");
    QString m_latencyDetail;
    bool m_latencySameHost = false;
    // 端到端只打一条日志：自动化要断言这个数字真的来自 viewer，不需要每秒刷屏。
    bool m_e2eLogged = false;
    int m_fecRecovered = 0;
    bool m_remoteLocked = false;
    bool m_captureWaiting = false;
    QString m_remoteNotice;
    bool m_remoteNoticeWarn = false;
    quint64 m_frameCount = 0;

    // 持久化状态（QSettings）：最后一次成功填进输入框的参数 + 常用设备列表。
    QString m_lastAddress = QStringLiteral("127.0.0.1:9500");
    QString m_lastCodec = QStringLiteral("h264");
    int m_lastMaxKbps = 8000;
    int m_lastFps = 60;
    QString m_encoderSettingsText;
    int m_lastOutput = 0;
    QStringList m_devices;
    // 地址 → 设备名（用户改名，或扫描时拿到）；只用于显示，不参与连接。
    QHash<QString, QString> m_names;
    // 地址 → 对端握手报来的名字（HelloAck.device_name，见 crates/hrafnspan-client）；与 m_names 分开，让用户改名始终压过对端自称。
    QHash<QString, QString> m_peerNames;
    // 缩略图节流：m_thumbArmed 表示本次会话已抓过至少一张（首帧立抓），watcher 保证同一时刻只有一张在写。
    QElapsedTimer m_thumbClock;
    bool m_thumbArmed = false;
    QFutureWatcher<QString> *m_thumbWatcher = nullptr;
    // 首页用的三份视图数据：最近一次扫描看到的地址、扫描结果明细、最近连接时间。
    QSet<QString> m_lastSeen;
    QList<QPair<QString, QString>> m_discovered;
    QList<QPair<QString, qint64>> m_recent;
    QString m_activeAddress;
    // 最近一次失败的中文原因（见 Q_PROPERTY 注释）。
    QString m_lastError;
    // 失败原因下面的「下一步」一句；空串表示这类错误没有额外建议。
    QString m_lastErrorHint;
    // 正在重试：由 route_failed 置起，进入 connected/error/disconnected 或新会话时清掉。
    bool m_retrying = false;
    // 连接路线（IPC route）与它给人的中文短语；只认最新一条。
    QString m_route;
    QString m_routeLabel;
    // 连接计划与尝试记录（来自控制端 stderr，见 ingestRouteLogLine）。
    QString m_routePlan;
    QString m_routeTrace;
    QStringList m_routeAttempts;
    // pair / account（QSettings connection/mode）。
    QString m_connectionMode = QStringLiteral("pair");
    // 地址 → 上次成功走的路由枚举（devices/routes），只用于首页卡片展示。
    QHash<QString, QString> m_lastRoutes;
    // 本次会话是不是连接码拉起来的：码里没有明文地址，连上后要从 trust 清单补回来。
    bool m_linkCodeMode = false;
    // 连接码被判定无效、原因已显示：进程随后被杀，onFinished 不能再补一条「退出码 1」把真正原因盖掉。
    bool m_rejectedReasonShown = false;
    // trust 清单的紧凑视图（地址\t名字\t秒\t指纹），QML 只做 split。
    QString m_trustedInfoList;
    bool m_autoScan = false;
    QTimer *m_scanTimer = nullptr;
    // 自动刷新间隔（0 = 关闭）与通道选择，取值规则见 viewer_bridge.cpp 的 scanCadence()。
    int m_scanIntervalMs = 10000;
    bool m_scanFast = false;

    // 扫描用的独立进程：与主控制端分开，扫描时不会再顺手连上一台。
    QProcess m_scan;
    QByteArray m_scanBuffer;
    bool m_scanning = false;
    // 上一拍到期时上一轮扫描还没退：记下来，扫完立刻补一次（否则「间隔 2 s、一轮 2.7 s」会整拍丢掉）。
    bool m_scanPending = false;
    // 记一轮扫描的实际耗时（日志要打），也是「间隔 < 一轮耗时」诊断的证据。
    QElapsedTimer m_scanClock;
    // 文件发送进度（会话期内有效，State 变成 disconnected/error 时清零）。
    bool m_uploadActive = false;
    QString m_uploadName;
    int m_uploadPercent = 0;
    qint64 m_uploadSent = 0;
    qint64 m_uploadTotal = 0;
    // 共享内存帧通道：控制端把每帧写进命名内存，外壳按序号轮询读取，省掉管道两侧的整帧拷贝（1080p60 是 500 MB/s）。
    std::unique_ptr<FrameShmReader> m_shm;
    QTimer *m_shmTimer = nullptr;
    QString m_shmName;
    // 直传渲染项与映射锁：读像素在渲染线程、解除映射在 GUI 线程，两边都拿这把锁，保证不会在已 unmap 的内存上读。
    FrameItem *m_videoItem = nullptr;
    QMutex m_shmMapMutex;
    bool m_zeroCopy = false;
    bool m_shmActive = false;
    // GPU 零拷贝：开关、已生效、同步守门员。
    bool m_gpuZeroCopy = false;
    bool m_gpuActive = false;
    // 严格递增守门员：seq 不比它大的状态行直接跳过（重复/乱序/旧帧）。
    quint64 m_gpuLastSeq = 0;
    quint64 m_gpuDropped = 0;
    quint64 m_gpuAccepted = 0;
    // 控制端在发 gpu 对象但外壳没开开关：只提醒一次，不必每帧刷。
    bool m_gpuIgnoredLogged = false;
    // 双代际确认（可选，HRAFNSPAN_GPU_DOUBLE_GEN=1）：收到下一帧的 seq 才放行上一帧，把「正在被写的那块」排除一个帧周期，代价是 +1 帧延迟。
    // 它不提供内核保证；生产端报了 keyed-mutex 时直接放行（内核锁已经是真同步）。
    bool m_gpuDoubleGen = false;
    // 同步模式只在切换时打一行日志（keyed-mutex / seq 降级）。
    QString m_gpuSyncMode;
    GpuFrameInfo m_gpuQueue[2];
    int m_gpuQueued = 0;
    // 画面原始尺寸（来自状态行）；0 表示还没收到首帧。
    int m_frameWidth = 0;
    int m_frameHeight = 0;
    bool m_haveFrameSize = false;
    // 音量既进命令行（--volume，决定首帧之前的电平）也进会话内命令（{"cmd":"volume"}，会话中随时改）。
    int m_volume = 100;
    // 录制状态（来自控制端状态行）。
    bool m_recording = false;
    bool m_playMode = false;
    int m_playPositionMs = 0;
    int m_playDurationMs = 0;
    bool m_playPaused = false;
    QString m_playPath;
    // 回放进度日志的上一秒：每秒一条足够看出「在走」，逐帧打会淹掉日志。
    int m_playLoggedSec = -1;
    // 显示器列表的紧凑 JSON（[{index,label}]），QML 自己解析。
    QString m_outputsJson = QStringLiteral("[]");
    // 模式表的紧凑 JSON；"[]" 表示对端没声明能力（对端未协商能力）。
    QString m_displayModesJson = QStringLiteral("[]");
    QString m_originalDisplayModesJson = QStringLiteral("[]");
    QString m_displayModeError;
    QVariantMap m_displayScale;
    int m_managementSequence = 0;
    int m_scaleQueryRequest = 0;
    QString m_displayProfileKey;
    bool m_displayProfileRestored = false;
    int m_savedScaleRequest = 0;
    int m_restoreDisplayScale = 0;
    QVariantList m_requestedDisplayMode;
    int m_revokeRequest = 0;
    QString m_revokeAddress;
    int m_jitterUs = 0;
    // 抖动只打第一条非零样本：它每秒都在变，持续打会把状态日志刷满。
    bool m_jitterLogged = false;
    // 每秒一条 "fps,rttUs"，最多 60 条（多了把最旧的挤掉）。
    QStringList m_history;
    quint64 m_inputSent = 0;
    quint64 m_textSent = 0;
};
