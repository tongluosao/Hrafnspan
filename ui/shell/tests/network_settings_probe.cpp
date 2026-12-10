// Headless integration check: real setting/host bridges and Windows named pipes,
// with a child agent stand-in so no account, desktop or existing host is touched.
#include "host_bridge.h"
#include "relay_bridge.h"
#include <QCoreApplication>
#include <QFile>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLocalServer>
#include <QLocalSocket>
#include <QSettings>
#include <QTemporaryDir>
#include <QTcpServer>
#include <QTimer>
#include <cstdio>

static void append(const QByteArray &line) {
    QFile file(qEnvironmentVariable("HRAFNSPAN_PROBE_TRACE"));
    if (file.open(QIODevice::Append)) { file.write(line + '\n'); file.flush(); }
}
static QByteArray trace() {
    QFile file(qEnvironmentVariable("HRAFNSPAN_PROBE_TRACE"));
    file.open(QIODevice::ReadOnly); return file.readAll();
}

int main(int argc, char **argv) {
    QCoreApplication app(argc, argv);
    const auto args = app.arguments();
    if (args.contains("--control-pipe")) {
        append("START");
        QLocalServer server;
        if (!server.listen(args.value(args.indexOf("--control-pipe") + 1))) return 2;
        QObject::connect(&server, &QLocalServer::newConnection, &app, [&] {
            auto *socket = server.nextPendingConnection();
            QObject::connect(socket, &QLocalSocket::readyRead, socket, [socket] {
                if (!socket->canReadLine()) return;
                append(socket->readLine().trimmed());
                socket->write("ok\n"); socket->flush();
            });
            QObject::connect(socket, &QLocalSocket::disconnected, socket, &QObject::deleteLater);
        });
        // Simulate an already established stream: updating settings must not restart it.
        std::fprintf(stderr, "event=\"host_waiting\"\nevent=\"first_frame\"\n");
        std::fflush(stderr);
        return app.exec();
    }
    QTemporaryDir directory;
    if (!directory.isValid()) return 3;
    qputenv("HRAFNSPAN_SETTINGS", (directory.path() + "/settings.ini").toUtf8());
    qputenv("HRAFNSPAN_PROBE_TRACE", (directory.path() + "/pipe.log").toUtf8());
    HostBridge host;
    RelayBridge relay(nullptr);
    host.setFakeServiceState("stopped");
    host.setAgentPath(app.applicationFilePath());
    host.setAccountSession("http://unused.invalid", directory.path() + "/unused-session");
    QTcpServer port;
    if (!port.listen(QHostAddress::LocalHost, 0)) return 4;
    host.setListen(QStringLiteral("127.0.0.1:%1").arg(port.serverPort()));
    port.close();
    QObject::connect(&relay, &RelayBridge::configurationChanged, &host, &HostBridge::refreshNetworkSettings);
    bool started = false;
    QObject::connect(&host, &HostBridge::stateChanged, &app, [&] {
        if (host.state() != "streaming" || started) return;
        started = true;
        QTimer::singleShot(100, &app, [&] {
            relay.setStunPrimary("127.0.0.1:3478");
            relay.addPunchExtra("39.185.147.12", 3);
            relay.setPunchExtraNat(0, 5);
            relay.setPhysicalOnly(true);
        });
        QTimer::singleShot(1000, &app, [&] {
            const auto lines = trace().trimmed().split('\n');
            const auto last = lines.last();
            const auto json = QJsonDocument::fromJson(last.mid(8)).object();
            QSettings settings(qEnvironmentVariable("HRAFNSPAN_SETTINGS"), QSettings::IniFormat);
            const bool ok = last.startsWith("network ") && json["extra"] == "39.185.147.12#preserve"
                && json["physical_only"].toBool() && json["stun"] == "127.0.0.1:3478"
                && settings.value("punch/extra").toStringList() == QStringList{"39.185.147.12#preserve"}
                && trace().count("START") == 1 && host.running();
            if (!ok) { std::fprintf(stderr, "update failed: %s\n", trace().constData()); app.exit(5); return; }
            relay.removePunchExtra(0);
            QTimer::singleShot(500, &app, [&] {
                const auto beforeProbe = trace();
                const auto line = beforeProbe.trimmed().split('\n').last();
                const bool ok = QJsonDocument::fromJson(line.mid(8)).object()["extra"] == ""
                    && beforeProbe.count("START") == 1 && host.running();
                relay.probeStun(); // Error/UI-only changed() must not send configuration.
                QTimer::singleShot(200, &app, [&, ok, beforeProbe] {
                    const bool passed = ok && trace() == beforeProbe;
                    std::puts(passed ? "PASS: saved, applied, removed, no restart, no UI-only reload" : "FAIL");
                    app.exit(passed ? 0 : 6);
                });
            });
        });
    });
    QTimer::singleShot(10000, &app, [&] { std::fprintf(stderr, "timeout state=%s\n", qPrintable(host.state())); app.exit(7); });
    host.begin();
    return app.exec();
}
