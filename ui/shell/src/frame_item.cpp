#include "frame_item.h"
#include "shared_frame_view.h"

#include <QElapsedTimer>
#include <QMutexLocker>
#include <QQuickWindow>
#include <QSGSimpleTextureNode>

#include <atomic>
#include <cstring>

namespace {

// 头布局见 crates/hrafnspan-viewer/src/ipcshm.rs：magic(0) version(4) seq(8) ...
quint64 readSeq(const uchar *header)
{
    quint64 value = 0;
    if (header)
        std::memcpy(&value, header + 8, sizeof(value));
    std::atomic_thread_fence(std::memory_order_acquire);
    return value;
}

} // namespace

FrameItem::FrameItem(QQuickItem *parent)
    : QQuickItem(parent)
    , m_gpuCache(std::make_unique<GpuTextureCache>())
{
    setFlag(ItemHasContents, true);
}

void FrameItem::setFitMode(int mode)
{
    if (mode == m_fitMode)
        return;
    m_fitMode = mode;
    emit fitModeChanged();
    update();
}

void FrameItem::submitFrame(const uchar *header, const uchar *pixels, int width, int height, int stride)
{
    if (!header || !pixels || width <= 0 || height <= 0 || stride <= 0)
        return;
    {
        QMutexLocker lock(&m_lock);
        m_pending.header = header;
        m_pending.pixels = pixels;
        m_pending.width = width;
        m_pending.height = height;
        m_pending.stride = stride;
        m_pending.valid = true;
    }
    update();
}

void FrameItem::submitGpuFrame(const GpuFrameInfo &info)
{
    if (!info.isValid())
        return;
    {
        QMutexLocker lock(&m_gpuLock);
        m_gpuPending.info = info;
        m_gpuPending.valid = true;
    }
    update();
}

void FrameItem::clearGpuFrame()
{
    QMutexLocker lock(&m_gpuLock);
    m_gpuPending.valid = false;
}

QString FrameItem::gpuStatus() const
{
    QMutexLocker lock(&m_gpuLock);
    if (!m_gpuError.isEmpty())
        return m_gpuError;
    return m_gpuActive.load() ? QStringLiteral("active") : QStringLiteral("inactive");
}

void FrameItem::detachFrame()
{
    // 先拿映射锁等在途上传读完，再让 pending 失效；加锁顺序与渲染线程一致，不会互锁。
    if (m_mapMutex) {
        QMutexLocker mapLock(m_mapMutex);
        QMutexLocker lock(&m_lock);
        m_pending = {};
    } else {
        QMutexLocker lock(&m_lock);
        m_pending = {};
    }
    update();
}

void FrameItem::releaseGpuSampling()
{
    // afterRendering 只代表命令已提交，不保证 GPU 采样完成；直接 ReleaseSync 会让生产端立即改写，D3D11 返回黑帧。
    // 这里只发 D3D11_QUERY_EVENT 结束标记，下一帧 GetData 确认后才 ReleaseSync；2 帧未完成则告警并强制释放。
    if (m_gpuCache)
        m_gpuCache->markFrameSubmitted();
}

void FrameItem::releaseResources()
{
    // 场景图失效时放掉缓存纹理：在 GUI 线程删除已销毁 QRhi 的纹理会崩；先还锁再删。
    if (m_gpuCache) {
        m_gpuCache->releaseSampling();
        m_gpuCache->clear();
    }
    m_gpuLastSeq = 0;
    m_gpuActive.store(false);
}

void FrameItem::applyLayout(QSGSimpleTextureNode *node, int sourceWidth, int sourceHeight)
{
    // 与 QML Image.fillMode 同义：适应留边 / 铺满裁切，缩放比一致才不变形。
    const qreal sx = width() / qreal(sourceWidth);
    const qreal sy = height() / qreal(sourceHeight);
    const qreal scale = (m_fitMode == 1) ? qMax(sx, sy) : qMin(sx, sy);
    const QSizeF shown(sourceWidth * scale, sourceHeight * scale);
    node->setRect(QRectF((width() - shown.width()) / 2.0, (height() - shown.height()) / 2.0,
                         shown.width(), shown.height()));
}

void FrameItem::failGpu(const QString &reason)
{
    if (m_gpuFailed)
        return;
    m_gpuFailed = true;
    {
        QMutexLocker lock(&m_gpuLock);
        m_gpuError = reason;
        m_gpuPending.valid = false;
    }
    if (m_gpuCache) {
        m_gpuCache->releaseSampling();
        m_gpuCache->clear();
    }
    m_gpuActive.store(false);
    // 同一行写清原因：验收脚本只认这一行。
    qWarning("gpu zero-copy 不可用：%s（本会话回退共享内存路径）", qPrintable(reason));
    emit gpuFailed(reason);
}

