import QtQuick
import QtQuick.Controls.Basic as C

FocusScope {
    id: dialog
    anchors.fill: parent
    z: 185
    visible: viewer && viewer.windowsSessionPending
    focus: visible
    onVisibleChanged: if (visible) forceActiveFocus()
    property var rows: {
        try { return JSON.parse(viewer.windowsSessionsJson) } catch (e) { return [] }
    }
    function reason(row) {
        if (row.unavailable === "Locked") return qsTr("已锁定")
        if (row.unavailable === "Busy") return qsTr("正在使用")
        if (row.unavailable === "Starting") return qsTr("正在准备")
        if (row.unavailable === "Inactive") return qsTr("已断开")
        return row.selectable ? "" : qsTr("暂不可用")
    }
    Keys.onPressed: function(event) {
        if (event.key === Qt.Key_Escape) { viewer.stop(); event.accepted = true; return }
        if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) { viewer.selectWindowsSession(sessions.currentIndex); event.accepted = true; return }
        if (event.key !== Qt.Key_Up && event.key !== Qt.Key_Down) return
        var step = event.key === Qt.Key_Up ? -1 : 1
        for (var n = 1; n <= rows.length; ++n) {
            var next = (sessions.currentIndex + step * n + rows.length) % rows.length
            if (rows[next].selectable) { sessions.currentIndex = next; sessions.positionViewAtIndex(next, ListView.Contain); break }
        }
        event.accepted = true
    }
    Rectangle {
        anchors.fill: parent
        color: "#70000000"
        MouseArea { anchors.fill: parent; acceptedButtons: Qt.AllButtons }
    }
    Rectangle {
        anchors.centerIn: parent
        width: Math.min(480, parent.width - 32)
        height: content.implicitHeight + 40
        radius: 18
        color: "#202126"
        Column {
            id: content
            anchors { left: parent.left; right: parent.right; top: parent.top; margins: 20 }
            spacing: 16
            Text { text: qsTr("选择 Windows 会话"); color: "#ffffff"; font.pixelSize: 22; font.bold: true }
            ListView {
                id: sessions
                width: parent.width
                height: Math.min(count * 80, Math.max(80, dialog.height - 220), 400)
                clip: true
                spacing: 8
                model: dialog.rows
                boundsBehavior: Flickable.StopAtBounds
                C.ScrollBar.vertical: C.ScrollBar { policy: C.ScrollBar.AsNeeded }
                delegate: C.ItemDelegate {
                    id: sessionRow
                    required property var modelData
                    required property int index
                    width: ListView.view.width
                    height: 72
                    enabled: modelData.selectable
                    padding: 14
                    background: Rectangle {
                        radius: 10
                        color: sessionRow.down ? "#34496d" : sessionRow.hovered ? "#303b4e" : "#2b2d35"
                        border.color: sessionRow.hovered || (dialog.activeFocus && sessions.currentIndex === sessionRow.index) ? "#538ef4" : "transparent"
                    }
                    contentItem: Item {
                        Column {
                            anchors { left: parent.left; right: status.left; rightMargin: 12; verticalCenter: parent.verticalCenter }
                            spacing: 5
                            Text { width: parent.width; text: sessionRow.modelData.username; color: sessionRow.enabled ? "#ffffff" : "#a7aab4"; font.pixelSize: 17; elide: Text.ElideRight }
                            Text { width: parent.width; text: sessionRow.modelData.name + " · " + qsTr("会话") + " " + sessionRow.modelData.target.id; color: "#b8bdca"; font.pixelSize: 14; elide: Text.ElideRight }
                        }
                        Text {
                            id: status
                            anchors { right: parent.right; verticalCenter: parent.verticalCenter }
                            text: sessionRow.enabled ? "›" : dialog.reason(sessionRow.modelData)
                            color: sessionRow.enabled ? "#80b3ff" : "#b8bdca"
                            font.pixelSize: sessionRow.enabled ? 28 : 14
                        }
                    }
                    onClicked: viewer.selectWindowsSession(index)
                }
            }
            Text {
                visible: dialog.rows.length === 0
                text: qsTr("暂无可连接的会话")
                color: "#b8bdca"; font.pixelSize: 16
            }
            C.Button {
                anchors.right: parent.right
                text: qsTr("取消连接")
                implicitHeight: 42; implicitWidth: 112
                contentItem: Text { text: parent.text; color: "#ededf4"; font.pixelSize: 15; horizontalAlignment: Text.AlignHCenter; verticalAlignment: Text.AlignVCenter }
                background: Rectangle { color: parent.down ? "#41434c" : "#30323a"; radius: 8 }
                onClicked: viewer.stop()
            }
        }
    }
}
