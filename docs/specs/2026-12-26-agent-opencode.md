# Luma 07 · OpenCode 2 原生适配

目标是让用户在同一个 GPUI 工作台按 OpenCode 原生语义选择 Agent、模型、变体、速度和权限。Chat 由 OpenCode 自行执行，Terminal 直接启动已验证的 CLI。旧历史、Shell、ACP 和独立 AI 的归属不变。只建立新终端或交接草稿，不解析 TUI，不承诺跨界面无损恢复。

## 能力矩阵与验收

两种本机服务 2.4.4、2.6.7 分别验证同版本官方客户端。契约声明不代表当前账号获权。连接、项目、目录、会话或身份发生变化时必须重新证明归属。除已登记的临时工具外，服务与外部配置只读，写操作只在当前会话与明确授权范围内执行。

|编号与来源|能力、权限和作用时间|请求回执与落点|复验|
|---|---|---|---|
|AC1 受管服务与 CLI|精确配对，检查 api/info、回环、URL、隔离实例和回收，仅关闭本进程创建的服务。终端保留 PTY 和参数|服务不支持时说明升级、ACP 或 Terminal，原会话不误发|隔离 HOME、双二进制与同版 client、失败启动及关闭|
|AC2 agent、model、plugin、command、skill 与 mcp.list|启用且能聊天的 provider 模型、模态、限制、可选 Agent、原 variant 和默认值。仅匹配同 provider 的 base/id/faster，未知档位保留|switchAgent、switchModel 和 session.get 回读。共享控件明确所选、下轮、请求、未确认、拒绝、确认及改道。运行中不改当前选择。权限与 form 独立|检查实际出站参数、重开、拒绝复原、空目录及同名冲突|
|AC3 session、message、execution 与 inbox|按真实目录、项目、会话、父子关系、步骤、调用和收件 ID 分流，历史分页、Fork、取消、压缩、命令、技能与变更可核验|先订阅，分开提交、HTTP 入列、送达和执行结束。引导需对应送达。缺口或重连先暂停权限，再重读状态、历史、日志、inbox、表单与许可。不能确认时不重发，保留不确定结果|夹具注入缺口、重复、乱序、断开、跨目录、同项目双会话。真实本地服务复测|
|AC4 usage 与 limits|step 的输入、输出、公开计量、缓存、费用与上下文分列。限额只对支持此契约的 Go 或 Console 身份和工作区，第三方与 null 不填零|在初始化、实际轮次边界或主动刷新时读取，过期结果作废。用量详情显示来源、百分比、重置时间及预算|限额有值、空、无权、过期和第三方 provider|
|AC5 MCP 与 IDE|仅在自有服务、独立连接和当前可信根生效。工具空参，原生权限和 IDE 一次性许可分开。只允许返回版本与索引数。新子会话、Fork、CLI 不继承|仅允许唯一能证明 session 和当前工具来源的调用。撤销、断线和换号作废。终端显式新配对，不能证明身份的路径关闭。日志白名单|注册、发现、调用、拒绝、撤回、重开及隔离；真实服务与 GPUI 证据分列|
|AC6 GPUI 回归|共享已有时间线、权限卡、详情、主题和输入框；不使用另一套品牌控件|320 放大减弱、420 深色、640 英文、960 亮色。键盘选择、停读、回底、两条文件定位、命令审批和撤权|阶段 01 固定 12 场、Claude 与 Codex 对照、带时间戳原图、桌面构建|

## 接口与验证

- JS 在 open 结果沿用 models、model、commands、capabilities，新增 openCode 对象。模型条目保留 id 为 providerID/id，另传 providerID、modelID、variants（字符串列表）、defaultVariant、speed（base、id、faster）、contextWindow 和 image。efforts 默认为空。openCode 包含 agent、agents（id/name 对象）、variant、plugins（名称数组）、mcp（name/status 对象数组）、limits（null 或无敏感值的 Go 和 budgets）。模型、Agent 和 variant 分别是实际出站的 model、agent、variant。速度切换实际选中对应模型。权限由 OpenCode 原生规则与每次许可驱动，禁止仿造全局放权。
- 主机使用 deferStart 与 onSubmitted(id) 标记实际提交。事件 type 为 configuration（state、model、agent、variant）、catalog（与 open 同形）、accounting（input、output、reasoning、cacheRead、cacheWrite、costUsd 及可选 limits）、delivery（state 为 submitted、queued、delivered、reconciling、unconfirmed）及共用媒体、工具、快照事件。所有事件携带本机 turnId。传输以用户输入 ID 做单独的宿主映射。关闭或预检失败保留未提交草稿。视图从会话事实读取本轮状态。
- 自有服务在会话确认后调用 options.connectIde({server,session})，不支持时返回 undefined。成功后返回 {name,begin,observe,suspend,end,close}，name 为服务端展示给模型的唯一完整工具名。仅真实事件流调用 begin({id,signal})、observe(event)、suspend()、end() 和 close()。每次明确重连前撤销，重建会话归属前不开放。Rust 收 ide/read 请求后用共享 Authority、Permit 和项目索引验证。未能核实身份或发生并发歧义直接拒绝。
- 针对服务缺失、版本漂移、过期身份、忙碌、断线、损坏帧、满队列、卡住工具与关闭确认失败，停止授权、控制超时或有限重读。禁止自动重试写入、提交和工具。回退本阶段驱动、共享适配及其控件与测试，不改历史数据库和已有工作树。正式验证运行 Node 夹具和隔离服务、cargo test --locked -p agent_servers --features e2e --lib、agent_ui、桌面与 Metal 程序。

## 评审补充

两个 service 的 durable.aggregateID 是 sessionID。每会话独立保存连续水位。订阅缓冲后以 session.log 的 after 和 log.synced 确认补齐边界，不能从 HTTP 回执或空闲推断成功。断流期间只撤本地待办和 IDE 票，不自动调用会写入的 form.cancel。恢复后对权限、表单重新取详情。拒绝来源不明的重放审批。agent、model 更新返回 void，按真实 session.get 对账，部分成功需保稿。模型引用为 providerID 和目录 id，modelID 另保留用于显示。无 variant 覆盖与字面值 default 分开，补 input/output 字符串数组。按客户端公开返回的 usage.limits.data 处理滚动、周、月和预算。通过 MCP _meta 中服务端的 ai.opencode/sessionID 验证宿主归属，模型传入的参数无身份效力。
