#include "theme_manager.h"

#include <QColor>
#include <QGuiApplication>
#include <QWindow>

#ifdef Q_OS_WIN
// windows.h 会污染 min/max 宏，放在 Qt 头之后、并只在本文件里用。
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

// 读 HKCU 下的 DWORD 值；读不到返回 false。
// 不能用 int 当返回值：强调色 0xAABBGGRR 高位常为 0xFF，按 int 是负数会被当成读取失败。
bool readRegistryDword(const wchar_t *subKey, const wchar_t *valueName, DWORD *out)
{
#ifdef Q_OS_WIN
    if (!out)
        return false;
    HKEY key = nullptr;
    if (RegOpenKeyExW(HKEY_CURRENT_USER, subKey, 0, KEY_QUERY_VALUE, &key) != ERROR_SUCCESS)
        return false;
    DWORD value = 0;
    DWORD size = sizeof(value);
    DWORD type = 0;
    const LONG rc = RegQueryValueExW(key, valueName, nullptr, &type,
                                     reinterpret_cast<LPBYTE>(&value), &size);
    RegCloseKey(key);
    if (rc != ERROR_SUCCESS || type != REG_DWORD)
        return false;
    *out = value;
    return true;
#else
    Q_UNUSED(subKey);
    Q_UNUSED(valueName);
    Q_UNUSED(out);
    return false;
#endif
}

// 读不到 Windows 强调色时退回产品色，否则 primaryColor 会算成全透明。
constexpr auto kProductAccent = "#6d7cff";

// 系统强调色在注册表里是 0xAABBGGRR（BGR 序）。
QString accentFromRegistry()
{
    DWORD value = 0;
    if (!readRegistryDword(L"Software\\Microsoft\\Windows\\DWM", L"AccentColor", &value))
        return {};
    // 高 8 位是 alpha；颜色只取低 24 位，全 0 表示没有有效强调色。
    if ((value & 0x00FFFFFFu) == 0)
        return {};
    const int r = static_cast<int>(value & 0xFF);
    const int g = static_cast<int>((value >> 8) & 0xFF);
    const int b = static_cast<int>((value >> 16) & 0xFF);
    return QColor(r, g, b).name();
}

bool systemPrefersDark()
{
    // AppsUseLightTheme：0 = 深色，1 = 浅色；读不到按深色。
    DWORD light = 1;
    if (!readRegistryDword(L"Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
                           L"AppsUseLightTheme", &light))
        return true;
    return light != 1;
}

// 强调色：系统给的就用系统的，读不到退回产品色。
QString resolveAccent()
{
    const QString fromSystem = accentFromRegistry();
    return fromSystem.isEmpty() ? QString::fromLatin1(kProductAccent) : fromSystem;
}

} // namespace

ThemeManager::ThemeManager(QObject *parent)
    : QObject(parent)
    , theme_(systemPrefersDark() ? QStringLiteral("Dark") : QStringLiteral("Light"))
    , backdrop_(QStringLiteral("mica"))
    , accent_(resolveAccent())
{
    // 主色最容易静默坏掉（透明时只是变丑、不报错），启动留一行证据。
    qInfo("theme: name=%s accent=%s%s", qPrintable(theme_), qPrintable(accent_),
          accent_ == QString::fromLatin1(kProductAccent) ? " (系统强调色不可用，用产品色)" : "");
}

QString ThemeManager::get_theme_name() const
{
    return theme_;
}

QString ThemeManager::get_theme() const
{
    return theme_;
}

QString ThemeManager::get_theme_color() const
{
    return accent_;
}

void ThemeManager::set_theme_color(const QString &hex)
{
    const QColor color(hex);
    if (!color.isValid())
        return;
    accent_ = color.name();
}

QString ThemeManager::get_backdrop_effect() const
{
    return backdrop_;
}

void ThemeManager::apply_backdrop_effect(const QString &effect)
{
    if (effect.isEmpty() || effect == backdrop_)
        return;
    backdrop_ = effect;
    emit backdropChanged(backdrop_);
    apply_to_windows();
}

void ThemeManager::force_theme(const QString &mode)
{
    const QString wanted = mode.compare(QStringLiteral("light"), Qt::CaseInsensitive) == 0
                               ? QStringLiteral("Light")
                           : mode.compare(QStringLiteral("dark"), Qt::CaseInsensitive) == 0
                               ? QStringLiteral("Dark")
                               : QString();
    // "system" / 空串 = 回到构造时读到的系统偏好。
    if (wanted.isEmpty())
        return;

    // RinUI 主题单例启动时会 toggle 当前模式，所以这里先写目标的反面，等 QML 加载时翻到 --theme 指定的主题。
    // 应用内没有其它 QML 调 setTheme/toggle_theme；若加界面切换主题，必须同时改这条链路。
    theme_ = wanted == QStringLiteral("Dark") ? QStringLiteral("Light") : QStringLiteral("Dark");
    emit themeChanged(theme_);
    apply_to_windows();
    qInfo("theme: --theme %s (pre-set %s; RinUI singleton will flip it on load)",
          qPrintable(wanted), qPrintable(theme_));
}

void ThemeManager::toggle_theme(const QString &current_mode)
{
    // QML 传进来的是它以为的当前模式；按相反方向切，避免两边状态不一致。
    const QString next = (current_mode.compare(QStringLiteral("Light"), Qt::CaseInsensitive) == 0)
                             ? QStringLiteral("Dark")
                             : QStringLiteral("Light");
    if (next == theme_)
        return;
    theme_ = next;
    emit themeChanged(theme_);
    // 深色模式要同步 DWM，否则非客户区标题栏会出现白边。
    apply_to_windows();
}

void ThemeManager::apply_to_windows()
{
    const auto windows = QGuiApplication::topLevelWindows();
    for (QWindow *window : windows) {
        if (!window)
            continue;
        apply_to_window(reinterpret_cast<void *>(window->winId()));
    }
}

void ThemeManager::apply_to_window(void *hwnd) const
{
#ifdef Q_OS_WIN
    if (!hwnd)
        return;
    const HWND handle = static_cast<HWND>(hwnd);

    // DWMWA_USE_IMMERSIVE_DARK_MODE = 20（旧 SDK 头文件里没有，写字面量）。
    const BOOL dark = theme_ == QStringLiteral("Dark") ? TRUE : FALSE;
    DwmSetWindowAttribute(handle, 20, &dark, sizeof(dark));

    // DWMWA_SYSTEMBACKDROP_TYPE = 38：1=None 2=Mica 3=Acrylic 4=Tabbed。
    int backdrop = 1;
    if (backdrop_ == QStringLiteral("mica"))
        backdrop = 2;
    else if (backdrop_ == QStringLiteral("acrylic"))
        backdrop = 3;
    else if (backdrop_ == QStringLiteral("tabbed"))
        backdrop = 4;
    DwmSetWindowAttribute(handle, 38, &backdrop, sizeof(backdrop));
#else
    Q_UNUSED(hwnd);
#endif
}