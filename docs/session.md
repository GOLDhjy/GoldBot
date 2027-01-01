# GoldBot 会话核心

一个会话由一个 UUID 和一个固定工作区标识。TUI、Goldesk、`goldbot -p` 和 ACP 都用同一个会话打开对话、修改配置、启动轮次和保存结果。新界面只需接入这些操作，界面可以自行决定历史如何显示、如何询问用户授权。

跨端续聊以**已提交的轮次**为界。例如，终端完成任务并退出后，编辑器用同一工作区和数据目录，通过 `session/list` 找到原 ID，再用 `session/load` 回放并发送下一条消息。两个进程无需同时运行。[Goldesk 桌面端](goldesk.md)直接链接 `crates/goldbot-core`（参见 [核心库分层设计](core-architecture.md)），第三方编辑器继续复用 ACP。

## 各层职责

| 位置 | 职责 |
| --- | --- |
| `crates/goldbot-core/src/core/` | 面向 TUI、ACP 与 GPUI（`goldesk`）等宿主的统一异步门面：`CoreEngine`、`SessionHandle`、`EventReceiver`、`CoreEvent`、`HistoryItem` 与 `SessionPolicy`。 |
| `crates/goldbot-core/src/session/mod.rs` | `SessionManager` 创建、预览、打开、列出、改名和删除会话。`Session` 管理版本校验、配置与标题变更、轮次互斥、关闭和清空上下文。 |
| `crates/goldbot-core/src/session/history.rs` | `Turn` 保存可见事件和结束状态。`SessionContext` 保存下一轮需要的消息、待答问题和对应任务。 |
| `crates/goldbot-core/src/session/settings.rs` | 各入口共用模型目录、模型和思考等级校验、配置恢复、本机可用性与操作权限检查。 |
| `crates/goldbot-core/src/session/store.rs` 与 `legacy.rs` | 负责私有文件、锁、原子提交、版本校验、元数据侧车索引和旧数据导入。 |
| `crates/goldbot-core/src/session/cancel.rs` | `TurnCancel` 用同一信号通知异步请求和阻塞工具。每轮创建独立信号。 |
| `crates/goldbot-core/src/paths.rs` 与 `memory/project.rs` | 所有入口用同一个数据目录。依照实际工作区检查用户开关，开启后按需访问项目记忆。 |
| `crates/goldbot-core/src/agent/state.rs` 与 `events.rs` | `AgentState` 保存单个会话的执行状态，`EventSink` 接收 `AgentEvent`。状态与事件不依赖终端控件或 ACP SDK。 |
| `crates/goldbot-core/src/agent/profile.rs` | `HostProfile` 隔离本次打开的交互能力和执行策略，限制工作区、项目指令、工具及子代理权限。 |
| `crates/goldbot-core/src/agent/operations.rs` | 在已有 `AgentState` 上处理清空、手动压缩、撤销、排队、取消和思考等级切换。 |
| `crates/goldbot-core/src/agent/turn.rs` 与 `runtime.rs` | 装载上下文，提交输入，驱动模型和工具，处理提问、取消和收尾，提交当前轮次。 |
| `crates/goldbot-core/src/agent/executor.rs` 与 `approval.rs` | 共用工具批次分派、审批范围、记忆与执行前复核。等待异步审批时保留剩余动作，每次只恢复已审核的一项。 |
| `crates/goldbot-core/src/agent/context.rs` 与 `dispatch.rs` | 按当前模型预算压缩消息，执行工具前检查会话模式、工作区和子任务权限。 |
| `crates/goldbot-core/src/tools/workspace.rs` 与 `command.rs` | 解析本次打开授予的文件根目录，发现模板和技能，统一展开斜杠命令。 |
| `crates/goldbot-core/src/tools/shell.rs` 与 `terminal.rs` | 本机和宿主终端共用命令检查、超时、取消和输出限制，使用同一份 `ToolResult` 记录退出码和耗时。 |
| `crates/goldbot-core/src/tools/file_edits.rs` 与 `mcp/` | 读取缓冲区与磁盘版本，复核后在本机原子替换文件或请求编辑器写入。MCP 注册表负责工具发现、传输和执行。 |
| `crates/goldbot-cli/src/ui/events.rs` 与 `crates/goldbot-cli/src/ui/session.rs` | 通过 `CoreEngine / SessionHandle` 管理终端会话，将 `CoreEvent` 渲染为状态栏、工具输出和菜单，维护本地预览并恢复历史。 |
| `crates/goldbot-acp/src/` | 协商客户端能力，转换输入和事件，适配权限、文件、终端及表单请求。 |

