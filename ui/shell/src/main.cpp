// Hrafnspan 桌面外壳入口：只做控制面（参数、状态、画面呈现），媒体面全在 Rust 进程——把 hrafnspan-viewer 作为子进程拉起，
// 经 --ipc-stdout 二进制帧读状态 JSON 与 BGRA 画面（每帧一次内存拷贝），解码/驱动崩溃不带走 UI 进程；
// 外观只认 RinUI（third_party/rinui），模块缺失或宿主加载失败回退 Qt Quick Controls 的 Main.qml；--screenshot <png> 首帧后抓图退出。

#include "account_bridge.h"
#include "frame_item.h"
#include "frame_provider.h"
#include "host_bridge.h"
#include "relay_bridge.h"
#include "theme_manager.h"
#include "tray_controller.h"
#include "viewer_bridge.h"
#include "viewer_launch.h"
#include "win_event_manager.h"

#include <QApplication>
#include <QIcon>
#include <QDir>
#include <QElapsedTimer>
#include <QFile>
#include <QFontDatabase>
#include <QFileInfo>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQuickStyle>
#include <QQuickWindow>
#include <QString>
#include <QStringList>
#include <QTimer>
#include <QtGlobal>

#include <algorithm>
#include <atomic>
#include <memory>

#ifdef Q_OS_WIN
#define NOMINMAX
#include <windows.h>
#endif

