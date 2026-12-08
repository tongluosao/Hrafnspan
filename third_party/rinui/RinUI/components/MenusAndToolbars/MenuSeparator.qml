import QtQuick
import QtQuick.Controls.Basic
import QtQuick.Layouts
import "../../themes"
import "../../components"


MenuSeparator {
    id: root
    Layout.fillWidth: true

    contentItem: Rectangle {
        implicitHeight: 1
        color: Theme.currentTheme.colors.dividerBorderColor
    }
}
