import QtQuick
import QtQuick.Controls.Basic as C

Item {
    id: dialog
    anchors.fill: parent
    z: 180
    visible: viewer && viewer.offlineReturn.length > 0
    property bool copied: false
    onVisibleChanged: copied = false

    Rectangle {
        anchors.fill: parent
        color: "#70000000"
        MouseArea { anchors.fill: parent; acceptedButtons: Qt.AllButtons }
    }
    Rectangle {
        width: Math.min(480, parent.width - 32)
        height: Math.min(content.implicitHeight + 48, parent.height - 32)
        anchors.centerIn: parent
        color: "#202126"
        radius: 18
        C.ScrollView {
            anchors.fill: parent
            anchors.margins: 24
            clip: true
            contentWidth: availableWidth
            Column {
                id: content
                width: parent.width
                spacing: 18
                Text { text: qsTr("完成跨网配对"); color: "#ffffff"; font.pixelSize: 22; font.bold: true }
                Text {
                    width: parent.width
                    text: qsTr("将回传码交给被控端，随后自动连接。")
                    color: "#d5d5dc"; font.pixelSize: 15; wrapMode: Text.WordWrap
                }
                Image {
                    width: Math.min(320, parent.width); height: width
                    anchors.horizontalCenter: parent.horizontalCenter
                    source: dialog.visible ? viewer.offlineReturnQr(640) : ""
                    fillMode: Image.PreserveAspectFit; smooth: false
                }
                Row {
                    anchors.horizontalCenter: parent.horizontalCenter
                    spacing: 12
                    C.Button {
                        text: dialog.copied ? qsTr("已复制") : qsTr("复制回传码")
                        implicitHeight: 44; implicitWidth: 144
                        contentItem: Text { text: parent.text; color: "white"; font.pixelSize: 15; horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter }
                        background: Rectangle { color: parent.down ? "#2859b8" : "#3478f6"; radius: 8 }
                        onClicked: { viewer.copyOfflineReturn(); dialog.copied = true }
                    }
                    C.Button {
                        text: qsTr("取消连接"); implicitHeight: 44; implicitWidth: 120
                        contentItem: Text { text: parent.text; color: "#ededf4"; font.pixelSize: 15; horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter }
                        background: Rectangle { color: parent.down ? "#41434c" : "#30323a"; radius: 8 }
                        onClicked: viewer.stop()
                    }
                }
            }
        }
    }
}
