#include "gpu_frame.h"

#include <QDebug>
#include <QQuickWindow>
#include <QSGTexture>
#include <QSize>

#include <rhi/qrhi.h>

#include <vector>

#ifdef Q_OS_WIN
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <d3d11_1.h> // 会带上 <dxgi.h>，IDXGIKeyedMutex 就声明在那里（Win8+）
#endif

bool GpuFrameInfo::isValid() const
{
    return pid != 0 && handle != 0 && width > 0 && height > 0 && seq != 0;
}

namespace {

const char *backendName(QRhi::Implementation impl)
{
    switch (impl) {
    case QRhi::Null:
        return "Null";
    case QRhi::OpenGLES2:
        return "OpenGL";
    case QRhi::Vulkan:
        return "Vulkan";
    case QRhi::Metal:
        return "Metal";
    case QRhi::D3D11:
        return "D3D11";
    case QRhi::D3D12:
        return "D3D12";
    }
    return "unknown";
}

int maxEntries()
{
    // 解码器是 2 块环形纹理（SHARED_SLOTS），留余量给分辨率切换时新旧句柄并存。
    return 4;
}

// HRAFNSPAN_GPU_KEYED_MUTEX：未设置/1/true/on = 开，0/false/off/no = 强制关；两侧进程读同一变量。
bool keyedMutexEnabled()
{
    static const bool enabled = [] {
        const QByteArray value = qgetenv("HRAFNSPAN_GPU_KEYED_MUTEX").trimmed().toLower();
        return !(value == "0" || value == "false" || value == "off" || value == "no");
    }();
    return enabled;
}

#ifdef Q_OS_WIN

// 同步协议常量，必须与 crates/hrafnspan-codec/src/keyed_sync.rs 一致。
// 二元互斥：两边都用 key 0；不做 0→1 交还，否则旧槽会永久停在 key 1 持有。
constexpr quint64 kProducerKey = 0;
constexpr quint64 kConsumerKey = 0;
// 等锁预算 8ms：再长会吃掉 60fps 的一帧，宁可跳这一帧。
constexpr DWORD kAcquireTimeoutMs = 8;
// 这两个值是正数，SUCCEEDED() 会当成功，必须用相等比较。
constexpr HRESULT kWaiteAbandoned = HRESULT(0x80L); // WAIT_ABANDONED
constexpr HRESULT kWaitTimeout = HRESULT(0x102L);   // WAIT_TIMEOUT
// query 迟迟不完成时的强制释放帧数（2 帧≈33ms），防止槽永久卡在消费端。
constexpr int kForceReleaseFrames = 2;

QString winError(quint32 code)
{
    wchar_t *buffer = nullptr;
    const DWORD length = ::FormatMessageW(
        FORMAT_MESSAGE_ALLOCATE_BUFFER | FORMAT_MESSAGE_FROM_SYSTEM
            | FORMAT_MESSAGE_IGNORE_INSERTS,
        nullptr, code, MAKELANGID(LANG_NEUTRAL, SUBLANG_DEFAULT),
        reinterpret_cast<wchar_t *>(&buffer), 0, nullptr);
    QString text;
    if (length && buffer)
        text = QString::fromWCharArray(buffer, int(length)).trimmed();
    if (buffer)
        ::LocalFree(buffer);
    if (text.isEmpty())
        return QStringLiteral("0x%1").arg(code, 8, 16, QLatin1Char('0'));
    return QStringLiteral("%1 (0x%2)").arg(text).arg(code, 8, 16, QLatin1Char('0'));
}

#endif // Q_OS_WIN

} // namespace