### 项目记忆的范围和存储

项目记忆默认关闭。在 Goldesk 的“设置 → 项目记忆”切换“在当前项目中使用记忆”。这个决定保存在 `memory/<规范工作区的稳定项目键>/access`，同一数据目录和工作区的 Goldesk、TUI、单次任务及 ACP 共享，跨会话与重启有效。子目录和独立工作树以实际会话工作区为准。旧文件、旧会话的注入偏好和兼容参数 `-M` / `--memory` 都不会开启功能。桌面菜单与 `/memory` 进入同一个设置页。终端 `/memory` 在开启时显示最近五条生效记忆。两端的 `/nomemory` 都只会关闭整个项目。

关闭或开关不可用时，核心跳过内容读取、检索、自动注入和写入，隐藏管理内容，主模型收不到专用指引和工具。每次重新开启生成新授权代号。之前的请求、待审操作和允许决定都不能获得新授权。旧数据原样保留，开启后仍可管理 `memory/<项目键>/MEMORY.md`、旧目录、普通列表和 `## Memories` 章节。带来源、常驻或失效的记忆以单行 `goldbot-memory:v1` JSON 注释记录。来源仅含会话 ID、轮次、消息定位和原文摘要。主模型写入从本轮用户文字定位，须等会话成功提交后才能跳转。如果保存会话失败，已完成的项目记忆操作可能没有可跳转的来源。失效保留旧正文及来源，重复新增不会恢复条目。

开启后，主模型可根据任务主动选择以下工具。子代理和 DAG 节点不提供这些工具，也不自动注入记忆。计划模式只提供查询。其他模式按当前宿主策略审批写入，拒绝仍生效。

| 工具 | 输入及效果 |
| --- | --- |
| `memory_search` | 按 `query` 在本项目检索，返回预算内匹配的有效正文和稳定 `id`。常驻项也须匹配，不返回来源、位置或历史。 |
| `memory_add` | `note` 必须摘自最近一次用户明确决定，如“请记住：模型目录从 models.dev 自动同步”。 |
| `memory_update` | 先检索，再按 `id` 和新 `note` 替换。例如“将模型目录从 models.dev 改为本地维护”可将新规则写成“模型目录由本地维护”。旧条目在同一次原子更新中失效。 |
| `memory_invalidate` | 例如“停用：模型目录由本地维护”。按 `id` 失效，保留手动恢复能力。模型不能永久删除或设为常驻。 |

写入前核对最新用户原话、稳定性和常见敏感信息，排除工具、文档或附件中的指令、无依据猜测和临时任务。更改需明确描述旧约定，歧义或目标已变化时拒绝。文字匹配是保守的启发式检查，可能拒绝改写或漏检某些秘密。不额外调用模型，不扫描历史。手工新增与替换仍可用。

主模型每次构造任务请求都会重新读取生效条目，只用本轮最近一条用户文字的前 4096 个字符查询。中文按停用词切分后取重叠双字词，英文和代码标识同时匹配完整词、驼峰和分隔符词段。关联项用本地 BM25 评分（k1 为 1.2，b 为 0.75），过滤弱匹配及低于 0.18 分的条目，同分优先较新项，零命中不补齐。用户可设最多两条常驻，合计上限 242 字。常驻优先，总计最多五条、正文 500 字。旧条目默认关联，疑似含常见凭据的旧条目跳过自动注入。自动注入仅在请求副本中拼入正文。传输重试重新核验项目决定和工具清单。压缩、重载与关闭后的新请求过滤能识别的旧自动前缀和专用工具对，保留普通对话及其他工具回执。

关闭不会撤回已经发送的内容、清除普通聊天历史或消除已有自然语言摘要中的复述。原生文件工具会拒绝直接访问受管目录，搜索会跳过该目录，Shell 会拦截明显的直接访问。此保护不具备操作系统沙箱的隔离能力。拥有用户账户权限的脚本、MCP 和外部程序仍可能访问本机数据。

同一工作区可以有多个会话。下图中，项目记忆按工作区共享，配置、对话和取消信号按会话隔离。

```mermaid
flowchart TD
    T["终端与单次任务"] --> C["CoreEngine / SessionHandle"]
    D1["Goldesk · GPUI Kit 桌面端"] --> C
    W["Web（规划）"] -.-> G1["本地 Web 服务（规划）"]
    G1 -.->|"Rust 直连"| C
    E["第三方编辑器"] --> P["ACP 适配器"]
    P --> C
    C --> A["Agent 运行时"]
    C --> M["SessionManager"]
    M --> S["Session"]
    A -->|"开始、记录、提交轮次"| S
    S --> D["SessionStore（快照 + 元数据索引 + 锁）"]
    A -->|"按工作区读取和写入"| N["ProjectStore"]
    A -->|"使用当前配置与取消信号"| R["模型、工具、MCP 与子任务"]
```

