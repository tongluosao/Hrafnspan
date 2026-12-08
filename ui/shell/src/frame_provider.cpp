#include "frame_provider.h"

#include <QMutexLocker>

FrameImageProvider::FrameImageProvider()
    : QQuickImageProvider(QQuickImageProvider::Image)
{
}

QImage FrameImageProvider::requestImage(const QString &id, QSize *size, const QSize &requestedSize)
{
    Q_UNUSED(id);
    QMutexLocker lock(&m_mutex);
    if (m_frame.isNull()) {
        if (size)
            *size = QSize(0, 0);
        return {};
    }
    // 视频按原始像素呈现，缩放交给 QML 的 Image.fillMode。
    Q_UNUSED(requestedSize);
    if (size)
        *size = m_frame.size();
    return m_frame;
}

void FrameImageProvider::setFrame(int width, int height, const QByteArray &bgra)
{
    if (width <= 0 || height <= 0)
        return;
    const qsizetype expected = qsizetype(width) * height * 4;
    if (bgra.size() < expected)
        return;

    // 小端机器上 BGRA 即 Format_ARGB32；QImage(uchar*) 不接管内存，必须 copy()。
    const QImage view(reinterpret_cast<const uchar *>(bgra.constData()), width, height,
                      width * 4, QImage::Format_ARGB32);
    QMutexLocker lock(&m_mutex);
    m_frame = view.copy();
    ++m_counter;
}

void FrameImageProvider::setImage(const QImage &frame)
{
    if (frame.isNull())
        return;
    QMutexLocker lock(&m_mutex);
    m_frame = frame; // QImage 隐式共享，这里只加一次引用计数
    ++m_counter;
}

quint64 FrameImageProvider::counter() const
{
    QMutexLocker lock(&m_mutex);
    return m_counter;
}