struct GpuTextureCache::Impl
{
    struct Entry
    {
        quint64 handle = 0;
        quint32 pid = 0;
        int width = 0;
        int height = 0;
        quint64 lastSeq = 0;
        quint64 usedAt = 0;
        // QSGTexture 由缓存持有（节点 setOwnsTexture(false)），否则每次 setTexture 会删掉另一块。
        QSGTexture *texture = nullptr;
#ifdef Q_OS_WIN
        // OpenSharedResource1 的引用归我们；QSG 侧只是借用，owns=false。
        ID3D11Texture2D *native = nullptr;
        // 同一块纹理的 keyed mutex（老纹理为 nullptr）；QueryInterface 的额外引用随 entry 释放。
        IDXGIKeyedMutex *mutex = nullptr;
        // 当前是否持有这把锁（采样中）；只在渲染线程读写。
        bool locked = false;
        // GPU 完成信号：采样命令提交后 End(finish)，只有 GetData == S_OK 才 ReleaseSync。
        ID3D11Query *finish = nullptr;
        bool submitted = false;
        int waitFrames = 0;
#endif
    };

    std::vector<Entry> entries;
    quint64 opens = 0;
    quint64 tick = 0;
#ifdef Q_OS_WIN
    // D3D11 每个 device 只有一个 immediate context，QRhi 也是同一个。
    ID3D11Device *device = nullptr;
    ID3D11DeviceContext *context = nullptr;
#endif

    ~Impl()
    {
        clear();
#ifdef Q_OS_WIN
        if (context) {
            context->Release();
            context = nullptr;
        }
        if (device) {
            device->Release();
            device = nullptr;
        }
#endif
    }

    void release(Entry &entry)
    {
        // 顺序：先还锁（否则槽永久卡住），再删 QSGTexture，最后放引用。
#ifdef Q_OS_WIN
        unlock(entry);
#endif
        delete entry.texture;
        entry.texture = nullptr;
#ifdef Q_OS_WIN
        if (entry.native) {
            entry.native->Release();
            entry.native = nullptr;
        }
        if (entry.mutex) {
            entry.mutex->Release();
            entry.mutex = nullptr;
        }
        if (entry.finish) {
            entry.finish->Release();
            entry.finish = nullptr;
        }
#endif
    }

    void clear()
    {
        for (Entry &entry : entries)
            release(entry);
        entries.clear();
    }

#ifdef Q_OS_WIN
    // 把 entry 仍持有的锁还给生产端；失败只告警，这条路径在渲染线程上。
    void unlock(Entry &entry)
    {
        if (!entry.locked)
            return;
        entry.locked = false;
        entry.submitted = false;
        entry.waitFrames = 0;
        if (!entry.mutex)
            return;
        const HRESULT hr = entry.mutex->ReleaseSync(kProducerKey);
        if (FAILED(hr)) {
            qWarning("gpu zero-copy: ReleaseSync 失败（0x%08x），该槽可能一直卡在消费端",
                     quint32(hr));
        }
    }

    // 给 entry 备 EVENT query（首次持锁时建）；失败退回「推迟一帧」兜底。
    bool ensureQuery(Entry &entry)
    {
        if (entry.finish)
            return true;
        if (!device)
            return false;
        D3D11_QUERY_DESC desc{};
        desc.Query = D3D11_QUERY_EVENT;
        desc.MiscFlags = 0;
        return SUCCEEDED(device->CreateQuery(&desc, &entry.finish)) && entry.finish != nullptr;
    }

    // 采样命令提交后发结束标记（FrameItem::releaseGpuSampling → afterRendering）。
    void endQuery(Entry &entry)
    {
        if (!entry.locked || !entry.finish || entry.submitted)
            return;
        if (!context)
            return;
        context->End(entry.finish);
        entry.submitted = true;
        entry.waitFrames = 0;
    }

    // 轮询上一帧 GPU 采样是否完成，完成才还锁。
    // S_FALSE 继续等，超过 kForceReleaseFrames 帧强制还并告警；无 query 时直接还。
    void pollLocked()
    {
        for (Entry &entry : entries) {
            if (!entry.locked)
                continue;
            if (!entry.finish || !entry.submitted) {
                unlock(entry);
                continue;
            }
            const HRESULT hr = context ? context->GetData(entry.finish, nullptr, 0, 0) : S_OK;
            if (hr == S_OK) {
                unlock(entry);
                continue;
            }
            ++entry.waitFrames;
            if (entry.waitFrames < kForceReleaseFrames)
                continue;
            qWarning("gpu zero-copy: GPU %d 帧未执行完采样，强制 ReleaseSync"
                     "（EVENT query 一直 S_FALSE，可能出现一次撕裂）",
                     entry.waitFrames);
            unlock(entry);
        }
    }

