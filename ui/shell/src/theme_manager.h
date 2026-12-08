// RinUI 主题桥：把 Windows 深色模式/强调色/Mica 暴露给 QML，替代 PySide 版 ThemeManager。
// theme.qml 用全局标识符 ThemeManager 访问，并订阅 themeChanged/backdropChanged，信号名必须一致。

#pragma once

#include <QObject>
#include <QString>

class ThemeManager : public QObject
{
    Q_OBJECT

public:
    explicit ThemeManager(QObject *parent = nullptr);

    // 当前生效主题："Dark" 或 "Light"（跟随系统 AppsUseLightTheme）。
    Q_INVOKABLE QString get_theme_name() const;
    // 与 get_theme_name 等价：RinUI 里 get_theme() 返回要实例化的 QML 主题对象名。
    Q_INVOKABLE QString get_theme() const;

    // 系统强调色，形如 "#3A6FF7"；读不到返回空串。
    Q_INVOKABLE QString get_theme_color() const;
    Q_INVOKABLE void set_theme_color(const QString &hex);

    // 窗口背景效果："mica" / "acrylic" / "tabbed" / "none"。
    Q_INVOKABLE QString get_backdrop_effect() const;
    Q_INVOKABLE void apply_backdrop_effect(const QString &effect);

    // 在 Light/Dark 之间切换（不写注册表，只影响本进程）。
    Q_INVOKABLE void toggle_theme(const QString &current_mode);

    // 强制主题（light / dark / system）；system 表示恢复跟随系统。
    void force_theme(const QString &mode);

    // 把当前深色模式与背景效果应用到所有顶层窗口；窗口创建后调用一次即可。
    void apply_to_windows();

signals:
    void themeChanged(const QString &theme);
    void backdropChanged(const QString &effect);

private:
    void apply_to_window(void *hwnd) const;

    QString theme_;      // "Dark" / "Light"
    QString backdrop_;   // "mica" / "acrylic" / "tabbed" / "none"
    QString accent_;     // "#RRGGBB" 或空
};
