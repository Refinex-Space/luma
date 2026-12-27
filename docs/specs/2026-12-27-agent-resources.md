# Luma 10 · 数据库、SSH 与内置浏览器

在可信本地项目内，用户选中一个聊天会话，再从各自的 IDE 面板共享已连接的数据源、主机或标签。新建、Fork、改账号、重连、恢复或交接不继承授权。断开共享不会关闭 IDE 原有连接。普通消息附件、外部 Browser MCP 和 Terminal 继续独立授权。保留旧记录读取，旧 Agent 执行循环不参与新调用。

## 验收

|编号|用户操作与判据|
|---|---|
|AC1|Codex App Server、Claude Agent SDK、OpenCode 2、兼容 ACP 均能自动发现资源工具。未分享时不能读取，在原会话选择资源、操作、拒绝、撤权。每条路径都以隔离进程和模拟模型要求同样的三组契约，单列真实业务与协议夹具。|
|AC2|数据库按源授予元数据或数据，列出、查看结构、浏览、受限查询、翻页、控制台草稿和变更审批。元数据不能读行，SQL 内容、目标或底层连接变动不可沿用批准。临时 SQLite 实测，其他已有引擎保留各自限制。手工附加仍需预览并绑定原草稿。|
|AC3|SSH 在既有连接上分享，目录、脱敏尾部日志、精确命令和上传清单可检查。用临时服务或受控端点覆盖拒绝、成功、超时或中断、换目标和重连。禁止分享密钥及通过会话恢复授权。|
|AC4|内置浏览器可显式共享单个回环页面或批准后新建隔离预览，检查快照、元素、批注、截图、诊断和交互。跨源即撤回，旧代次无效。用本地页面完成选区、诊断、修复及复验，保留独立 MCP。|
|AC5|按会话展示可用入口、受限状态、资源、时限、最近操作和撤销。禁用、撤信、并发两会话、断流和过期结果默认拒绝。所有敏感操作受原生模式、工具策略与宿主审批共同约束。|
|AC6|核对正式安装路径和缺能力降级，回归 09 实际 Java/TSX、01 固定与 03–05 相邻画面和动效。工作台使用本机 GPUI，复跑相关包、脚本、Clippy、构建并记录缺口。|

## 接口与实施

1. crates/agent_servers/src/resources.rs 持有会话级注册表。使用项目实体、唯一可信根、工作树、AcpThread 实体、许可和回合代次。每份共享持有独立 UUID 与撤销信号，按资源代次复核。资源面板只在用户动作捕获一次 Target，执行时只使用捕获对象与弱引用，不向模型接收调用者或真实连接 ID。业务层无旧 Thread 依赖。共享服务通过 agent_ui 重新导出，不增加资源 UI 之间的依赖。
2. 注册独立 luma_resources_v1，复用 09 原生动态工具和两条 SDK、ACP 的受控 MCP 通道。输入仅 action、reference、value 三个字符串。action 采用 database.list、ssh.list、browser.list 等组名加操作。引用来自 list。可选 value 是只包含动作参数的 JSON 对象字符串，键沿用现有资源协议。未知字段、额外身份、越界、重复或过期请求拒绝。输出含 version=1、action、reference、data、locations。模型只拿资源的会话别名、权限和临时引用。每次有界、可撤销且有超时，结果按不可信文本处理。Terminal 只保留先前配对的概览。
3. 各组使用现有专用服务。数据库从活动连接派生会话级授权，复核角色、引擎、连接、SQLite 文件身份和缓存页归属。使用数据库自身变更审批与采样预览。SSH 复核连接账户、主机、路径、上传文件内容及权限，使用 SSH 的原生单次审批。禁止静默重复写入。浏览器沿用单页、来源、隔离引擎和纯数据交互，禁止任意脚本。读取和交互通过统一宿主票据审核，使用资源原生审批的操作不再弹重复的 IDE 审批。撤权取消等待并阻止迟到交付，已派发变更提示核对。
4. 用户在原面板授权。会话详情的工具页沿用 GPUI 原有行、状态与小按钮，展示资源组和撤回。手工数据库结构快照独立复核项目、编辑器、草稿版本、目标和空闲状态。不会因粘贴 ID 或历史消息得到授权。无数据库迁移，无全局配置写入。回滚可移除新声明和注册入口，不改原用户连接。
5. 本地验证使用 cargo test --locked、GPUI Metal、Node 内置测试与隔离回环模型，手工复核画面与录屏。用户资源、真实账号、网络端第三方服务及未经授权的凭据不参与。不同平台和外部设备缺证时单列未验收。

