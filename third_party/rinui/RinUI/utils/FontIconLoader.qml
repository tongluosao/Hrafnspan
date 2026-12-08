pragma Singleton
import QtQuick
import "../themes"


Item {
    property string name: fontLoader.name
    FontLoader {
        id: fontLoader
        source: Utils.fontIconSource
    }
}
