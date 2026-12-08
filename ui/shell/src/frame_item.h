#pragma once

#include "gpu_frame.h"

#include <QImage>
#include <QMutex>
#include <QQuickItem>
#include <QString>

#include <atomic>
#include <memory>

class QSGNode;
class QSGSimpleTextureNode;

// 直接消费共享内存槽的渲染项：上传裸 BGRA 为 QSGTexture；GPU 共享纹理失败则整体回退。
// 线程：submit* 在 GUI 线程只登记，读像素/开纹理在渲染线程；映射生命周期由 ViewerBridge 的锁保证。
class FrameItem : public QQuickItem
{
    Q_OBJECT
    // 0 = 保持宽高比适应（留黑边），1 = 铺满裁切；与画质抽屉的 fitMode 同义。
    Q_PROPERTY(int fitMode READ fitMode WRITE setFitMode NOTIFY fitModeChanged)

public:
    explicit FrameItem(QQuickItem *parent = nullptr);

    int fitMode() const { return m_fitMode; }
    void setFitMode(int mode);

    // header 是共享内存头（只读 seq），pixels 是槽内像素；调用方保证在下次 detachFrame/closeShm 前有效。
    void submitFrame(const uchar *header, const uchar *pixels, int width, int height, int stride);

    // 共享内存即将解除映射：等在途上传结束后返回，之后 updatePaintNode 不再碰这些指针。
    void detachFrame();

    // 状态行里的 gpu 对象；真正的打开发生在渲染线程，仅开关打开且校验（pid/handle/尺寸/seq）通过才进来。
    void submitGpuFrame(const GpuFrameInfo &info);
    // 会话结束/控制端换尺寸：丢掉未上屏的帧，避免下一场会话看到上一场的纹理。
    void clearGpuFrame();

    void setMapMutex(QMutex *mutex) { m_mapMutex = mutex; }

    // 统计由渲染线程写、GUI 线程读，用原子量即可（只用于日志）。
    quint64 uploaded() const { return m_uploaded.load(); }
    quint64 dropped() const { return m_dropped.load(); }
    quint64 uploadAvgUs() const
    {
        const quint64 n = m_uploaded.load() + m_dropped.load();
        return n ? m_uploadTotalUs.load() / n : 0;
    }
    quint64 uploadLastUs() const { return m_uploadLastUs.load(); }

    // GPU 路径统计：presented = 用共享纹理上屏的帧，skipped = seq 重复/乱序被跳过的帧。
    quint64 gpuPresented() const { return m_gpuPresented.load(); }
    quint64 gpuSkipped() const { return m_gpuSkipped.load(); }
    bool gpuActive() const { return m_gpuActive.load(); }
    // "active" / "inactive" / "failed: 原因"，给日志与验收断言用。
    QString gpuStatus() const;

signals:
    void fitModeChanged();
    // 渲染线程发现共享纹理走不通：记原因并通知 GUI，呈现回退共享内存。
    void gpuFailed(const QString &reason);

protected:
    QSGNode *updatePaintNode(QSGNode *oldNode, UpdatePaintNodeData *data) override;
    // 场景图失效（窗口关闭/换后端）时由 Qt 在渲染线程调用，释放缓存的 QSGTexture。
    void releaseResources() override;

private:
    struct Pending
    {
        const uchar *header = nullptr;
        const uchar *pixels = nullptr;
        int width = 0;
        int height = 0;
        int stride = 0;
        bool valid = false;
    };

    struct GpuPending
    {
        GpuFrameInfo info;
        bool valid = false;
    };

    // 适应留边 / 铺满裁切：缩放比两边一致才不会变形。
    void applyLayout(QSGSimpleTextureNode *node, int sourceWidth, int sourceHeight);
    void failGpu(const QString &reason);
    // 渲染线程：afterRendering 里把 keyed mutex 还给生产端（command buffer 已提交）。
    void releaseGpuSampling();

    QMutex m_lock;              // 只保护 Pending，临界区是几次指针赋值
    // mutable：gpuStatus() 是 const（只给日志读），但它要拿锁读 m_gpuError。
    mutable QMutex m_gpuLock;   // 只保护 m_gpuPending / m_gpuError
    QMutex *m_mapMutex = nullptr; // 保护共享内存映射，和 ViewerBridge 的 closeShm 共用
    Pending m_pending;
    GpuPending m_gpuPending;
    int m_fitMode = 0;
    std::atomic<quint64> m_uploaded{0};
    std::atomic<quint64> m_dropped{0};
    std::atomic<quint64> m_uploadLastUs{0};
    std::atomic<quint64> m_uploadTotalUs{0};
    // 只在渲染线程读写（m_gpuActive/m_gpuPresented 例外，GUI 线程只读）。
    std::unique_ptr<GpuTextureCache> m_gpuCache; // 只在渲染线程访问
    quint64 m_gpuLastSeq = 0;                    // 已上屏的最大 seq（严格递增的守门员）
    // afterRendering 只在 window() 存在后才能挂，懒连接一次。
    bool m_gpuAfterRenderingHooked = false;
    // 只用来限流告警，逐帧刷会把日志淹掉。
    bool m_gpuAcquireWarned = false;
    bool m_gpuDegradedLogged = false;
    bool m_gpuFailed = false;                    // 本会话不再尝试 GPU 路径
    QString m_gpuError;                          // 失败原因，受 m_gpuLock 保护
    std::atomic<bool> m_gpuActive{false};
    std::atomic<quint64> m_gpuPresented{0};
    std::atomic<quint64> m_gpuSkipped{0};
};