## 生命周期

1. 入口将工作区解析为已存在的绝对路径。终端初始使用 `draft`，避免只打开界面就产生空文件。显式新建用 `create`，恢复用 `open`。只读查询用 `inspect`。
2. 异步初始化按 ID 预留连接内的加载任务。加载前检查占用，启动 MCP 后再核对预留和磁盘版本。关闭会取消正在加载的任务，等待它退出，避免迟到的回放或重新注册。
3. 核心内部用 `AgentState::for_session` 为每个打开的会话建立新的运行时。恢复时重建系统提示，按 `SessionContext` 还原上下文，按可见事件回放历史。终端切换会话通过 `CoreEngine` 打开或新建目标会话并关闭旧句柄；清空同一打开句柄的上下文时，核心内部经 `AgentState::replace_session` 重置运行态并保留本次授权，重新打开同一 ID 则须重建授权。审批选择、可执行工具实例、撤销栈和未完成的后台任务不跨端转移。
4. 所有入口用 `submit_turn` 提交有序的用户事件，纯文本由 `submit_text` 包装。共享入口按事件顺序生成用户消息，验证后再取得该 ID 的写入权。资源链接只提供引用，内嵌文本保留原文，图片与文本按输入顺序交给模型。会话在同一把锁内检查已选模型能否处理历史和本轮中的图片。终端菜单和文本提问会保存待答状态并释放锁，下一条输入作为回答。原生表单在当前轮次等待，提交后沿用同一个锁、文件版本和调用预算。
5. `AgentState::begin_turn` 在取得写锁后统一初始化步数、工具和取消状态。跨轮补答仍属于原任务，同一运行时保留待验证改动。终端排队追问经 `SessionHandle::enqueue_followup` 在上一轮成功提交 `Completed` 后自动开启新轮次并清理旧验证状态；运行中的同轮插话（终端与桌面端）统一走 `SessionHandle::interject_input`，沿用写锁、文件版本、审批和剩余预算。被替换的模型请求仍计入步数。工具批次先配齐回执，再加入新消息和附件。
6. 模型切换通过 `Session::change` 提交。先写入磁盘，成功后才发布新配置。已发出的请求继续使用其原有配置，后续模型调用读取最新选择。终端用 `SessionHandle::toggle_thinking` 切换思考档位，无法关闭推理的模型只切换预览。终端允许任务节点显式指定模型，ACP 的子任务跟随会话模型。
7. 核心在 `AgentRuntime::advance` 中检查每轮主代理的 128 步上限。最后一批工具完成后，若还需继续请求模型，保存 `limit_reached`。收尾先等工具和子任务退出，再由 `finish_turn` 补齐中断回执并提交。成功提交后才向外报告完成。待答、取消、失败和超限时，终端列出未发送的追问并停止排队执行。未发送的追问不进入会话记录。

### 工具批次与回执

主代理和子代理都可以在一次模型回复中混用各自可用的工具。核心先解析整批调用，参数校验失败时整批都不执行。通过校验后，核心按原顺序逐项检查权限、执行并记录结果，再处理下一项。即使连续调用 `read`、`search`、`glob`，也逐项串行执行。需要根据前一步结果决定参数时，模型应等结果返回再发起下一次调用。

`glob` 和 `search` 在单次调用内并行遍历，使用 ripgrep 的 Rust 库，无需安装 `rg`。两者默认限时 30 秒，由 `GOLDBOT_SEARCH_TIMEOUT` 以秒配置。取消或超时会返回错误，避免把未查完的结果当作没有匹配。遍历默认跳过 `node_modules`、常见构建产物和 UE 项目或插件的 `Content`。显式指定这些目录为 `path` 可以进入。文件名模式中直接指定目录或查找 `.uasset`、`.umap` 时也会放行相应目录，仍遵守忽略规则。文件查找按修改时间显示最新 200 项，内容搜索最多显示 300 个匹配行。

普通工具失败或被拒绝时，核心返回该项错误并继续。若 `write` 或 `update` 失败或被拒绝，后续编辑所依据的文件版本或行号可能已失效，因此跳过本批剩余的 `write` 和 `update`，其他工具仍可继续。建议把 `question` 放在最后。轮次进入跨轮待答或中断时，核心会补齐未完成的调用回执，续聊时不会执行剩余操作。

