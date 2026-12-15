<div align="center">

# Whale Model Hub

**一个用 Rust 打造的本地优先、开箱即用的通用大模型 API 网关**

[![Release](https://img.shields.io/github/v/release/zsky1/whale-model-hub?color=blue&label=version)](https://github.com/zsky1/whale-model-hub/releases/latest)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/zsky1/whale-model-hub/releases)
[![Protocols](https://img.shields.io/badge/protocol-OpenAI%20%7C%20Anthropic-orange.svg)](#主要特性)
[![Language](https://img.shields.io/badge/built%20with-Rust-dea584.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-personal-green.svg)](#许可)

</div>

---

Whale Model Hub 是一个**独立的、通用的大模型 API 中转网关**。它把你手上已有的多个大模型账号（WorkBuddy、豆包等）统一管理起来，对外暴露成一套标准 API，让几乎任何 AI 客户端都能直接调用。

- **单文件、零依赖**：一个可执行文件，免安装、开箱即用，无需 Python / Node / Docker 环境
- **三平台一致体验**：Windows / macOS 有托盘（菜单栏）常驻，Linux 后台运行
- **三协议统一**：兼容 OpenAI Chat、Anthropic Messages、OpenAI Responses 三大主流协议
- **数据真实可溯**：余额、用量、模型列表均来自上游实时查询，不写死、不伪造

> 如果你的多个 AI 账号散落各处、客户端各接一套、额度用完还要手动换号——这个网关把这一切收拢成**一个地址、一把密钥**。

---

## 目录

- [下载安装](#下载安装)
- [它是干什么的](#它是干什么的)
- [快速上手](#快速上手)
- [豆包通道（双账号池）](#豆包通道双账号池)
- [管理页功能](#管理页功能)
- [自动更新](#自动更新)
- [数据存储](#数据存储)
- [构建](#构建)
- [版本发布流程](#版本发布流程)
- [安全提示](#安全提示)
- [支持项目](#支持项目)
- [许可](#许可)

---

## 下载安装

### 下载最新版（推荐）

| 平台 | 一键下载 | 说明 |
|---|---|---|
| **Windows** | [下载安装器 .exe](https://github.com/zsky1/whale-model-hub/releases/latest/download/whale-model-hub-setup-1.5.0.exe) | 双击安装到 `%LOCALAPPDATA%\WhaleModelHub`，免管理员权限，带桌面/开始菜单快捷方式 |
| **Linux** | [下载 .tar.gz](https://github.com/zsky1/whale-model-hub/releases/latest/download/whale-model-hub-1.5.0-linux-x86_64.tar.gz) | 解压即用，后台服务运行（无托盘） |
| **macOS** | [下载 .dmg](https://github.com/zsky1/whale-model-hub/releases/latest/download/WhaleModelHub-1.5.0-macos-universal.dmg) · [下载 .pkg](https://github.com/zsky1/whale-model-hub/releases/latest/download/WhaleModelHub-1.5.0-macos-universal.pkg) | Apple Silicon / Intel 通用包；`.dmg` 拖入 Applications，`.pkg` 双击安装 |

> 上表链接固定指向 **v1.5.0** 的文件名。有新版本时文件名中的版本号会变化，请以 [最新版本页面](https://github.com/zsky1/whale-model-hub/releases/latest) 里的实际附件名为准。
> 每个 Release 同时提供 `.dmg`（拖拽安装）、`.pkg`（安装器）和 `.app.zip`（应用内自动更新）；manifest 中 macOS 更新源指向 `.app.zip`。

**装好之后不用再来这里下载**：管理页右上角有「检查更新」，发现新版本可直接在应用内下载安装并自动重启（见[自动更新](#自动更新)）。

### 所有版本 / 历史版本

- **最新版本页面**：https://github.com/zsky1/whale-model-hub/releases/latest
- **全部版本列表**：https://github.com/zsky1/whale-model-hub/releases
- **v1.5.0 版本页**（高并发短锁改造 + 数据分目录 + 定时落盘 + 页面局部刷新）：https://github.com/zsky1/whale-model-hub/releases/tag/v1.5.0
- **v1.4.0 版本页**（豆包账号管理 + 浏览器签到 + macOS 安装包）：https://github.com/zsky1/whale-model-hub/releases/tag/v1.4.0
- **v1.3.0 版本页**（分域菜单 + Provider 前缀 + 豆包额度/签到）：https://github.com/zsky1/whale-model-hub/releases/tag/v1.3.0
- **v1.2.1 版本页**（更新源可配置 + 实机验证）：https://github.com/zsky1/whale-model-hub/releases/tag/v1.2.1
- **v1.2.0 版本页**（应用内自动更新）：https://github.com/zsky1/whale-model-hub/releases/tag/v1.2.0
- **v1.1.0 版本页**（豆包通道 + 三平台）：https://github.com/zsky1/whale-model-hub/releases/tag/v1.1.0
- **v1.0.0 版本页**（首个版本）：https://github.com/zsky1/whale-model-hub/releases/tag/v1.0.0

每个版本页都包含：安装包附件 + 该版本的完整更新说明（来自 `CHANGELOG.md`）。

### 免安装便携版

如果不想装到系统里，也可直接下载单个可执行文件，和 `data/` 放同一目录即可运行：

- 从对应版本的 [Release 页面](https://github.com/zsky1/whale-model-hub/releases/latest) 下载（若该版本附带了裸 exe），或按下方[构建](#构建)章节自行编译（产物为单个 exe，约 2.7 MB）。

启动后浏览器打开管理页 `http://127.0.0.1:18901/`，对外开放 API 地址为 `http://127.0.0.1:18900/v1`。详细配置见[快速上手](#快速上手)。

---

## 它是干什么的

很多 AI 客户端（Claude Code、Cursor、Cline、各种 Agent 工具）都支持自定义 API，但每家账号的获取方式、鉴权头、协议细节都不一样，直接接往往对不上。

Whale Model Hub 把这些差异全部收拢：

```
你的 AI 客户端  ──标准协议──▶  Whale Model Hub  ──自动适配/换号──▶  上游大模型账号池
 (WorkBuddy /                    (本地 18900 端口)                    (多个账号，自动轮换)
  Qoder / Trae /                                                     
  DSH / 任意 OpenAI                                                  
  / Anthropic 客户端)                                                
```

你只需要在客户端里填一个 Base URL 和密钥，剩下的账号管理、负载均衡、限流切换、协议转换都由网关完成。

### 主要特性

| 特性 | 说明 |
|---|---|
| **三协议统一** | 同一套服务同时提供 OpenAI Chat Completions、Anthropic Messages、OpenAI Responses 端点；图片、工具调用、流式输出全部支持 |
| **高并发架构** | 模型调用采用「短锁快照 + 锁外并行 IO」：请求之间真正并行，页面刷新与管理接口不被长请求阻塞；API 密钥鉴权走内存缓存，多账号轮询分散负载（v1.5.0 起） |
| **多账号池** | 集中管理多个上游账号，自动检测余额与限流状态，失败自动换号重试；支持手动把账号加入/移出池 |
| **双通道（WorkBuddy + 豆包）** | 两套账号池完全独立、互不影响，对外仍是同一个 Base URL 和同一套密钥；豆包模型带 `doubao/` 前缀路由 |
| **跨平台凭据保护** | 豆包会话只密封在本机：Windows 用 DPAPI，macOS / Linux 用 AES-256-GCM + 0600 密钥文件，换机器解不开 |
| **真实数据** | 余额、调用量、Token 消耗、模型列表均为上游实时数据；按密钥、按模型、逐条明细统计，时间倒序、分页展示 |
| **扫码 / 导入** | 管理页扫码登录自动入池；支持一键导入 WorkBuddy 导出的账号 JSON（自动去重、兼容多种格式） |
| **每日自动化** | 内置签到、领福利、点亮、兑换等自动化任务，可定时执行 |
| **渠道兼容** | 自动适配并脱敏各类第三方客户端的 system 提示词，绕过上游渠道校验（`11128` 等），WorkBuddy / Qoder / Trae / DSH 等均可使用 |
| **深度思考模型** | 正确处理 `reasoning_content`，推理模型的输出不会丢失 |
| **单实例锁** | 通过独立锁端口防止重复启动，占用时自动顺延端口 |
| **应用内自动更新** | 后台定时检查 GitHub Release，页面右上角可手动检查；确认后自动下载安装并重启，无需再跑去下载安装包 |
| **跨平台** | Windows 单 exe + 安装器、Linux 单二进制、macOS 托盘支持；macOS 安装包需在 Mac 上打包（构建脚本已就绪） |

---

## 快速上手

### 1. 启动

直接双击 `whale-model-hub.exe`（Windows），或命令行运行：

```bash
./whale-model-hub.exe
```

启动后浏览器会自动打开管理页。默认：

- **管理页**：<http://127.0.0.1:18901/>
- **对外 API**：<http://127.0.0.1:18900/v1>

命令行选项：

```
  --host <地址>       监听地址，默认 127.0.0.1
  --port <端口>       对外 API 端口，默认 18900（被占用会自动顺延）
  --admin-port <端口> 管理页端口，默认 18901
  --data-dir <目录>   数据目录（也可用环境变量 WHALE_DATA_DIR）
  --allow-lan         等价于 --host 0.0.0.0（请同时设置管理令牌）
  --no-browser        不自动打开浏览器
  --open-browser      启动后打开浏览器（Linux 默认不开）
  --help              显示帮助
```

环境变量：

- `WHALE_DATA_DIR`：数据目录
- `WHALE_ADMIN_TOKEN`：管理接口令牌（公网 / 局域网部署强烈建议设置）

### 2. 配置账号

在管理页「账号池」里扫码登录，或导入已有的账号 JSON 文件。系统会自动检测账号状态与余额。

「账号池」下有两个互相独立的子池：

- **WorkBuddy**：扫码 / 导入 WorkBuddy 导出的账号 JSON。
- **豆包**：扫码登录（起一个独立 Chromium 窗口，扫码后自动抓取 Cookie），或手动粘贴 Cookie。见[豆包通道](#豆包通道双账号池)。

### 3. 创建 API 密钥

在「API 密钥」页创建一个密钥，复制出来给客户端用。

### 4. 配置你的客户端

在任意客户端里把 Base URL 设为 `http://127.0.0.1:18900/v1`，密钥填上一步创建的值。三种协议端点：

| 协议 | 端点 | 鉴权头 |
|---|---|---|
| OpenAI Chat | `POST /v1/chat/completions` | `Authorization: Bearer <密钥>` |
| Anthropic Messages | `POST /v1/messages` | `x-api-key: <密钥>` |
| OpenAI Responses | `POST /v1/responses` | `Authorization: Bearer <密钥>` |
| 模型列表 | `GET /v1/models` | `Bearer` / `x-api-key` |

模型名带不带 `workbuddy/` 前缀都可以，网关会自动处理。管理页「接入示例」标签里有针对各客户端的完整配置样例。

---

## 豆包通道（双账号池）

参考 [dsh-connect-doubao-plus](https://github.com/Chsw-CC/dsh-connect-doubao-plus) 的实现思路，把豆包账号也接进同一个网关。核心原则是**对外一个入口，对内两套池**：

```
                 ┌─ 模型名不带 doubao/ ─▶ WorkBuddy 账号池 ─▶ upstream /v2/chat/completions（标准 SSE）
客户端 ─▶ 18900 ─┤
                 └─ 模型名带 doubao/  ─▶ 豆包账号池      ─▶ /chat/completion（三行块私有流）
```

- 两个池的登录、冷却、额度、换号**互不影响**；豆包请求永远不会去动 WorkBuddy 的账号。
- 豆包模型在 `/v1/models` 里以 `doubao/<key>` 出现（如 `doubao/5`），不会和现有模型撞名。
- 对外输出统一转换成标准 OpenAI SSE，所以 Chat / Anthropic / Responses 三种协议都能直接用。

### 登录方式

1. **扫码登录**（推荐）：管理页点「扫码登录」，程序用独立的 `browser-profile` 拉起 Chrome / Edge / Chromium 打开豆包，扫码或手机号验证完成后，通过 CDP 一次取回全部 Cookie 并密封落盘。
2. **手动粘贴 Cookie**：从浏览器开发者工具复制 `Cookie` 头粘进来，适合服务器或没有图形界面的环境。

浏览器探测覆盖：

| 平台 | 查找范围 |
|---|---|
| Windows | `%LOCALAPPDATA%` / `Program Files` 下的 Chrome、Edge，以及 `PATH` |
| macOS | `/Applications`、`~/Applications` 下的 Chrome / Edge / Chromium / Brave `.app` |
| Linux | `PATH`（`google-chrome`、`chromium`、`microsoft-edge`…）、`/opt`、`/snap/bin`、Flatpak 导出目录 |

任意平台都可以用环境变量 `WHALE_DOUBAO_CHROME=/path/to/chrome` 直接指定浏览器可执行文件。

### 凭据保护

| 平台 | 方式 | 密钥位置 |
|---|---|---|
| Windows | DPAPI（当前用户作用域） | 由系统托管 |
| macOS / Linux | AES-256-GCM | `data/doubao/credentials.key`（`0600`） |

会话密文在 `data/doubao/sessions/*.bin`，密钥与密文分离存放，拷到别的机器或别的账户都解不开 —— 换机后重新扫码即可。

### 能力边界

- 豆包没有公开 API，本通道逆向其客户端协议；上游改动可能让它失效，需要在管理页重新登录或等待适配。
- 首版只接**普通对话模型**：不实现「工作任务」模式的本地工具回传，也不做 Seedream 生图。
- 触发风控（`710022004`）需要人工在登录窗口完成滑块，账号会进入冷却，不会自动绕过。
- Linux 服务器没有桌面环境时无法弹浏览器，请用「手动粘贴 Cookie」。

---

## 管理页功能

管理页（`18901`）分为以下面板：

| 面板 | 功能 |
|---|---|
| **总览** | 服务状态、账号与调用概况、快速上手指引 |
| **账号池** | 分 WorkBuddy / 豆包两个独立子池：扫码登录、导入/导出、余额刷新、状态检测、手动加入/移出池、删除账号 |
| **模型池** | 查看/刷新可用模型，配置模型选项 |
| **API 密钥** | 创建、编辑、删除密钥；受保护密钥标识 |
| **用量信息** | 调用总量、Token 统计、成功率；逐条明细（时间、账号、Token 量），时间倒序、每页 50 条；按密钥筛选 |
| **设置与限流** | 功能开关、限流与冷却策略、局域网访问设置 |
| **诊断** | 一键体检、清空用量/活动记录等运维操作 |
| **接入示例** | 各客户端配置样例 |
| **右上角更新** | 显示当前版本、检查更新、应用内下载安装并自动重启 |

---

## 自动更新

装好一次之后，后续版本不需要再手动下载安装包：

- **自动检查**：服务启动 20 秒后在后台查一次 GitHub Release，之后每 6 小时一次；只写缓存与日志，不会自动安装。
- **手动检查**：管理页右上角「检查更新」按钮；发现新版本时按钮高亮并显示目标版本号。
- **更新流程**：弹窗展示 `当前版本 → 最新版本` 与更新说明 → 确认后自动下载（显示进度）→ 安装 → 自动重启 → 页面自动恢复。
- **已是最新**：直接提示「当前已是最新版本」，不会有任何下载动作。

各平台安装方式：

| 平台 | 更新方式 |
|---|---|
| **Windows** | 下载安装器后退出当前进程，静默安装（NSIS `/S`）到程序原目录，再按原启动参数重新拉起；账号与用量数据都在 `data/`，不受影响 |
| **Linux** | 下载 `.tar.gz` → 解压 → 同目录原子替换可执行文件 → 延迟 2 秒重新启动；安装目录只读时会提示需要更高权限 |
| **macOS** | 解开 `.app.zip` 后替换整个 `.app` 包并重新打开；若该版本只提供 `.dmg`，会打开镜像提示手动拖拽覆盖 |

> 更新检查走 GitHub 公共 API，网络不通时只会在页面提示失败，不影响网关正常转发。
> 内网或镜像环境可用环境变量 `WHALE_UPDATE_API` 指向自建代理（默认 `https://api.github.com`）。
> macOS 包已纳入发布工作流（在 macOS 运行器上构建），Release 会同时上传 `.dmg`、`.pkg` 和 `.app.zip`，自动更新取 `.app.zip`。

---

## 数据存储

所有数据都放在**数据目录**，默认就是 **exe 同级的 `data/`**，可用 `WHALE_DATA_DIR` 覆盖：

```
whale-model-hub.exe
data/
├── settings.json           设置
├── api-keys.json           API 密钥（含指纹，不存明文）
├── usage.jsonl             逐条调用记录
├── workbuddy/              WorkBuddy 通道数据（与 doubao 完全独立）
│   ├── account-states.json   账号状态 / 限流冷却 / 余额 / 积分 / 最近更新时间
│   ├── activity.jsonl        活动记录
│   ├── auto-ops.json         自动任务运行状态
│   └── credentials/          自持账号凭据（按区域分子目录）
├── doubao/                 豆包通道数据
│   ├── accounts.json       豆包账号 / 积分 / 额度 / 最近检查时间
│   ├── states.json         豆包冷却 / 额度状态
│   ├── catalog.json        豆包模型目录缓存
│   ├── credentials.key     macOS / Linux 的 AES 密钥（0600）
│   └── sessions/           豆包会话密文
└── logs/                   运行日志（按日期拆分，自动保留最近 2 天）
    ├── whale-2026-12-15.log
    └── whale-2026-12-14.log
```

数据不上传，全部本地保存。两个通道的账号数据分别放在 `workbuddy/` 与 `doubao/`，互不干扰；余额 / 积分 / 更新时间由每 5 分钟的后台任务刷新并落盘，服务重启后依然保留。旧版本平铺在 `data/` 根目录的数据会在首次启动时自动迁移到对应子目录。

> **数据持久化说明**：数据目录以 **exe 所在目录为锚点**，与启动时的当前工作目录无关。
> 无论双击 exe、用快捷方式、还是从别的目录拉起，读写的都是同一个 `data/`。
> 换电脑时把 `whale-model-hub.exe` 和它旁边的 `data/` 文件夹一起复制过去，账号、密钥、用量全部保留。
> 可在管理页「诊断」面板查看当前的 `dataDir` 路径确认。

---

## 构建

### Windows

需要 Rust 工具链（GNU 或 MSVC）与 `windres`（用于打包管理员权限 manifest）：

```bash
cargo build --release
```

产物为单个 `whale-model-hub.exe`（便携版，把它和 `data/` 放一起即可用）。

**安装包（`.exe` 安装器）**：由统一发布工作流自动构建并上传到 GitHub Release（见下方「版本发布流程」）。安装器会把程序和空的 `data/` 模板装到 `%LOCALAPPDATA%\WhaleModelHub`，创建桌面/开始菜单快捷方式，免管理员权限。本地生成安装包需安装 NSIS，然后运行：

```bash
python scripts/png_to_ico.py scripts/logo.png scripts/logo.ico 256
copy target\release\whale-model-hub.exe scripts\
makensis /DAPP_VERSION=<版本号> scripts\installer.nsi
```

版本号从 `Cargo.toml` 读取，构建脚本会自动传给安装器（本地不传则用脚本内默认值）。生成的安装包在项目根目录。卸载时默认保留 `data/`（账号数据不会误删）。

### macOS / Linux

核心代码为纯 Rust，按平台条件编译托盘依赖：

```bash
cargo build --release
```

- **macOS**：在 Mac 本机一键构建 Universal `.app` / `.dmg` / `.pkg` / `.app.zip`：

```bash
bash scripts/build_macos_release.sh
```

  产物在 `out/mac/`，版本号取自 `Cargo.toml`。没有安装 x86_64 目标时自动降级为本机架构单包，
  不会把 arm64 包误标成 Universal。发布工作流同样在 macOS 运行器上构建这三件套，无需手工改文件名。
  若要正式分发（去掉 Gatekeeper 提示），设置 `MACOS_SIGN_IDENTITY` / `MACOS_INSTALLER_IDENTITY`
  为 Apple Developer ID 证书名并重新运行脚本；未签名时首次打开需右键「打开」一次。
  `.app` 的数据目录在 `~/Library/Application Support/WhaleModelHub/data`（包内可能只读），
  也可用 `WHALE_DATA_DIR` 指定。
- **Linux**：无托盘，作为后台服务运行；Release 里提供 `whale-model-hub-<版本>-linux-x86_64.tar.gz`，
  解压后 `./start.sh` 前台运行，或用 systemd / `nohup` 常驻：

```bash
tar -xzf whale-model-hub-1.5.0-linux-x86_64.tar.gz
cd whale-model-hub-1.5.0-linux-x86_64
./start.sh            # 前台；默认管理页 http://127.0.0.1:18901/
```

> 豆包扫码登录需要 Chromium 内核浏览器；纯服务器没有桌面时请用「手动粘贴 Cookie」。

### 项目结构

```
src/
├── main.rs          入口、命令行参数、单实例锁、托盘启动
├── config.rs        配置读写
├── store.rs         数据持久化（密钥、账号状态、用量）
├── accounts.rs      账号池管理、状态分类、换号逻辑
├── upstream.rs      上游请求、重试与故障转移
├── protocols.rs     三协议适配、消息清洗、图片处理、渠道指纹脱敏
├── gateway.rs       HTTP 服务与全部 API 端点
├── tray.rs          托盘（macOS/Linux）
├── tray_win.rs      托盘（Windows）
├── webui.html       管理页（单文件前端）
└── logo_data.rs     内嵌图标资源
```

---

## 版本发布流程

项目采用语义化版本（`x.y.z`）与 Git tag 做版本管理，每个版本都会生成一个 GitHub Release，附带**安装包**和**变更说明**。

### 版本号的唯一来源

版本号只在 **`Cargo.toml` 的 `[package].version`** 维护一处，程序内显示的版本（`env!("CARGO_PKG_VERSION")`）、安装包文件名、Release 标题都从这里派生。`scripts/version.py` 提供辅助命令：

```bash
python scripts/version.py get           # 查看当前版本，如 1.0.0
python scripts/version.py tag           # 输出 tag 名，如 v1.0.0
python scripts/version.py notes 1.0.0   # 输出该版本在 CHANGELOG 中的说明
```

### 每次发版的步骤

1. **改版本**：修改 `Cargo.toml` 的 `version`（如 `1.0.0` → `1.1.0`）。
2. **写变更**：在 `CHANGELOG.md` 顶部按格式补充该版本的「新增 / 修复 / 变更」内容。
3. **提交**：`git add . && git commit -m "chore: release v1.1.0"`。
4. **打 tag 并推送**：

   ```bash
   git tag v1.1.0
   git push origin main
   git push origin v1.1.0
   ```

5. **自动发布**：推送 tag 会触发 `.github/workflows/release.yml`，它会：
   - 校验 tag 版本与 `Cargo.toml` **完全一致**（不一致直接失败，防止版本错乱）；
   - 并行构建 Windows 安装包（NSIS）与 macOS Universal 包（`.dmg` + `.pkg` + `.app.zip`）；
   - 在 [GitHub Releases](https://github.com/zsky1/whale-model-hub/releases) 创建对应版本的 Release，正文自动取自 `CHANGELOG.md`，并上传所有安装包。

也可以不带 tag 直接在 **Actions** 页面手动触发 `Release` 工作流（可指定版本号），适合临时构建测试。

### 下载历史版本

所有版本的安装包与更新说明都在 [Releases 页面](https://github.com/zsky1/whale-model-hub/releases)。每个 Release 包含：

- `whale-model-hub-setup-<版本>.exe` — Windows 安装器
- `WhaleModelHub-<版本>-macos-universal.dmg` — macOS 拖拽安装
- `WhaleModelHub-<版本>-macos-universal.pkg` — macOS 双击安装器
- `WhaleModelHub-<版本>-macos-universal.app.zip` — macOS 应用包（自动更新用）
- 该版本的完整变更说明（来自 CHANGELOG）

> 数据目录已锚定 exe 同级 `data/`，升级安装不会丢失账号数据。

---

## 安全提示

- 默认只监听 `127.0.0.1`，管理页无外网暴露风险。
- 如需局域网/公网访问（`--allow-lan`），**务必设置 `WHALE_ADMIN_TOKEN`**，否则管理页与密钥将无保护地暴露。
- API 密钥以指纹形式保存，明文只在创建时显示一次，请妥善保管。

---

## 许可

自用项目，供个人合法合规使用。请遵守上游服务条款。
