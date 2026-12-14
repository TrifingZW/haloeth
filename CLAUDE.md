# CLAUDE.md

## 项目概览

Haloeth 是一个 GPUI 桌面智能体，工作区包含三个 crate：

- `haloeth`（根 crate，二进制）：界面、会话存储、配置、运行编排。
- `agent`（`agent/`，库）：消息模型、工具契约、模型后端、审核、记忆、MCP、Skill。
- `remote`（`remote/`，库）：远程协议、连接服务与参考客户端，不依赖 GPUI 或代理内核。

代理内核不感知文件路径与会话文件：它只收 `ContextSnapshot`，由前端负责持久化。

## 目录结构

```text
haloeth/
├── src/                       前端（二进制）
│   ├── main.rs                进程入口与模块声明
│   ├── app.rs                 应用外壳：窗口、标题栏、工具栏、状态栏
│   ├── app/                   外壳拥有的对话框与主视图测试
│   │   ├── access.rs
│   │   ├── sessions.rs
│   │   ├── remote_tests.rs
│   │   └── tests.rs
│   ├── remote.rs              远程桥：宿主实现、命令泵、事件投影与配对设备
│   ├── config.rs              配置模型与读写
│   ├── session.rs             会话运行编排
│   ├── session_store.rs       会话文件原子读写
│   ├── ui.rs                  主题、色调与通用小部件
│   ├── ui/                    展示组件
│   │   ├── composer.rs
│   │   ├── conversation.rs
│   │   └── image_viewer.rs
│   ├── settings.rs            设置面板与分页
│   ├── settings/              跨会话配置界面
│   │   ├── models.rs
│   │   ├── preferences.rs
│   │   ├── mcp_form.rs
│   │   ├── media_form.rs
│   │   ├── remote.rs
│   │   └── skill_form.rs
│   ├── audio.rs               语音能力入口
│   ├── audio/                 麦克风、识别、合成与 WAV
│   ├── background.rs          托盘与全局快捷键
│   └── logging.rs             日志
├── remote/                    远程接入（库，零 GPUI 依赖）
│   ├── src/
│   │   ├── lib.rs             模块声明与重导出
│   │   ├── proto.rs           协议常量；proto/ 放信封、操作与线上 DTO
│   │   ├── host.rs            RemoteHost 契约与广播信箱
│   │   ├── server.rs          axum 路由、WS 升级、资源白名单与优雅停机
│   │   ├── conn.rs            每连接状态机：鉴权、分发、扇出、背压
│   │   ├── auth.rs            令牌生成与哈希校验
│   │   ├── tls.rs             自签证书生成与指纹计算
│   │   ├── client.rs          参考客户端
│   │   └── web.rs             内置 Web 客户端入口（web/index.html）
│   └── tests/                 wire（黄金快照）与 e2e（回环连接）
├── examples/remote-cli.rs     参考命令行客户端
└── agent/                     代理内核（库）
    ├── src/
    │   ├── lib.rs             模块声明与顶层重导出
    │   ├── runtime.rs         动作—观测循环
    │   ├── runtime/           提示词与上下文快照
    │   ├── model.rs           模型抽象与模态
    │   ├── model/             OpenAI Chat / Anthropic Messages 后端
    │   ├── tool.rs            工具契约
    │   ├── tools.rs           内置工具装配
    │   ├── tools/             基础、文件、Shell、搜索与生成工具
    │   ├── approval.rs        审核
    │   ├── memory.rs          步骤记忆
    │   ├── message.rs         消息模型
    │   ├── metrics.rs         用量与计时
    │   ├── mcp.rs             MCP 接入
    │   ├── skill.rs           Skill 读取与目录管理
    │   ├── error.rs           错误类型
    │   └── text.rs            文本工具
    └── tests/                 实网与 Skill 测试
```

- 模块采用 Rust 2018+ 布局：`<模块>.rs` 与同名目录并存，不使用 `mod.rs`。
- `app.rs` 是主窗口外壳，`app/` 放它直接打开的对话框与主视图测试。
- `ui.rs` 放主题、色调与通用小部件，`ui/` 放展示组件。
- `settings.rs` 放设置面板与分页，`settings/` 放偏好窗口与各配置对话框。
- 代理内核按 `runtime`（循环、提示、快照）、`model`（抽象与协议后端）、`tools`（工具契约与实现）分组。

