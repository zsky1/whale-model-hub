# 更新日志

本项目所有版本变更记录在此。格式遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

发布流程见 [README.md](README.md#版本发布流程)。每个版本对应的安装包可在 [GitHub Releases](https://github.com/zsky1/whale-model-hub/releases) 下载。

---

## [1.5.0] - 2026-12-15

并发架构升级：模型调用从「全局锁串行」改造为「短锁快照 + 锁外并行 IO」。

### 性能（Performance）

- **去除跨网络 IO 的全局账号池锁**：模型调用改为在短锁内 clone 账号快照后立即释放锁，网络请求与 SSE 流式转发全程在锁外执行。多个请求真正并行，管理接口（页面刷新 / 账号列表 / 健康检查）不再被正在进行的模型调用阻塞
- **API 密钥校验走内存缓存**：鉴权与用量累加不再每次全量读写 `api-keys.json`，改为内存读 + 用量批量落盘（16 次或 5 秒触发），消除每请求的文件 IO 热点；管理接口改动自动失效缓存，保证一致
- **多账号轮询分散**：并发请求通过无锁原子游标轮转候选账号起点，避免所有请求撞在同一账号上，实现「各用各个」
- 生图 / 生视频调用同步改为短锁取号、锁外 IO

> 基准测试（32 并发 / 单次模拟 IO 50ms）：串行 1.82s → 并行 59ms，约 **30 倍**提速，接近单次 IO 的理论下限。

### 数据与日志（Data & Logging）

- **账号数据按通道分目录**：WorkBuddy 的账号状态 / 活动记录 / 自动运营状态 / 账号凭据归入 `data/workbuddy/`，豆包通道保持 `data/doubao/`，两通道数据彻底隔离；旧版本平铺在 `data/` 根目录的数据首次启动自动迁移，升级不丢数据
- **余额 / 积分 / 更新时间真正落盘**：WorkBuddy 账号的剩余积分、到期时间、最近更新时间写入运行时状态文件，每 5 分钟的余额 / 状态定时刷新结果持久保存，服务重启后不再回到「未读取」状态；管理页账号列表新增「更新 · N 分钟前」
- **日志按日期拆分并自动清理**：日志写入 `data/logs/whale-YYYY-MM-DD.log`（本地时区），每天首次写入时清理超过 2 天的旧日志，无需手动维护
- **管理页局部刷新**：新增「↻ 刷新」按钮与「刷新于 HH:MM:SS」提示；当前页数据每 5 分钟自动局部刷新（不重载页面、不丢失未保存输入），表单 / 静态页在自动刷新时自动跳过

## [1.4.0] - 2026-12-15

豆包账号完整管理、浏览器签到、macOS 安装包。

### 新增（Features）

- **豆包账号完整管理**：备份导出 / 导入（按上游确认的用户 ID 合并，导入逐份验证身份）、账号状态自动检查（24 小时缓存）、可用积分与 7 天内到期积分展示
- **豆包浏览器签到**：一次性无界面浏览器打开官方活动页，由页面 SDK 生成签名，原生鼠标事件领取；一键签到逐账号执行并汇总，结果不明标记「待核对」且停止自动重试；自动签到北京时间 09:00 起执行
- **macOS 安装包**：`scripts/build_macos_release.sh` 一键产出 `.app` / `.dmg` / `.pkg` / `.app.zip`；Universal 二进制缺失另一架构时自动降级，不误标架构；发布默认在 macOS 运行器构建并上传三件套

### 修复（Fixed）

- 签到状态解析改为读取 `data.tasks[].daily_checkin.*`，并校验活动组；企业版额度窗口 `enterprise_window_limit_section` 不再漏读
- macOS 打包脚本不再把版本号硬编码为 1.0.0；发布工作流不再默认跳过 macOS 构建

## [1.3.0] - 2026-12-14

页面分域重构、Provider 前缀统一、豆包额度与签到。

### 新增（Features）

- **左侧菜单式控制台**：首页 / WorkBuddy（账号池、模型池）/ 豆包（账号池、模型池）/ API 密钥 / 用量信息 / 接入示例；两个 Provider 的账号与模型完全分开管理
- **Provider 前缀注册表**：`WorkBuddy/`、`doubao/`，并预留 `qwen/`、`huawei/`；网关按前缀自动分流到对应账号池，新增 Provider 只需注册一行
- **豆包签到**：签到状态只读查询、手动签到一次、每天自动签到开关；已签/无活动不发写请求，需要活动页 SDK 签名时提示到页面点一次，绝不循环重试

### 修复（Fixed）

- **扫码成功后仍显示未登录**：入池校验原本用 GET 请求 `quota/summary/`，该接口只接受 POST；改为 POST 并增加 `subscription/overview` 兜底后，扫码与粘贴 Cookie 都能正确识别登录态
- **豆包额度一直为空**：免费账号没有订阅窗口，真实额度在 `subscription/overview?aid=1044603` 的赠送额度里，现已合并展示
- **`/v1/models` 模型名错乱**：旧逻辑给所有模型套 `workbuddy/`，会把 `doubao/3` 输出成 `workbuddy/doubao/3`；现在原样输出带 Provider 前缀的完整名称
- CDP 偶发失败不再直接结束扫码会话，错误持续显示在弹窗里；扫码请求会向上游确认登录态

---

## [1.2.2] - 2026-12-14

豆包登录可用性修复：扫码判定、Cookie 解析与失败提示。

### 修复（Fixed）

- **扫码登录不再卡在「等待登录中」**：改为向上游账号接口确认昵称才算登录成功（游客访问也会下发 `sessionid`，旧逻辑要么一直等、要么把游客态当登录）；45 秒仍未被上游确认则放行并在列表里显示真实失败原因
- **扫码启动更可靠**：浏览器加 `--remote-allow-origins=*`（Chrome 111+ 会拒绝来源不明的 CDP 握手）、独立 `--new-window`，浏览器 stdout/stderr 落盘到 `data/doubao/browser.log` 便于排查
- **Cookie 不再要求四项齐全**：只认 `sessionid`（`sessionid_ss` / `sid_tt` / `uid_tt` 缺失只提示、不判死），修复「只复制 sessionid 永远提示不完整」
- **粘贴解析容错**：支持整行 `cookie:` 请求头、DevTools 表格复制出的 `name<TAB>value` 多行文本、`name=value` / `name: value`、以及只贴 `sessionid` 的值；自动剥掉首尾引号与 `Cookie:` 前缀
- **导入不再「假成功」**：入池前先向上游校验（额度或账号信息任一可读），校验失败会标记「需重新登录」并把上游原因回显到页面，而不是加进去却用不了
- 前端「手动粘贴 Cookie」补齐复制路径（Network → Request Headers → `cookie:` 整行；或 Application → Cookies → `sessionid`），粘贴时实时显示识别到的项数与是否含 `sessionid`

---

## [1.2.1] - 2026-12-14

自动更新的补强与真机验证版本。

### 新增（Features）

- **更新源可配置**：环境变量 `WHALE_UPDATE_API` 可把更新检查指向内网镜像/自建代理，默认仍是 GitHub 官方 API

### 变更（Changed）

- CI 增加 Linux 端到端验证：本地 mock 一个更高版本 → 真实下载 → 解压替换自身 → 延迟重启 → 断言新进程已拉起、旧进程已退出、文件确实被替换；同时冒烟校验 `/admin/update/*` 三个接口与页面更新控件

### 修复（Fixed）

- 安装器在自动更新（`/S` 静默安装）时会重写 `data/api-keys.json` 与 `data/account-states.json`，现已改为「文件存在则跳过」，更新不再丢密钥与账号状态
- 修复静默安装仍会弹出「程序正在运行」提示框的问题：`IfSilent` 的相对跳转偏移写错（`+3` 落在弹窗指令上），会让自动更新卡在无人可点的对话框上；改用标签跳转，静默安装不再弹窗

---

## [1.2.0] - 2026-12-14

加入应用内自动更新：不用再手动跑去下载安装包，页面右上角即可检查、下载并安装新版本。

### 新增（Features）

- **在线检查更新**：管理页右上角新增版本号与「检查更新」按钮；启动 20 秒后自动在后台检查一次，之后每 6 小时一次，发现新版本时按钮高亮并显示目标版本号
- **更新弹窗**：展示当前版本 → 最新版本、Release 更新说明与安装包文件名；已是最新版本时给出明确提示
- **应用内下载安装**：确认后自动下载对应平台产物并安装，页面显示下载进度与安装状态；安装完成后自动重启服务，页面自动恢复
  - Windows：退出后静默安装（NSIS `/S`）到当前程序所在目录，并把原启动参数原样传给新进程
  - Linux：解压 `.tar.gz` → 同目录原子替换可执行文件 → 延迟 2 秒重新拉起（避开端口与单实例锁）
  - macOS：解开 `.app.zip` → 替换 `.app` 包 → 重新打开；只有 `.dmg` 时提示手动拖拽安装
- **平台产物匹配**：按 `windows` / `macos` / `linux` 关键字自动挑选安装包，找不到时明确提示去 Release 页面手动下载

### 变更（Changed）

- 安装器 `scripts/installer.nsi`：静默安装（`/S`）时不再弹出「程序正在运行」提示，避免自动更新被阻塞
- 后台更新检查只写缓存与日志，不会自动下载或安装，是否更新始终由用户确认

---

## [1.1.0] - 2026-12-14

接入豆包通道，形成「一个入口、两套账号池」，并把豆包能力扩展到 Windows / macOS / Linux 全平台。参考 [dsh-connect-doubao-plus](https://github.com/Chsw-CC/dsh-connect-doubao-plus) 的跨平台实现。

### 新增（Features）

- **豆包通道**：豆包账号池与 WorkBuddy 账号池完全独立，登录、冷却、额度、换号互不影响；对外仍是同一套 Base URL 与同一套 API 密钥
- **豆包模型路由**：豆包模型以 `doubao/<key>` 出现在 `/v1/models`（如 `doubao/5`），按前缀自动选择账号池，不会跨池换号；输出统一转成标准 OpenAI SSE，Chat / Anthropic / Responses 三种协议均可直接调用
- **豆包扫码登录**：独立 `browser-profile` 拉起 Chromium 内核浏览器，通过 CDP `Storage.getCookies` 一次取回全部 Cookie；也支持手动粘贴 Cookie（适合无桌面服务器）
- **豆包额度看板**：解析套餐积分、赠送额度、重置时间等额度窗口，管理页展示并可手动刷新
- **豆包模型目录**：静态目录 + 远程 `brief_list` 发现，结果缓存到 `data/doubao/catalog.json`
- **双池管理页**：账号池改为 WorkBuddy / 豆包两个子页签，总览增加豆包通道卡片

### 跨平台（Cross-platform）

- **凭据密封全平台可用**：Windows 继续使用 DPAPI（当前用户作用域）；macOS / Linux 改用 AES-256-GCM，密钥落 `data/doubao/credentials.key` 并强制 `0600`，与密文分离存放
- **浏览器探测覆盖三平台**：macOS 查 `/Applications` 与 `~/Applications` 下的 Chrome / Edge / Chromium / Brave；Linux 查 `PATH`、`/opt`、`/snap/bin` 与 Flatpak 导出目录；任意平台可用 `WHALE_DOUBAO_CHROME` 指定可执行文件
- **Linux 容器适配**：自动追加 `--disable-dev-shm-usage`，以 root 运行时追加 `--no-sandbox`
- **CI 覆盖三平台**：编译验证从仅 Windows 扩展为 Windows / Ubuntu / macOS 矩阵，避免平台专属分支漏编

### 修复（Fixes）

- 修复豆包私有流帧切分在 `\r\n\r\n` 与 `\n\n` 混用时取错边界的问题
- 修复 CDP 连接传参类型导致的编译失败
- 修复 `json!` 深层嵌套触发递归上限的问题

---

## [1.0.0] - 2026-12-14

首个正式版本。从零构建的独立通用大模型 API 中转网关，单可执行文件、免安装、数据本地保存。

### 新增（Features）

- **多协议统一网关**：OpenAI Chat `/v1/chat/completions`、Anthropic `/v1/messages`、Responses `/v1/responses` 三协议全适配，兼容任意标准客户端（WorkBuddy / Qoder / Trae / DSH / Cursor 等）
- **多账号池与自动换号**：自持账号扫码登录 / 文件导入，按 RPM 与 Token 配额调度，遇到限流自动切换可用账号
- **真实数据**：账户余额、模型列表、调用用量均来自上游实时数据，无写死内容；用量支持按密钥 / 模型聚合与逐条明细（时间倒序、每页 50 条）
- **API 密钥管理**：密钥增删改、改名称 / RPM 上限 / Token 配额 / 过期时间 / 启用状态；受保护密钥不可删除；仅存指纹不存明文
- **管理页**：总览、账号池、模型池、API 密钥、用量信息、设置与限流、诊断、接入示例八大页签
- **每日自动化**：定时刷新余额与探测账号状态；图片识别、深度思考模型输出自动适配
- **Windows 安装包**：NSIS 安装器，装到 `%LOCALAPPDATA%\WhaleModelHub`，带桌面 / 开始菜单快捷方式，卸载保留数据
- **macOS 构建**：Universal `.app` / `.dmg` 自动构建工作流（Apple Silicon + Intel 通吃）

### 修复（Fixes）

- 修复 Responses 协议 `completed` 事件 output 不完整导致 WorkBuddy 自定义模型 `.map` 报错
- 修复 Responses-on-Chat 首字节慢 3–4 秒（改为增量流式转换）
- 修复账号限流状态误判与手动 / 定时刷新失效
- 修复 WorkBuddy 图片上传无法识别（`input_image` / `image_url` 归一层适配）
- 修复密钥用量明细弹窗右侧空白列、Token 列缺少含义说明
- 修复账号导入兼容性（裸数组 / BOM / 去重 / 保留 accountId 状态）与扫码新账号不自动入池
- 修复第三方客户端 system 提示词触发上游 `11128 unapproved channel`：改为通用同义词扰动打散渠道指纹，一次修复对所有客户端生效
- 修复深度思考模型（如 `hy4flash-free`）非流式输出为空：从 `reasoning_content` 回退提取
- 修复换电脑 / 换启动方式后数据丢失：数据目录锚定到 exe 同级 `data/`，不再依赖当前工作目录

[1.0.0]: https://github.com/zsky1/whale-model-hub/releases/tag/v1.0.0
