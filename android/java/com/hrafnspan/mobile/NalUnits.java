package com.hrafnspan.mobile;

import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.List;

/** Annex-B 码流里的 NAL 识别：H.264 与 H.265 的起始码扫描完全一样，只有 nal_unit_type 的位置不同（H.264 在头字节低 5 位，H.265 在 (头字节 >> 1) & 0x3F）。
 *  解码循环、参数集提取与自检页切帧必须共用同一份，否则「自检通过、串流黑屏」这种分裂没法排查。 */
final class NalUnits {
    /** H.264 / AVC。 */
    static final int AVC = 0;
    /** H.265 / HEVC。 */
    static final int HEVC = 1;
    /** 看不出编码（码流里还没有参数集）。 */
    static final int UNKNOWN = -1;

    private NalUnits() {
    }

    /** 头字节里取出 nal_unit_type。 */
    static int type(byte header, int codec) {
        int b = header & 0xff;
        return codec == HEVC ? (b >> 1) & 0x3f : b & 0x1f;
    }

    /** 参数集：H.264 是 SPS(7)/PPS(8)；H.265 是 VPS(32)/SPS(33)/PPS(34)。 */
    static boolean isParamSet(int type, int codec) {
        return codec == HEVC ? (type >= 32 && type <= 34) : (type == 7 || type == 8);
    }

    /** 判定码流编码：参数集是唯一可靠的锚点。
     *  「看到过一个 32..34」不足以认定 HEVC——H.264 的 P 片头字节 0x41（nal_ref_idc=2、type=1）按 H.265 取法恰好是 32；要求两组参数集同时出现（VPS+SPS 或 SPS+PPS），H.264 凑不出这种组合。 */
    static int detect(byte[] data, int length) {
        boolean vps = false;
        boolean sps = false;
        boolean pps = false;
        boolean avcParamSet = false;
        int i = 0;
        while (i + 3 < length) {
            int header = headerAt(data, length, i);
            if (header < 0) {
                i++;
                continue;
            }
            int hevcType = type(data[header], HEVC);
            if (hevcType == 32) {
                vps = true;
            } else if (hevcType == 33) {
                sps = true;
            } else if (hevcType == 34) {
                pps = true;
            }
            int avcType = type(data[header], AVC);
            if (avcType == 7 || avcType == 8) {
                avcParamSet = true;
            }
            i = header + 1;
        }
        // 单看某一个 32..34 不够：H.264 的 P 片头字节 0x41 按 H.265 的取法正好是 32，一个字节就能把 AVC 认成 HEVC；两组参数集同时出现才认定。
        if ((vps && sps) || (sps && pps)) {
            return HEVC;
        }
        return avcParamSet ? AVC : UNKNOWN;
    }

    /** 把参数集按编码器约定的顺序拼成一个 csd 缓冲（Annex-B，每个 NAL 前带 4 字节起始码）：HEVC 的 csd-0 必须是 VPS → SPS → PPS 连在一起，少任何一组 configure 都会失败；H.264 习惯 csd-0=SPS、csd-1=PPS，这里都按「一次给全」拼好。找不到全部参数集返回 null。 */
    static ByteBuffer paramSets(byte[] data, int length, int codec) {
        int count = codec == HEVC ? 3 : 2;
        int[] starts = new int[count];
        int[] ends = new int[count];
        for (int k = 0; k < count; k++) {
            starts[k] = -1;
        }
        int i = 0;
        int nalHeader = -1;
        int nalType = -1;
        while (i + 3 < length) {
            int header = headerAt(data, length, i);
            if (header < 0) {
                i++;
                continue;
            }
            if (nalHeader >= 0) {
                capture(data, codec, starts, ends, nalType, nalHeader + 1, i);
            }
            if (header < length) {
                nalHeader = header;
                nalType = type(data[header], codec);
            } else {
                nalHeader = -1;
            }
            i = header;
        }
        if (nalHeader >= 0) {
            capture(data, codec, starts, ends, nalType, nalHeader + 1, length);
        }
        int total = 0;
        for (int k = 0; k < count; k++) {
            if (starts[k] < 0) {
                // VPS(32) 可以缺：有的编码器只在会话第一个 IDR 前带 VPS，之后的关键帧只剩 SPS/PPS 平台照样能解；SPS(33)/PPS(34) 少任何一组都配不起来，直接判失败。
                if (codec == HEVC && k == 0) {
                    continue;
                }
                return null;
            }
            total += 4 + (ends[k] - starts[k]);
        }
        if (total <= 0) {
            return null;
        }
        ByteBuffer out = ByteBuffer.allocate(total);
        for (int k = 0; k < count; k++) {
            if (starts[k] < 0) {
                continue;
            }
            out.put((byte) 0).put((byte) 0).put((byte) 0).put((byte) 1);
            out.put(data, starts[k], ends[k] - starts[k]);
        }
        out.position(0);
        return out;
    }

