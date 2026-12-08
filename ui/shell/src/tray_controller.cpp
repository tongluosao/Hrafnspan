#include "tray_controller.h"

#include "host_bridge.h"

#include <QAction>
#include <QCoreApplication>
#include <QApplication>
#include <QEvent>
#include <QMenu>
#include <QQuickWindow>
#include <QWindow>

TrayController::TrayController(HostBridge *host, QObject *parent)
    : QObject(parent)
    , m_host(host)
{
    m_tray = new QSystemTrayIcon(QApplication::windowIcon(), this);
    m_tray->setToolTip(QStringLiteral("Hrafnspan"));
    buildMenu();
    // 左键单击与双击都拉回主界面。
    connect(m_tray, &QSystemTrayIcon::activated, this,
            [this](QSystemTrayIcon::ActivationReason reason) {
                if (reason == QSystemTrayIcon::Trigger || reason == QSystemTrayIcon::DoubleClick)
                    showWindow();
            });
    if (QSystemTrayIcon::isSystemTrayAvailable())
        m_tray->show();
    else
        qWarning("tray: system tray unavailable（关窗口将直接退出）");

    if (m_host) {
        // 被控端状态一变，菜单项文字跟着换；服务托管时整项置灰。
        connect(m_host, &HostBridge::runningChanged, this, &TrayController::syncHostAction);
        connect(m_host, &HostBridge::serviceManagedChanged, this, &TrayController::syncHostAction);
    }
    qInfo("tray: created available=%d", available() ? 1 : 0);
}

TrayController::~TrayController()
{
    // 托盘图标要在菜单之前收，否则退出瞬间菜单可能挂在已销毁的图标上。
    if (m_tray) {
        m_tray->hide();
        m_tray->setContextMenu(nullptr);
    }
    delete m_menu;
    m_menu = nullptr;
}

bool TrayController::available() const
{
    return m_tray && QSystemTrayIcon::isSystemTrayAvailable() && m_tray->isVisible();
}

void TrayController::buildMenu()
{
    m_menu = new QMenu();
    m_showAction = m_menu->addAction(tr("显示主界面"));
    connect(m_showAction, &QAction::triggered, this, &TrayController::showWindow);

    m_menu->addSeparator();
    m_hostAction = m_menu->addAction(tr("本机被控：开"));
    connect(m_hostAction, &QAction::triggered, this, &TrayController::toggleHost);

    m_menu->addSeparator();
    m_exitAction = m_menu->addAction(tr("退出"));
    connect(m_exitAction, &QAction::triggered, this, &TrayController::requestExit);

    m_tray->setContextMenu(m_menu);
    syncHostAction();
}

void TrayController::syncHostAction()
{
    if (!m_host || !m_hostAction)
        return;
    const bool running = m_host->running();
    // 文案写「点下去会发生什么」：正在跑给「关」，没跑给「开」。
    m_hostAction->setText(running ? tr("本机被控：关") : tr("本机被控：开"));

    // 服务托管时页面与托盘都不许点：SCM 已拉起 agent，再点只会抢 9500。
    const bool managed = m_host->serviceManaged();
    m_hostAction->setEnabled(!managed);
    m_hostAction->setToolTip(managed ? tr("由系统服务托管，页面开关不可用") : QString());
}

bool TrayController::hostRunning() const
{
    return m_host && m_host->running();
}

void TrayController::toggleHost()
{
    if (!m_host)
        return;
    if (m_host->running()) {
        // 先打日志再动作：验证脚本在进程退出后读日志，晚一行可能读不到。
        qInfo("tray: host off");
        m_host->stop();
        return;
    }
    if (m_host->serviceManaged()) {
        qInfo("tray: host on refused=service-managed");
        // 把窗口拉起来，让用户看到「由系统服务托管」，而不是以为菜单坏了。
        showWindow();
        return;
    }
    qInfo("tray: host on");
    m_host->begin();
}

void TrayController::requestExit()
{
    qInfo("tray: exit");
    if (m_host)
        m_host->stop();
    if (m_tray)
        m_tray->hide();
    emit exitRequested();
}

void TrayController::showWindow()
{
    if (!m_window)
        return;
    qInfo("tray: show");
    if (m_window->visibility() == QWindow::Minimized)
        m_window->showNormal();
    else
        m_window->show();
    m_window->raise();
    m_window->requestActivate();
}

void TrayController::attachWindow(QQuickWindow *window)
{
    if (!window)
        return;
    m_window = window;
    window->installEventFilter(this);
}

void TrayController::setStartHidden(bool hidden)
{
    if (!hidden || !m_window)
        return;
    m_window->hide();
    // 开机自启不弹提示：用户刚开机看到「程序还在运行」只会困惑。
    m_hintShown = true;
    qInfo("tray: start hidden");
}

void TrayController::hideToTray()
{
    qInfo("tray: minimize");
    if (m_window)
        m_window->hide();
    if (!m_hintShown) {
        m_hintShown = true;
        // 第一次必须说清「程序没关、还在托盘」，否则用户会重复点图标。
        m_tray->showMessage(
            tr("Hrafnspan 仍在运行"),
            tr("被控端继续在后台等待连接。要真正退出，请右键托盘图标并选择「退出」。"),
            QSystemTrayIcon::Information, 4000);
    }
}

bool TrayController::eventFilter(QObject *watched, QEvent *event)
{
    if (event->type() != QEvent::Close || watched != m_window)
        return QObject::eventFilter(watched, event);

    if (hostRunning() && available()) {
        // 吃掉这次关闭：窗口收起来，被控端继续等着被连。
        event->ignore();
        hideToTray();
        return true;
    }

    // 被控端没跑或无托盘：关窗口就是退出，不留无入口的进程。
    qInfo("tray: close quits");
    QCoreApplication::quit();
    return false;
}