    // 按句柄 + pid + 尺寸找已打开的 entry。
    Entry *find(const GpuFrameInfo &info)
    {
        for (Entry &entry : entries) {
            if (entry.handle == info.handle && entry.pid == info.pid
                && entry.width == info.width && entry.height == info.height) {
                return &entry;
            }
        }
        return nullptr;
    }
#endif
};

GpuTextureCache::GpuTextureCache()
    : d(std::make_unique<Impl>())
{
}

GpuTextureCache::~GpuTextureCache() = default;

quint64 GpuTextureCache::opens() const
{
    return d->opens;
}

int GpuTextureCache::cached() const
{
    return int(d->entries.size());
}

void GpuTextureCache::clear()
{
    if (!d->entries.empty())
        qInfo("gpu zero-copy: 释放 %d 块共享纹理", int(d->entries.size()));
    d->clear();
}

#ifdef Q_OS_WIN

QSGTexture *GpuTextureCache::texture(QQuickWindow *window, const GpuFrameInfo &info,
                                     QString *error)
{
    const auto fail = [error](const QString &why) -> QSGTexture * {
        if (error)
            *error = why;
        return nullptr;
    };

    if (!info.isValid())
        return fail(QStringLiteral("状态行里的 gpu 对象不完整"));
    if (!window)
        return fail(QStringLiteral("渲染项还没挂到窗口上"));

    QRhi *rhi = window->rhi();
    if (!rhi)
        return fail(QStringLiteral("scene graph 还没初始化（rhi 为空）"));
    if (rhi->backend() != QRhi::D3D11)
        return fail(QStringLiteral("RHI 后端是 %1，共享纹理只能走 D3D11")
                        .arg(QLatin1String(backendName(rhi->backend()))));

    // 用公开的 QRhi::nativeHandles() 而非私有 QRhiD3D11::dev，避免随 Qt 小版本改布局。
    const QRhiNativeHandles *handles = rhi->nativeHandles();
    const auto *d3d11 = static_cast<const QRhiD3D11NativeHandles *>(handles);
    if (!d3d11 || !d3d11->dev)
        return fail(QStringLiteral("拿不到 QRhi 的 ID3D11Device（nativeHandles 为空）"));
    auto *device = static_cast<ID3D11Device *>(d3d11->dev);

    // query 需要 device 与 immediate context；QRhi 生命周期比缓存长，但这里仍自己 AddRef。
    if (!d->device) {
        device->AddRef();
        d->device = device;
        device->GetImmediateContext(&d->context);
    }

    // 命中缓存：同句柄同尺寸只开一次；环形 2 块时真正打开只发生在前两帧。
    for (Impl::Entry &entry : d->entries) {
        if (entry.handle == info.handle && entry.pid == info.pid && entry.width == info.width
            && entry.height == info.height) {
            entry.lastSeq = info.seq;
            entry.usedAt = ++d->tick;
            return entry.texture;
        }
    }

    // 尺寸/句柄变了才重新打开；旧的一块先放掉。
    for (auto it = d->entries.begin(); it != d->entries.end();) {
        if (it->handle == info.handle && it->pid == info.pid) {
            d->release(*it);
            it = d->entries.erase(it);
        } else {
            ++it;
        }
    }

    HANDLE process = ::OpenProcess(PROCESS_DUP_HANDLE, FALSE, info.pid);
    if (!process)
        return fail(QStringLiteral("OpenProcess(pid=%1) 失败：%2")
                        .arg(info.pid)
                        .arg(winError(::GetLastError())));

    HANDLE duplicated = nullptr;
    const BOOL duplicatedOk =
        ::DuplicateHandle(process, reinterpret_cast<HANDLE>(quintptr(info.handle)),
                          ::GetCurrentProcess(), &duplicated, 0, FALSE, DUPLICATE_SAME_ACCESS);
    const DWORD duplicateError = duplicatedOk ? 0 : ::GetLastError();
    ::CloseHandle(process);
    if (!duplicatedOk)
        return fail(QStringLiteral("DuplicateHandle(handle=0x%1 pid=%2) 失败：%3")
                        .arg(info.handle, 0, 16)
                        .arg(info.pid)
                        .arg(winError(duplicateError)));

    ID3D11Device1 *device1 = nullptr;
    HRESULT hr = device->QueryInterface(__uuidof(ID3D11Device1),
                                        reinterpret_cast<void **>(&device1));
    if (FAILED(hr) || !device1) {
        ::CloseHandle(duplicated);
        return fail(QStringLiteral("ID3D11Device1 查询失败：%1").arg(winError(quint32(hr))));
    }

    ID3D11Texture2D *native = nullptr;
    hr = device1->OpenSharedResource1(duplicated, __uuidof(ID3D11Texture2D),
                                      reinterpret_cast<void **>(&native));
    device1->Release();
    // 打开后自己持有一份引用，本地句柄立刻关掉。
    ::CloseHandle(duplicated);
    if (FAILED(hr) || !native)
        return fail(QStringLiteral("OpenSharedResource1 失败：%1")
                        .arg(winError(quint32(hr))));

    // 老纹理/生产端降级时查不到 keyed mutex，那时按 seq 门保护（调用方日志里写明）。
    IDXGIKeyedMutex *keyedMutex = nullptr;
    if (!keyedMutexEnabled()) {
        static bool announced = false;
        if (!announced) {
            announced = true;
            qWarning("gpu zero-copy: HRAFNSPAN_GPU_KEYED_MUTEX=0，消费端强制不加锁"
                     "（仅 seq 门，用于对比验证）");
        }
    } else {
        const HRESULT keyedHr = native->QueryInterface(__uuidof(IDXGIKeyedMutex),
                                                       reinterpret_cast<void **>(&keyedMutex));
        if (FAILED(keyedHr))
            keyedMutex = nullptr;
    }

    QRhiTexture *rhiTexture =
        rhi->newTexture(QRhiTexture::BGRA8, QSize(info.width, info.height));
    if (!rhiTexture) {
        if (keyedMutex)
            keyedMutex->Release();
        native->Release();
        return fail(QStringLiteral("QRhi::newTexture(BGRA8) 失败"));
    }
    QRhiTexture::NativeTexture source{};
    source.object = quint64(quintptr(native));
    source.layout = 0; // D3D11 不需要布局状态
    if (!rhiTexture->createFrom(source)) {
        if (keyedMutex)
            keyedMutex->Release();
        native->Release();
        delete rhiTexture;
        return fail(QStringLiteral("QRhiTexture::createFrom 拒绝这块共享纹理"));
    }

    QSGTexture *qsgTexture = window->createTextureFromRhiTexture(
        rhiTexture, QQuickWindow::TextureHasAlphaChannel);
    if (!qsgTexture) {
        // 只有 adopt 失败时才由我们释放；成功时所有权已转给 QSGTexture。
        if (keyedMutex)
            keyedMutex->Release();
        native->Release();
        delete rhiTexture;
        return fail(QStringLiteral("createTextureFromRhiTexture 返回空"));
    }

    Impl::Entry entry;
    entry.handle = info.handle;
    entry.pid = info.pid;
    entry.width = info.width;
    entry.height = info.height;
    entry.lastSeq = info.seq;
    entry.usedAt = ++d->tick;
    entry.texture = qsgTexture;
    entry.native = native;
    entry.mutex = keyedMutex;
    entry.locked = false;
    d->entries.push_back(entry);
    ++d->opens;

    qInfo("gpu zero-copy open: pid=%u handle=0x%llx %dx%d sync=%s (opens=%llu cached=%d)",
          info.pid, static_cast<unsigned long long>(info.handle), info.width, info.height,
          keyedMutex ? "keyed-mutex" : "seq", static_cast<unsigned long long>(d->opens),
          int(d->entries.size()));

    // 超过上限时淘汰最久没用过的（正常只会因分辨率变化短暂多出一块）。
    while (int(d->entries.size()) > maxEntries()) {
        size_t victim = 0;
        for (size_t i = 1; i < d->entries.size(); ++i) {
            if (d->entries[i].usedAt < d->entries[victim].usedAt)
                victim = i;
        }
        d->release(d->entries[victim]);
        d->entries.erase(d->entries.begin() + qsizetype(victim));
    }
    return qsgTexture;
}

