// Hrafnspan 被控端面板：把「在不在跑 / 配对码 / 谁连过」做成一眼可见，代替命令行窗口。

#include "agent_bridge.h"

#include <QDir>
#include <QFileInfo>
#include <QGuiApplication>
#include <QIcon>
#include <QQmlApplicationEngine>
#include <QQmlContext>
#include <QQuickWindow>
#include <QScreen>
#include <QStringList>
#include <QTimer>
#include <QtGlobal>

#include <cstdio>

namespace {

bool fluentUiAvailable(const QQmlApplicationEngine &engine)
{
    const auto paths = engine.importPathList();
    for (const QString &dir : paths) {
        if (QFile::exists(dir + QStringLiteral("/FluentUI/qmldir")))
            return true;
    }
    return false;
}

QString argValue(const QStringList &args, const QString &flag)
{
    const int i = args.indexOf(flag);
    if (i < 0 || i + 1 >= args.size())
        return {};
    const QString value = args.at(i + 1);
    if (value.startsWith(QStringLiteral("--")))
        return {};
    return value;
}

// 找 hrafnspan-agent.exe：显式参数 > 环境变量 > 本 exe 同目录 > 开发机构建目录。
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

// 无人值守截图：先 grab 一次丢弃，再延时 grab——首次 map 会撞上 DPI 重排，只拿到半张。
void scheduleScreenshot(QQuickWindow *window, const QString &path, int delayMs)
{
    QTimer::singleShot(200, window, [window]() {
        if (window)
            window->grabWindow();
    });
    QTimer::singleShot(delayMs, window, [window, path]() {
        if (!window)
            return;
        const QImage image = window->grabWindow();
        const bool ok = image.save(path);
        std::fprintf(stderr, "screenshot saved: %s (%dx%d) ok=%d\n", qUtf8Printable(path),
                     image.width(), image.height(), ok ? 1 : 0);
        std::fflush(stderr);
    });
}

} // namespace

int main(int argc, char *argv[])
{
    QGuiApplication app(argc, argv);
    app.setWindowIcon(QIcon(QStringLiteral(":/brand/hrafnspan.ico")));
    app.setApplicationName(QStringLiteral("HrafnspanAgentUI"));

    const QStringList args = app.arguments();
    AgentBridge bridge;
    bridge.setAgentPath(resolveAgentPath(args));
    const QString listen = argValue(args, QStringLiteral("--listen"));
    if (!listen.isEmpty())
        bridge.setListen(listen);

    QQmlApplicationEngine engine;
    engine.rootContext()->setContextProperty(QStringLiteral("bridge"), &bridge);
    const bool fluent = fluentUiAvailable(engine);
    engine.rootContext()->setContextProperty(QStringLiteral("fluentUiAvailable"), fluent);
    std::fprintf(stderr, "Hrafnspan agent panel %s, appearance: %s\n",
                 HRAFNSPAN_VERSION, fluent ? "FluentUI" : "basic");

    engine.loadFromModule(QStringLiteral("HrafnspanAgent"),
                          fluent ? QStringLiteral("MainFluent") : QStringLiteral("Main"));
    if (engine.rootObjects().isEmpty())
        return 1;

    auto *window = qobject_cast<QQuickWindow *>(engine.rootObjects().constFirst());
    if (!window)
        return 1;

    QTimer::singleShot(150, &bridge, [&bridge]() { bridge.begin(); });

    const QString screenshot = argValue(args, QStringLiteral("--screenshot"));
    int delay = argValue(args, QStringLiteral("--screenshot-delay")).toInt();
    if (delay <= 0)
        delay = 3500;
    if (!screenshot.isEmpty()) {
        scheduleScreenshot(window, screenshot, delay);
        QTimer::singleShot(delay + 700, &app, [&bridge]() {
            bridge.reportSnapshot();
            QCoreApplication::quit();
        });
    }

    // 无人值守验证用：--set-autostart on|off 直接写/删自启项（配合 HRAFNSPAN_RUN_KEY 指到测试键）。
    const QString setAutostart = argValue(args, QStringLiteral("--set-autostart"));
    if (!setAutostart.isEmpty()) {
        QTimer::singleShot(400, &bridge, [&bridge, setAutostart]() {
            bridge.setAutostart(setAutostart == QStringLiteral("on"));
        });
    }

    // 验证用：--kick-after-ms N 到点自动断开一次。
    const int kickAfter = argValue(args, QStringLiteral("--kick-after-ms")).toInt();
    if (kickAfter > 0) {
        QTimer::singleShot(kickAfter, &bridge, [&bridge]() { bridge.disconnectClient(); });
    }

    // --autostart-minimized 只用于日志区分开机自启与双击。
    if (args.contains(QStringLiteral("--autostart-minimized")))
        std::fprintf(stderr, "started from autostart\n");

    QObject::connect(&app, &QCoreApplication::aboutToQuit, &bridge, &AgentBridge::stop);
    return app.exec();
}
