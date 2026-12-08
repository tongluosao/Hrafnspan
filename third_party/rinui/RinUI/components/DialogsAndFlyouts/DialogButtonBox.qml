import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import "../../components"


DialogButtonBox {
    id: buttonBox

    implicitWidth: 320

    background: Rectangle {
        anchors.fill: parent
        color: Theme.currentTheme.colors.backgroundColor
        border.color: Theme.currentTheme.colors.windowBorderColor
        radius: Theme.currentTheme.appearance.windowRadius

        Rectangle {
            anchors.top: parent.top
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.margins: 1
            height: parent.radius
            color: parent.color
        }
    }

    padding: 24
    spacing: 8

    alignment: undefined

    function setPrimaryButton(button) {
        if (!button)
            return

        if ("defaultButton" in buttonBox)
            buttonBox["defaultButton"] = button
        else
            button.highlighted = true
    }

    contentItem: RowLayout {
        spacing: buttonBox.spacing

        Repeater {
            model: buttonBox.contentModel
        }
    }

    delegate: Button {
        Layout.alignment: Qt.AlignRight
        Layout.preferredWidth: buttonBox.availableWidth / 2
        Layout.fillWidth: !(buttonBox.count === 1)
        highlighted: DialogButtonBox.buttonRole === DialogButtonBox.AcceptRole  // 高亮

        Component.onCompleted: {
            if (highlighted)
                buttonBox.setPrimaryButton(this)
        }
    }
}
