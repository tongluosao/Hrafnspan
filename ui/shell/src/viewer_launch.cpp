#include "viewer_launch.h"

#include <QCoreApplication>

QString viewerMissingMessage()
{
    // 写出两种动作；不写具体盘符路径——那是构建机器的事实。
    return QCoreApplication::translate(
        "viewer_launch",
        "找不到控制端程序 hrafnspan-viewer.exe：用 --viewer 指定它的路径，或先构建控制端"
        "（cargo build -p hrafnspan-viewer）。");
}
