// 细滚动条：4px 圆头，位置与长度按视口/内容比例计算。
// 不用 RinUI ScrollBar（自带三角按钮与槽，像第二条导航栏）；声明为 Flickable 子项并绑定 flickable。
import QtQuick
import RinUI

Item {
    id: scroll
    // 被服务的 Flickable。为空时整根隐藏，不会在没绑定时画一根跑错位置的条。
    property Flickable flickable: null
    readonly property bool needed: scroll.flickable !== null
        && scroll.flickable.contentHeight > scroll.flickable.height + 1

    // 滑块高度按视口/内容比例算，最短 24px，否则长内容时抓不住。
    readonly property real trackHeight: scroll.flickable ? scroll.flickable.height : 0
    readonly property real thumbHeight: {
        if (!scroll.flickable || scroll.flickable.contentHeight <= 0)
            return 0;
        return Math.min(scroll.trackHeight,
                        Math.max(24, scroll.trackHeight * scroll.trackHeight
                                      / scroll.flickable.contentHeight));
    }
    readonly property real maxScroll: scroll.flickable
        ? Math.max(0, scroll.flickable.contentHeight - scroll.flickable.height) : 0
    readonly property real travel: Math.max(0, scroll.trackHeight - scroll.thumbHeight)

    visible: scroll.needed
    x: scroll.flickable ? scroll.flickable.width - scroll.width - 2 : 0
    y: scroll.maxScroll > 0
       ? Math.min(scroll.travel, Math.max(0, scroll.flickable.contentY) / scroll.maxScroll * scroll.travel)
       : 0
    width: 8
    height: scroll.thumbHeight
    z: 10

    Rectangle {
        id: bar
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        width: 4
        height: parent.height
        radius: 2
        color: scrollHover.hovered ? UiTokens.scrollThumbHover : UiTokens.scrollThumb
        Behavior on color { ColorAnimation { duration: UiTokens.durationFast } }
    }

    HoverHandler {
        id: scrollHover
        acceptedDevices: PointerDevice.Mouse
    }
}