## 常用命令

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
cargo run
```

每个阶段完成前必须让上面三条全部通过。

## 代码约定

- 文档注释与用户可见文案用中文；**面向模型的文本**（提示词、工具描述、错误回灌观测）用英文。
- Windows 图标由 `build.rs` + `embed-resource` 写入 `assets/icon.ico`。
- 所有边框统一 2px：`.border_2()`、`.border_t_2()`、`.border_b_2()`；组件默认的 1px 边框要在调用处覆盖。
- 可测试元素加 `.test_support()` 与稳定 `ElementId`；`window.find` / `within` 依赖它。
- 偏好窗口（`src/settings/preferences.rs`）即时生效：控件改动直接写配置，文本框通过订阅触发保存；旧的设置 / 模型对话框仅保留给测试与内部入口。
- 确认动作用 `open_alert_dialog`；Skill 删除使用 `agent::skill::delete_skill`（要求目录里存在 `SKILL.md`）。
- 颜色语义集中在 `src/ui.rs`：`Tone`、`tinted`、`chip`、`cancel_button`。启用用绿色、停用/取消用淡红、等待用黄色、当前项用主色。
- 表单小部件同样在 `src/ui.rs`：`field`（标签 + 控件）、`input_frame`（2px 外框输入框）、`pick_folder`（系统目录选择器）。新面板直接复用，不要各自再写一份。
- 主界面只放当前对话需要快速调整的东西（审核模式、目录授权、工具/MCP/Skill 开关、语音按钮）；跨会话配置放「偏好设置」独立窗口。
- 左下角「⋯」是 `Popover` 控制的常驻面板：开关项点击后不收起，点击面板外才关闭。不要改回点击即关的 `dropdown_menu`。
- 功能启停分两层：`Config.feature_prefs`（显示 / 默认启用，隐藏即不加载）+ `SessionFile.features`（会话级覆盖）。不要再用「空列表 = 全部启用」的哨兵语义。
- 新建 MCP / Skill 使用独立对话框（`src/settings/mcp_form.rs`、`src/settings/skill_form.rs`），字段纵向排列；对话框只写设置草稿，由设置面板统一保存。
- 代理内核的公开类型尽量保持无 UI 依赖；UI 相关类型（`TranscriptEntry`、`ActivityRecord`）放在 `src/ui/conversation.rs`。

## 架构要点

### 界面与输入

- 配色：`ui::apply_theme` 的 `System` 分支调用 `Theme::sync_system_appearance`，必须把窗口传进去；`None` 会退回应用级外观，绝不能写死浅色。
- 发送键：`UiConfig.send_key`（`Enter` / `SecondaryEnter`）。Composer 用 `EditorState::set_submit_on_enter` 切换默认行为，设置保存后由 `Haloeth::sync_input_preferences` 同步。
- 输入区：`UiConfig.line_numbers` 控制行号（默认关闭）；Composer 顶部的拖动条调整高度。当前会话的审核 / 目录 / 模型 / 语音按钮在输入框上方的工具条，底部状态栏只放状态、用量与发送。
- 思考过程是 `ActivityCard` 里标题为「思考过程」的卡片：灰色斜体、正文字体，与最终答复（默认字体与颜色）区分；这类卡片不显示状态文字与展开按钮。
- 用量：`Session` 用 `UsageLedger` 从 `RunMeter` 的实报累计总量与分模型用量；状态栏 Token 胶囊的 tooltip 列出各模型用量。恢复会话时只读取 `file.usage` 与 `usage_by_model`，不再从上下文步骤反推，也不把估算计入实耗。
- Release 构建用 `windows_subsystem = "windows"` 去掉控制台；Debug 保留控制台查看日志。

### 运行链路

```
Composer 提交 → Conversation 写用户消息 → Session::submit
  → Tokio 运行时任务：构建模型 → prepare_tools（内置 + MCP + Skill）→ Agent::new
  → restore_context → Agent::run_with_cancel
  → 每步：select 按预算成组选择完整历史 → 可选前缀摘要 → 最终请求
  → Event 通道回到 UI 执行器 → Conversation / 状态栏
  → finish：快照写回 Session → 状态变化触发自动保存
