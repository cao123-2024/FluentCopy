# FluentCopy · 更快的传输

面向 Windows 10 / 11 x64 的开源文件传输工具，MIT 许可证。

在资源管理器里照常拖放。看清进度，传错了还能停止并回滚。

**官网与下载：** https://luminayun.cn/fluentcopy/  
**GitHub Releases：** https://github.com/cao123-2024/FluentCopy/releases

## 从源码构建

> 当前版本：`1.0.3`（开发版）。已发布的安装包仍以 [Releases](https://github.com/cao123-2024/FluentCopy/releases) 为准。新版可以直接把项目拖入控制面板，或在概览选择“新建传输”。普通复制和移动无需另装 FastCopy。资源管理器自动接管的状态请在安全诊断中单独核对。

在 Windows x64 上准备 Rust MSVC 工具链、Visual Studio C++ 桌面开发工具、Windows SDK、Node.js 22.18+、PowerShell 7 和 WebView2。在仓库根目录运行以下命令。

```powershell
npm ci --prefix fluent-app
npm run release:build --prefix fluent-app
```

安装版、便携包和 SHA-256 清单位于 `artifacts/v1.0.3/`。可先使用临时文件夹核对复制、移动及回滚。应用内升级只接受版本更高且附有 SHA-256 摘要的正式安装包。当前构建未做发布者签名。

- [桌面应用](fluent-app/) · [传输核心](crates/fluent-core/) · [更新日志](CHANGELOG.md)
- [MIT 许可](LICENSE) · [第三方组件说明](THIRD-PARTY-NOTICES.md)

## 功能亮点

- **资源管理器里照常拖放**：快捷键、菜单和拖放沿用你的习惯，文件从资源管理器直接开始传输。
- **进度浮窗**：浮窗显示进度、耗时与文件类型；引擎提供逐项信息时，还能看到当前文件。
- **停止并回滚**：正在传输时展开详细信息，选择「停止并回滚」，随后在浮窗里确认回滚结果。
- **历史撤销**：开启安全撤销记录后，同一批文件夹在 FluentCopy 里从 A 移到 B 再移到 C，可以从最新记录撤销到 A。
- **FastCopy 加速**：可启用 FastCopy 引擎加速传输；FastCopy 是独立的第三方程序，需单独安装，不随 FluentCopy 分发。
- **安装版与便携版**：安装版（EXE）适合日常使用，便携版（ZIP）解压即可运行；下载由 GitHub Releases 提供。

## 下载

- 官网：https://luminayun.cn/fluentcopy/
- GitHub Releases：https://github.com/cao123-2024/FluentCopy/releases

Windows 10 / 11 x64 · MIT 许可证

## English

FluentCopy is an open-source file transfer tool for Windows 10 / 11 x64, released under the MIT License. Drag and drop files in File Explorer as usual and follow the transfer in a floating progress window. If something goes wrong, stop the transfer and roll it back; with safety undo history enabled, you can also undo past folder moves. FastCopy acceleration is available when the separately installed FastCopy engine is present. Both an installer (EXE) and a portable ZIP build are offered through GitHub Releases. Learn more and download at https://luminayun.cn/fluentcopy/.