QSGNode *FrameItem::updatePaintNode(QSGNode *oldNode, UpdatePaintNodeData *data)
{
    Q_UNUSED(data);
    auto *node = static_cast<QSGSimpleTextureNode *>(oldNode);
    if (!node) {
        node = new QSGSimpleTextureNode();
        node->setOwnsTexture(true);
        node->setFiltering(QSGTexture::Linear);
    }
    if (!window())
        return node;

    // ---- GPU 零拷贝：共享纹理已经在显卡上，这里只负责开一次句柄并换纹理 ----
    GpuPending gpu;
    {
        QMutexLocker lock(&m_gpuLock);
        gpu = m_gpuPending;
        m_gpuPending.valid = false;
    }
    if (gpu.valid && !m_gpuFailed && m_gpuCache) {
        QString error;
        QSGTexture *texture = m_gpuCache->texture(window(), gpu.info, &error);
        bool present = false;
        if (!texture) {
            failGpu(error);
        } else if (gpu.info.seq <= m_gpuLastSeq) {
            // seq 门：重复/乱序的状态行一律跳过，继续用上一张纹理。
            m_gpuSkipped.fetch_add(1);
        } else if (gpu.info.keyedSync()) {
            if (!m_gpuAfterRenderingHooked) {
                // Direct 连接让结束标记在渲染线程发出；这里不能还锁——GPU 可能仍在采样（会黑屏）。
                m_gpuAfterRenderingHooked = true;
                connect(window(), &QQuickWindow::afterRendering, this,
                        &FrameItem::releaseGpuSampling, Qt::DirectConnection);
            }
            bool degraded = false;
            if (!m_gpuCache->acquireSampling(gpu.info, gpu.info.syncKey, &degraded, &error)) {
                // 拿不到锁 = 生产端正在写这一帧：保留上一张纹理、丢掉这一帧，绝不采样。
                m_gpuSkipped.fetch_add(1);
                if (!m_gpuAcquireWarned) {
                    m_gpuAcquireWarned = true;
                    qWarning("gpu zero-copy: 共享纹理加锁失败，跳过该帧（%s）",
                             qPrintable(error));
                }
            } else {
                if (degraded && !m_gpuDegradedLogged) {
                    m_gpuDegradedLogged = true;
                    qWarning("gpu zero-copy: 共享纹理没有 keyed mutex，降级为 seq 门"
                             "（写保护窗口重新出现）");
                }
                present = true;
            }
        } else {
            // 生产端自己声明 seq 门（降级/老进程）：没有锁可用，按 seq 走。
            present = true;
        }
        if (present) {
            m_gpuLastSeq = gpu.info.seq;
            // 首次从共享内存切过来时节点 owns=true，setTexture 会删掉上一张上传纹理；之后 owns=false。
            node->setTexture(texture);
            node->setOwnsTexture(false);
            {
                // 这一帧已由共享纹理呈现，共享内存那份不必再上传。
                QMutexLocker lock(&m_lock);
                m_pending.valid = false;
            }
            applyLayout(node, gpu.info.width, gpu.info.height);
            const quint64 presented = m_gpuPresented.fetch_add(1) + 1;
            if (presented == 1 || presented % 120 == 0) {
                qInfo("gpu zero-copy present: seq=%llu handle=0x%llx %dx%d presented=%llu "
                      "opens=%llu skipped=%llu",
                      static_cast<unsigned long long>(gpu.info.seq),
                      static_cast<unsigned long long>(gpu.info.handle), gpu.info.width,
                      gpu.info.height, static_cast<unsigned long long>(presented),
                      static_cast<unsigned long long>(m_gpuCache->opens()),
                      static_cast<unsigned long long>(m_gpuSkipped.load()));
            }
            if (!m_gpuActive.exchange(true))
                qInfo("gpu zero-copy: 共享纹理已上屏（不再每帧上传像素）");
            return node;
        }
    }

    // Match detachFrame's lock order; never retain a pointer across unmapping.
    QMutexLocker mapLock(m_mapMutex);
    Pending pending;
    {
        QMutexLocker lock(&m_lock);
        pending = m_pending;
        m_pending.valid = false; // 一帧只上传一次；重复 update 不会重复拷同一帧
    }
    if (!pending.valid)
        return node;

    const auto latest = hrafnspan::latestSharedFrame(pending.header, pending.width, pending.height);
    if (!latest) { m_dropped.fetch_add(1); return node; }
    // Skip the GUI's obsolete slot and upload the latest completed picture.
    const quint64 seqBefore = latest->sequence;
    const QImage view(latest->pixels, pending.width, pending.height, pending.stride,
                      QImage::Format_ARGB32);
    QElapsedTimer timer;
    timer.start();
    QSGTexture *texture =
        window()->createTextureFromImage(view, QQuickWindow::TextureHasAlphaChannel);
    const quint64 elapsedUs = quint64(timer.nsecsElapsed() / 1000);
    const quint64 seqAfter = readSeq(pending.header);

    m_uploadLastUs.store(elapsedUs);
    m_uploadTotalUs.fetch_add(elapsedUs);
    if (!texture || seqBefore != seqAfter) {
        delete texture;
        m_dropped.fetch_add(1);
        return node;
    }

    // 所有权交接：GPU 帧（owns=false）时 setTexture 不删纹理，随后拿回所有权；上传帧则顺手删旧纹理。
    // 不能 setTexture(nullptr) 先摘：Qt 6.8 会解引用空纹理崩溃，直接传新纹理。
    node->setTexture(texture);
    node->setOwnsTexture(true);

    applyLayout(node, pending.width, pending.height);
    m_uploaded.fetch_add(1);
    return node;
}
