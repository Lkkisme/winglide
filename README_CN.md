<div align="center">

# WinGlide

**3.5 MB 纯 Rust 写成的 Windows 桌面 MCP 执行层与白玻璃语音副驾——给你现有的 Claude、Codex、Cursor 或本地 Ollama 装上不抢鼠标的 Windows 手眼。**

[English](README.md) · [简体中文](README_CN.md)

[![CI](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml/badge.svg)](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Lkkisme/winglide?color=2563EB&label=Release)](https://github.com/Lkkisme/winglide/releases)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64%20%7C%20ARM64-2563EB?logo=windows)](https://github.com/Lkkisme/winglide/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-16A34A)](LICENSE-MIT)

<br/>
<img src="docs/hero_preview.png" alt="WinGlide 珍珠白液态磨砂玻璃光球、实时声波、弯曲教练箭头与深色自适应" width="100%" />

</div>

OpenAI 的 Skydive 目前只支持 macOS（$100/月起）。如果你本来就在用 Claude Desktop、Codex、Cursor、VS Code 或者本地 Ollama，在 Windows 上不需要再多交一份平台订阅，也不用折腾 Python/Node 运行时，更没必要每次点个按钮都被 AI 抢走鼠标。

**WinGlide** 是用纯 Rust 写成的 **3.5 MB** Windows 单个可执行文件（支持 `x64` 和 `ARM64`），基于 Windows 官方公开接口（UI Automation、`PrintWindow`、Windows Graphics Capture、DXGI、Direct2D 与 WASAPI），给你手头已有的大模型装上不抢鼠标的桌面操控能力。

---

## 核心特性

**能后台干的绝不抢鼠标，必须切前台的先给 0.9 秒反悔窗。**
用 `bind_bg` 绑定窗口后，只要软件控件支持 Windows 无障碍接口（Excel、资源管理器、记事本、系统对话框、Win32/WPF/WinUI 按钮菜单、浏览器的标准可访问控件等），WinGlide 就能在后台点击、滚动、填表并回读验真，你的鼠标指针和当前窗口全程不动。
遇到 Photoshop 画布、CAD 视口这类不暴露无障碍接口的自绘区域，WinGlide 会先在屏幕四边亮起 `900 ms` 琥珀色提示框，晃一下鼠标或按任意键可在 `30 ms` 内立即退让取消。

**教练模式（`--mode guide`）：只画给眼睛看、对 AI 截图隐身的弯曲蓝箭头。**
不想让 AI 替你点按钮、只想让它指出藏得很深的菜单在哪？切到 `guide` 模式后，WinGlide 会在 `WDA_EXCLUDEFROMCAPTURE` 透明层上画出柔光光学蓝弯曲箭头和说明胶囊（肉眼清晰可见，AI 截屏里完全不可见），同时在底层阻断所有点击、按键、启动窗口和修改型脚本。

**DXGI 硬件脏矩形 1:1 局部裁剪：4K 屏不再把小字糊成马赛克。**
每步上传整张缩放 4K 截屏既浪费视觉 Token，又会让本地免费的 `7B/8B` Ollama 模型看不清 10 号字。WinGlide 直接读取显卡 DXGI 脏矩形：屏幕变化面积不足三分之一时，只把变化区域按 1:1 原生像素裁出，再叠加控件增量 Diff（`since_epoch`）。

**珍珠白液态磨砂玻璃语音光球（`winglide orb`）。**
按住 `Alt+Q` 开口改指令、松手发送，或短按一次免提连说（按 `Esc` 取消）。基于 Windows 11 原生 `HostBackdropBrush` + Direct2D 与事件驱动 WASAPI，默认珍珠白磨砂玻璃（自动跟随系统浅色/深色主题），待机自动停掉渲染定时器与音频流。转写支持本机 Whisper 兼容服务（`WINGLIDE_STT_URL`）、Groq、OpenAI 或 Gemini。

---

## 10 秒离线试玩（不用 API Key，不用联网）

去 [Releases](https://github.com/Lkkisme/winglide/releases/latest) 下载 `winglide-win32-x64.exe`（也有 ARM64 版），在下载目录打开 PowerShell 运行：

```powershell
.\winglide.exe demo
```

它会打开一个本地演练窗口，依次演示弯曲教练箭头、不抢鼠标的后台打字、`Alt+Q` 版本号围栏拦截过期回复，以及 `900 ms` 接管倒计时（晃动鼠标立即取消）。

```powershell
.\winglide.exe orb               # 启动顶部珍珠白磨砂玻璃语音/改道光球
.\winglide.exe preview           # 本地生成状态预览图
```

*(录演示视频时加 `--demo-visible-in-capture`，即可让默认防录屏的浮层和光球正常入镜。)*

---

## 一条命令配齐你的 MCP 客户端

```powershell
.\winglide.exe init all
```

自动扫描本机已安装的客户端，修改前自动留 `.bak` 备份：

- **Claude Desktop**：自动识别常规安装版与微软商店 MSIX 沙箱路径；不想碰命令行可直接下载 Releases 中的 `winglide-win32-x64.mcpb` 双击安装。
- **Claude Code**（`~/.claude.json`）、**OpenAI Codex CLI**（`~/.codex/config.toml`）、**Cursor**（`~/.cursor/mcp.json`）、**VS Code**（`%APPDATA%\Code\User\mcp.json`）。

运行 `.\winglide.exe doctor` 可检查环境，或自行编译源码：

```powershell
git clone https://github.com/Lkkisme/winglide.git
cd winglide
cargo build --release
.\target\release\winglide.exe init all
```

---

## 架构与安全设计

<img src="docs/architecture.svg" alt="WinGlide 架构图" width="100%" />

- **三档信任模式（对 MCP 工具与 Rhai 脚本同样生效）**：`guide` 只画箭头禁点禁写；默认 `review` 遇到删除、付款、发送、提交等高危动作暂停并要求你亲手按 `Enter` 放行；`auto` 放开绑定窗口执行但永久保留 `< 30 ms` 鼠标让权与双击 `Esc` 急停；加 `--read-only` 强制全局只读。
- **输入钩子范围说明**：`winglide orb` 仅用系统热键 `RegisterHotKey`，不挂全局键盘钩子；主服务 `winglide --stdio` 实盘运行时使用 `WH_KEYBOARD_LL` 和 `WH_MOUSE_LL` 仅用于双击 `Esc` 急停与 `< 30 ms` 鼠标让权（`--dry-run` 不挂载，绝不记录或上传任何按键）。
- **剪贴板隐私与零遥测**：剪贴板粘贴自动写入 Windows 隐私标记，不污染 `Win+V` 历史；普通用户权限运行，零内置遥测。详见 [SECURITY.md](SECURITY.md)。

---

## 可选：本地 Ollama 与语音识别

连 Claude Desktop / Cursor / Codex / VS Code 使用 11 个 MCP 工具无需配置 API Key。如需内置 `winglide_fast_loop` 或语音光球转文字，配置对应环境变量即可：

```powershell
# 本地零云端费用视觉模型（Ollama）
$env:OLLAMA_HOST = "http://127.0.0.1:11434"
$env:WINGLIDE_OLLAMA_MODEL = "qwen2.5vl:7b"

# 或自带 OPENAI_API_KEY / ANTHROPIC_API_KEY / GEMINI_API_KEY
# 语音转写支持本机 WINGLIDE_STT_URL，或 GROQ_API_KEY / OPENAI_API_KEY / GEMINI_API_KEY
```

## 构建溯源与代码签名

所有发布产物均由 GitHub Actions 自动编译并附带 **Sigstore 构建溯源证明**（可运行 `gh attestation verify winglide-win32-x64.exe --repo Lkkisme/winglide` 核验）。Windows Authenticode 免费开源代码签名由 [SignPath.io](https://signpath.io/) 与 [SignPath Foundation](https://signpath.org/) 提供（正在审核接入中；详见 [安全与签名策略](SECURITY.md#code-signing-policy)）。在签名正式上线前，直接下载 `.exe` 可能触发 Windows SmartScreen 提示，可先核验 Sigstore 证明或通过 `cargo build --release` 从源码编译。

## 开源协议

采用 [MIT](LICENSE-MIT) / [Apache-2.0](LICENSE-APACHE) 双协议开源。