```

- `Event`：`Delta`（文本）、`Step`（整步完成，持久化与用量）、`Activity`（思考/工具/审批/计划）。
- 审批门与运行任务共享事件发送端；运行结束释放发送端，消费侧排空事件后按轮次提交终态。
- 从运行准备起共享一次取消信号：停止可中断准备、模型生成与审批等待，不再启动后续工具。已开始的调用保留真实观测，不承诺回滚。
- 工具调用顺序固定为：查找 → 校验参数 → 审核 → 执行。参数不合法不产生审批请求。
- 可恢复错误作为观测回灌；`Denied` / `Cancelled` 不附重试提示。

### 存储边界

- `agent::runtime::persist::ContextSnapshot` 含步骤与可选的摘要缓存（派生数据，损坏时只丢弃缓存）；系统提示每次重建。
- 系统提示包含 `## File permissions` 段落：会话授权的目录随每次运行传入（`Agent::with_workspace`）。没有授权时告诉模型「没有固定工作区，按用户需求判断，写入前询问」；有授权时说明这些目录优先可用，但以用户要求为准。
- `src/session_store.rs` 负责 `SessionFile` 的原子读写；`Conversation` 负责显示记录的导出与恢复。列表能同时返回有效会话和读取错误，未知版本不回写。会话与嵌套 `ContextSnapshot` 当前均为 v1：加载时同时校验外层与上下文版本，保存前复核内存中的版本，并在替换磁盘前重读目标文件，避免旧内存覆盖更高版本；未知版本只报读取错误，不迁移、不改名、不写回。摘要缓存等派生数据可重建，损坏时只丢弃缓存。
- `src/config.rs` 原子替换 TOML；只有配置文件缺失才使用环境或默认配置。读取或解析失败时保留原件并禁止保存，修复或移走已备份的原件后重新加载。
- 桌面、托盘和远程共用 `Haloeth` 的会话切换入口，当前会话落盘失败时保留内存修改，不继续切换或新建。正常退出保存失败时由用户决定重试、返回或明确放弃。
- 显示记录与执行上下文分开保存，恢复时互不补写，避免重复消息或重复上下文。

### 审核

- `agent/src/approval.rs`：四档 `ApprovalMode`、`PolicyGate`、路径授权、Shell 分类、审核模型。
- 路径比较：`dunce` 规范化、Windows 忽略大小写。
- 授权目录之外不是硬拒绝：规则模式升级为人工审批，模型模式交给审核模型（`Escalation::Ask`）；只有参数缺失、无法解析这类情况才直接拒绝。
- 审核模型通过 `ApprovalGate::set_context` 拿到最近 16 条文本消息（代理每步更新），系统提示要求它结合用户意图判断；没有可用审核模型时退回人工，而不是静默全拒。
- 审核回答允许包裹说明文字（`parse_review` 会找 JSON 对象）；无法解析才是拒绝。
- 目录授权与「始终允许」规则跟随会话；审核模式与审核模型是全局配置。

### 模型

- `GenerateRequest` 默认要求调用工具，但真正发送的 `tool_choice` 由 `HttpModelOptions.tool_choice` 决定：`Auto`（默认）/ `Required` / `Omit`。
- 没有工具调用但有文本时，`action_step` 把这段文本当作最终答案（很多模型在 `auto` 下直接作答）；只有空回复才记 `Parsing` 错误。
- 思考型模型（DeepSeek `deepseek-flash`、`deepseek-v4-pro`）只接受 `auto` 或省略；发送 `required` 会返回 400。
- 每个提供商保存 `protocol`（`openai-chat` / `anthropic-messages`）、自定义请求头、额外请求体与 `max_tokens`；`agent::model::openai::build_model` 按协议构造模型，会话与审核器都走它。
- 每个模型条目带输入 / 输出模态（`text` / `image` / `audio` / `video`）；所有模型选择器用 `Config::models_with` 过滤：对话与审核 = 文本→文本，ASR = 音频→文本，TTS = 文本→音频，生成工具 = 文本→图像/视频/音频。
- 每个模型条目还可声明 `ModelLimits`（上下文窗口、最大输出）；两项均为可选，旧配置缺省视为未知。能力声明只用于预算与限幅，未声明时保持原有请求行为。
- 请求预算由 `Model::budget` 基于最终协议请求体估算（`agent/src/model/budget.rs`），用于动作、计划、兜底、审核与摘要；估算值不进入实耗账本。
- 历史选择在 `agent/src/runtime/select.rs`：只裁剪本次请求投影，工具调用与结果按 ID 成组；`agent/src/runtime/summary.rs` 只摘要被省略的原始前缀，缓存可重建。
- 模型请求前按 `HttpModelOptions.input_modalities` 裁剪消息；工具结果里的媒体块在 OpenAI 投影中拆到随后的用户消息，Anthropic 放进 `tool_result`。
- 内置提供商预设见 `src/config.rs::PROVIDER_PRESETS`。

