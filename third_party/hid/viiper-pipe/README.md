# VIIPER 命名管道 fork（viiper-pipe）

本目录不存放二进制，只存放**改动过的 Go 源码**（src-overlay/）、构建脚本（build.ps1）
和说明。产物由 build.ps1 现场从上游源码 + 本 overlay 生成。

## 为什么 fork

用户要求：「viiper 通信时通过进程间通信，不要网络通信」。

上游 VIIPER 0.9.0 的控制 API 只开一个 TCP 监听器（internal/server/api/server.go 的
net.Listen("tcp", s.addr)），而**同一个监听器**既接控制命令（一条命令一条连接，
读 NUL 结尾的一行、回一行 JSON），也接 bus/{busId}/{devId} 设备流（HID 报文双向长连）。
所以只要把那个监听器换成 Windows 命名管道，控制面与输入流就同时变成 IPC，本机
不再出现任何 API TCP 端口。

fork 的方式刻意做到最小：只改必要文件，Pipe 为空时行为与上游一致。

## 改了哪些文件（详见 NOTES.md 的逐文件对照）

| 文件 | 改动 |
| --- | --- |
| internal/server/api/server.go | Start() 在有 Pipe 时走 startPipe()，绝不 另开 TCP；serve() 标记管道连接；认证改为 requiresAuthConn() |
| internal/server/api/config.go | 新增 Pipe 字段（kong flag = --api.pipe，env = VIIPER_API_PIPE） |
| internal/cmd/server.go | --api.pipe 非空时只走管道并 warn 忽略 --api.addr；为空时与上游一致 |
| internal/server/api/pipe_windows.go | 新增：winio.ListenPipe + SDDL（windows 构建） |
| internal/server/api/pipe_other.go | 新增：非 windows 的编译桩（go-winio 是 windows-only 包） |
| internal/install/install.go | go:embed bundle → go:embed all:bundle（上游 zip 里 bundle 只有 .gitignore，否则编译失败） |
| go.mod / go.sum | github.com/Microsoft/go-winio v0.6.2 提为直接依赖 |

## 如何构建

     powershell -NoProfile -ExecutionPolicy Bypass -File third_party/hid/viiper-pipe/build.ps1 -OutDir <构建输出目录>

脚本做的事：下载上游 zip（可 -SourceZip 指定本地 zip 复用）→ **校验 SHA-256** →
解压到临时目录 → 把 src-overlay 覆盖上去 → go build -trimpath → 写 viiper.exe
与 SHA256SUMS。任何一步失败都 throw，不会产出半个产物。

脚本内固定的工具链设置（不需要调用方准备环境）：

    GOTOOLCHAIN=auto
    GOPROXY=https://goproxy.cn,https://proxy.golang.org,direct
    GOSUMDB=sum.golang.google.cn
    CGO_ENABLED=0
    GOFLAGS=-mod=mod
    go build -trimpath -buildvcs=false

不依赖 git：源码来自 zip，hash 由脚本校验。

## 上游来源与校验值

- 上游 tag：v0.9.0
- 源码 URL：https://github.com/Alia5/VIIPER/archive/refs/tags/v0.9.0.zip
- zip SHA-256：303C9CA3613863DC8EB9FA432F092D70B3240C514D898920199AFA68B5651918
- zip 字节数：702486

（本机实测值，build.ps1 里写死同一个常量；上游若重新打包会导致校验失败——这是有意的，
发布前必须重新核对而不是静默换源码。）

## 接口契约（Go 侧）

- 开关：--api.pipe=STRING（env VIIPER_API_PIPE）。非空 = 只用命名管道；空 = 完全上游行为。
- 管道名：完整路径 \\.\pipe\<name>（winio.ListenPipe 直接吃这个形式）。
- ACL：D:P(A;;GA;;;SY)(A;;GA;;;OW) —— 只给 SYSTEM 与**对象属主**（OW）完全访问，
  不给 Everyone、不给 Authenticated Users。
- 认证：管道连接**不**走 TCP 的 auth 握手（见下）。
- 语义完全不变：仍是「一条连接 = 一条命令，读 NUL 结尾一行，回一行 JSON」；
  bus/{busId}/{devId} 仍是长连设备流，HID 报文收发不变。

## 为什么 USB/IP 必须继续用 TCP（127.0.0.1）

VIIPER 还要当 USB/IP server 把虚拟设备交给 usbip-win2 的 **已签名 UDE 驱动**，
驱动侧只认 TCP 连接（不接受命名管道），这是硬约束而不是我们的选择。
所以 internal/server/usb/server.go 的 net.Listen 原样保留，我们只把它绑到 127.0.0.1
的随机端口（由 Rust 侧 reserve_loopback_port 决定）。

结论：改造后**唯一**的 TCP 监听是 USB/IP，且只在本机回环；控制面与设备流都是 IPC。
这一点由验证脚本用 Get-NetTCPConnection -OwningProcess <pid> -State Listen 实测确认
（只会看到 USB/IP 那一个端口）。

## ACL 语义与认证

上游对 TCP 连接的认证规则是「回环可免认证、远程必须握手（requiresAuth）」。
管道连接的 RemoteAddr() 是管道路径字符串，不是 host:port，SplitHostPort 必然失败；
若沿用原逻辑，每一条管道连接都会被判成「远程」而拒绝。

因此：

1. serve() 把管道连接包成 namedPipeConn，带一个 isNamedPipe() bool 标记；
2. handleConn 用 requiresAuthConn(conn)：命中标记直接返回 false（不需要认证）；
3. isLocalHostClient 增加 addr == nil 保护，并且**不做类型断言**（不假设 *net.TCPConn）。

安全边界因此从「网络 + 握手」变成「管道 ACL」：只有 SYSTEM 与管道属主能打开它。
对本产品来说属主就是 Agent 进程所在账号（交互用户或 SYSTEM），与「谁能注入输入」
的判定一致。

## 许可与修改声明（GPL-3.0-or-later §5a）

上游 VIIPER 是 GPL-3.0-or-later。本目录下的 src-overlay/* 是对其源码的修改版，
同样以 GPL-3.0-or-later 发布，并在此明确声明修改：

- 修改者：Hrafnspan 项目
- 修改日期：2026-12-05
- 上游版本：VIIPER 0.9.0（tag v0.9.0）
- 修改内容：见上文「改了哪些文件」与 NOTES.md 的逐文件 diff 摘要

发布要求（必须遵守）：

1. 分发 viiper.exe 时，必须**同时**提供对应完整源码：上游 v0.9.0 源码 +
   本目录的 src-overlay（覆盖上去即可复现同一二进制）；
2. 必须附上本 README（含上述修改声明）与构建脚本 build.ps1；
3. 必须附许可证全文（GPL-3.0），并保留上游版权声明；
4. 不得声称该二进制来自上游官方发布。

仓库内只保存源码 overlay + 脚本 + 说明：**二进制不入库**（体积大、不可审计），
由发布流水线构建并附源码。