namespace {

// 冷启动时间线：从 main 第一行起算的单调毫秒数；外部只看到「窗口出现」，这几行用来区分卡在进程/Qt、RinUI、QML、首帧还是账号。
// 统一 ASCII 前缀 startup:，脚本按行断言，不依赖本地代码页。
struct StartupClock
{
    QElapsedTimer timer;
    StartupClock() { timer.start(); }
    qint64 ms() const { return timer.elapsed(); }
    void mark(const char *stage) const
    {
        qInfo("startup: %s t=%d ms", stage, int(timer.elapsed()));
    }
};

QString argValue(const QStringList &args, const QString &flag);

// 找 RinUI 模块根目录（其下有 RinUI/qmldir）：--rinui > HRAFNSPAN_RINUI > exe 同级 rinui/ > third_party/rinui。
QString resolveRinUiRoot(const QStringList &args)
{
    const QString fromArgs = argValue(args, QStringLiteral("--rinui"));
    if (!fromArgs.isEmpty()) {
        // 显式指定就只认它：目录里没有模块按「未安装」处理，不往后退，否则开发机上永远测不出回退路径。
        if (QFile::exists(fromArgs + QStringLiteral("/RinUI/qmldir")))
            return fromArgs;
        qWarning("--rinui 指定的目录不含 RinUI/qmldir：%s，按未安装 RinUI 处理", qPrintable(fromArgs));
        return {};
    }

    const QString fromEnv = qEnvironmentVariable("HRAFNSPAN_RINUI");
    if (!fromEnv.isEmpty() && QFile::exists(fromEnv + QStringLiteral("/RinUI/qmldir")))
        return fromEnv;

    const QString sibling = QCoreApplication::applicationDirPath() + QStringLiteral("/rinui");
    if (QFile::exists(sibling + QStringLiteral("/RinUI/qmldir")))
        return sibling;

#ifdef HRAFNSPAN_RINUI_DIR
    const QString sourceTree = QString::fromUtf8(HRAFNSPAN_RINUI_DIR);
    if (QFile::exists(sourceTree + QStringLiteral("/RinUI/qmldir")))
        return sourceTree;
#endif
    return {};
}

// 判断 RinUI 是否可用：直接看导入路径里有没有 RinUI/qmldir（模块也可能来自 Qt qml 目录或 QML_IMPORT_PATH）。
bool rinUiAvailable(const QQmlApplicationEngine &engine)
{
    const auto paths = engine.importPathList();
    for (const QString &dir : paths) {
        if (QFile::exists(dir + QStringLiteral("/RinUI/qmldir")))
            return true;
    }
    return false;
}

// 取 --xxx <value> 形式的参数值；没有时返回空串。
QString argValue(const QStringList &args, const QString &flag)
{
    const int i = args.indexOf(flag);
    if (i < 0 || i + 1 >= args.size())
        return {};
    const QString value = args.at(i + 1);
    // 下一个 token 本身是开关时不能当值：Start-Process 会丢掉空串参数，--pair-code 的「值」会变成 --identity。
    if (value.startsWith(QStringLiteral("--")))
        return {};
    return value;
}

// 构建目录候选：仓库 target/{debug,release} 与 I:/cargo-target/<任务>/{debug,release}；共享工作树里目录会搬家，不写死任务名，
// 多个时按 exe 修改时间取最新——最新构建的那份通常就是当前在验证的那份。
QStringList viewerBuildDirs()
{
    QStringList dirs;
    QDir up(QCoreApplication::applicationDirPath());
    for (int i = 0; i < 4; ++i) {
        if (!up.cdUp())
            break;
        for (const char *cfg : {"debug", "release"}) {
            const QString dir = up.absolutePath() + QStringLiteral("/target/") + QLatin1String(cfg);
            if (QFileInfo::exists(dir + QStringLiteral("/hrafnspan-viewer.exe")))
                dirs << dir;
        }
    }
    QDir cargo(QStringLiteral("I:/cargo-target"));
    const QStringList tasks = cargo.exists()
        ? cargo.entryList(QDir::Dirs | QDir::NoDotAndDotDot, QDir::Name)
        : QStringList();
    for (const QString &task : tasks) {
        for (const char *cfg : {"debug", "release"}) {
            const QString dir = cargo.absolutePath() + QLatin1Char('/') + task + QLatin1Char('/')
                + QLatin1String(cfg);
            if (QFileInfo::exists(dir + QStringLiteral("/hrafnspan-viewer.exe")))
                dirs << dir;
        }
    }
    return dirs;
}

// 测试注入：HRAFNSPAN_VIEWER_DIRS（分号分隔）替换默认构建目录，验收脚本据此证明查找顺序。
QStringList injectedViewerDirs()
{
    const QString raw = qEnvironmentVariable("HRAFNSPAN_VIEWER_DIRS");
    QStringList dirs;
    for (const QString &part : raw.split(QLatin1Char(';'), Qt::SkipEmptyParts))
        dirs << QDir::cleanPath(part.trimmed());
    return dirs;
}

// 找 hrafnspan-viewer.exe：外壳同目录（分发形态）> --viewer > 构建目录；HRAFNSPAN_VIEWER 是第二顺位旁路，命中时日志写 source=env。
// 找不到返回空串：不猜不存在的路径，让调用方把「用 --viewer 指定或先构建」说出来。
QString resolveViewerPath(const QStringList &args, QString *sourceOut = nullptr)
{
    auto hit = [sourceOut](const QString &path, const char *source) {
        if (sourceOut)
            *sourceOut = QString::fromLatin1(source);
        return path;
    };

    const QString sibling =
        QCoreApplication::applicationDirPath() + QStringLiteral("/hrafnspan-viewer.exe");
    if (QFileInfo::exists(sibling)) {
        const QString fromArgs = argValue(args, QStringLiteral("--viewer"));
        if (!fromArgs.isEmpty() && QDir::cleanPath(fromArgs) != QDir::cleanPath(sibling))
            qWarning("viewer: --viewer 指定了 %s，但同目录已有分发副本，用后者", qPrintable(fromArgs));
        return hit(sibling, "dir");
    }

    const QString fromArgs = argValue(args, QStringLiteral("--viewer"));
    if (!fromArgs.isEmpty())
        return hit(fromArgs, "arg");

    const QString fromEnv = qEnvironmentVariable("HRAFNSPAN_VIEWER");
    if (!fromEnv.isEmpty())
        return hit(fromEnv, "env");

    // 注入的列表按给定顺序（脚本断言用），默认列表按构建时间从新到旧。
    QStringList dirs = injectedViewerDirs();
    const bool injected = !dirs.isEmpty();
    if (!injected)
        dirs = viewerBuildDirs();
    if (!injected) {
        std::sort(dirs.begin(), dirs.end(), [](const QString &a, const QString &b) {
            const QFileInfo fa(a + QStringLiteral("/hrafnspan-viewer.exe"));
            const QFileInfo fb(b + QStringLiteral("/hrafnspan-viewer.exe"));
            return fa.lastModified() > fb.lastModified();
        });
    }
    for (const QString &dir : dirs) {
        const QString candidate = dir + QStringLiteral("/hrafnspan-viewer.exe");
        if (QFileInfo::exists(candidate))
            return hit(candidate, "build");
    }
    if (sourceOut)
        *sourceOut = QStringLiteral("none");
    return {};
}

// 找 hrafnspan-agent.exe：显式参数 > 环境变量 > 外壳同目录 > 开发机构建目录（与 viewer 同一套顺序）。
QString resolveAgentPath(const QStringList &args)
{
    const QString fromArgs = argValue(args, QStringLiteral("--agent"));
    if (!fromArgs.isEmpty())
        return fromArgs;

    const QString fromEnv = qEnvironmentVariable("HRAFNSPAN_AGENT");
    if (!fromEnv.isEmpty())
        return fromEnv;

    const QString sibling =
        QCoreApplication::applicationDirPath() + QStringLiteral("/hrafnspan-agent.exe");
    if (QFileInfo::exists(sibling))
        return sibling;

    return QStringLiteral("I:/cargo-target/hrafnspan/debug/hrafnspan-agent.exe");
}

// 抓根窗口到 PNG，失败只告警：窗口首次 map 可能撞上 DPI 重排/尺寸变化，第一帧是旧的，丢弃后 250ms 再抓才可靠。
void scheduleScreenshot(QQuickWindow *window, const QString &path, int delayMs)
{
    qInfo("screenshot: scheduled window=%p delay=%d", static_cast<void *>(window), delayMs);
    QTimer::singleShot(delayMs, window, [window, path]() {
        qInfo("screenshot: first grab begin");
        window->grabWindow();
        qInfo("screenshot: first grab end");
        QTimer::singleShot(250, window, [window, path]() {
            qInfo("screenshot: second grab begin");
            const QImage image = window->grabWindow();
            qInfo("screenshot: second grab end (%dx%d)", image.width(), image.height());
            if (image.isNull() || !image.save(path)) {
                qWarning("截图失败：%s", qPrintable(path));
            } else {
                qInfo("截图已保存：%s (%dx%d)", qPrintable(path), image.width(), image.height());
            }
            QCoreApplication::quit();
        });
    });
}

} // namespace