### 语音与生成工具（前端）

- 语音识别用 `gpui-kit` 的 `speech` feature（`SpeechState` + `SelectableMicrophone`，支持设备选择），`src/audio/recognizer.rs` 实现云端转写或系统听写；百炼自动走原生 `multimodal-generation` + Base64 音频。
- 语音播报在专用线程执行：Windows SAPI（`windows` crate）或云端语音 + `PlaySound`；百炼自动使用原生 Qwen TTS 并下载 WAV。`TtsService` 只接收「朗读 / 停止」命令；偏好页提供麦克风测试与试听。
- 生成工具在 `agent/src/tools/media.rs`：绘图默认走 OpenAI 兼容 `images/generations`；百炼（DashScope）自动切换为原生异步任务（`X-DashScope-Async` + `/api/v1/tasks/{{id}}`）；视频 / 音乐使用可配置的「提交 → 轮询 → 下载」适配器，`src/settings/media_form.rs` 提供高级设置。产物路径由模型参数给出并走写审核。
- 生成工具默认隐藏且默认禁用；未配置可用模型时工具页只显示「未配置模型」，点击跳到模型页。
- 后台能力在 `src/background.rs`：独立线程跑隐藏窗口 + 托盘 + 低级键盘钩子（`WH_KEYBOARD_LL`，因为 `RegisterHotKey` 收不到松开）；事件经通道由界面线程的轮询任务取出。
- **事件处理必须在实体更新之外完成**：在 `this.update(...)` 里再 `this.update(...)` 会 panic（`cannot update ... while it is already being updated`），托盘「偏好设置」就是这样崩的。轮询任务先 `take_background_events()`，再在顶层用 `cx.update_window` / `this.update` 分别处理每个事件。
- 关闭主窗口时按 `UiConfig.run_in_background` 选择「最小化到后台」或「退出」：用 `Window::on_window_should_close` 拦截平台 `WM_CLOSE`（`TitleBar::on_close_window` 只在 Linux 生效）并返回 `false`，否则 GPUI 在最后一个窗口关闭后直接退出。
- 托盘菜单用 `TPM_RETURNCMD` 取回命令号：未加该标志时 `TrackPopupMenu` 只发 `WM_COMMAND`，隐藏窗口不处理它，菜单项点了没有反应。
- 托盘菜单里的会话列表由 `Haloeth::refresh_tray` 推给后台线程（`TrayState`）；「当前对话」是子菜单，勾选当前会话，点击其它会话即切换。
- 按住说话：`TalkStart` 置 `auto_submit_speech`，`SpeechEvent::Final` 经 `Haloeth::apply_speech_result` 直接提交；手动点麦克风只追加到输入框。快捷键在偏好里点「录制」按下组合键写入（`SettingsForm::capture_hotkey`）。
- 日志在 `src/logging.rs`，写到应用数据目录的 `Haloeth/logs/haloeth.log`；`logging::init()` 在 `main` 里调用一次。
- `show_image` 把本地图片显示到对话；`Activity::Images` 携带本地路径，`src/ui/image_viewer.rs` 用 `RenderImage` 渲染，支持旋转 / 镜像 / 滚轮缩放 / 左键拖动，窗口与图片默认居中。
- 多模态实测：DeepSeek / 百炼 / 智谱的文本与工具循环、百炼视觉输入、智谱 CogView 与百炼万相图片生成；真实密钥只通过 `HALOETH_TEST_KEYS_FILE` 传入 ignored 测试，不写入仓库。

### MCP

- 协议与传输全部由 `rmcp` 处理，项目代码不做 JSON-RPC。
- stdio 用 `TokioChildProcess::builder(..).stderr(piped())`（`new` 会覆盖 stderr）。
- Streamable HTTP 用 `StreamableHttpClientTransport::from_config`；默认客户端只跟随同源重定向。
- 工具名 `mcp__{server}__{tool}` 会清洗并截断；参数校验交给服务器（`Validation::None`），审核按 `ToolEffect::Unknown` 处理。
- 连接失败只让该服务器的工具不可用。

### Skill

- 目录包：`SKILL.md` 的 YAML frontmatter（`name` / `description` / `when_to_use`）+ 正文。
- 系统提示只列元数据；`load_skill` 返回正文与资源清单。
- Skill 目录隐式只读授权；默认目录是 `~/.agents/skills`，旧的 `%APPDATA%/Haloeth/skills` 仍会读取。

### 远程

