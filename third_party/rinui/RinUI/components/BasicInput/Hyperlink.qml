import QtQuick
import QtQuick.Controls
import "../../themes"
import "../../components"


Button {
    id: root
    property url openUrl: root.openUrl
    property alias url: root.openUrl
    flat: true
    highlighted: true
    // underline: !root.hovered

    onClicked: {
        Qt.openUrlExternally(openUrl)
    }
}
