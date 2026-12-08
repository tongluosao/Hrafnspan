#pragma once

#include <QString>
#include <QtGlobal>

#include <memory>

class QQuickWindow;
class QSGTexture;

// 控制端状态行里的 gpu 对象 {pid,handle,width,height,format,seq,sync,key}：像素在解码器进程的 D3D11 共享纹理里。
// sync/key 与 crates/hrafnspan-codec/src/keyed_sync.rs 是同一协议，改一边必须改另一边。
struct GpuFrameInfo
{
    quint32 pid = 0;
    quint64 handle = 0;
    int width = 0;
    int height = 0;
    quint64 seq = 0;
    QString format;
    // 生产端声明的同步方式（"keyed-mutex" / "seq"），用于日志与降级判定。
    QString sync;
    // 采样前 Acquire 用的 key；两边都是 0，不能拿 0 当「没有锁」的判据，要看 sync 字符串。
    quint64 syncKey = 0;

    bool isValid() const;
    // 是否走 keyed mutex；降级时生产端发 "seq"，只靠 seq 门。
    bool keyedSync() const { return sync == QLatin1String("keyed-mutex"); }
};

// 共享纹理缓存（仅渲染线程）：句柄 → ID3D11Texture2D → QRhiTexture → QSGTexture，按句柄缓存避免每帧三次系统调用。
// 线程：createFrom 与 createTextureFromRhiTexture 只能在 scenegraph 渲染线程调用。
class GpuTextureCache
{
public:
    GpuTextureCache();
    ~GpuTextureCache();

    // 拿到可交给 QSGSimpleTextureNode 的纹理；失败返回 nullptr 并写原因，调用方整体回退共享内存。
    QSGTexture *texture(QQuickWindow *window, const GpuFrameInfo &info, QString *error);

    // 采样前拿槽：AcquireSync(key, 8ms)。返回 true 且 degraded=false 时已持有内核锁，采样后必须 releaseSampling()。
    // 返回 false 表示没拿到锁（超时/异常），本帧不能采样；上一次遗留的锁会先还掉。
    bool acquireSampling(const GpuFrameInfo &info, quint64 key, bool *degraded, QString *error);

    // 采样完把槽还给生产端；不要在 afterRendering 里调用——那只保证命令已提交，GPU 可能仍在采样，会黑屏。
    // 本函数保留为强制释放路径（场景图失效、会话失败、析构），正常路径用 markFrameSubmitted()。
    void releaseSampling();

    // 本帧采样命令已提交（afterRendering 调用）：只发 D3D11_QUERY_EVENT 的 End()。
    // 下一次 acquireSampling() 用 GetData 确认 GPU 读完后才 ReleaseSync，提前还锁会黑屏。
    void markFrameSubmitted();

    // 释放全部缓存纹理（同样要求渲染线程）；换 backend、会话结束、场景图失效时调用。
    void clear();

    quint64 opens() const;   // 真正打开过几个句柄（不是帧数）
    int cached() const;

private:
    struct Impl;
    std::unique_ptr<Impl> d;
};