- crate 边界：`remote` 只放协议与服务（不依赖 GPUI 与 `agent`），`src/remote.rs` 是宿主桥，代理内核完全不感知远程。
- 两条通道：命令经 `tokio mpsc` 交给界面线程的泵任务（`cx.spawn` + 顶层 `this.update`，与后台事件轮询同构）；通知经 `tokio broadcast` 回服务线程。无接收者时 `send` 直接返回错误，可忽略。
- 通知序号：桥在发布时分配 `seq`；连接建立时合成的 `transcript.reset` 携带计数器高水位（不消耗计数），会话切换时推送的按普通通知计数。客户端按游标去重。
- 发布点：运行事件在 `Session::submit` 的泵中逐条投影（`Session` 持有 `remote_tap`）；状态与用量在 `Session` 内发布；`transcript.reset` 在 `Haloeth::activate`；`sessions.changed` 挂在 `refresh_tray`（其调用点即会话列表变化时机）；停用或重启服务前由桥广播 `shutdown`。
- 提交单点：`Haloeth::submit_message` 由 composer 回调与远程命令共用；忙碌时返回 `false`，调用方决定把文本放回输入框或回 `busy` 错误。
- 偏好页（`settings/remote.rs`）渲染期间不读 `Haloeth`：窗口首帧发生在 `open_preferences` 的更新内，读取会触发嵌套借用断言；状态缓存在页面内，用 `window.defer` 与提交后刷新。
- 图片：仅 `images.appended` 公布过的路径可经 `GET /v1/assets` 拉取（有界白名单）；其余文件访问仍走工具与审核链。
- 附件：上传（`POST /v1/attachments`）与桌面拖放（主视图 `on_drop` → `Haloeth::attach_paths`）都复制到 `Haloeth/attachments/<会话>`；目录获得会话级只读授权，消息以 `[附件] <路径>` 行前置，删除会话时清理。服务端持附件标识→路径映射（256 条 FIFO），`message.send` 前解析。
- TLS：`[remote].tls` 开启后由 `remote::tls::self_signed` 生成证书（真实配置写 `Haloeth/remote-tls`，测试写临时目录），服务改用 `wss://`，配对串追加证书指纹 `fp`；页面缓存的指纹来自桥。
- 配置在 `[remote]`：`enabled` / `port` / `bind` / `tls` / `devices`（只存 `token_hash`）；`Haloeth::sync_remote` 是唯一同步入口（设备表 + 启停服务），偏好页每次提交后调用。
- 增量续接：`session.resume` 由 `Haloeth::apply_remote_command` 查询桥的历史环形缓冲（容量 = `BROADCAST_CAPACITY`）；会话不匹配或历史不覆盖游标时回退 `transcript.reset`（快照取实时状态）。回放由连接写任务执行（`biased` 优先），保证与实时通知同序；重复帧由客户端游标丢弃。
- 参考客户端：`remote::client`（`connect` / `connect_pinned`）、`examples/remote-cli.rs` 与 `remote/web/index.html`（`GET /` 直接托管，内联样式与脚本）。Web 每条连接只发一次 `hello`，成功应用首份 `transcript.reset` 后才开放操作；鉴权失败或设备撤销时回到配对。

## 测试

- 纯逻辑：`#[test]`；异步：`#[tokio::test]`；UI：`#[gpui_kit::test]`。
- UI 测试用 `open_shell`（临时会话目录 + 空配置），通过稳定的 ElementId 查找。
- 需要真实运行代理时，用 `ScriptedModel` + `Session::set_model_builder` 离线完成。
- 跨 Tokio 运行时的事件测试先调用 `cx.executor().allow_parking()`。
- MCP 测试用 `rmcp` 的 server feature 与 `tokio::io::duplex` 进程内对端。
- 远程：`remote` crate 的 `wire`（黄金快照）与 `e2e`（回环连接）；UI 侧 `app/remote_tests.rs` 直接驱动桥的命令通道并订阅通知流。
- Web 离线交互：用浏览器打开 `remote/web/index.offline-test.html` 并选取同目录 `index.html`，以模拟 WebSocket 驱动页面脚本，不需要启动服务。

## 已知边界

- 不做代码即动作 / 沙箱执行器。
- MCP 只支持 tools，不支持 resources / prompts / OAuth。
- 不支持第三方搜索 API；搜索依赖提供商接口。
- 视频 / 音乐生成没有统一标准，只提供通用异步任务适配器。
- 语音播报目前仅 Windows 可用；识别云端部分跨平台。
- 会话文件与配置为明文，未做加密。
