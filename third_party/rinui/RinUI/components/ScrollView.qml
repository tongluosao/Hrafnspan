import QtQuick
import QtQuick.Templates
import "../themes"
import "../components"

ScrollView {
    ScrollBar.vertical: ScrollBar {
        policy: ScrollBar.AsNeeded
    }
    ScrollBar.horizontal: ScrollBar {
        policy: ScrollBar.AsNeeded
    }
}
