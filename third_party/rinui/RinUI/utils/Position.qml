pragma Singleton
import QtQuick

QtObject {
    id: typography

    enum Type {
        Top,
        Bottom,
        Left,
        Right,
        TopLeft,
        TopRight,
        BottomLeft,
        BottomRight,
        Center,
        AlignCenter,
        None
    }
}