bool GpuTextureCache::acquireSampling(const GpuFrameInfo &info, quint64 key, bool *degraded,
                                      QString *error)
{
    if (degraded)
        *degraded = false;
    // 先轮询上一帧的锁：GetData == S_OK 才 ReleaseSync；query 不可用时退回「推迟一帧」。
    d->pollLocked();

    Impl::Entry *entry = d->find(info);
    if (!entry) {
        if (error)
            *error = QStringLiteral("共享纹理还没打开（缓存里没有这个句柄）");
        return false;
    }
    // key 只用 info.syncKey（当前恒为 0）。
    if (!entry->mutex) {
        // 生产端降级（或老进程的纹理）：没有锁，调用方按 seq 门走。
        if (degraded)
            *degraded = true;
        return true;
    }

    if (entry->locked) {
        // 生产端连续两帧用了同一块槽：锁已在自己手里，不能再 End query，跳过本帧。
        if (error)
            *error = QStringLiteral("同一槽上一帧的 GPU 采样还没完成");
        return false;
    }

    const HRESULT hr = entry->mutex->AcquireSync(key, kAcquireTimeoutMs);
    // 不能用 SUCCEEDED()：WAIT_TIMEOUT 也是正数，会被当成拿到锁。
    if (hr == S_OK || hr == kWaiteAbandoned) {
        entry->locked = true;
        entry->submitted = false;
        entry->waitFrames = 0;
        // 首次持锁时建 EVENT query；建不出来按「推迟一帧」兜底。
        if (!d->ensureQuery(*entry)) {
            static bool announced = false;
            if (!announced) {
                announced = true;
                qWarning("gpu zero-copy: CreateQuery(D3D11_QUERY_EVENT) 失败，"
                         "退回推迟一帧释放（无 GPU 完成信号）");
            }
        }
        if (hr == kWaiteAbandoned) {
            qWarning("gpu zero-copy: 共享纹理锁被遗弃（生产端可能异常退出），本帧按已获取处理");
        }
        return true;
    }
    if (hr == kWaitTimeout) {
        if (error) {
            *error = QStringLiteral("AcquireSync %1ms 超时（生产端正在写这一帧）")
                         .arg(kAcquireTimeoutMs);
        }
        return false;
    }
    if (error)
        *error = QStringLiteral("AcquireSync 失败：%1").arg(winError(quint32(hr)));
    return false;
}

void GpuTextureCache::markFrameSubmitted()
{
    // afterRendering：只发结束标记，还锁时机由下一次 acquireSampling 的 GetData 决定。
    for (Impl::Entry &entry : d->entries)
        d->endQuery(entry);
}

void GpuTextureCache::releaseSampling()
{
    // 强制释放：场景图失效/会话失败/析构，必须立刻把槽还给生产端。
    for (Impl::Entry &entry : d->entries)
        d->unlock(entry);
}

#else // Q_OS_WIN

QSGTexture *GpuTextureCache::texture(QQuickWindow *, const GpuFrameInfo &, QString *error)
{
    if (error)
        *error = QStringLiteral("当前平台没有 D3D11 共享纹理");
    return nullptr;
}

bool GpuTextureCache::acquireSampling(const GpuFrameInfo &, quint64, bool *degraded,
                                      QString *error)
{
    if (degraded)
        *degraded = true;
    if (error)
        *error = QStringLiteral("当前平台没有 D3D11 共享纹理");
    return false;
}

void GpuTextureCache::releaseSampling()
{
}

#endif // Q_OS_WIN
