# 逐文件 diff 摘要（上游 v0.9.0 → 本 fork）

行号说明：左列是**上游 v0.9.0** 的位置，右列是**本 overlay 文件**的位置。
没写上游行号的条目是新增文件。所有改动都集中在 6 个文件 + go.mod/go.sum。

## 1. internal/server/api/server.go

| 位置（fork） | 位置（上游） | 改动 | 为什么 |
| --- | --- | --- | --- |
| 68-89 Start() | 64-73 | 开头 74-76：if s.config.Pipe != "" { return s.startPipe(...) } | 有管道就**绝不**再 net.Listen("tcp")，不存在「两个都开」的中间态 |
| 91-107 startPipe() | — 新增 | listenNamedPipe(name) → s.ln；s.pipe = true；s.addr = name；s.config.Addr = ""；日志 API listening (named pipe) | 让 Config().Addr 不再宣传一个没人监听的 TCP 地址 |
| 109-110 IsPipe() | — 新增 | 暴露当前是否管道模式 | 给 cmd 层与测试判断，不靠猜 Config().Addr |
| 113-117 Close() | 109-115 | 逻辑未变（Close 监听器即可） | winio 的 ErrPipeListenerClosed 等价于 net.ErrClosed |
| 119-143 serve() | 115-139 | 132-134：s.pipe 时把连接包成 namedPipeConn{Conn: c} | 管道连接必须带标记，供认证判断；不靠解析 RemoteAddr |
| 135-140 | 同左 | if tcpConn, ok := c.(*net.TCPConn); ok 保持不变（comma-ok） | winio 的连接不是 *net.TCPConn，断言失败只是跳过 SetNoDelay，不会 panic |
| 168-190 handleConn() | 160-182 | 186 行：if !isAuth && s.requiresAuthConn(conn) | 管道连接不走 TCP 认证；用连接感知的判定，避免 RemoteAddr 解析 |
| 357-373 isLocalHostClient() | 349-365 | 358-360 增加 addr == nil 保护；363 用 SplitHostPort 失败返回 false，**不做类型断言** | 管道地址不是 host:port，原逻辑会 panic 或误判 |
| 375-380 requiresAuth() | 367-372 | 未改（仍按 TCP 语义） | 保留给 TCP 连接用 |
| 382-388 namedPipeConn | — 新增 | 包装 net.Conn + isNamedPipe() bool | 一个不依赖具体类型的标记 |
| 390-396 isNamedPipeConn() | — 新增 | comma-ok 断言 interface{ isNamedPipe() bool } | 任何其他 conn 返回 false 而不是 panic |
| 398-408 requiresAuthConn() | — 新增 | 管道 → false；否则回退 requiresAuth(RemoteAddr()) | 一行决定「管道 ACL 即边界」 |

## 2. internal/server/api/config.go

| 位置 | 改动 |
| --- | --- |
| 7 | Addr 字段原样保留（--api.addr，默认 :3242） |
| 8-14 | 新增 Pipe string，kong tag：help + default:"" + env:"VIIPER_API_PIPE" |

于是 flag 自动是 --api.pipe（kong 用字段名小写），无需手写 flag 注册。

## 3. internal/cmd/server.go

| 位置（fork） | 位置（上游） | 改动 |
| --- | --- | --- |
| 97-105 | 94-96 | if Pipe != ""：Info「API 仅命名管道（--api.pipe）：不会创建 TCP API 监听器」；若 Addr != "" 再 Warn「已忽略 --api.addr：API 只监听命名管道」；否则 else if Addr == "" 保留上游的报错分支 |
| 107 | 98 | api.New(...) 未改：Addr 仍传进去，但 Start() 因 Pipe 非空而不会用它 |

## 4. internal/install/install.go

| 位置 | 改动 | 为什么 |
| --- | --- | --- |
| 57 | go:embed bundle → go:embed all:bundle | 上游 GitHub zip 里 internal/install/bundle 只有 .gitignore；不加 all: 会把空目录当成空 embed，编译直接失败 |

## 5. internal/server/api/pipe_windows.go（新增）

| 位置 | 内容 |
| --- | --- |
| 1 | //go:build windows |
| 11-20 | 注释 + const PipeSDDL = "D:P(A;;GA;;;SY)(A;;GA;;;OW)" |
| 27-31 | listenNamedPipe(name)：winio.ListenPipe(name, &winio.PipeConfig{SecurityDescriptor: PipeSDDL, MessageMode: false}) |

MessageMode: false 是必须的：VIIPER 的控制协议是「字节流 + 自己按 NUL/换行分帧」，
消息模式会在边界语义上与 TCP 不一致。

## 6. internal/server/api/pipe_other.go（新增）

| 位置 | 内容 |
| --- | --- |
| 1 | //go:build !windows |
| 13 | listenNamedPipe(string) 返回「named pipe API is only supported on Windows」错误 |

为什么需要它：go-winio 是 windows-only 包，server.go 里无条件 import 会让非 windows
构建直接失败。build tag 拆分后 Linux 仍可编译（只是不支持 --api.pipe）。

## 7. go.mod / go.sum

- go.mod：github.com/Microsoft/go-winio v0.6.2 从 indirect 提到直接 require（带注释）。
- go.sum：包含 go-winio 及其依赖的校验行（由 go mod tidy 生成，未手改）。

## 与上游保持一致的语义（刻意没动）

- 协议：一条连接一条命令，读 NUL 结尾一行，回一行 JSON（含 RFC7807 错误）。
- 设备流：bus/{busId}/{devId} 长连，HID 帧收发与 LED 字节方向不变。
- USB/IP 监听（internal/server/usb/server.go）：完全没改，仍 net.Listen("tcp", ...)。
- auto-attach（--api.auto-attach-local-client）：走 usbip/Windows 原生 IOCTL，不读 API Addr，
  因此管道模式下照样可用。
