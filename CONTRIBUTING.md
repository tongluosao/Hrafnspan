# 贡献指南

## 提交 PR

- **一个 PR 一件事**：功能、重构、修复分开，避免把无关改动混在一起。
- **标题**：`<type>(<scope>): 简述`
  - `type`：feat / fix / perf / refactor / test / docs / chore / build / ci
  - `scope`：crate 短名，如 proto、capture、codec、transport、viewer、agent、ui、shell
- **描述**要写清三件事：改了什么、为什么改、怎么验证的（跑过哪些脚本或测试、需要什么硬件）。
- 界面或交互有变化时附截图或录屏（可选）；修复类 PR 关联对应 issue。
- 提交前 rebase 到最新主分支，保持线性历史；一个 PR 的提交数尽量少。

## 代码要求

- `cargo fmt` 与 `cargo clippy --workspace --all-targets -- -D warnings` 必须通过；
- 新逻辑补单元测试；依赖真机/GPU/桌面的测试用 `#[ignore]` 标注；
- 日志统一用 `tracing`，不要 `println!`；
- 处理外部输入（协议、文件、网络）不要 `unwrap()`；
- 模块顶部用两三行说明职责与边界，不写实现细节与演进过程。

## 构建环境

脚本不写死磁盘路径，按环境变量找工具；缺哪个会直接报错说明。构建产物默认落在仓库内 `build\`、`target\`、`dist\`。

| 变量 | 指向 | 谁需要 |
| --- | --- | --- |
| `QT_ROOT` | Qt 6 的 `msvc2022_64` 目录 | 构建 Qt 外壳、打包、发 Windows 版 |
| `JAVA_HOME` | JDK 17 及以上 | 构建 Android |
| `GRADLE_HOME` | 含 `bin\gradle.bat` 的目录（也可把 gradle 放进 PATH） | 构建 Android |
| `INNO_SETUP` | `ISCC.exe` 所在目录或完整路径（也可装进 PATH） | 打 Windows 安装包 |
| `HRAFNSPAN_DENYLIST` | 禁用词表文件；刻意放在仓库之外 | 命名检查 |

## 提交前自检

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\lint.ps1   # 格式 + clippy + 命名检查
. .\scripts\smoke.ps1                                                # 构建 + 测试 + 自检
```

依赖 GPU、桌面会话或 Qt 的用例留在本地脚本里，CI 只跑不依赖硬件的部分。
