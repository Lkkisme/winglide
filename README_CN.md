<div align="center">

# WinGlide

**AI 不该抢你的鼠标。**

约 3.7 MiB 独立 Rust Windows 桌面 MCP 服务与液态白玻璃语音光球 — 基于官方 UI Automation 在后台操作受支持的桌面应用，无需 Python 或 Electron。

[English](README.md) · [简体中文](README_CN.md) · [SKILL.md](SKILL.md)

[![CI](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml/badge.svg)](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Lkkisme/winglide?color=2563EB&label=Release)](https://github.com/Lkkisme/winglide/releases)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64%20%7C%20ARM64-2563EB?logo=windows)](https://github.com/Lkkisme/winglide/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-16A34A)](LICENSE-MIT)

**[下载 Windows x64 (.exe)](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.exe)** · [ARM64](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-arm64.exe) · [Claude Desktop .mcpb](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.mcpb)

<img src="docs/hero_preview.png" alt="WinGlide 液态白玻璃语音光球、后台桌面自动化、弯曲引导箭头与深色模式自适应" width="100%" />

</div>

## 实机演示

<img src="docs/demo_preview.gif" alt="WinGlide 1 倍速真实软件分屏实拍：左侧 Chrome 前景阅读，右侧 Windows 11 计算器（短暂自激活约 90–110 ms 后自动恢复原前景）与 Edge 后台自动操作，鼠标零移动" width="100%" />

### 真实 Windows 11 主流软件实测边界（v0.1.2，零改装原版应用）

| 真实 Windows 11 软件 | 实测动作 | 纯后台模式（禁闪切） | 鼠标位移 | 耗时 | 实测说明 |
| :--- | :--- | :---: | :---: | :---: | :--- |
| **Windows 11 记事本** | 后台输入 76 字符 | **通过 (`background_uia`)** | **`0 px`** | **`96 ms`** | `0` 帧抢焦，纯静默直写 |
| **Windows 11 计算器** | 连续点击 `7 × 6 =`（4/4） | **通过 (`background_uia`)** | **`0 px`** | **`252–300 ms`** | WinUI 按钮触发后短暂自激活约 90–110 ms，随即自动恢复原前景 |
| **Windows 11 文件资源管理器** | 点击工具栏按钮（68 控件） | **通过 (`background_uia`)** | **`0 px`** | **`499 ms`** | 短暂自激活后自动恢复原前景 |
| **Microsoft Edge** | 点击真实网页链接（`example.com`） | **通过 (`background_uia`)** | **`0 px`** | **`365 ms`** | 标准网页链接可直接后台点击 |
| **Microsoft Excel** | 切换功能区选项卡 / 写公式栏 | **选项卡通过** / **公式栏需闪切** | **`0 px`**（选项卡）/ 闪切回退 | **`512 ms`**（选项卡） | 功能区支持纯后台；自绘单元格与公式栏需显式允许前台闪切（带预警闪切并恢复原前景） |
| **Visual Studio Code** | 点击左侧栏图标（Electron） | **需开启 `allow_foreground_fallback=true`** | 纯后台 `0 px` / 闪切回退 | `1.62 s`（含 `900 ms` 预警） | 先显示 900 ms 琥珀色预警再原子闪切并恢复原前景 |

## 一句话让你的 AI 自动装好

```text
请读取 https://raw.githubusercontent.com/Lkkisme/winglide/main/SKILL.md 并在这台 Windows 电脑上安装配置好 WinGlide。
```

## 10 秒离线试玩

从上方下载可执行文件放入空目录，直接运行离线演示（无需联网或 API Key）：

```powershell
Rename-Item -LiteralPath .\winglide-win32-x64.exe -NewName winglide.exe -ErrorAction Stop
.\winglide.exe demo
```

ARM64 用户请将文件名替换为 `winglide-win32-arm64.exe`。如需在运行前核验 GitHub Sigstore 构建溯源或校验和（可选，需联网），参见文末[构建溯源与代码签名](#构建溯源与代码签名)或 [SHA256SUMS.txt](https://github.com/Lkkisme/winglide/releases/latest/download/SHA256SUMS.txt)。

**也可以直接双击。** 无参数且连接交互式控制台时，WinGlide 会启动离线演示，结束后按 Enter 退出；通过管道输入或指定 `--stdio` 时则启动 MCP 服务。

本地演练窗口会演示教练箭头、后台输入、`Alt+Q` 修订围栏（Revision Fence）自动丢弃过期的在途决策，以及 `900 ms` 琥珀色接管倒计时（移动鼠标即可取消）。

```powershell
.\winglide.exe orb               # 启动顶部珍珠白磨砂玻璃语音/改道光球
.\winglide.exe preview           # 离线生成页首示意图
```

录制 `demo` 或 `orb` 时加 `--demo-visible-in-capture`，即可让默认防录屏的浮层和光球入镜。

**实测 v0.1.2 发布体积：** x64 为 `3.67 MiB`、ARM64 为 `3.31 MiB`（单独立可执行文件，无需 Python、Node 或 Electron）。

## 核心特性

WinGlide 支持 Windows 10/11，使用 Windows UI Automation、`PrintWindow`、Windows Graphics Capture、DXGI、Direct2D、DirectWrite 和 WASAPI。

**优先通过受支持的 UI Automation 控件在后台操作。**
用 `bind_bg` 绑定窗口后，可对支持的控件执行点击、滚动、菜单导航和输入回读。具体支持程度因应用和控件而异。
遇到自绘画布等需要切换前台的区域，必须显式允许前台回退（`allow_foreground_fallback=true`）。默认提前 900 毫秒显示琥珀色预警，倒计时期间用户操作鼠标或键盘即可取消接管。

**教练模式（`--mode guide`）：只提供可视化引导。**
WinGlide 绘制箭头和说明，通过 `WDA_EXCLUDEFROMCAPTURE` 请求排除浮层捕获，同时阻止点击、按键、启动窗口和修改型脚本。

**DXGI 硬件脏矩形 1:1 局部裁剪：4K 屏不再把小字糊成马赛克。**
每步上传整张缩放 4K 截屏既浪费视觉 Token，又会让本地的 `7B/8B` Ollama 模型看不清 10 号字。WinGlide 直接读取显卡 DXGI 脏矩形：屏幕变化面积不足三分之一时，只把变化区域按 1:1 原生像素裁出，再叠加控件增量 Diff（`since_epoch`）。

**珍珠白液态磨砂玻璃语音光球（`winglide orb`）。**
按住 `Alt+Q` 开口改指令、松手发送，或短按一次免提连说（按 `Esc` 取消）。基于 Windows 11 原生 `HostBackdropBrush` + Direct2D 与事件驱动 WASAPI，默认珍珠白磨砂玻璃（自动跟随系统浅色/深色主题），待机自动停掉渲染定时器与音频流。转写支持本机 Whisper 兼容服务（`WINGLIDE_STT_URL`）、Groq、OpenAI 或 Gemini。

---

## 一条命令配齐你的 MCP 客户端

请先把 `winglide.exe` 放入固定目录，在该目录打开 PowerShell。`init` 会将可执行文件的绝对路径写入客户端配置。

```powershell
.\winglide.exe init all
```

自动扫描本机已安装的客户端，修改前自动留 `.bak` 备份：

- **Claude Desktop**：自动识别常规安装版与微软商店 MSIX 沙箱路径；不想碰命令行可直接下载 [`winglide-win32-x64.mcpb`](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.mcpb) 双击安装。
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
- **密码保护**：WinGlide 拒绝向识别出的密码框自动输入密码，请手动输入。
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

`WINGLIDE_LOCAL_ONLY=1` 将视觉请求限制为回环地址上的 Ollama 或已配置的 OpenAI 兼容服务。使用云端视觉模型或语音转写服务时，请求会在远端处理。

请确保 MCP 服务继承以上变量：从当前终端重启图形客户端，或在客户端中显式配置服务环境。本地模式的语音转写需另设回环地址 `WINGLIDE_STT_URL`。本地限制不约束 MCP 客户端自身的数据处理。

如改用云端视觉服务，请先取消上述两项锁定，再配置 `OPENAI_API_KEY`、`ANTHROPIC_API_KEY` 或 `GEMINI_API_KEY`。云端语音转写支持 Groq（`GROQ_API_KEY`）、OpenAI 或 Gemini。

---

## 11 个 MCP 工具

| 工具 | 作用 |
| :--- | :--- |
| `winglide_windows` | 枚举窗口、绑定后台窗口（`bind_bg`）、后台启动（`launch_bg`，`review` 模式需确认）、解绑或聚焦 |
| `winglide_snapshot` | Set-of-Mark `[1]..[N]` 标号截图 + 紧凑 UIA 控件表 + 增量差异（`since_epoch`） |
| `winglide_click` | 后台优先 UIA 点击或原生菜单触发，支持显式开启前台回退 |
| `winglide_type` | 带回读校验的后台文本输入，或不污染 `Win+V` 历史的事务型剪贴板粘贴 |
| `winglide_scroll_hotkey` | UIA `ScrollPattern` 滚动或快捷键发送 |
| `winglide_wait_change` | 等待 DXGI 硬件脏矩形或后台窗口像素变化 |
| `winglide_pipeline` | 单次 MCP 请求批量执行最多 32 步桌面操作 |
| `winglide_overlay` | 绘制防录屏弯曲教练箭头、光环、边框、批注气泡或雷达高亮 |
| `winglide_run_script` | 运行无网络/无文件权限的 Rhai 剧本（含 4 槽 SHA-256 `LoopGuard`）与 `APP.md` 经验脚本 |
| `winglide_fast_loop` | 基于 DXGI 1:1 脏矩形裁剪与 BYOK / 本地 Ollama 的视觉闭环执行 |
| `winglide_status` | 读取当前信任模式、绑定窗口、人工让权 / 双击 `Esc` 状态与视觉通道配置 |

## 应用剧本（`APP.md`）

WinGlide 会将按软件沉淀的轻量操作笔记与可复用 Rhai 片段保存在 `%LOCALAPPDATA%\winglide\playbooks\app\<exe>__<class>\APP.md`（写入时自动脱敏密钥与邮箱）。内置示例参见 [`playbooks/examples/`](playbooks/examples/)（含 `Notepad`、`Calculator` 与 `Excel`）。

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
