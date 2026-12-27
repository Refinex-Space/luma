# Luma 06 · Claude Code 原生适配

同一工作台用 Claude Agent SDK 启动 Chat。用户在官方终端使用自己的登录。二者使用独立会话，继续工作时新建终端或生成可编辑交接草稿。现有会话不自动发消息、不读 TUI、不使用旧执行引擎。执行与审批受可信本机工作树、组织策略和各自账号限制。

## 能力与验收

基于 SDK 0.3.353 与候选 0.3.358 的本地类型和运行结果决定精确版本。目录是支持声明，不能证明账户有权调用。目录和状态由每个 query 实例维护，模式或凭据变化使旧回执失效。下表以运行时上报和协议测试共同约束控件。

|编号和来源|支持、权限与写入边界|时机、回执与界面|复验|
|---|---|---|---|
|AC1 官方 query 与 CLI|Chat 仅显式 firstParty API Key，按身份隔离历史。默认不加载项目配置。用户可选可信来源。独立 CLI 保留 PTY 和可信路径。|启动核对初始化和 accountInfo，重开和 Fork 校验真实目录与身份。配置来源选择仅限后续新连接。|两版隔离 HOME、诊断、换身份、项目文件和 Terminal 用例|
|AC2 输入流和交互|按会话、用户与应答 UUID、索引、调用及父调用归并。仅闭合且可信的字段可展示或批准。权限、AskUserQuestion、多选、MCP 表单和退出计划分开。|区分中间 result、失败细项、未读引导、后台任务与真实终态。撤回即失效，晚到任务归原任务。|Node 夹具和本地 Messages，恢复、分支、早到、拒绝、取消无续跑|
|AC3 目录和设置|supportedModels、supportedAgents、supportedCommands、mcpServerStatus 和 init 提供模型、禁用原因、工具和命令。仅显示已知图片能力。禁用跳过审批。|共享模型和权限控件下轮应用。setModel、setPermissionMode、applyFlagSettings 逐项校验，区分所选、下轮、已请求、未确认、确认、拒绝及改道。刷新 commands_changed 和压缩后目录。|检查出站、回执、切换、恢复、失败保稿和过期回执|
|AC4 用量|只读已上报 usage、累计、modelUsage、缓存、费用和 rate_limit_event。getContextUsage 只在边界或主动操作读取。|详情分开列示，缺失不补零。事件为观察值，不代表个人订阅余额。换号清空。|缺失、限流、费用、两轮和压缩测试|
|AC5 共享 IDE 工具|内置 MCP 实例只暴露项目概览空参数。发现无权。绑定宿主工作树、会话、代次、调用和父子来源。未核实或归属冲突时拒绝。|SDK 权限与一次性 IDE 审批分别生效。回传前重验时限、身份和撤权。终端不继承 Chat 授权。|真实 SDK 配本地服务、共享 Permit、读计数、拒绝、撤销、断线、切会话及脱敏|
|AC6 共用工作台|沿用 03–05 已验证的 GPUI 颜色、排版、详情与操作。|320、420、640、960，深浅、中英、放大和减弱。停读时不跟随。|固定 01 全场景、Claude 同源任务子集、Codex 回归、连续帧、桌面构建|

## 实现契约

- JS 驱动只返回无密钥的初始化元数据。open 包含 models、commands、capabilities、model、effort 以及 claude 对象。后者含 modes、mode、agents、skills、plugins 字符串数组或当前模式，mcp 为 name 和 status 列表，fastDisabled 为可选原因。运行时事件沿用 host.mjs，新增 type 为 catalog（与 open 相同的目录字段）、commands（commands）、configuration（state 为 confirmed、unconfirmed、rejected、adjusted，含可选 model、effort、fast、mode）、accounting（turn 和 cumulative 各含 input、output、cacheRead、cacheWrite、costUsd 可选，models 为模型名到相同指标的映射，limit 含 status、resetsAt、rateLimitType、utilization 可选）。普通 usage 使用已知上下文。输入新增 claudeMode。上下文、目录和命令事件允许空闲时到达并做会话校验。
- 主机传入 ideTool 为共享 definition，ide(request,signal) 只接受 tool、callId、arguments 和可信关联，返回 success 与 structuredContent 或 errorMessage。JS 注册 SDK MCP 服务 luma，工具名 luma_project_overview_v1，声明 ide-read。Rust 在 runtime 校验调用与会话，沿用 ide.rs 的 Permit，拒绝未确认来源。Claude 复用 session::Writer，工具保留 command、cwd、exitCode、path、parentId 等已知事实，未报告字段不推测。配置参数 trustedConfig 为 isolated 或 user。项目不自动扩权。诊断只存类型。
- 模型和模式更新失败在发送前拒绝。禁止自动重放输入、调用或审批，取消及断开撤销票据，队列有上限。重试仅限安全读。历史不重建授权，私密回显无法核实时仅放状态。SDK 缺失、版本不符或来源不符均关闭相应路径，提示修复。回退按模块整体撤回本阶段适配和版本，保留原 SDK 数据目录与现有历史，不改数据库。

## 回执与隔离细节

主机区分启动回执和消息已入队。Claude 的 prompt 在实际 push 前执行设置，push 后同步通知宿主 onSubmitted(userUuid)，在此之前失败走未发送拒绝，保留草稿。收尾阶段的后台任务带原生 turnId，宿主映射回原轮次。未知归属不传进当前轮。只在明确关联的任务上允许晚到修正。usage 只指本轮主循环。modelUsage 和 total_cost_usd 均覆盖累计快照，不重复加总。自动上下文只取 summary。

对专用配置目录按显式 API 身份隔离，在读取历史前完成，所有权不明时不跨身份迁移。SDK 工具指定 always_ask，按 SDK 给出的调用标识校验，无权或无法关联时拒绝。终端配对独立显式发起，限制在已选择的本机可信工作树，逐次授权，退出或撤销即过期。CLI 无法证明来源时不回传数据。
