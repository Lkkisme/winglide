<div align="center">

# WinGlide

**使用 Rust 编写的 Windows 桌面 MCP 服务，支持可视化引导和可选语音光球，可配合 Claude、Codex、Cursor 或本地 Ollama 使用。**

[English](README.md) · [简体中文](README_CN.md)

[![CI](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml/badge.svg)](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Lkkisme/winglide?color=2563EB&label=Release)](https://github.com/Lkkisme/winglide/releases)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64%20%7C%20ARM64-2563EB?logo=windows)](https://github.com/Lkkisme/winglide/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-16A34A)](LICENSE-MIT)

<br/>
<img src="docs/hero_preview.png" alt="WinGlide 珍珠白液态磨砂玻璃光球、实时声波、弯曲教练箭头与深色自适应" width="100%" />

</div>

把 Claude Desktop、Codex、Cursor 或 VS Code 接入 Windows 桌面应用，无需另装 Python 或 Node 运行时。

**WinGlide** 使用 Rust 编写，以独立的 Windows 10/11 可执行文件分发（x64 约 3.66 MiB，ARM64 预计约 3.2 MiB），基于 UI Automation、`PrintWindow`、Windows Graphics Capture、DXGI、Direct2D 和 WASAPI。

---

## 核心特性

**优先通过受支持的 UI Automation 控件在后台操作。**
用 `bind_bg` 绑定窗口后，可对支持的控件执行点击、滚动、菜单导航和输入回读。具体支持程度因应用和控件而异。
遇到自绘画布等需要切换前台的区域，必须显式允许前台回退（`allow_foreground_fallback=true`）。默认提前 900 毫秒提示，并在倒计时期间检查用户的鼠标和键盘输入。

**教练模式（`--mode guide`）：只提供可视化引导。**
WinGlide 绘制箭头和说明，通过 `WDA_EXCLUDEFROMCAPTURE` 请求排除浮层捕获，同时阻止点击、按键、启动窗口和修改型脚本。

**DXGI 硬件脏矩形 1:1 局部裁剪：4K 屏不再把小字糊成马赛克。**
每步上传整张缩放 4K 截屏既浪费视觉 Token，又会让本地的 `7B/8B` Ollama 模型看不清 10 号字。WinGlide 直接读取显卡 DXGI 脏矩形：屏幕变化面积不足三分之一时，只把变化区域按 1:1 原生像素裁出，再叠加控件增量 Diff（`since_epoch`）。

**珍珠白液态磨砂玻璃语音光球（`winglide orb`）。**
按住 `Alt+Q` 开口改指令、松手发送，或短按一次免提连说（按 `Esc` 取消）。基于 Windows 11 原生 `HostBackdropBrush` + Direct2D 与事件驱动 WASAPI，默认珍珠白磨砂玻璃（自动跟随系统浅色/深色主题），待机自动停掉渲染定时器与音频流。转写支持本机 Whisper 兼容服务（`WINGLIDE_STT_URL`）、Groq、OpenAI 或 Gemini。

---

## 10 秒离线试玩（不用 API Key，不用联网）

从 [Releases](https://github.com/Lkkisme/winglide/releases/latest) 下载 `winglide-win32-x64.exe`，在下载目录打开 PowerShell 运行以下命令。ARM64 用户请将源文件名替换为 `winglide-win32-arm64.exe`：

```powershell
Rename-Item -LiteralPath .\winglide-win32-x64.exe -NewName winglide.exe
.\winglide.exe demo
```

本地演练窗口会演示教练箭头、后台输入、`Alt+Q` 版本号围栏拦截过期回复和 `900 ms` 接管倒计时（可移动鼠标取消）。

```powershell
.\winglide.exe orb               # 启动顶部珍珠白磨砂玻璃语音/改道光球
.\winglide.exe preview           # 本地生成状态预览图
```

*(录演示视频时加 `--demo-visible-in-capture`，即可让默认防录屏的浮层和光球正常入镜。)*

---

## 一条命令配齐你的 MCP 客户端

请先把 `winglide.exe` 放入固定目录，在该目录打开 PowerShell。`init` 会将可执行文件的绝对路径写入客户端配置。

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
cargo build --release --locked
.\target\release\winglide.exe init all
```

---

## 架构与安全设计

<img src="docs/architecture.svg" alt="WinGlide 架构图" width="100%" />

- **信任模式**：`guide` 只引导、不操作；默认 `review` 对后台启动和识别出的高风险操作（删除、付款、导出、覆盖等）要求按 `Enter` 确认，取消或超时均不执行。`auto` 允许在其余保护措施下自主操作。`--read-only` 阻止修改桌面，与 `guide` 一样，快照时不还原最小化窗口。
- **输入钩子**：实盘 `winglide --stdio` 和 `winglide demo` 使用 `WH_KEYBOARD_LL` 和 `WH_MOUSE_LL` 处理双击 `Esc` 急停、用户输入让权和确认键，不记录或上传钩子捕获的按键。代理无法解除急停，需人工检查后重启服务。`orb` 仅用 `RegisterHotKey`，`--dry-run` 不安装钩子。
- **快照**：默认在内存中将图片返回给 MCP 客户端。`save_image:true` 或 `WINGLIDE_SAVE_CAPTURES=1` 可另存到 `%TEMP%\winglide\captures`；显式 `save_image:false` 优先。
- **剪贴板隐私与零遥测**：剪贴板粘贴自动写入 Windows 隐私标记，不污染 `Win+V` 历史；普通用户权限运行，零内置遥测。详见 [SECURITY.md](SECURITY.md)。

---

## 可选：本地 Ollama 与语音识别

10 个核心桌面工具无需 API Key。`winglide_fast_loop` 需要配置视觉模型，可使用本地 Ollama 或自带密钥的第三方服务。

```powershell
$env:WINGLIDE_PROVIDER = "ollama"
$env:WINGLIDE_LOCAL_ONLY = "1"
$env:OLLAMA_HOST = "http://127.0.0.1:11434"
$env:WINGLIDE_OLLAMA_MODEL = "qwen2.5vl:7b"
```

请确保 MCP 服务继承以上变量：从当前终端重启图形客户端，或在客户端中显式配置服务环境。本地模式的语音转写需另设回环地址 `WINGLIDE_STT_URL`。本地限制不约束 MCP 客户端自身的数据处理。

如改用云端视觉服务，请先取消上述两项锁定，再配置 `OPENAI_API_KEY`、`ANTHROPIC_API_KEY` 或 `GEMINI_API_KEY`。云端语音转写支持 Groq（`GROQ_API_KEY`）、OpenAI 或 Gemini。

## 卸载

关闭正在运行的 WinGlide 会话，先预览，再移除客户端配置：

```powershell
.\winglide.exe uninstall all --dry-run
.\winglide.exe uninstall all
```

卸载仅移除 `winglide` 配置项，修改前创建 `.bak` 备份，不会删除其他 MCP 服务。如通过 Claude Desktop 的 `.mcpb` 扩展安装，请在该客户端另行移除扩展。

确认无需保留本地剧本和截图后，可手动删除 `%LOCALAPPDATA%\winglide`、`%TEMP%\winglide` 和 `winglide.exe`。

## 构建溯源与代码签名

当前 Windows 发布版本尚未进行 Authenticode 签名，提供 GitHub Sigstore 构建溯源证明。重命名前运行 `gh attestation verify winglide-win32-x64.exe --repo Lkkisme/winglide` 核验，重命名后请改用 `winglide.exe`。[SignPath Foundation](https://signpath.org/) 的免费开源代码签名仍在等待接入，因此 Windows SmartScreen 可能显示未知发布者提示。详见[安全与签名策略](SECURITY.md#code-signing-policy)。

## 开源协议

采用 [MIT](LICENSE-MIT) / [Apache-2.0](LICENSE-APACHE) 双协议开源。
