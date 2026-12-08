// 设计 token：颜色/字号/圆角/间距/控件高度只在此定义，页面只选名字不选数值。
// 颜色取自 RinUI 主题；压在视频画面上的浮层只能用半透明白/黑，否则会挖掉画面。
pragma Singleton
import QtQuick
import RinUI

QtObject {
    id: tokens

    // ---------- 颜色：底 / 面 / 边框 ----------
    readonly property color bg: Theme.currentTheme.colors.backgroundColor
    readonly property color surface: Theme.currentTheme.colors.cardColor
    readonly property color surfaceAlt: Theme.currentTheme.colors.cardSecondaryColor
    readonly property color surfaceActive: Theme.currentTheme.colors.cardTertiaryColor
    readonly property color surfaceHover: Theme.currentTheme.colors.controlSecondaryColor
    // 深色模式下 RinUI 的三档淡色在 #202020 底上对比不足，按层级重给：分割线 < 边框 < 强调边框。
    // 次级文字抬亮到白 72% / 62%，避免未选中态看起来像禁用。
    readonly property bool darkMode: Theme.currentTheme.isDark
    readonly property color border: darkMode ? Qt.rgba(1, 1, 1, 0.16)
                                             : Theme.currentTheme.colors.controlBorderColor
    readonly property color borderStrong: darkMode ? Qt.rgba(1, 1, 1, 0.30)
                                                   : Theme.currentTheme.colors.controlBorderStrongColor
    readonly property color divider: darkMode ? Qt.rgba(1, 1, 1, 0.14)
                                              : Theme.currentTheme.colors.dividerBorderColor

    // ---------- 颜色：文字 ----------
    readonly property color textPrimary: Theme.currentTheme.colors.textColor
    // 深色模式下两档次级文字抬亮（0.72 / 0.62），否则未选中态像禁用。
    readonly property color textSecondary: darkMode ? Qt.rgba(1, 1, 1, 0.72)
                                                    : Theme.currentTheme.colors.textSecondaryColor
    readonly property color textMuted: darkMode ? Qt.rgba(1, 1, 1, 0.62)
                                                : Theme.currentTheme.colors.textTertialyColor
    readonly property color textDisabled: Theme.currentTheme.colors.textDisabledColor

    // ---------- 颜色：语义 ----------
    readonly property color accent: Theme.currentTheme.colors.primaryColor.a > 0
        ? Theme.currentTheme.colors.primaryColor
        : "#6d7cff"
    // 名字不能以 on 开头：QML 会把 onXxx 当信号处理器解析（`onAccent` 会报
    // "Cannot assign a value to a signal"），整个文件因此加载失败。
    readonly property color textOnAccent: "#ffffff"
    readonly property color success: Theme.currentTheme.colors.systemSuccessColor
    // 危险区只用 systemCritical 描边与强调，不铺满红字。
    readonly property color danger: Theme.currentTheme.colors.systemCriticalColor
    // 警示黄压在深色画面上太刺眼，取一层暖色替代。
    readonly property color warning: "#f2c08a"
    readonly property color accentSoft: Qt.alpha(tokens.accent, 0.14)
    readonly property color accentBorder: Qt.alpha(tokens.accent, 0.45)
    readonly property color dangerBorder: Qt.alpha(tokens.danger, 0.55)
    readonly property color dangerSoft: Qt.alpha(tokens.danger, 0.07)

    // ---------- 颜色：压在画面 / 浮层上 ----------
    readonly property color overlaySurface: "#8c000000"
    readonly property color overlaySurfaceStrong: "#f2101014"
    readonly property color overlayBorder: Qt.rgba(1, 1, 1, 0.15)
    readonly property color overlayBorderStrong: Qt.rgba(1, 1, 1, 0.20)
    readonly property color overlayHover: Qt.rgba(1, 1, 1, 0.14)
    readonly property color overlayHoverStrong: Qt.rgba(1, 1, 1, 0.22)
    readonly property color overlayText: "#ffffff"
    readonly property color overlayTextDim: "#ccffffff"
    readonly property color overlayTextMuted: "#a6a6b2"
    readonly property color overlayTextFaint: "#66ffffff"

    // ---------- 颜色：滚动指示 ----------
    readonly property color scrollThumb: Qt.rgba(1, 1, 1, 0.20)
    readonly property color scrollThumbHover: Qt.rgba(1, 1, 1, 0.38)

    // ---------- 字号 / 字重 / 行高 ----------
    readonly property int fontPageTitle: 22
    readonly property int linePageTitle: 28
    readonly property int fontSectionTitle: 15
    readonly property int lineSectionTitle: 20
    readonly property int fontRowTitle: 14
    readonly property int lineRowTitle: 20
    readonly property int fontBody: 13
    readonly property int lineBody: 18
    readonly property int fontCaption: 13
    readonly property int lineCaption: 18
    readonly property int fontMonoSmall: 11
    readonly property int lineMonoSmall: 14
    readonly property string monoFamily: "Cascadia Mono"
    readonly property int weightStrong: Font.DemiBold
    readonly property int weightMedium: Font.Medium

    // ---------- 圆角 ----------
    readonly property int radiusCard: 12
    readonly property int radiusControl: 8
    readonly property int radiusSmall: 6
    readonly property int radiusPill: 999

    // ---------- 间距 ----------
    readonly property int space2: 2
    readonly property int space4: 4
    readonly property int space6: 6
    readonly property int space8: 8
    readonly property int space10: 10
    readonly property int space12: 12
    readonly property int space16: 16
    readonly property int space20: 20
    readonly property int space24: 24
    readonly property int space32: 32

    // ---------- 控件尺寸 ----------
    // 下拉 / 输入框 / 按钮统一 32 高：同一行里三个控件不再各自差 2px。
    readonly property int controlHeight: 32
    readonly property int buttonHeight: 30
    readonly property int rowMinHeight: 60
    readonly property int cardPadding: 14

    // ---------- 动效 ----------
    readonly property int durationFast: 90
    readonly property int duration: 130
}
