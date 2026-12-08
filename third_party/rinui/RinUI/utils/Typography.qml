pragma Singleton
import QtQuick

QtObject {
    id: typography

    enum Type {
        Display,
        TitleLarge,
        Title,
        Subtitle,
        Body,
        BodyStrong,
        BodyLarge,
        Caption
    }
}
