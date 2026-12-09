# Hrafnspan

<p><img src="docs/branding/hrafnspan.svg" width="60" alt="Hrafnspan"></p>

低延迟开源远程桌面。Windows 桌面端既能远程控制别人，也能被别人控制。
Android 可作控制端，被控端未完成。数据面用 Rust，界面用 Qt 6 / QML。

[快速上手](docs/QUICKSTART.md) · [使用手册](docs/USER-GUIDE.md) · [常见问题](docs/FAQ.md) · [架构说明](docs/ARCHITECTURE.md)

## 能做什么

| 场景 | 怎么用 |
| --- | --- |
| 同一局域网临时连一台 | 在「设备」页的「局域网发现」里点那台机器 |
| 跨网络连自己的另一台电脑 | 在「本机被控」页打开开关，把连接码或二维码发给控制端 |
| 多台设备、免手输地址 | 登录自己部署的信令服务器，账号下的设备直接点选 |
| 手机看电脑 | Android 端扫码或粘贴连接码 |

## 功能

| 分类 | 能力 |
| --- | --- |
| 连接 | 局域网自动发现、地址直连、连接码/二维码（跨网免服务器）、账号登录（信令服务器 + 中继回退） |
| 画面 | H.264/H.265 硬编硬解，最高 4K；自适应码率、丢帧优先、前向纠错、关键帧自愈；多显示器切换，分辨率/刷新率/缩放调整，虚拟屏 |
| 操作 | 键鼠、触控板、输入法文本（中文与 emoji）、手写笔、多指触摸；Ctrl+Alt+Del 与 UAC/登录界面（安全桌面） |
| 数据 | 剪贴板文本/图片/文件双向同步；文件与整个目录传输，可拖放到画面；按路径反向拉取 |
| 其他 | 声音播放与麦克风上行、会话录制（MP4 带音轨）、托盘常驻、开机自启、系统服务（登录前即可被控） |

## 安全

- 传输默认 TLS 1.3。被控端自签证书，控制端首次连接固定指纹（TOFU），指纹变化会明确提示。
- 首次配对需要被控端一次性 8 位配对码；跨网用 10 分钟有效、带签名的连接码或二维码。
- 账号模式免配对码，由你自己的信令服务器鉴权；设备身份是 Ed25519 公钥，密码只留在本机。
- 服务端只做会合与中继，媒体流端到端只在两台设备之间。

## 下载与安装

到 Releases 下载：

1. **安装版（推荐）**：`hrafnspan-<版本>-setup-win64.exe`。双击安装，装进开始菜单与「设置 → 应用」，随时可正常卸载；安装最后可选装虚拟显示器驱动（需要一次管理员授权）。
2. **便携版**：`hrafnspan-<版本>-portable-win64.zip`。解压到任意目录，双击 `Hrafnspan.exe` 运行，不写注册表，删掉目录即卸载。
3. **Android 控制端**：`hrafnspan-<版本>-android-arm64.apk`。要求 Android 8.0 及以上、arm64 设备。

前两个功能相同。安装版多了快捷方式与卸载项；便携版目录里同样带 `hrafnspan-setup.exe`，需要注册被控服务或被驱动时以管理员身份运行它。
三个文件由 GitHub Actions 在打 tag 时自动构建，同一批还会给出 `SHA256SUMS.txt`。

程序没有代码签名，SmartScreen 会提示「未知发布者」，核对发布页的 SHA-256 后放行即可。
APK 由发布密钥签名，之后同密钥的版本可直接覆盖安装。

## 配对模式

不部署服务器时用这一种：两端各自持有密钥，靠一次性配对码建立信任。

1. **被控电脑**：打开 Hrafnspan →「本机被控」→ 打开开关，页面会显示连接码、二维码和 8 位配对码。
2. **控制端**：把连接码粘贴到「设备」页的连接码栏（或扫描二维码），点「连接」。
3. 第一次连接时按要求输入配对码，之后同一台设备直接连，不用再配对。

同一局域网通常不需要连接码：打开「设备」页，装了 Hrafnspan 的电脑会出现在「局域网发现」里。

## 账号模式

配对模式不需要服务器，代价是每次跨网都要交换连接码。如果有多台设备、希望随手点选，可以登录一个自建的信令服务：

1. 部署服务端 **Hrafnspan-Server**（独立仓库，与客户端分开维护；仓库地址待发布后补上）；
2. 在客户端「账号」页填服务端地址，用自己的邮箱注册或登录；
3. 之后同一账号下的设备会出现在列表里，在线就能直接点开连接，不用连接码也不用配对码。

账号模式仍然优先直连：打洞失败才按服务端下发的配置走中继。设备身份是 Ed25519 公钥，密码与服务端会话都只在你自己的服务器上，媒体流不经过它。

## 从源码构建

需要 Rust、Qt 6、Visual Studio 2022 生成工具；脚本用环境变量定位工具链（`QT_ROOT`、`JAVA_HOME`、`GRADLE_HOME`、`INNO_SETUP`），缺哪个会直接报错说明。仓库约定与构建步骤见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 平台与限制

- Windows 10/11 x64；Android 8.0 及以上（控制端已可用，被控端为实验功能）。
- 两台设备都不在公网时靠 UDP 打洞直连；打不通才回退中继，中继只转发，不解码。
- 无显示器的机器需要虚拟显示器：安装时可勾选随包提供的驱动，也可以在设置里单独安装。
- 暂不支持 HDR；安装包没有 Authenticode 签名。

## 致谢

感谢以下开源项目与服务，让这个项目成为可能：

| 项目 | 用在 |
| --- | --- |
| [Qt 6](https://www.qt.io/) | 桌面端界面框架 |
| [RinUI](https://github.com/RinLit-233-shiroko/Rin-UI) | 桌面端的 QML 组件与视觉风格 |
| [Miuix](https://github.com/miuix-kotlin-multiplatform/miuix) | Android 入口页与设置页的组件库 |
| [EasyTier](https://github.com/EasyTier/EasyTier) | 对称 NAT 打洞的撒包策略与节奏，借鉴它的思路 |
| [VIIPER](https://github.com/Alia5/VIIPER) | 虚拟 HID 输入 |
| [usbip-win2](https://github.com/vadimgrn/usbip-win2) | USB/IP 客户端与 UDE 驱动 |
| [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver) | 无显示器机器的虚拟屏 |
| [Cloudflare Workers / D1 / TURN](https://workers.cloudflare.com/) | 信令服务与中继的托管平台 |

许可证与版权声明见 [NOTICE](NOTICE) 及 third_party/ 下各目录。

## 许可证

AGPL-3.0-or-later，见 [LICENSE](LICENSE)。第三方组件与许可见 [NOTICE](NOTICE)。

## AI 辅助声明

本项目在架构设计、代码实现、调试过程中，均使用了 AI 编程工具辅助开发。