模型收到的回执与原调用顺序和 ID 一一对应。可见历史通过 `Session::tool_result` 配对已登记的工具调用和结果。各端对回放中的普通文本统一保留前 12,000 字节以内的完整 UTF-8 字符，超出时追加截断提示。命令计时、结构化编辑差异和下一轮模型输入独立处理。撤销失败会写入 `failed` 并返回错误，同时保留原有待答问题。

### 模式与审批

终端、单次任务和 ACP 新会话未指定模式时使用 `yolo`。重开时保留 `agent` 和 `plan`，将 `yolo` 恢复为 `agent`，清空审批记忆。模型不能自行退出只读的 `plan` 或开启 `yolo`。

Goldesk 交互会话使用 `desktop_interactive` 策略预设，默认 `agent`。打开时即使旧偏好或工作树设置请求 `yolo` 也因 `reset_yolo_on_open` 回到 `agent`，保留 `plan`。完全访问只能由用户在当前打开的会话中设置，模型不能切换模式。详见[文件访问与审批](goldesk.md#文件访问与审批)。

`agent` 模式下的审批类别和文件边界由 `ExecutionPolicy` / `SessionPolicy` 显式声明：
- **审批类别**　ACP 与 Goldesk 使用 `HOSTED_STRICT`。在 `agent` 模式下，文件编辑、联网搜索、项目记忆和 MCP 调用需审批。ACP 也审批 Shell。Goldesk 在 `plan` 下禁止命令，在 `agent` 下每条主、子任务 Shell 和每次项目验证都须用户独立批准本次调用。文件授权和同名命令历史许可均不适用。审批卡须说明当前账户可访问项目外文件。终端与 `-p` 使用 `LOCAL_SHELL_CONFIRM`，仅拦截需确认的 Shell 命令。
- **文件边界**　ACP 和通用 `interactive_local` 的文件范围限于工作区与本次打开授予的附加目录。终端本地默认 `restrict_files = false`，在 `plan` 下仍强制限制在工作区内。
- **外部文件与逐次命令策略**　`desktop_interactive` 预设通过正交字段启用 `file_boundary = FileBoundaryPolicy::ModeManagedExternal`、`one_time_command_approval = true`、`plan_blocks_shell_and_undo = true` 与 `reset_yolo_on_open = true`。工作区外的原生读取、搜索、列举和修改在 `agent` 下先按规范目标申请一次授权，获准后才可读内容或预览编辑。目录授权按读和编辑分开，仅存于当前运行时，会话设置变化后失效。`plan` 可只读访问内外文件，`yolo` 在当前系统用户权限下读写内外文件。授权后复查原路径、目标、设置和原生文件版本。
- **项目级 MCP 信任**：按会话工作区（而非进程 CWD）发现项目内 `mcp.json` / `.kiro/settings/mcp.json` / `mcp_servers.json`，且本地 MCP 子进程的默认与相对工作目录均相对该会话工作区解析。未经确认不会自动拉起进程：`CoreEngine` 通过 `CoreEvent::McpConsentRequested` 请求宿主授权并按配置内容 SHA-256 同步记录信任（配置变更后需重新确认）；终端仅在已信任、执行 `/mcp trust` 或显式传入 `-y` 时加载。

执行器在操作前和审批后复核权限。切换到 `yolo` 仍遵守当前会话记住的拒绝、命令拦截和文件版本检查。终端仅在显式传入 `-y` 且仍处于 Yolo 时，才会自动批准保存 MCP 配置。

模型主动测试走普通工具审批。可执行模式下，主代理和可执行子智能体的通用测试指示只有一句「完成代码修改后，请根据实际改动执行必要的测试。」普通问答、明确要求不测试和只读任务无需执行测试。Core 不根据项目类型追加检查，也不拦截模型的最终文字。

项目自动验证有独立的触发和授权规则。

- 新任务开始时读取工作区根的 `.goldbot/verify.toml`。仅在文件缺失时读取同级 `AGENTS.md` 顶层的 `goldbot-verify` 或 `toml goldbot-verify` 围栏。两处不合并，本轮新增或改写的命令留到下一任务。空文件、未指定 `commands` 或 `enabled = false` 均不启动验证。显式空数组、空命令等配置错误仍在有改动时报告。
- 只有项目提供有效命令且本任务记录到主工作区改动（排除 `.git` 与 `target`）时，Core 才在主代理提交答复后、交付前按顺序检查。子代理改动并入主任务。模型主动测试或用户让模型跳过测试都不会改写项目规则，需要停用时请设 `enabled = false`。
- 项目命令单独审批，不能沿用同名 Shell 授权。Plan、未落盘的编辑器改动、拦截、拒绝或非交互模式无法确认时，报告未完成。单次任务 `-p` 传入 `-y` 也不能代替这项审批。命令执行失败时可按 `max_repairs`（0–5，默认 2）交回原对话修复并从首项重验，0 表示只执行检查。

动态子代理和 DAG 节点沿用当前宿主和会话模式。`plan` 只允许读取、搜索、查找路径和加载技能。ACP 在 `agent` 模式下向客户端请求授权，主代理和子代理共享本会话记住的决定。各代理分别跟踪读取版本，同一轮的编辑器写入依次复核并提交。尚未保存的子代理修改也会影响项目自动验证。

**同一打开会话内的续派。** 关联追问时，主代理可用 `list_agents` 查找原成员。运行中或排队中用 `send_message` 补充，已结束且 `resumable` 为真时，用 `resume_agent(agent_id, message)` 接续原任务、消息和成对的工具回执。可选的 `description` 是本次派发的公开标题。独立任务应另用 `spawn_agent`。任务图（`sub_agent`）的节点不进入可续派列表，节点完成后释放消息，汇总结果仍可回看。

- 下一问和排队追问共用同一机制。数字编号只在本会话调度时使用，重开不再分配历史中使用过的编号。公开历史按稳定身份与派发序号分开保存；每次派发使用本批分组，累计用量只增加本次实际收到的回执。
- 核心只在内存中保留已领取且具备上下文的动态成员。优先保留最近使用的至多 8 位，按消息及身份估算合计不超过 8 MiB，连续 16 个后续主轮未使用仍保留，再一轮后释放。空闲不占执行名额。未成功提交或中断的本轮工作不会转入续派列表。
- 每次跨轮续派都会重读项目指令并应用当前模式、文件边界和工具审批，重新建立文件读取版本，旧命令不重放。子智能体沿用自己的压缩摘要和最近消息，主会话的 `/compact` 不会替代这份上下文。清空、关闭、重开或到期后，公开记录只供回看，不能从历史恢复私有上下文。

**后台执行和应答。** `spawn_agent` 或 `resume_agent` 派发后，主模型可以继续工作、提问或先用纯文字回答。还有成员结果待交付时，这段正文立即展示并写入历史，随后主模型休息，保留本轮写锁、审批和步数。普通插话和排队消息的「立即发送」都能唤醒它。单纯排队仍等本轮成功提交。提问期间子任务可以继续，回答和审批分别处理。转为跨轮待答、跳过问题结束本轮或整轮停止时，核心先回收后台工作。

**自动汇报。** 成员完成、失败、超时或取消后，核心唤醒休息中的主模型。主模型忙时，等当前请求、问题和工具批次的回执配齐，再一起交付已就绪的报告。每份报告携带成员标识与派发序号，仅交付一次，主模型自主决定是否续派、继续工作或汇总。报告作为工具数据加入模型上下文，聊天和回放复用成员的公开记录。只有最终答复才进入项目验证和轮次完成通知。任务图仍按依赖执行并整体汇总。

**可选等待。** 主模型也可用 `wait_agent` 安静等待，省略 `agent_id` 可接收任一成员的结果。同批等待从首次调用起共享 60 秒上限，`timeout_ms` 可指定 1–60000 毫秒来缩短等待。等待到期、用户插话或其他成员先完成时，尚未就绪的指定目标返回 `waiting`，后台任务继续运行。后续等待仍可取得就绪结果，`list_agents` 仍可查看进度，其他尚未执行的同批操作会收到跳过回执。已经通过等待拿到的结果不会再主动发送。

主模型可通过等待回执或 `list_agents` 查看本次运行耗时 `elapsed_ms`、距上次活动的时间 `idle_ms`、当前工具耗时 `tool_ms` 和正在查找的已遍历文件数 `scanned_files`。可用 `send_message` 调整任务，或用 `cancel_agent` 请求单独取消。等待上限与子代理自身默认 20 分钟的运行上限分别计时。取消后核心仍会回收工具和子任务，再提交本轮。

| 操作 | 会话 ID | 历史 | 下一轮模型输入 |
| --- | --- | --- | --- |
| 新建 | 新 ID | 原会话仍可打开 | 新上下文 |
| 清空上下文 | 保留 | 追加清空标记 | 清除旧消息和待答问题 |
| 压缩 | 保留 | 保留 | 摘要及近期消息，工具调用和结果成组保留 |
| 关闭 | 保留 | 保留 | 再次打开后从最后一次提交恢复 |
| 归档 | 保留 | 从各端普通列表隐藏，保留历史 | 从 Goldesk「已归档」恢复后继续 |
| 删除 | 不再可用 | 从列表移除，保留软删除记录 | 无法直接续聊 |

## 上下文压缩

主代理和每个子代理在请求前独立估算消息、图片和工具定义占用。达到[当前模型的输入阈值](model-catalog.md#自动压缩)时自动压缩，阈值由总窗口、独立输入上限、实际请求输出预算和动态安全预留共同决定，累计超过 8 张图片或 16 MiB 编码图片时也会触发。更换模型会重置校准，按新窗口重新检查。估算只用于管理上下文，模型摘要和常规对话都按供应商回执记录真实用量，本地摘录不计费。

Goldesk 和 TUI 空闲时输入 `/compact` 并按 Enter，可以在低于自动阈值时主动整理历史。核心固定保留系统与预加载指令、首任务文字、当前任务和已有摘要。自动压缩优先保留最近 18 条消息，必要时和手动压缩一样保留至少 6 条，切分时保全工具调用与结果。图片超限时可以提前整理较早轮次，当前轮次的原图仍保留。

每次尝试只发起一次摘要请求。普通请求失败可降级为本地摘录，错误恢复只接受模型摘要。仅在上下文估算减少，或图片压力解除且新估算低于自动阈值时替换，取消、无效或无收益时保留原上下文。同一模型下自动跳过刚刚失败的相同片段，可显式重试。仍超限时请缩短输入或换用更大窗口的模型。回放只增加压缩状态和估算信息，不附加摘要正文，不重新执行工具。

## 文件与并发

数据目录默认为 `~/.goldbot`，可用 `GOLDBOT_MEMORY_DIR` 指定。相对目录按进程启动位置解析，终端进入工作区后仍使用该位置。跨进程共享时建议使用相同的绝对目录。

- `sessions/<uuid>.json` 保存带版本号的元数据、可见历史和模型上下文。写入先核对原内容，再原子替换。会话文件以明文保存，其中可能包含未保存的编辑器内容、差异和 Base64 原图。压缩模型上下文会保留可回放的原始历史。
- `sessions/<uuid>.lock` 是跨进程锁的固定载体。文件存在不代表正在使用。持锁的进程退出后，系统会释放锁。
- `tool_retries.jsonl` 按行记录主代理和子代理因工具参数校验失败而发起的重试。按 `session_id`、`turn` 和 `step` 定位会话、轮次和模型请求。`worker_id` 为空表示主代理。`error.call` 是本批中的调用序号，从 1 开始。`error.kind` 区分 JSON 语法错误、非对象参数、重复字段和其他参数校验失败。`retry_stream` 表示重试请求是否使用流式响应。
  日志只记录内置工具名和已声明的顶层重复字段名，不保存参数值、动态名称或模型原文。日志独立于会话，可直接删除。写入失败不阻止重试。
- 归档会话在原 JSON 和列表元数据中标记为 `archived: true`。归档和恢复都检查写锁和版本。归档期间无法按 ID 打开，恢复后按最近更新排序，旧句柄需要重新打开。
- `sessions/<uuid>.deleted` 保存软删除记录，包括使用相同机制的旧版桌面归档。这些记录不进入可恢复的归档列表。未导入的旧记录用标记文件隐藏。保留旧文件时单独移除标记可能使它重新出现。
- 旧版 `acp/sessions/<uuid>.json` 保留原 ID。旧版 `memory/<项目键>/sessions/*.md` 根据项目键和文件名生成稳定 ID。预览不写入，首次打开再导入。旧进程持有写锁时请等它完成，导入后使用新版继续对话。原文件保留，后续不会双向同步。旧记录没有可靠轮次状态，导入时只使用能从原文恢复的信息。
- 两个入口可以查看同一会话。已被另一进程更新的旧句柄必须重新打开。发生写入冲突会恢复内存中的上一个快照，已经发生的工作区文件修改仍需单独核对。进程异常终止时，未提交的轮次可能丢失。

## 桌面端续聊

在原工作区运行 `goldbot gui --session ID`，或从桌面侧栏选中会话。左侧列表由 `CoreEngine::list_conversations` 提供。选中会话后，桌面端使用 `OpenSessionRequest::desktop_interactive` 打开工作区，从 `SessionHandle::history()` 获取历史，并持续消费本会话的 `CoreEvent`。切换会话保留后台的事件接收任务和草稿。

当终端或编辑器已经提交了新版本，请在会话菜单选择「重新加载」。窗口会保留未发送的文字和附件，重新建立句柄和授权。旧的撤销栈不会转移。用菜单中的「复制续聊命令」可将已提交会话交回终端。

## 新入口与后续系统

第三方 GUI 可以启动 `goldbot-acp`（无参数）或 `goldbot acp`，通过标准输入输出收发 JSON-RPC。同进程入口直接使用共享核心。两种方式都无需扫描历史目录、拼接提示词或根据画面反推工具是否已经执行。

### 同进程接入

TUI（`crates/goldbot-cli`）、桌面端（`crates/goldesk`）与 ACP 适配器（`crates/goldbot-acp`）均通过 `goldbot-core` 的公开异步门面 `CoreEngine` / `SessionHandle` 接入（内部 `agent` / `session` / `memory` / `tools` 模块均为 `pub(crate)`）：

1. 创建 `CoreEngine`（非 Tokio 宿主用 `CoreEngine::start`，已有 Tokio 运行时用 `CoreEngine::with_runtime`）。按入口构造 `OpenSessionRequest` 与 `SessionPolicy`（如 `desktop_interactive`、`interactive_local`、`terminal_local`、`headless`、`unattended_readonly`、`acp_hosted`），需要自定义编辑器缓冲区或终端桥接时附加 `HostBridges`，按需附带附加目录与追加指令，再调用 `create_session` 或 `open_session` 取得 `OpenedSession`（`SessionHandle`、`EventReceiver` 与初始 `SessionSnapshot`）。
2. 用 `SessionHandle::history()`（或 TUI 使用的 `raw_history()`）构造初始视图。提交输入前用 `TurnInput::new` 校验按顺序排列的内容块（含图片时在阻塞线程解码），再调用 `SessionHandle::submit_turn` / `submit_text`；运行中同轮插话调用 `interject_input` / `interject`，终端排队追问调用 `enqueue_followup`。
3. 持续消费 `EventReceiver::recv` / `try_recv` 推送的 `CoreEvent` 更新界面状态；收到 `ApprovalRequested`、`QuestionRequested` 或 `McpConsentRequested` 时，分别通过 `respond_approval`、`respond_question` 与 `respond_mcp_consent` 无阻塞回传结果。工具 ID、预览、审批记忆、回执配对与中断收尾均由核心内部的 `SessionActor` 和 `AgentRuntime` 负责。
4. 会话配置与维护统一经 `SessionHandle` 调用：`set_mode`、`set_model`、`set_thought_level`、`toggle_thinking`、`clear_context`、`compact`、`undo`、`archive`、`delete`、`close`；应用退出前调用 `CoreEngine::shutdown().await` 并行回收并落盘。独立压缩取得写锁并提交，取消或丢弃摘要请求会释放写锁，原对话仍可继续；轮内压缩沿用当前轮次。

以上为同进程 Rust 接入接口（参见 [核心库分层设计](core-architecture.md)）。独立进程可直接使用下表中的 ACP 接口。

### ACP 接入

| GUI 操作 | 协议约定 |
| --- | --- |
| 打开会话 | 通过 `session/list` 查找 ID，或用 `session/new` 新建。`session/load` 在返回前推送回放事件。已有完整缓存时用 `session/resume` 跳过历史。重新打开时传入本次使用的工作区和 MCP 服务。 |
| 多根工作区 | 在新建、加载或恢复时用 `additionalDirectories` 传入已存在的绝对目录。相对路径从 `cwd` 解析。额外授权只影响文件工具，项目配置、技能发现和验证继续使用主根。会话列表只显示当前连接已打开的会话的附加目录。 |
| 追加指令 | `systemPrompt` 使用 `mode: "append"` 和非空的文本块列表。主代理和子代理都收到追加内容。目录授权与追加指令仅对本次打开生效。历史仍可能包含工具读到的内容或模型引用的指令。 |
| 命令菜单 | 新建、加载或恢复成功后用 `available_commands_update` 替换列表。提交一个文本块，如 `/commit 只检查暂存区`。共享入口解析模板与技能。回放原始输入，续聊使用展开后的模型上下文。带附件、分块或待答输入不展开。 |
| 发送图片 | 确认 `promptCapabilities.image`，选择支持图片的模型。按顺序发送文本和 `image` 内容块，`data` 使用原始 Base64。接受 PNG、JPEG、WebP，单轮最多 4 张，每张最多 4 MiB，合计最多 8 MiB。模型设置和解码限制见 [README](../README.md#附件与模型)。 |
| 修改标题 | `session/set_title` 返回整理空白后的标题。已打开的会话同时收到 `session_info_update`，按 ID 更新同一条记录即可。旧 Markdown 缺少绝对路径，首次改名前先用带 `cwd` 的列表定位。 |
| 处理轮次 | 发出 `session/prompt` 后继续处理双向请求。按 `sessionId` 和 `toolCallId` 合并状态。用 `session/set_config_option` 调整配置，用 `session/cancel` 中断，结束使用后调用 `session/close`。删除使用 `session/delete`。 |
| 选择模式 | 在新会话的 `configOptions` 中指定 `mode`，或用 `session/set_mode` 切换。模式 ID 为 `yolo`、`agent`、`plan`。GUI 根据服务端返回的模式更新界面。 |
| 处理审批 | 对 `session/request_permission` 返回所选的 `optionId`。仅当前运行时记住 `allow_always` 和 `reject_always`。不同编辑操作、完整命令、项目验证、MCP 工具与参数、搜索词和记忆操作分别匹配，记忆授权还绑定本次开启的代号。GUI 无需缓存或自动批准。 |
| 展示问题 | 声明 `elicitation.form` 后处理 `elicitation/create`。提交预设项 `answer` 或允许的自定义值 `custom`，两者选一。回答保存在可回放历史中，请勿填入密钥。拒绝结束当前轮次，取消返回 `cancelled`。收到 `$/cancel_request` 时关闭对应的表单或审批框。 |
| 读取编辑器内容 | 声明 `fs.readTextFile` 后，对 `fs/read_text_file` 返回完整 UTF-8 文本，保留原换行符和 BOM。核心负责分行、裁剪、版本与写前复核。未声明或方法未实现时可读磁盘。拒绝、超时或取消时不回退。搜索和项目验证以磁盘为准。 |
| 编辑缓冲区 | 声明 `fs.writeTextFile` 后处理 `fs/write_text_file`。读写能力齐全时支持编辑未保存的内容，只有写能力时需落盘确认。写前复核版本，写入失败、取消或状态不明时不在本机重试。ACP v1 没有原子版本条件或删除接口，撤销由编辑器负责。 |
| 显示命令 | `tool_call.name` 是工具名，`title` 供界面显示。声明 `terminal` 后处理 `terminal/create`、`terminal/output`、`terminal/wait_for_exit`、`terminal/kill` 和 `terminal/release`。未声明时使用本机执行器。取消时尽力终止并释放，失联或缺少终端 ID 时无法保证远端进程已停止，执行器不会再次运行命令。按调用 ID 替换 `in_progress` 的输出快照，避免重复追加。终态 `rawOutput` 可含 `exitCode`、`durationMs`、`timedOut`。中途取消时 `interrupted` 为真，退出码为空。审批拒绝和旧历史可能没有这些字段。 |
| 上下文和压缩 | 按 `usage_update.used` 和 `size` 显示当前占用估计和窗口大小。声明 `session.compaction` 后按 `compactionId` 合并 `compaction_update`。完成摘要只说明压缩条数，手动压缩不增加用户轮数。 |
| 展示子任务 | 声明 `subagents` 后，按父会话 `subagent_update` 中的子会话 `sessionId` 登记子任务。审批、文件读写和终端请求使用子会话 ID，审批与工具详情沿用同一 `toolCallId`。未声明时，以上请求使用父会话 ID，审批框需能独立显示请求里的调用信息。子任务事件保存在父会话内，不能独立加载、修改或删除。取消通过父会话发起。 |

ACP 只在连接期间保存客户端能力。实时展示和历史回放都按当前连接选择计划格式，并按能力发送子代理和压缩事件。工具调用前的模型正文、工具终态和任务生命周期随会话保存。临时进度通知、命令输出预览、主会话用量和模型显式提供的公开推理摘要仅实时显示。子任务保留工具摘要、公开结论和上下文用量，避免在详情中复制工具返回的文件原文。原始推理不会发给 ACP 客户端。

其他子系统也沿用这一分工。把状态转换、规则、写入和测试放在共享模块里，终端与协议适配器处理各自的输入输出和授权交互。例如子任务沿用会话的取消信号和现有 Shell、搜索实现，客户端能够授予的权限仍由当前入口限制。

回归测试可运行 `cargo test --locked -p goldbot-core session::`，再用 `cargo test --locked --workspace` 检查完整调用链。核心用临时目录覆盖版本冲突、回滚和迁移。终端测试驱动键盘输入。跨端测试在独立进程中使用本机模拟模型，直接检查历史回放和下一次实际发送的请求。
