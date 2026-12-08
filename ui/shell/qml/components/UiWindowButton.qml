// 窗口按钮：最小化 / 最大化还原 / 关闭。
// 自绘而不用 RinUI CtrlBtn：后者内部裸标识符 window 解析失败，图标画不出来。
import QtQuick
import RinUI

Item {
    id: btn
    // 0 = 最大化/还原，1 = 最小化，2 = 关闭
    property int mode: 0
    // 目标窗口由使用方传入：本文件不直接依赖 Window 类型（RinUI 也导出了同名类型）。
    property var targetWindow: null

    implicitWidth: 46
    implicitHeight: 32

    HoverHandler {
        id: hover
        acceptedDevices: PointerDevice.Mouse
    }

    Rectangle {
        anchors.fill: parent
        color: btn.mode === 2 && hover.hovered
               ? Theme.currentTheme.colors.captionCloseColor
               : hover.hovered ? Theme.currentTheme.colors.subtleSecondaryColor
                               : "transparent"
        Behavior on color { ColorAnimation { duration: 90 } }
    }

    Icon {
        anchors.centerIn: parent
        size: btn.mode === 0 ? 14 : 16
        name: btn.mode === 0 ? "ic_fluent_square_20_regular"
              : btn.mode === 1 ? "ic_fluent_subtract_20_regular"
                               : "ic_fluent_dismiss_20_regular"
        color: btn.mode === 2 && hover.hovered
               ? Theme.currentTheme.colors.captionCloseTextColor
               : Theme.currentTheme.colors.textColor
    }

    MouseArea {
        anchors.fill: parent
        acceptedButtons: Qt.LeftButton
        onClicked: {
            if (!btn.targetWindow)
                return;
            if (btn.mode === 0) {
                // QWindow::Visibility: 4 = Maximized。
                if (btn.targetWindow.visibility === 4)
                    btn.targetWindow.showNormal();
                else
                    btn.targetWindow.showMaximized();
            } else if (btn.mode === 1) {
                btn.targetWindow.showMinimized();
            } else {
                btn.targetWindow.close();
            }
        }
    }
}
