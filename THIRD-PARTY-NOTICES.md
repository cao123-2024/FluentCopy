# 第三方组件说明

## FastCopy

FluentCopy 可以调用用户另行安装的 FastCopy 作为文件传输引擎，但本项目的安装包、便携包和源代码发行物均不包含 FastCopy 可执行文件。

- 项目主页：https://fastcopy.jp/
- 官方许可说明：https://fastcopy.jp/pro/license
- 版权所有：FastCopy 的原作者及权利人

FastCopy 是独立的软件，其许可不受 FluentCopy 的 MIT License 覆盖。用户需要根据个人、家庭、商业或工作场所等实际使用场景，自行安装并遵守对应许可。当前官方页面没有给本项目可依赖的第三方二进制再分发授权，因此发布脚本不会把 FastCopy 复制进 FluentCopy 安装包。未找到 FastCopy 时，已接管的普通传输仍可通过内置 Windows 文件操作执行。若 Explorer 桥接未完成交接，则由资源管理器继续处理。

发布脚本只把 FluentCopy 自身的原生组件、README、更新日志、MIT 许可证和本说明加入安装版与便携版，并在打包前拒绝名为 FastCopy 的可执行安装资源。FluentCopy 不会在安装或首次启动时自动下载 FastCopy；如需启用外部加速，请自行从官方渠道取得并安装。

## Rust、Tauri 与 WebView2 依赖

FluentCopy 还使用 Cargo 与 npm 锁文件中列出的开源依赖。各依赖仍分别适用其原始许可证；FluentCopy 的 MIT License 不会替代这些许可证。

## ReGlass 液态玻璃着色器参考

FluentCopy 的逐控件玻璃材质参考了 ReGlass GUI shader 的渲染结构：先取得真实背景，再只在控件边缘应用折射、色散和 Fresnel 高光。Minecraft/Fabric 的 Java 与渲染运行时没有被打包进 FluentCopy。

- 项目主页：https://github.com/sh4dowgirl/ReGlass
- 参考提交：`fc1fdbfc4cf568dec224ad8b2a6cf8f7b85e7bda`
- 许可证：MIT License
- Copyright (c) 2025 ReStudio By RedxAx

ReGlass MIT License：

> Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## AndroidLiquidGlass 圆角透镜参考

FluentCopy 的圆角距离场、边缘法线透镜、色散通道与短按阻尼交互参考了 Kyant0 的 Compose Multiplatform `AndroidLiquidGlass`（Backdrop）。Android/Compose 运行时和示例应用没有被打包进 FluentCopy；本项目只在 WebView2 中实现了等价的事件驱动边缘位移，并保留 Windows Acrylic 作为真实桌面背景。

- 项目主页：https://github.com/Kyant0/AndroidLiquidGlass
- 参考提交：`65ab177e90e5c1d8c62e70cf7755841982da65f6`
- 许可证：Apache License 2.0
- 版权所有：Kyant0 及该项目贡献者

Apache License 2.0 全文见上游仓库的 `LICENSE`。发布包保留本说明、原始项目链接、许可证名称和修改范围；FluentCopy 未声称 OriginOS 7 或其他闭源系统的专有代码已被开源或移植。

## DOM 液态玻璃位移引擎

FluentCopy 的 Chromium/WebView2 边缘位移图、SVG `feDisplacementMap` 管线、色散通道和生命周期管理改编自 `@xcyberpunkx0/liquid-glass`。本项目将滤镜限制在最多两个关键可见结构表面，且只在交互期间接入合成器，不运行持续逐帧渲染循环；不能使用 SVG 折射时会退回 Windows Acrylic 与透明 CSS 材质。

- 项目主页：https://github.com/xcyberpunkx0/liquid-glass
- 参考提交：`b1313491cd29bc7a3cb66284324b01bdc3f41313`
- 许可证：MIT License
- Copyright (c) 2026 Aditya Gupta
- Copyright (c) 2026 Deepika Rao（原始实现：https://github.com/deepika-builds/liquid-glass）

MIT License：

> Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
