<div align="center">

# WinGlide

**AI 不该抢你的鼠标。**

独立 Rust MCP 服务，基于官方 UI Automation 在后台操控受支持的 Windows 应用，无需 Python 或 Electron。

[English](README.md) · [简体中文](README_CN.md) · [SKILL.md](SKILL.md) · [Website](https://lkkisme.github.io/winglide/)

[![CI](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml/badge.svg)](https://github.com/Lkkisme/winglide/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Lkkisme/winglide?color=2563EB&label=Release)](https://github.com/Lkkisme/winglide/releases)
[![Platform](https://img.shields.io/badge/Windows-10%2F11%20x64%20%7C%20ARM64-2563EB?logo=windows)](https://github.com/Lkkisme/winglide/releases)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-16A34A)](LICENSE-MIT)

**[下载 Windows x64 (.exe)](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.exe)** · [ARM64](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-arm64.exe) · [Claude Desktop .mcpb](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.mcpb)

<img src="docs/hero_preview.gif" alt="WinGlide 珍珠白液态磨砂玻璃语音光球与 Windows 后台桌面自动化，全程不抢鼠标" width="100%" />

</div>

## 实机演示

<img src="docs/demo_preview.gif" alt="WinGlide 1 倍速真实软件分屏实拍：左侧 Chrome 里鼠标持续拖拽旋转 3D 街景模型，右侧 Edge 由 WinGlide 画出蓝色弯箭头在后台输入 tiny-skia、搜索 crates.io、打开包详情并切到 Dependencies 依赖页，鼠标始终留在左侧" width="100%" />

### 真实 Windows 11 主流软件实测边界（v0.1.2，零改装原版应用）

| 真实 Windows 11 软件 | 实测动作 | 纯后台模式（禁闪切） | 鼠标位移 | 耗时 | 实测说明 |
| :--- | :--- | :---: | :---: | :---: | :--- |
| **Windows 11 记事本** | 后台输入 76 字符 | **通过 (`background_uia`)** | **`0 px`** | **`96 ms`** | `0` 帧抢焦，纯静默直写 |
| **Windows 11 计算器** | 连续点击 `7 × 6 =`（4/4） | **通过 (`background_uia`)** | **`0 px`** | **`252–300 ms`** | WinUI 按钮触发后短暂自激活约 90–110 ms，随即自动恢复原前景 |
| **Windows 11 文件资源管理器** | 点击工具栏按钮（68 控件） | **通过 (`background_uia`)** | **`0 px`** | **`499 ms`** | 短暂自激活后自动恢复原前景 |
| **Microsoft Edge** | 实时搜索（`crates.io`）、井字棋（`Tic-Tac-Toe`）、电路仿真（`Falstad`） | **通过 (`background_uia`)** | **`0 px`** | **`193–1079 ms`** | 标准网页输入框、链接、原生按钮与菜单均可纯后台操作（触发自激活时自动恢复原前景） |
| **Microsoft Excel** | 切换功能区选项卡 / 写公式栏 | **选项卡通过** / **公式栏需闪切** | **`0 px`**（选项卡）/ 闪切回退 | **`512 ms`**（选项卡） | 功能区支持纯后台；自绘单元格与公式栏需显式允许前台闪切（带预警闪切并恢复原前景） |
| **Visual Studio Code** | 点击左侧栏图标（Electron） | **需开启 `allow_foreground_fallback=true`** | 闪切回退（恢复原前景） | `1.62 s`（含 `900 ms` 预警） | 先显示 900 ms 琥珀色预警再闪切并恢复原前景 |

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

本地演练窗口会演示教练箭头、后台输入、模拟 `Alt+Q` 改道以演示修订围栏（Revision Fence）自动丢弃过期的在途决策，以及 `900 ms` 琥珀色接管倒计时（移动鼠标即可取消）。

```powershell
.\winglide.exe orb               # 启动系统托盘珍珠白磨砂玻璃语音/改道光球
.\winglide.exe preview           # 离线生成页首示意图
```

录制 `demo` 或 `orb` 时加 `--demo-visible-in-capture`，即可让默认防录屏的浮层和光球入镜。

**实测 v0.1.4 发布体积：** x64 为 `3.89 MiB`、ARM64 为 `3.51 MiB`（单独立可执行文件，无需 Python、Node 或 Electron）。

## 核心特性

WinGlide 支持 Windows 10/11，使用 Windows UI Automation、`PrintWindow`、Windows Graphics Capture、DXGI、Direct2D、DirectWrite 和 WASAPI。

| 后台滑行（`bind_bg`） | 教练引导（`--mode guide`） | 语音改道（`Alt+Q`） |
| :---: | :---: | :---: |
| <img src="docs/mode_background.gif" alt="后台滑行模式：鼠标留在 main.rs，后台文档静默完成导出" width="100%" /> | <img src="docs/mode_guide.gif" alt="教练引导模式：蓝色发光弯箭头指向 Export PDF，只指路不误点" width="100%" /> | <img src="docs/mode_voice.gif" alt="语音改道模式：轻按 Alt+Q 开始录音，再按一次发送，珍珠白磨砂胶囊实时显示麦克风状态" width="100%" /> |
| 优先在后台操控受支持控件，物理鼠标全程归你自由使用。 | 仅绘制弯曲教练箭头与批注气泡，阻止点击与状态修改。 | 按住 `Alt+Q` 说话，轻按锁定免提；可给活动会话改道或启动独立任务。 |

**优先通过受支持的 UI Automation 控件在后台操作。**
用 `bind_bg` 绑定窗口后，可对支持的控件执行点击、滚动、菜单导航和输入回读。具体支持程度因应用和控件而异。
遇到自绘画布等需要切换前台的区域，必须显式允许前台回退（`allow_foreground_fallback=true`）。默认提前 900 毫秒显示琥珀色预警，倒计时期间移动鼠标、点击鼠标主按键或按键即可取消接管。

**教练模式（`--mode guide`）：只提供可视化引导。**
WinGlide 绘制箭头和说明，通过 `WDA_EXCLUDEFROMCAPTURE` 请求排除浮层捕获，同时阻止点击、按键、启动窗口和修改型脚本。

**DXGI 硬件脏矩形 1:1 局部裁剪：4K 屏不再把小字糊成马赛克。**
每步上传整张缩放 4K 截屏既浪费视觉 Token，又会让本地的 `7B/8B` Ollama 模型看不清 10 号字。在不绑定后台窗口的前台 `winglide_fast_loop` 首步之后，WinGlide 会读取显卡 DXGI 脏矩形，当变化区域合并并留边后的外接矩形不超过屏幕三分之一时，可将当前帧按 1:1 原生像素裁剪；同时 `winglide_snapshot` 独立支持按 `since_epoch` 返回控件增量差异。

**独立语音光球（`winglide orb`，v0.1.4）。**

按住 `Alt+Q` 说话，松开发送；轻按一次可锁定免提录音，再按一次发送。左键单击托盘图标也可切换录音，按 `Esc` 取消录音或丢弃待返回的转写结果。右键可选择麦克风、主题和执行方式，查看转写状态。待机时胶囊完全隐藏，停止录音和动画定时器。

未配置转写服务时，自动通过原生 SAPI 5 使用已安装的 Windows 离线语音识别。设置 `WINGLIDE_STT_PROVIDER=windows` 可强制使用该模式，无需 API Key。也可使用 Whisper 兼容服务（`WINGLIDE_STT_URL`）、Groq、OpenAI 或 Gemini。仅设置 `WINGLIDE_LOG_TRANSCRIPTS=1` 时才向标准输出打印转写文本。

语音优先向正在运行的 `winglide_fast_loop` 发送改道指令。没有活动会话时，通过托盘 **Brain ▸** 选择 Auto / BYOK & Ollama / Codex CLI / Claude Code / Steer Only。Auto 优先使用进程内 Review 模式，自动发现本地 Ollama 模型，再依次尝试已安装并登录的 Codex 和 Claude CLI。Steer Only 不会启动独立任务。

---

## 一条命令配齐你的 MCP 客户端

请先把 `winglide.exe` 放入固定目录，在该目录打开 PowerShell。`init` 会将可执行文件的绝对路径写入客户端配置。

```powershell
.\winglide.exe init all
```

自动扫描本机已安装的客户端，修改前自动留 `.bak` 备份：

- **Claude Desktop**：自动识别常规安装版与微软商店 MSIX 沙箱路径；不想碰命令行可直接下载 [`winglide-win32-x64.mcpb`](https://github.com/Lkkisme/winglide/releases/latest/download/winglide-win32-x64.mcpb) 双击安装。
- **Claude Code**（`~/.claude.json`）、**OpenAI Codex CLI**（`~/.codex/config.toml`）、**Cursor**（`~/.cursor/mcp.json`）、**VS Code**（`%APPDATA%\Code\User\mcp.json`）。
- **其他标准 stdio MCP 客户端（如 Cherry Studio、Trae）**：在客户端 MCP 设置中直接填写命令为 `winglide.exe`、参数为 `--stdio` 即可接入，底层模型沿用客户端自身配置（如 DeepSeek、通义千问或本地 Ollama）。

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
- **输入钩子**：在线运行 `winglide --stdio` 和 `winglide demo` 使用 `WH_KEYBOARD_LL` 和 `WH_MOUSE_LL` 处理双击 `Esc` 急停、用户输入让权和确认键，不记录或上传钩子捕获的按键。代理无法解除急停，需人工检查后重启服务。光球录音使用 `RegisterHotKey`，仅在等待判定长按或轻按时检查松键。进程内实时自动化同样需要安全钩子。`--dry-run` 不安装钩子。
- **快照**：默认在内存中将图片返回给 MCP 客户端。`save_image:true` 或 `WINGLIDE_SAVE_CAPTURES=1` 可另存到 `%TEMP%\winglide\captures`；显式 `save_image:false` 优先。
- **剪贴板隐私与零遥测**：剪贴板粘贴自动写入 Windows 隐私标记并在粘贴后恢复原有纯文本剪贴板内容，不污染 `Win+V` 历史；普通用户权限运行，零内置遥测。详见 [SECURITY.md](SECURITY.md)。

---

## 可选：本地 Ollama 与语音识别

10 个核心桌面工具无需 API Key。`winglide_fast_loop` 需要配置视觉模型，可使用本地 Ollama 或自带密钥的第三方服务。

```powershell
$env:WINGLIDE_PROVIDER = "ollama"
$env:WINGLIDE_LOCAL_ONLY = "1"
$env:OLLAMA_HOST = "http://127.0.0.1:11434"
$env:WINGLIDE_OLLAMA_MODEL = "qwen2.5vl:7b"
```

`WINGLIDE_LOCAL_ONLY=1` 禁用 CLI 执行和远程服务，将视觉请求限制为回环地址上的 Ollama 或已配置的 OpenAI 兼容服务。否则，云端转写服务可接收音频，云端视觉服务可接收桌面截图、控件图例和任务目标。本地 CLI 通过进程参数接收提示词，使用自身登录凭据，可能访问各自的云端服务。

请确保 MCP 服务继承以上变量：从当前终端重启图形客户端，或在客户端中显式配置服务环境。Windows 离线识别无需设置 `WINGLIDE_STT_URL`，也可选用回环地址上的转写服务。本地限制不约束 MCP 客户端自身的数据处理。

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
| `winglide_overlay` | 绘制弯曲教练箭头、光环、边框、批注气泡或雷达高亮（默认请求排除录屏捕获） |
| `winglide_run_script` | 运行无网络/无文件权限的 Rhai 剧本（含 4 槽 SHA-256 `LoopGuard`）与 `APP.md` 经验脚本 |
| `winglide_fast_loop` | 基于 DXGI 1:1 脏矩形裁剪与 BYOK / 本地 Ollama 的视觉闭环执行 |
| `winglide_status` | 读取当前信任模式、绑定窗口、人工让权 / 双击 `Esc` 状态与视觉通道配置 |

## 应用剧本（`APP.md`）

应用笔记保存在 `%LOCALAPPDATA%\winglide\playbooks\app\<exe>__<class>\APP.md`，可复用的 Rhai 脚本分别保存在同目录下的 `recipes/<id>.json`（写入笔记与脚本时会拒绝包含检测到的密钥或邮箱地址的内容）。内置示例参见 [`playbooks/examples/`](playbooks/examples/)（含 `Notepad`、`Calculator` 与 `Excel`）。

## 卸载

关闭正在运行的 WinGlide 会话，先预览，再移除客户端配置：

```powershell
.\winglide.exe uninstall all --dry-run
.\winglide.exe uninstall all
```

卸载仅移除 `winglide` 配置项，修改前创建 `.bak` 备份，不会删除其他 MCP 服务。如通过 Claude Desktop 的 `.mcpb` 扩展安装，请在该客户端另行移除扩展。

确认无需保留本地剧本和截图后，可手动删除 `%LOCALAPPDATA%\winglide`、`%TEMP%\winglide` 和 `winglide.exe`。

## 构建溯源与代码签名

当前 Windows 发布版本尚未进行 Authenticode 签名，因此 Windows SmartScreen 可能显示未知发布者提示。请通过 GitHub Sigstore 构建溯源证明及发布页提供的 `SHA256SUMS.txt` 校验文件。重命名前运行 `gh attestation verify winglide-win32-x64.exe --repo Lkkisme/winglide` 核验，重命名后请改用 `winglide.exe`。详见[安全与签名策略](SECURITY.md#code-signing-policy)。

## 开源协议

采用 [MIT](LICENSE-MIT) / [Apache-2.0](LICENSE-APACHE) 双协议开源。