    /** 关键帧的 nal_unit_type：H.264 只有 IDR(5)；H.265 是 IRAP(16..21)，实际会发的是 IDR_W_RADL=19、IDR_N_LP=20。不看固定字节偏移——起始码前可能带若干 0x00，参数集/SEI 个数也不固定。 */
    static boolean isIrap(int type, int codec) {
        return codec == HEVC ? (type >= 16 && type <= 21) : type == 5;
    }

    /** 整帧里有没有关键帧 NAL（按 nal_unit_type 判，不猜偏移）。 */
    static boolean hasIrap(byte[] data, int length, int codec) {
        int i = 0;
        while (i + 3 < length) {
            int header = headerAt(data, length, i);
            if (header < 0) {
                i++;
                continue;
            }
            if (isIrap(type(data[header], codec), codec)) {
                return true;
            }
            i = header + 1;
        }
        return false;
    }

    /** 按 NAL 切分，返回 {start, end, type}：start 含起始码，end 不含且已去掉尾随 0；自检页按这个序列逐 NAL 入队。 */
    static List<int[]> scan(byte[] data, int length, int codec) {
        List<int[]> out = new ArrayList<>();
        int i = 0;
        int start = -1;
        int nalHeader = -1;
        int nalType = -1;
        while (i + 3 < length) {
            int header = headerAt(data, length, i);
            if (header < 0) {
                i++;
                continue;
            }
            if (nalHeader >= 0) {
                int end = trimZeros(data, nalHeader + 1, i);
                if (end > nalHeader + 1) {
                    out.add(new int[]{start, end, nalType});
                }
            }
            start = i;
            nalHeader = header;
            nalType = type(data[header], codec);
            i = header;
        }
        if (nalHeader >= 0) {
            int end = trimZeros(data, nalHeader + 1, length);
            if (end > nalHeader + 1) {
                out.add(new int[]{start, end, nalType});
            }
        }
        return out;
    }

    private static void capture(byte[] data, int codec, int[] starts, int[] ends,
                                int type, int from, int to) {
        int index;
        if (codec == HEVC) {
            index = type - 32;
        } else {
            index = type == 7 ? 0 : type == 8 ? 1 : -1;
        }
        if (index < 0 || index >= starts.length || starts[index] >= 0) {
            return;
        }
        int end = trimZeros(data, from, to);
        if (end <= from) {
            return;
        }
        starts[index] = from;
        ends[index] = end;
    }

    private static int trimZeros(byte[] data, int from, int to) {
        int end = to;
        while (end > from && data[end - 1] == 0) {
            end--;
        }
        return end;
    }

    /** 若 i 处是 00 00 01 或 00 00 00 01，返回 NAL 头字节下标；否则 -1。 */
    private static int headerAt(byte[] data, int length, int i) {
        if (data[i] != 0 || data[i + 1] != 0) {
            return -1;
        }
        if (data[i + 2] == 1) {
            return i + 3;
        }
        if (data[i + 2] == 0 && i + 3 < length && data[i + 3] == 1) {
            return i + 4;
        }
        return -1;
    }
}
