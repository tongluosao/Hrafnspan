package com.hrafnspan.mobile;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;

/** Rust 侧 OrStats 的只读视图（48 字节，小端，与 repr(C) 一致）。 */
final class Stats {
    static final int PAIR_CODE_REQUIRED = 5;
    static final int PAIR_CODE_REJECTED = 6;
    static final int AUTH_FAILED = 7;

    int state;
    int width;
    int height;
    int fpsX10;
    long frames;
    long bytes;
    long dropped;
    int queued;

    private final ByteBuffer buf = ByteBuffer.allocateDirect(48).order(ByteOrder.LITTLE_ENDIAN);

    ByteBuffer buffer() {
        return buf;
    }

    void read(long handle) {
        if (Native.stats(handle, buf) != 0) {
            return;
        }
        buf.position(0);
        state = buf.getInt();
        width = buf.getInt();
        height = buf.getInt();
        fpsX10 = buf.getInt();
        frames = buf.getLong();
        bytes = buf.getLong();
        dropped = buf.getLong();
        queued = buf.getInt();
    }

    String stateText() {
        switch (state) {
            case 0: return "空闲";
            case 1: return "连接中";
            case 2: return "串流中";
            case 3: return "已断开";
            case 4: return "出错";
            case PAIR_CODE_REQUIRED: return "等待配对码";
            case PAIR_CODE_REJECTED: return "配对码未通过";
            case AUTH_FAILED: return "鉴权失败";
            default: return "未知(" + state + ")";
        }
    }
}
