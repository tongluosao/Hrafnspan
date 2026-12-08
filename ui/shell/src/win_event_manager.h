// RinUI 窗口桥：替代 PySide 版 WinEventManager，提供原生拖拽/最大化/DWM 同步。
// 缺少这些方法时 RinUI 会抛 TypeError，方法名必须与 QML 调用一致。

#pragma once

#include <QObject>
#include <QtGlobal>

class WinEventManager : public QObject
{
    Q_OBJECT

public:
    explicit WinEventManager(QObject *parent = nullptr);

    // QML 传入 Window 对象，返回原生句柄（HWND 的整数值）。
    Q_INVOKABLE qint64 getWindowId(QObject *window) const;

    // 标题栏拖拽：把鼠标按下转交系统移动循环，比手动累加 x/y 更跟手。
    Q_INVOKABLE void drag_window_event(qint64 window_id) const;

    // 最大化 / 还原。
    Q_INVOKABLE void maximizeWindow(QObject *window) const;

    // 窗口创建后同步一次 DWM 属性：深色标题栏 + Win11 圆角。
    Q_INVOKABLE void syncWindowFrame(QObject *window) const;
};
