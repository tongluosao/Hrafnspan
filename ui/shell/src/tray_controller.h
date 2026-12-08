#pragma once

#include <QObject>
#include <QSystemTrayIcon>

class QAction;
class QMenu;
class QQuickWindow;
class HostBridge;

// 托盘常驻：被控端在跑时关窗口只隐藏，真正退出必须走托盘「退出」。
// 无托盘会话下不得拦截关闭，否则窗口没了、进程还在、没有入口能找回。
class TrayController : public QObject
{
    Q_OBJECT

public:
    explicit TrayController(HostBridge *host, QObject *parent = nullptr);
    ~TrayController() override;

    // 无托盘会话（精简系统/组策略/CI）为 false，此时关窗口必须真退出。
    bool available() const;

    // 把窗口纳入关闭拦截：点 X 时先问「被控端在跑吗」。
    void attachWindow(QQuickWindow *window);
    // 自动化：--autostart-minimized 直接缩进托盘，不弹窗挡人。
    void setStartHidden(bool hidden);

    Q_INVOKABLE void showWindow();
    // 菜单「本机被控：开|关」只把动作转给 HostBridge，不自己拼 agent 命令行。
    Q_INVOKABLE void toggleHost();
    // 菜单「退出」：先停被控端再退出；日志打 tray: exit 供脚本断言。
    Q_INVOKABLE void requestExit();

signals:
    void exitRequested();

protected:
    bool eventFilter(QObject *watched, QEvent *event) override;

private:
    void buildMenu();
    void syncHostAction();
    void hideToTray();
    bool hostRunning() const;

    HostBridge *m_host = nullptr;
    QSystemTrayIcon *m_tray = nullptr;
    // QSystemTrayIcon::setContextMenu 不接管所有权，菜单得自己收。
    QMenu *m_menu = nullptr;
    QAction *m_showAction = nullptr;
    QAction *m_hostAction = nullptr;
    QAction *m_exitAction = nullptr;
    QQuickWindow *m_window = nullptr;
    // 提示只弹一次（本次运行内），否则每次关窗都弹气泡会成为噪音。
    bool m_hintShown = false;
};
