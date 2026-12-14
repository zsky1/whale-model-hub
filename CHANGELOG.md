# 更新日志

本项目所有版本变更记录在此。格式遵循 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循[语义化版本](https://semver.org/lang/zh-CN/)。

发布流程见 [README.md](README.md#版本发布流程)。每个版本对应的安装包可在 [GitHub Releases](https://github.com/zsky1/whale-model-hub/releases) 下载。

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