## 切片协作契约

以下接口由主会话实现。agent_ui::resource_target(workspace: &Entity<Workspace>, cx: &App) -> anyhow::Result<resources::Target> 只返回当前已连接的非旧引擎根会话。agent_ui::resources 重新导出 agent_servers::resources。Target 可 Clone，thread_id() 和 project_id() 返回 gpui::EntityId，is_current(&App) -> bool，表示绑定会话仍可用。Target::share(&self, group: Group, label: String, access: String, valid: impl Fn(&App) -> bool + 'static, handler: impl Fn(Call, &mut App) -> gpui::Task<anyhow::Result<serde_json::Value>> + 'static, cx: &mut App) -> anyhow::Result<Grant>。valid 捕获弱面板和资源代次，调用时面板不能已在更新，不能再次按活跃会话找资源。注册时不调用 valid。label 只本地展示，access 用短的安全访问描述。Group::Database、Group::Ssh、Group::Browser。
- Grant 由各自面板实例保存，不 Clone，Drop 时立即撤权。Grant::reference(&self) -> uuid::Uuid、thread_id(&self) -> gpui::EntityId、active(&self) -> bool、revoke(&self)。active 和 revoke 不需要 App。回调 Call 可 Clone，公有字段 action: String 是去掉组前缀的 snake_case 短操作，arguments: serde_json::Value 是已解析的对象，无 action、source_id 或 server_id，reference: uuid::Uuid、thread: gpui::EntityId、id: uuid::Uuid。Call::validate(&self, cx: &App) -> anyhow::Result<()>、async fn cancelled(&self)。validate 检查宿主票据和作用域，资源方自行复核具体资源，尤其异步后及提交前。原生审批拒绝返回 anyhow::anyhow!("denied")，已执行或状态不明使用 "verify_state"。只返回有界脱敏 Value，错误由宿主映射为固定原因。list 由宿主统一生成，不走 handler。
- browser.open 单独通过 resources::register_browser_opener(handler: impl Fn(Target, Call, String, &mut App) -> Task<anyhow::Result<Value>> + 'static, cx: &mut App)，只为本机回环 URL。打开后对同一 Target 注册 Group::Browser，限一页。其余 browser 参数沿用原 BrowserInput。数据库操作为 catalog、describe、browse、query、read_result、open_console、request_change。SSH 为 browse、read、execute、upload。数据库 request_change 和 SSH execute、upload 使用资源方的原生确认，不再弹通用授权。读取类和浏览器使用宿主卡。服务校验回合与运行时模式，多提供方均保留自身更严格的约束。

## 风险复评

- SSH execute 和 upload 无论原有风险级别一律走精确的一次性原生审批。数据库绑定具体数据库子会话，SQLite 捕获共享时文件身份，批准后、打开后和实际执行前复核。两组使用原生面板的操作均须在审批等待、异步准备后和最后交付检查 Call 存活。对已发写操作的未知结果不重试。
- 浏览器打开时由宿主在这次异步工作期间监控许可、回合与来源，拒绝授权后留存新页面的控制权。浏览器组注册只允许当前待开的目标，新开未成功则撤销该次登记。现有页不得与其他会话共用引用。结果中的敏感标记、控制符和凭据一律拒绝或由所属服务脱敏。图片使用宿主的受控图像路径，受限时仅给本地查看入口。

- Target::recipient(&self) -> String 仅供本地展示。Call::is_live(&self) -> std::sync::Arc<dyn Fn() -> bool + Send + Sync> 供线程外执行前检查，Call::mark_dispatched(&self) 在一次批准后、产生效果前标记。browser.open 同时传入 Call，注册前最后复核该票据。调用来源投影和历史过滤同时处理新工具，拒绝父子串权。模型输入与宿主返回不写入普通聊天日志。审批按宿主 ID 检查，使用原 GPUI 的纯文本路径。
- 主动副作用至少要求确认的可写模式，并保留上游拒绝和独立资源策略。SSH 仅允许经用户本机明确授权的远程命令和上传，不授予本机 Shell。会话级工具最近记录只展示操作、别名、状态、耗时与必要的本机核对提示，结果不明持有独立提醒。对于明确拒绝不再次触发。
