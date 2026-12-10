#pragma once
#include <atomic>
#include <cstdint>
#include <cstring>
#include <limits>
#include <optional>
namespace hrafnspan {
struct SharedFrameView { const unsigned char *pixels; std::uint64_t sequence; };
inline std::uint64_t sharedFrameSequence(const unsigned char *header) {
    std::uint64_t value=0;
    if(header) std::memcpy(&value,header+8,sizeof(value));
    std::atomic_thread_fence(std::memory_order_acquire);
    return value;
}
// Width/height belong to this mapping and are immutable until remapping.
// Select at render time, rather than replaying the slot seen by the GUI.
inline std::optional<SharedFrameView> latestSharedFrame(const unsigned char *header,int width,int height) {
    if(!header || width<=0 || height<=0) return {};
    const auto bytes=std::uint64_t(width)*std::uint64_t(height)*4;
    if(bytes>std::numeric_limits<std::uint32_t>::max() || bytes>(std::numeric_limits<std::size_t>::max()-64)/3) return {};
    auto u32=[header](int offset){std::uint32_t value;std::memcpy(&value,header+offset,4);return value;};
    const auto seq=sharedFrameSequence(header);
    if(!seq || u32(0)!=0x4F524648u || u32(4)!=1 || u32(16)!=std::uint32_t(width) || u32(20)!=std::uint32_t(height) || u32(24)!=bytes || u32(32)!=3) return {};
    const auto slot=u32(28);
    if(slot>=3 || sharedFrameSequence(header)!=seq) return {};
    return SharedFrameView{header+64+std::size_t(slot)*std::size_t(bytes),seq};
}
}
