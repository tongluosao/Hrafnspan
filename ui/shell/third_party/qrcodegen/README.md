# qrcodegen（Nayuki QR Code generator，C++）

- 来源：https://github.com/nayuki/QR-Code-generator （cpp/ 目录）
- 许可：MIT，完整条款就在 `qrcodegen.hpp` 文件头里（版权声明随源码一起分发）。
- 用途：只编译不解码。外壳用它把「连接码 OR1-…」画成二维码（`host_bridge.cpp` 的 `linkCodeQr`），
  手机端用 CameraX + zxing 扫同一串，省掉手抄 90 多个字符。
- 改动：无。直接使用上游 `qrcodegen.hpp` / `qrcodegen.cpp`。

升级方式：把上游这两个文件覆盖过来即可，不需要改 CMake（文件名固定）。
