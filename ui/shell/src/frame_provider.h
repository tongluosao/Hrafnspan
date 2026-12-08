#pragma once

#include <QByteArray>
#include <QImage>
#include <QMutex>
#include <QQuickImageProvider>

// 把 Rust 数据面解码出的 BGRA 帧包装成 QML 图像源：Image { source: "image://hrafnspan/frame?t=" + viewer.frameCount }
// 线程：requestImage 在渲染线程、setFrame 在 GUI 线程，内部加锁并返回拷贝。
class FrameImageProvider : public QQuickImageProvider
{
public:
    FrameImageProvider();

    QImage requestImage(const QString &id, QSize *size, const QSize &requestedSize) override;

    // 由 ViewerBridge 收到整帧后调用，会做一次 BGRA → ARGB32 拷贝。
    void setFrame(int width, int height, const QByteArray &bgra);

    // 共享内存路径入口：像素已在 QImage 里，只做隐式共享，不再整帧 memcpy。
    void setImage(const QImage &frame);

    // 已收到的帧数；QML 用它拼出每次变化的 URL 以强制刷新。
    quint64 counter() const;

private:
    mutable QMutex m_mutex;
    QImage m_frame;
    quint64 m_counter = 0;
};
