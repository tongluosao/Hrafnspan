#include "win_event_manager.h"

#include <QGuiApplication>
#include <QWindow>

#ifdef Q_OS_WIN
#  ifndef WIN32_LEAN_AND_MEAN
#    define WIN32_LEAN_AND_MEAN
#  endif
#  ifndef NOMINMAX
#    define NOMINMAX
#  endif
#  include <windows.h>
#  include <dwmapi.h>
#endif

namespace {

QWindow *windowOf(QObject *object)
{
    return qobject_cast<QWindow *>(object);
}

} // namespace

WinEventManager::WinEventManager(QObject *parent)
    : QObject(parent)
{
}

qint64 WinEventManager::getWindowId(QObject *window) const
{
    if (QWindow *w = windowOf(window))
        return static_cast<qint64>(w->winId());
    return 0;
}

void WinEventManager::drag_window_event(qint64 window_id) const
{
    const auto windows = QGuiApplication::topLevelWindows();
    for (QWindow *window : windows) {
        if (window && static_cast<qint64>(window->winId()) == window_id) {
            // Qt 6 已把窗口移动交给系统处理，跨 DPI 缩放不会漂移。
            window->startSystemMove();
            return;
        }
    }
}

void WinEventManager::maximizeWindow(QObject *window) const
{
    QWindow *w = windowOf(window);
    if (!w)
        return;
    if (w->visibility() == QWindow::Maximized)
        w->showNormal();
    else
        w->showMaximized();
}

void WinEventManager::syncWindowFrame(QObject *window) const
{
    QWindow *w = windowOf(window);
    if (!w)
        return;
#ifdef Q_OS_WIN
    const HWND handle = reinterpret_cast<HWND>(w->winId());
    if (!handle)
        return;

    // DWMWA_USE_IMMERSIVE_DARK_MODE = 20：让系统按深色渲染非客户区。
    const BOOL dark = TRUE;
    const HRESULT darkHr = DwmSetWindowAttribute(handle, 20, &dark, sizeof(dark));

    // DWMWA_WINDOW_CORNER_PREFERENCE = 33：2 = 圆角（Win11）；Win10 调用失败不算错。
    const int corner = 2;
    const HRESULT cornerHr = DwmSetWindowAttribute(handle, 33, &corner, sizeof(corner));

    // 读回一次：只写不读无法确认系统真的接受了。
    int applied = -1;
    DWORD got = 0;
    const HRESULT readHr = DwmGetWindowAttribute(handle, 33, &applied,
                                                  sizeof(applied));
    if (SUCCEEDED(readHr))
        got = static_cast<DWORD>(sizeof(applied));
    qInfo("dwm: dark=0x%lx corner=0x%lx readback hr=0x%lx value=%d size=%lu",
          static_cast<unsigned long>(darkHr), static_cast<unsigned long>(cornerHr),
          static_cast<unsigned long>(readHr), applied, static_cast<unsigned long>(got));
#else
    Q_UNUSED(w);
#endif
}