int main(int argc, char *argv[])
{
    // 时间线第一行：后续每个阶段都打 startup: 前缀，外部脚本据此拆解构成。
    StartupClock clock;

    // 用 QApplication 而非 QGuiApplication：托盘图标/菜单属 Qt Widgets（QSystemTrayIcon 内部建隐藏 QWidget，QGuiApplication 下直接 abort）。
    QApplication app(argc, argv);
    app.setWindowIcon(QIcon(QStringLiteral(":/brand/hrafnspan.ico")));
    clock.mark("qt-app");

    // 关窗口不等于退出：被控端可能还在等着被连，真正的退出来自托盘菜单，所以不能让 Qt 在最后一个窗口关闭时自动退出。
    app.setQuitOnLastWindowClosed(false);

    app.setApplicationName(QStringLiteral("Hrafnspan"));
    app.setOrganizationName(QStringLiteral("Hrafnspan"));
    app.setApplicationVersion(QStringLiteral(HRAFNSPAN_VERSION));

    // RinUI 的控件在 Basic 风格上重新实现，必须先固定风格再创建引擎。
    QQuickStyle::setStyle(QStringLiteral("Basic"));

    // 直传渲染项单独一个 URI：模块里的 QML 类型由 qt_add_qml_module 扫描生成，C++ 类型运行期注册更直接，也不用改构建规则。
    qmlRegisterType<FrameItem>("Hrafnspan.Video", 1, 0, "VideoSurface");

    QQmlApplicationEngine engine;
    clock.mark("qt-engine");

    // RinUI 用全局标识符访问这两个桥（theme.qml / WindowManager.qml），必须在 load 之前设成上下文属性，且生命周期覆盖整个应用。
    ThemeManager themeManager;
    // 无人值守截图：--theme light|dark 强制一套配色（不写注册表）；必须在 engine.load 之前生效，QML 一加载就读 get_theme()。
    if (const QString forced = argValue(app.arguments(), QStringLiteral("--theme"));
        !forced.isEmpty()) {
        themeManager.force_theme(forced);
    }
    WinEventManager winEvents;
    engine.rootContext()->setContextProperty(QStringLiteral("ThemeManager"), &themeManager);
    engine.rootContext()->setContextProperty(QStringLiteral("WinEventManager"), &winEvents);

    const QString rinuiRoot = resolveRinUiRoot(app.arguments());
    if (!rinuiRoot.isEmpty()) {
        engine.addImportPath(rinuiRoot);
        // 图标是字体图标，必须在第一次加载 QML 之前注册，否则首屏图标是方块。
        const QString iconFont =
            rinuiRoot + QStringLiteral("/RinUI/assets/fonts/FluentSystemIcons-Resizable.ttf");
        // 字体注册要读 1.5 MB 的 TTF 并建索引，单独计时。
        QElapsedTimer fontTimer;
        fontTimer.start();
        if (QFontDatabase::addApplicationFont(iconFont) < 0)
            qWarning("RinUI 图标字体注册失败：%s", qPrintable(iconFont));
        qInfo("startup: fonts t=%d ms (icon font %d ms)", int(clock.ms()), int(fontTimer.elapsed()));
        qInfo("RinUI: root=%s", qPrintable(rinuiRoot));
    } else {
        qWarning("RinUI 未找到：界面会退回基础外观（设置 HRAFNSPAN_RINUI 或 --rinui 指定目录）");
    }

    // 图像提供者由引擎接管所有权，ViewerBridge 只保留裸指针。
    auto *frames = new FrameImageProvider();
    engine.addImageProvider(QStringLiteral("hrafnspan"), frames);
    // --identity 交给控制端：外壳自己不落身份，只把路径透传下去。
    const QString identityPath = argValue(app.arguments(), QStringLiteral("--identity"));
    QString viewerSource;
    const QString viewerExe = resolveViewerPath(app.arguments(), &viewerSource);
    if (viewerExe.isEmpty()) {
        // 启动就把结论打出来；用户看到的提示与会话页/账号页共用同一句（viewerMissingMessage）。
        qWarning("viewer: source=none（%s）", qPrintable(viewerMissingMessage()));
    } else {
        qInfo("viewer: source=%s exists=%d path=%s", qPrintable(viewerSource),
              QFileInfo::exists(viewerExe), qPrintable(viewerExe));
    }
    ViewerBridge bridge(frames, viewerExe);
    bridge.setSessionBroker(app.arguments().contains(QStringLiteral("--session-broker")));
    const QString sessionChoice = argValue(app.arguments(), QStringLiteral("--select-windows-session"));
    if (!sessionChoice.isEmpty()) {
        bool valid = false;
        const int index = sessionChoice.toInt(&valid);
        if (valid && index >= 0 && index < 64) {
            auto consumed = std::make_shared<bool>(false);
            QObject::connect(&bridge, &ViewerBridge::windowsSessionsChanged, &bridge,
                [&bridge, index, consumed]() {
                    if (!*consumed && bridge.windowsSessionPending()) {
                        *consumed = true;
                        QTimer::singleShot(50, &bridge, [&bridge, index]() { bridge.selectWindowsSession(index); });
                    }
                });
        }
    }
    if (!identityPath.isEmpty())
        bridge.setIdentityPath(identityPath);

    // 自动扫描：空闲时按间隔重扫（HRAFNSPAN_SCAN_INTERVAL_MS 可覆盖）；直接调用、不套 singleShot——loadFromModule() 同步要 4~6 s，
    // 事件循环不转，singleShot 会被推迟，扫描本身是独立子进程、不依赖窗口建好，第一轮落在 0 s。
    if (app.arguments().contains(QStringLiteral("--auto-scan")))
        bridge.setAutoScan(true);
    // 连接模式两个自动化入口都走与设置页同一个 Q_INVOKABLE：--connection-mode <m> 启动时设成该模式（截图/回归用），
    // --set-connection-mode <m> 启动后切换一次、落盘、退出（verify-connection-mode.ps1 用）；两者都真的写进同一个设置项。
    {
        const QString modeArg = argValue(app.arguments(), QStringLiteral("--connection-mode"));
        if (!modeArg.isEmpty() && !bridge.setConnectionMode(modeArg))
            qWarning("connection mode: startup set failed value=%s", qPrintable(modeArg));
        const QString switchArg = argValue(app.arguments(), QStringLiteral("--set-connection-mode"));
        if (!switchArg.isEmpty()) {
            QTimer::singleShot(250, &app, [&app, &bridge, switchArg]() {
                const bool ok = bridge.setConnectionMode(switchArg);
                // ASCII 断言行：脚本只看这一行，不用猜退出码含义。
                qInfo("connection mode switch: %s result=%d", qPrintable(switchArg), ok ? 1 : 0);
                QTimer::singleShot(200, &app, &QCoreApplication::quit);
            });
        }
    }
    // --print-connection-mode：重读落盘设置后报告模式、设备数、记住的路线数，然后退出。
    if (app.arguments().contains(QStringLiteral("--print-connection-mode"))) {
        QTimer::singleShot(250, &app, [&app, &bridge]() {
            qInfo("connection mode report: mode=%s locked=%d devices=%d routes=%d",
                  qPrintable(bridge.connectionMode()), bridge.connectionModeLocked() ? 1 : 0,
                  bridge.savedDeviceCount(), bridge.savedRouteCount());
            QCoreApplication::quit();
        });
    }
    // 共享内存直传默认关：4K 合成源上它把整帧 memcpy 换成 createTextureFromImage，后者自己也要拷像素进上传缓冲区，端到端没有净收益；
    // --zero-copy on 打开做对照，也是将来接真零拷贝的地基。
    const QString zeroCopyArg = argValue(app.arguments(), QStringLiteral("--zero-copy"));
    if (zeroCopyArg.compare(QLatin1String("on"), Qt::CaseInsensitive) == 0) {
        bridge.setZeroCopy(true);
    } else if (!zeroCopyArg.isEmpty() && zeroCopyArg.compare(QLatin1String("off"), Qt::CaseInsensitive) != 0) {
        qWarning("--zero-copy 只认 on/off（收到 \"%s\"），按默认 off 处理", qPrintable(zeroCopyArg));
    }
    qInfo("zero-copy: %s (surface attached by QML)", bridge.zeroCopy() ? "on" : "off");
    // GPU 零拷贝：控制端解码器写进带 NT 句柄的 BGRA 纹理，渲染线程 DuplicateHandle + OpenSharedResource1 直接采样，像素不过 CPU。
    // 默认关：依赖 D3D11 后端与私有 QRhi 接口，且解码器必须与本进程在同一块显卡上。
    const QString gpuArg = argValue(app.arguments(), QStringLiteral("--gpu-zerocopy"));
    if (gpuArg.compare(QLatin1String("on"), Qt::CaseInsensitive) == 0) {
        bridge.setGpuZeroCopy(true);
    } else if (!gpuArg.isEmpty() && gpuArg.compare(QLatin1String("off"), Qt::CaseInsensitive) != 0) {
        qWarning("--gpu-zerocopy 只认 on/off（收到 \"%s\"），按默认 off 处理", qPrintable(gpuArg));
    }
    qInfo("gpu-zerocopy: %s (decoder shared texture -> QRhi)", bridge.gpuZeroCopy() ? "on" : "off");
    engine.rootContext()->setContextProperty(QStringLiteral("viewer"), &bridge);

    // 中继/STUN/打洞地址桥（QML 的 relaySettings）：必须在 viewer 之后（探测要借控制端 --probe-stun），
    // 又要在 engine.loadFromModule 之前注册，否则 QML 里这个标识符是 undefined；生命周期与其它桥一致，活到事件循环结束。
    RelayBridge relayBridge(&bridge);
    engine.rootContext()->setContextProperty(QStringLiteral("relaySettings"), &relayBridge);

    // 账号桥调控制端 --account-login/--account-devices（契约见 account_bridge.h）；与控制端共用同一个 exe 与身份目录，换目录等于换账号会话。
    AccountBridge account(viewerExe);
    if (!identityPath.isEmpty())
        account.setIdentityPath(identityPath);
    engine.rootContext()->setContextProperty(QStringLiteral("account"), &account);

    // 本机被控桥：与 viewer 桥并列，分别负责「连出去」与「被连进来」；被控进程只在用户打开开关时启动，默认关闭。
    HostBridge host;
    host.setAgentPath(resolveAgentPath(app.arguments()));
    const auto syncHostAccount = [&host, &account] {
        if (account.signedIn())
            host.setAccountSession(account.server(),
                                   account.identityFilePath() + QStringLiteral(".account.json"));
        else
            host.setAccountSession(QString(), QString());
    };
    syncHostAccount();
    QObject::connect(&account, &AccountBridge::stateChanged, &host, syncHostAccount);
    QObject::connect(&account, &AccountBridge::loginFinished, &host, [&, syncHostAccount](bool ok) {
        if (ok)
            syncHostAccount();
    });
    QTimer accountDevicesPoll;
    accountDevicesPoll.setInterval(15'000);
    QObject::connect(&accountDevicesPoll, &QTimer::timeout, &account, &AccountBridge::refresh);
    accountDevicesPoll.start();
    engine.rootContext()->setContextProperty(QStringLiteral("host"), &host);
    // 三个桥的构造（读设置、查服务状态、探测控制端路径）都在这之前完成。
    clock.mark("bridges");
    // 连接码只在启动时打印，界面靠它显示；日志里只打长度，不落码本身。
    QObject::connect(&host, &HostBridge::linkCodeChanged, &app, [&host]() {
        qInfo("host link code: %d chars", static_cast<int>(host.linkCode().length()));
    });
    QObject::connect(&app, &QCoreApplication::aboutToQuit, &host, &HostBridge::stop);

    // 无人值守：--fake-service-state running 伪造「系统服务已在运行」；真装服务要管理员权限，置灰分支必须可重复验证。
    const QString fakeService = argValue(app.arguments(), QStringLiteral("--fake-service-state"));
    if (!fakeService.isEmpty())
        host.setFakeServiceState(fakeService);

    // --host-listen 地址:端口 改被控端监听地址（脚本在任意空闲端口回环，不抢默认 9500）；必须赶在 host.begin() 之前设。
    const QString hostListen = argValue(app.arguments(), QStringLiteral("--host-listen"));
    if (!hostListen.isEmpty()) {
        host.setListen(hostListen);
        qInfo("host listen: %s", qPrintable(hostListen));
    }

    // --host-encoder auto|nvenc|mft|software 强制本次被控端的编码后端并写进设置（与界面下拉同一个键）；必须在 host.begin() 之前设。
    const QString hostEncoder = argValue(app.arguments(), QStringLiteral("--host-encoder"));
    if (!hostEncoder.isEmpty()) {
        host.setEncoderPreference(hostEncoder);
        qInfo("host encoder: %s (requested by --host-encoder)",
              qPrintable(host.encoderPreference()));
    }

    // 默认启动即被控（--host off 才关）：一台等着被连的机器不该需要先有人去找开关。
    // 截图模式例外：--screenshot 每次都在同一台机器上跑多轮，抢 9500 会挤掉用户正在用的被控端。
    const QString hostArg = argValue(app.arguments(), QStringLiteral("--host"));
    const bool hostExplicitOn = hostArg.compare(QStringLiteral("on"), Qt::CaseInsensitive) == 0;
    const bool shotModeForHost = app.arguments().contains(QStringLiteral("--screenshot"));
    if (app.arguments().contains(QStringLiteral("--host-offline"))) {
        // 与跨网配对按钮同一个桥；可选的有界文件让无人值守测试交换二维码载荷，不必写 UI 脚本或把配对密钥放进命令行。
        const QString offerFile = argValue(app.arguments(), QStringLiteral("--offline-offer-file"));
        const QString returnFile = argValue(app.arguments(), QStringLiteral("--offline-return-file"));
        if (!offerFile.isEmpty()) QObject::connect(&host, &HostBridge::offlineChanged, &host, [&host, offerFile] {
            if (host.offlineCode().isEmpty()) return;
            QFile file(offerFile);
            if (file.open(QIODevice::WriteOnly | QIODevice::NewOnly)) {
                file.write(host.offlineCode().toLatin1() + '\n');
                file.close();
            }
        });
        if (!returnFile.isEmpty()) {
            auto *poll = new QTimer(&host);
            QObject::connect(poll, &QTimer::timeout, &host, [&host, returnFile, poll] {
                QFile file(returnFile);
                if (!file.exists() || file.size() > 1600 || !file.open(QIODevice::ReadOnly)) return;
                const QByteArray bytes = file.read(1601);
                if (!bytes.endsWith('\n')) return;
                host.submitOfflineReturn(QString::fromLatin1(bytes).trimmed());
                poll->stop();
            });
            poll->start(500);
        }
        QTimer::singleShot(0, &host, [&host] { host.startOfflinePairing(); });
    } else if (hostArg.compare(QStringLiteral("off"), Qt::CaseInsensitive) == 0) {
        qInfo("host: off (requested by --host off)");
    } else if (shotModeForHost && !hostExplicitOn) {
        qInfo("host: on (skipped in screenshot mode; pass --host on explicitly)");
    } else {
        qInfo("host: on%s", hostArg.compare(QStringLiteral("on"), Qt::CaseInsensitive) == 0
                  ? " (requested by --host on)" : " (default)");
        QTimer::singleShot(0, &host, [&host]() { host.begin(); });
    }

    // 启动落点 --page home|session|host|settings|account|quality：只影响打开时停在哪一页；正常启动没有它，一律从设备主页开始。
    const QString startPage = argValue(app.arguments(), QStringLiteral("--page"));
    engine.rootContext()->setContextProperty(QStringLiteral("startupPage"), startPage);
    qInfo("start page: %s", qPrintable(startPage.isEmpty() ? QStringLiteral("home") : startPage));

    // --open-add 启动就打开「添加设备」弹窗：模态遮罩是全屏的，只有真打开才能截图核对不透明与不吃穿透。
    const bool startAddOpen = app.arguments().contains(QStringLiteral("--open-add"));
    engine.rootContext()->setContextProperty(QStringLiteral("startupAddOpen"), startAddOpen);
    if (startAddOpen)
        qInfo("startup: add-device dialog open");

    // --settings-section connect|visual|host|files|privacy|about：设置页比一屏长，「被控」组在第 3 屏，而截图里没有鼠标；空串 = 停在顶部。
    const QString settingsSection =
        argValue(app.arguments(), QStringLiteral("--settings-section")).trimmed().toLower();
    engine.rootContext()->setContextProperty(QStringLiteral("startupSettingsSection"),
                                             settingsSection);
    if (!settingsSection.isEmpty())
        qInfo("startup: settings section %s", qPrintable(settingsSection));

    // 惰性页面默认开：首屏只实例化当前页，其余四页第一次进入才创建；HRAFNSPAN_LAZY_PAGES=0 退回五页全建，便于改前/改后对比。
    const bool lazyPages =
        qEnvironmentVariable("HRAFNSPAN_LAZY_PAGES").trimmed() != QLatin1String("0");
    engine.rootContext()->setContextProperty(QStringLiteral("startupLazyPages"), lazyPages);
    qInfo("startup pages: lazy=%d", lazyPages ? 1 : 0);


    // --window-size 1920x1080 固定窗口尺寸（默认 0 = 用 QML 默认值）：对比截图必须由参数决定大小，不能跟着桌面 DPI 变。
    {
        int windowWidth = 0;
        int windowHeight = 0;
        const QString size = argValue(app.arguments(), QStringLiteral("--window-size"));
        const QStringList parts = size.split(QLatin1Char('x'), Qt::SkipEmptyParts);
        if (parts.size() == 2) {
            bool okW = false;
            bool okH = false;
            windowWidth = parts.at(0).toInt(&okW);
            windowHeight = parts.at(1).toInt(&okH);
            if (!okW || !okH || windowWidth <= 0 || windowHeight <= 0) {
                qWarning("--window-size 格式不对（要 1920x1080 这样）：%s", qPrintable(size));
                windowWidth = 0;
                windowHeight = 0;
            }
        }
        if (windowWidth > 0)
            qInfo("window: size=%dx%d", windowWidth, windowHeight);
        engine.rootContext()->setContextProperty(QStringLiteral("shellWindowWidth"), windowWidth);
        engine.rootContext()->setContextProperty(QStringLiteral("shellWindowHeight"), windowHeight);
    }

    // --stats-open 启动就展开胶囊的详细指标：否则截图只能看到收起状态，等于没验证这一条。
    {
        const bool statsOpen = app.arguments().contains(QStringLiteral("--stats-open"));
        engine.rootContext()->setContextProperty(QStringLiteral("startupStatsOpen"), statsOpen);
        if (statsOpen)
            qInfo("session: stats-open=1");
    }

    // 截图模式 --screenshot 时告诉界面别自动淡出：否则 3 秒后胶囊与按钮组收起，抓到的图正好缺最该验证的两块。
    const QString shotPath = argValue(app.arguments(), QStringLiteral("--screenshot"));
    // 名字不能叫 screenshotMode：QML 里同名的未限定标识符会解析成正在定义的属性自身，typeof 出来不是 boolean。
    engine.rootContext()->setContextProperty(QStringLiteral("startupScreenshot"), !shotPath.isEmpty());

    // --link-code <码> 用连接码直连，交给 QML 的 connectWithCode（它会先把页面切到会话页，否则连接过程发生在首页背后）。
    QString autoLinkCode = argValue(app.arguments(), QStringLiteral("--link-code"));
    const QString linkCodeFile = argValue(app.arguments(), QStringLiteral("--link-code-file"));
    if (!linkCodeFile.isEmpty()) {
        QFile file(linkCodeFile);
        if (file.size() > 0 && file.size() <= 1600 && file.open(QIODevice::ReadOnly))
            autoLinkCode = QString::fromLatin1(file.read(1601)).trimmed();
    }
    engine.rootContext()->setContextProperty(QStringLiteral("startupLinkCode"), autoLinkCode);

    // 账号页自动化入口（仅测试用，脚本里写临时账号）：--account-server/--account-email/--account-password [--account-totp] 预填表单并立刻登录；
    // --account-select <n> 登录成功后点第 n 台设备（与界面点击走同一个 activateDevice）。
    {
        const QString accServer = argValue(app.arguments(), QStringLiteral("--account-server"));
        const QString accEmail = argValue(app.arguments(), QStringLiteral("--account-email"));
        const QString accPassword = argValue(app.arguments(), QStringLiteral("--account-password"));
        const QString accTotp = argValue(app.arguments(), QStringLiteral("--account-totp"));
        const QString accSelect = argValue(app.arguments(), QStringLiteral("--account-select"));
        if (!accServer.isEmpty() || !accEmail.isEmpty())
            account.setPrefill(accServer, accEmail);
        if (!accSelect.isEmpty()) {
            bool parsed = false;
            const int index = accSelect.toInt(&parsed);
            if (parsed && index >= 0) {
                // 轮询等「已登录且设备表里有这一台」再点：用保存的 Cookie 恢复登录态时不会再发登录成功信号，按信号等就永远点不到。
                auto *selectTimer = new QTimer(&account);
                selectTimer->setInterval(200);
                QObject::connect(selectTimer, &QTimer::timeout, &account,
                                 [&account, index, selectTimer]() {
                                     if (!account.signedIn() || index >= account.deviceCount())
                                         return;
                                     selectTimer->stop();
                                     account.activateDevice(index);
                                 });
                selectTimer->start();
            }
        }
        if (!accPassword.isEmpty()) {
            // 日志只写服务器与是否自动选设备：密码绝不能出现在任何一行日志里。
            qInfo("account: automation login server=%s select=%d", qPrintable(accServer),
                  accSelect.isEmpty() ? -1 : accSelect.toInt());
            QTimer::singleShot(300, &account, [&account, accServer, accEmail, accPassword, accTotp]() {
                account.login(accServer, accEmail, accPassword, accTotp);
            });
        } else if (account.signedIn()) {
            // 上次登录还在（cookie 由控制端按身份目录保存）：进页面就 refreshAll（两条命令串行，同时发第二条会被杀掉）。
            QTimer::singleShot(400, &account, [&account]() { account.refreshAll(); });
        }
        // --account-import <逗号分隔 id>：设备表读完就导入，与界面「勾选 → 导入所选」走同一个 importDevices。
        const QString accImport = argValue(app.arguments(), QStringLiteral("--account-import"));
        if (!accImport.isEmpty()) {
            // 不能只挂单次 accountDevicesChanged：启动清登录态也会发一次（0 台），单次连接会被吃掉；改常连接 + 一次性标记。
            auto importDone = std::make_shared<bool>(false);
            QObject::connect(&account, &AccountBridge::accountDevicesChanged, &account,
                             [&account, accImport, importDone]() {
                                 if (*importDone || account.accountDeviceCount() == 0)
                                     return;
                                 *importDone = true;
                                 QTimer::singleShot(0, &account, [&account, accImport]() {
                                     account.importDevices(accImport);
                                 });
                             });
            qInfo("account: automation import requested ids=%s", qPrintable(accImport));
        }
        // --account-logout 与按钮点击同一个 logout，验证脚本据此断言本地登录态清掉了，不必模拟鼠标。
        if (app.arguments().contains(QStringLiteral("--account-logout"))) {
            QTimer::singleShot(600, &account, [&account]() { account.logout(); });
        }
    }

    // 账号数据就绪：复用登录态会拉起一次 --account-devices，这是冷启动里唯一可能联网的异步路径；不挡首屏，但点进账号页时列表要已经在了。
    qInfo("startup: account state=%s t=%d ms", qPrintable(account.state()),
          int(clock.ms()));
    {
        auto accountReadyLogged = std::make_shared<std::atomic<bool>>(false);
        QObject::connect(&account, &AccountBridge::devicesChanged, &account,
                         [&clock, accountReadyLogged]() {
                             if (accountReadyLogged->exchange(true))
                                 return;
                             qInfo("startup: account-devices-ready t=%d ms", int(clock.ms()));
                         });
    }

    // 退出前先停子进程，避免窗口先销毁而 viewer 还在往已关闭的管道写帧。
    QObject::connect(&app, &QCoreApplication::aboutToQuit, &bridge, &ViewerBridge::stop);

    const bool rinui = rinUiAvailable(engine);
    const QString component = rinui ? QStringLiteral("MainRin") : QStringLiteral("Main");
    qInfo("Hrafnspan shell %s, appearance: %s, viewer: %s", HRAFNSPAN_VERSION,
          rinui ? "RinUI" : "Basic", qPrintable(bridge.viewerPath()));

    // 已退到 Basic 之后，objectCreated 的失败回调不能再把进程带走（它排队执行，兜底窗口可能已加载成功）；两层都失败才由 rootObjects 检查收尾。
    bool fellBackToBasic = false;
    QObject::connect(
        &engine, &QQmlApplicationEngine::objectCreated, &app,
        [&fellBackToBasic](QObject *obj, const QUrl &) {
            if (!obj && !fellBackToBasic) {
                qCritical("QML 根对象加载失败");
                QCoreApplication::exit(-1);
            }
        },
        Qt::QueuedConnection);

    // 用模块名加载，避免依赖 qt_add_qml_module 的资源前缀细节（QTP0001）。
    // 这一段同步：RinUI 的 102 个 .qml 首次解析/编译 + 首屏实例化，事件循环在这期间不转。
    QElapsedTimer loadTimer;
    loadTimer.start();
    clock.mark("qml-load-begin");
    engine.loadFromModule("Hrafnspan", component);
    qInfo("startup: qml-loaded t=%d ms (component=%s load=%d ms)", int(clock.ms()),
          qPrintable(component), int(loadTimer.elapsed()));

    // 模块目录在但宿主加载失败（如缺 Qt5Compat/Effects）时退回只依赖 Controls 的 Main.qml，并把原因写进日志，便于分清「没装」还是「装坏了」。
    if (engine.rootObjects().isEmpty() && rinui) {
        qWarning("RinUI 宿主加载失败，退回基础外观（Main.qml）；检查 Qt5Compat/Effects 是否随包分发");
        fellBackToBasic = true;
        engine.loadFromModule("Hrafnspan", QStringLiteral("Main"));
    }

    if (engine.rootObjects().isEmpty())
        return -1;

    auto *window = qobject_cast<QQuickWindow *>(engine.rootObjects().constFirst());

    // loadFromModule() 里 QML 的 visible: true 已把窗口显示出来，但「显示」不等于「画完」：首帧还要建场景图、编译着色器、栅格化字体。
    if (window) {
        qInfo("startup: window t=%d ms visible=%d exposed=%d", int(clock.ms()),
              window->isVisible() ? 1 : 0, window->isExposed() ? 1 : 0);
        // Win11 圆角 + 深色系统边框：DwmSetWindowAttribute 必须拿到原生句柄之后再设；最大化/还原会重建非客户区，show 之后再补一次。
        window->winId();
        winEvents.syncWindowFrame(window);
        QObject::connect(window, &QWindow::visibilityChanged, window,
                         [&winEvents, window]() { winEvents.syncWindowFrame(window); });
        QTimer::singleShot(150, window, [&winEvents, window]() { winEvents.syncWindowFrame(window); });
    }
    {
        auto firstFrameLogged = std::make_shared<std::atomic<bool>>(false);
        if (window) {
            // 直连 frameSwapped：它从渲染线程发出，排队到主线程会把时间戳推迟一整帧。
            QObject::connect(window, &QQuickWindow::frameSwapped, window,
                             [&clock, firstFrameLogged]() {
                                 if (firstFrameLogged->exchange(true))
                                     return;
                                 qInfo("startup: first-frame t=%d ms", int(clock.ms()));
                             },
                             Qt::DirectConnection);
            QObject::connect(window, &QQuickWindow::sceneGraphInitialized, window,
                             [&clock]() { clock.mark("scenegraph-ready"); }, Qt::DirectConnection);
        }
    }

    // 托盘常驻：由它决定「关窗口」是收起来还是真退出（见 tray_controller.h）。
    TrayController tray(&host);
    tray.attachWindow(window);
    QObject::connect(&tray, &TrayController::exitRequested, &app, &QCoreApplication::quit);
    // 开机自启的等价入口：起完直接缩进托盘，不挡在屏幕中央。
    if (app.arguments().contains(QStringLiteral("--autostart-minimized"))) {
        QTimer::singleShot(0, &tray, [&tray]() { tray.setStartHidden(true); });
    }

    // --tray-close-after <ms> 走与点窗口 X 相同的事件路径，--tray-exit-after <ms> 走托盘「退出」；
    // 脚本据此断言关窗后进程仍在且被控可用、退出后进程消失端口释放。
    const QString trayCloseAfter = argValue(app.arguments(), QStringLiteral("--tray-close-after"));
    if (!trayCloseAfter.isEmpty() && window) {
        QTimer::singleShot(trayCloseAfter.toInt(), window, [window]() {
            qInfo("tray: automation close");
            window->close();
        });
    }
    const QString trayExitAfter = argValue(app.arguments(), QStringLiteral("--tray-exit-after"));
    if (!trayExitAfter.isEmpty()) {
        QTimer::singleShot(trayExitAfter.toInt(), &tray, [&tray]() { tray.requestExit(); });
    }

    // 窗口刚创建时 DWM 属性还没设：等事件循环转一圈再套用 Mica/深色边框。
    QTimer::singleShot(0, &themeManager, [&themeManager]() { themeManager.apply_to_windows(); });
    QTimer::singleShot(300, &themeManager, [&themeManager]() { themeManager.apply_to_windows(); });

    if (!shotPath.isEmpty()) {
        int delay = argValue(app.arguments(), QStringLiteral("--screenshot-delay")).toInt();
        if (delay <= 0)
            delay = 1500;
        if (window)
            scheduleScreenshot(window, shotPath, delay);
    }

    // 扫描结果打一行 ASCII 前缀日志，验证脚本靠它断言；qInfo 在 Windows 控制台按本地代码页输出，中文写进重定向文件会变乱码。
    QObject::connect(&bridge, &ViewerBridge::scanFinished, &app, [](int found) {
        qInfo("scan finished: %d devices", found);
    });

    // 上传进度也打日志（ASCII 前缀便于脚本断言）：UI 上的进度条没法直接校验。
    QObject::connect(&bridge, &ViewerBridge::uploadChanged, &app, [&bridge]() {
        if (bridge.uploadActive()) {
            // 用 QString 组装而不是 printf：可变参数曾把 1 打成 256（参数错位）；QString::arg 只认 %1/%2，写 %% 会原样输出两个百分号。
            const QString line = QStringLiteral("upload progress: %1% %2")
                                     .arg(bridge.uploadPercent())
                                     .arg(bridge.uploadDetail());
            qInfo("%s", qPrintable(line));
        }
        else
            qInfo("upload progress: idle");
    });

    // --scan 启动后立刻扫一次，退出前的等待由 --screenshot 决定。
    const bool scanNow = app.arguments().contains(QStringLiteral("--scan"));

    // --add-device "地址|名字" 直接把一条收进「我的设备」，验证发现页/账号页那颗按钮写的是同一个位置。
    const QString addDeviceArg = argValue(app.arguments(), QStringLiteral("--add-device"));
    if (!addDeviceArg.isEmpty()) {
        const QStringList parts = addDeviceArg.split(QLatin1Char('|'));
        const bool isNew = bridge.addDevice(parts.value(0), parts.value(1));
        qInfo("add-device: %s new=%d", qPrintable(parts.value(0)), int(isNew));
    }

    // --autoconnect <addr> 直接连，用于验证画面真的进了外壳。
    const QString autoConnect = argValue(app.arguments(), QStringLiteral("--autoconnect"));
    // 自动连接也可以带配对码（首次连一台新机器时必须有）。
    const QString autoPairCode = argValue(app.arguments(), QStringLiteral("--pair-code"));
    if (!autoConnect.isEmpty()) {
        QTimer::singleShot(300, &bridge, [&bridge, autoConnect, autoPairCode]() {
            bridge.start(autoConnect, QStringLiteral("h264"), 60, 8000, autoPairCode);
        });
    }

    if (scanNow) {
        QTimer::singleShot(300, &bridge, [&bridge]() { bridge.scanDevices(); });
    }

    // --play <file> 直接回放一份录像（外壳里点「回放」是同一个入口）。
    const QString playFile = argValue(app.arguments(), QStringLiteral("--play"));
    if (!playFile.isEmpty()) {
        QTimer::singleShot(300, &bridge, [&bridge, playFile]() { bridge.playFile(playFile); });
    }
    // --seek-ms 只用于验证拖动：等回放起来之后跳一次。
    const QString seekMs = argValue(app.arguments(), QStringLiteral("--seek-ms"));
    if (!seekMs.isEmpty()) {
        QTimer::singleShot(2500, &bridge, [&bridge, seekMs]() { bridge.seekPlayback(seekMs.toInt()); });
    }

    // --send-file <path> 连上后立刻推一个文件，验证进度条真的会动——拖拽在自动脚本里没法模拟。
    const QString sendFile = argValue(app.arguments(), QStringLiteral("--send-file"));
    if (!sendFile.isEmpty()) {
        QTimer::singleShot(1500, &bridge, [&bridge, sendFile]() { bridge.sendFile(sendFile); });
    }

    // --send-tree <dir> 推整个目录（拖放目录走 sendTree）；--send-file 只收普通文件，控制端会直接拒绝目录。
    const QString sendTree = argValue(app.arguments(), QStringLiteral("--send-tree"));
    if (!sendTree.isEmpty()) {
        QTimer::singleShot(1600, &bridge, [&bridge, sendTree]() { bridge.sendTree(sendTree); });
    }

    // --volume <0..100> 先落盘再连（setVolume 同时更新设置与命令行）。
    const QString volumeArg = argValue(app.arguments(), QStringLiteral("--volume"));
    if (!volumeArg.isEmpty()) {
        bool ok = false;
        const int level = volumeArg.toInt(&ok);
        if (ok) {
            bridge.setVolume(level);
            qInfo("volume set: %d", bridge.volume());
        }
    }

    // --send-text <text> 连上后注入一段文本（IME/emoji 路径），与 QML 输入框走同一个 Q_INVOKABLE。
    const QString sendText = argValue(app.arguments(), QStringLiteral("--send-text"));
    if (!sendText.isEmpty()) {
        QTimer::singleShot(2000, &bridge, [&bridge, sendText]() { bridge.sendText(sendText); });
    }

    // --input-selftest 连上后走一遍与 QML 完全相同的键鼠接口，验证事件真的到了被控端。
    if (app.arguments().contains(QStringLiteral("--input-selftest"))) {
        QTimer::singleShot(2500, &bridge, [&bridge]() {
            const int w = bridge.frameWidth() > 0 ? bridge.frameWidth() : 640;
            const int h = bridge.frameHeight() > 0 ? bridge.frameHeight() : 360;
            const int cx = w / 2;
            const int cy = h / 2;
            bridge.mouseMove(32, 24);
            bridge.mouseMove(cx, cy);
            bridge.mouseButton(0, true, cx, cy);
            bridge.mouseButton(0, false, cx, cy);
            bridge.mouseWheel(120, cx, cy);
            bridge.keyEvent(0x41, 0x1E, false, true);
            bridge.keyEvent(0x41, 0x1E, false, false);
            qInfo("input selftest sent: 7 events at %dx%d", w, h);
        });
    }

    // --record-start 连上后开始录制，--record-stop-after <ms> 再停一次：QML 里的按钮点不到，而会话中途开关录制正是用户会用的路径。
    if (app.arguments().contains(QStringLiteral("--record-start"))) {
        QTimer::singleShot(3000, &bridge, [&bridge]() { bridge.startRecording(); });
        const QString stopAfter = argValue(app.arguments(), QStringLiteral("--record-stop-after"));
        if (!stopAfter.isEmpty()) {
            bool ok = false;
            const int delay = stopAfter.toInt(&ok);
            if (ok && delay > 0) {
                QTimer::singleShot(3000 + delay, &bridge, [&bridge]() { bridge.stopRecording(); });
            }
        }
    }

    // 录制状态变化也打 ASCII 前缀日志：脚本据此确认命令真的到了控制端并生效。
    QObject::connect(&bridge, &ViewerBridge::recordingChanged, &app, [&bridge]() {
        qInfo("recording state: %s", bridge.recording() ? "on" : "off");
    });

    return app.exec();
}
