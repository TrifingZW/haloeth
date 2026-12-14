# Haloeth

Haloeth 是一个用 Rust 与 GPUI 编写的轻量桌面智能体。它把对话、工具调用、审核与语音能力放在同一个窗口中，并将界面与代理内核分离，便于各自演进。

## 特性

- **独立的代理内核**：`agent` crate 只处理消息、工具、模型与编排循环，不感知界面；`haloeth` 负责界面、会话存储与运行编排。
- **对话式执行**：思考过程、工具调用、审批与计划以活动卡片呈现，最终答复按 Markdown 流式写入。
- **四档审核**：手动审核、规则自动、模型自动与无审核，默认规则自动。目录授权跟随会话；调用超出授权范围时不会被直接拒绝，规则模式转交用户确认，模型模式交给审核模型（未配置审核模型时回退用户确认）。
- **多提供商与多协议**：内置 OpenAI Chat 与 Anthropic Messages 两种协议，可按提供商附加请求头与额外请求体、选择工具调用策略；提供 OpenAI、Anthropic、DeepSeek、Gemini、OpenRouter、硅基流动、百炼、智谱、Moonshot 与本地 Ollama / vLLM 预设。
- **按模态筛选模型**：每个模型声明输入与输出模态，对话、审核、语音与生成工具各自只显示匹配的模型。
- **上下文预算**：模型可声明上下文窗口与最大输出上限；每次请求按最终协议投影估算输入，超出时保留最新工具交互并优先省略较旧历史，必需内容仍超窗时明确报错。
- **上下文压缩**：可手动压缩，或在偏好中开启自动压缩；摘要只针对被省略的完整历史前缀，作为可重建缓存随会话保存，可查看与重新生成，原始记录和累计用量不受影响。
- **内置工具**：默认提供 `current_time`、`fetch_url`、`read_file`、`write_file`、`list_dir`、`shell` 与 `show_image`，代理循环还会注入用于收尾的 `final_answer`；配置搜索接口或生成模型后，还会注册 `web_search`、`generate_image`、`generate_video` 与 `generate_music`；生成类工具默认隐藏且停用，可在工具页启用。
- **MCP 与 Skill**：MCP 支持 stdio 与 Streamable HTTP；Skill 是包含 `SKILL.md` 的目录包，系统提示只列元数据，模型按需调用 `load_skill`。
- **语音输入与播报**：支持云端转写或系统听写，以及 Windows SAPI 或云端 TTS；可配置按住说话快捷键。
- **远程接入**：桌面进程内置 WebSocket 服务，手机、平板等设备按 `docs/remote-protocol.md` 实现客户端即可镜像当前对话、审批与工具活动；默认关闭，配对二维码，设备令牌只存摘要且可随时撤销，可选自签 TLS 并由客户端按指纹钉扎。浏览器直接用 `http://<主机>:<端口>/` 打开内置 Web 客户端。
- **远程附件**：客户端可上传图片与文本（单文件 20 MiB 以内），桌面直接拖入文件同样生效；两端都复制到会话附件目录并获得只读授权，消息以 `[附件] <路径>` 行引用。
- **桌面集成**：托盘、后台运行、多会话管理、图片查看器与会话级功能开关。
- **偏好与界面**：跨会话配置在独立窗口中即时生效，支持 JSON 导出与导入；支持跟随系统、浅色与深色配色，统一 2px 描边，输入区高度可拖动，用量按模型分列。

## 架构

工作区包含三个 crate：

| crate     | 职责                                                              |
| --------- | ----------------------------------------------------------------- |
| `haloeth` | GPUI 界面、会话文件、配置、语音、后台线程与运行编排               |
| `agent`   | 消息模型、工具契约、模型后端、审核、记忆、MCP 与 Skill            |
| `remote`  | 远程协议类型、WebSocket 服务与参考客户端（不依赖 GPUI 与内核）     |

一次运行的链路如下：

```text
Composer 提交 → Conversation 写入用户消息 → Session::submit
  → 构建模型 → prepare_tools（内置 + MCP + Skill）→ Agent::run_with_cancel
  → Event → UI 执行器 → 对话与状态栏
  → finish：快照写回会话 → 状态变化触发自动保存
```

代理内核不负责持久化：会话文件由前端读写，运行上下文通过 `ContextSnapshot` 恢复。系统提示在每次运行时重建，内容包含当前工具、Skill 元数据与会话授权的目录。停止会中止准备、模型生成与审批等待，并阻止启动后续工具；已经开始的工具不强制终止，已经产生的副作用不回滚。

远程访问沿同一链路：桌面进程内启动 WebSocket 服务，远程命令经界面线程串行执行，运行事件以通知扇出；协议与实现见 `docs/remote-protocol.md` 与 `docs/remote-design.md`。

## 开始使用

1. 运行 `cargo run`，在「偏好设置 → 模型」中添加提供商与 API 密钥，并启用至少一个模型。
2. 在输入框上方选择模型，按 Enter 发送（可在偏好设置中改为 Ctrl+Enter，macOS 为 ⌘+Enter）。
3. 需要审批时，按提示选择「允许一次」「始终允许」或「拒绝」；需要访问文件时，通过工具栏的目录授权入口添加路径。目录授权与「始终允许」规则随当前会话保存，审核模式写入全局配置。

## 行为

Haloeth 的数据位置如下：

- 配置：Windows 为 `%APPDATA%\Haloeth\config.toml`；其它平台为 `$XDG_CONFIG_HOME/Haloeth/config.toml`，缺省时回退到 `~/.config/haloeth/config.toml`。
- 会话：Windows 为 `%LOCALAPPDATA%\Haloeth\sessions`；其它平台为系统本地数据目录下的 `Haloeth/sessions`。可在偏好设置中改为自定义目录。
- 日志：Windows 为 `%APPDATA%\Haloeth\logs\haloeth.log`；其它平台为系统数据目录下的 `Haloeth/logs/haloeth.log`。
- 远程证书：Windows 为 `%LOCALAPPDATA%\Haloeth\remote-tls`；其它平台为系统本地数据目录下的 `Haloeth/remote-tls`。
- 远程附件：Windows 为 `%LOCALAPPDATA%\Haloeth\attachments`；其它平台为系统本地数据目录下的 `Haloeth/attachments`；按会话分目录，会话删除时清理。
- Skill：默认读取 `~/.agents/skills`；旧版本配置目录下的 `skills` 子目录仍会读取。

需要注意：

- 配置、会话文件与 API 密钥均为明文，导出的偏好也可能包含密钥。
- 会话保存失败时，当前内容保留在内存中，可以重试；保存成功前不会切换或新建会话。正常退出遇到保存失败时，可以重试、继续使用或明确放弃未保存的修改。
- 配置不可读取或解析失败时，应用不会覆盖原件。修复文件或读取权限后重启，或先备份并移走原文件，再重启以初始化配置。不可读或版本不受支持的会话会在列表中提示，不会被自动改写。
- 会话文件与其执行上下文当前均为 v1；加载时同时校验外层会话版本与嵌套上下文版本，未知版本作为读取错误在列表中提示，不进入可打开列表，也不会被自动迁移、改名或回写。受支持的旧 v1 文件按缺失字段的默认值读取，保存后版本保持不变。摘要缓存等派生数据可随时重建，其损坏只丢弃缓存并重新生成，不影响会话原件。
- Shell 与文件操作以当前用户身份运行，项目不提供沙箱；stdio 方式的 MCP 服务器也是本地程序，添加即视为信任。
- `无审核` 模式会放行全部调用；未声明影响的工具按未知影响处理。非 Windows 平台的可用性尚未验证。
- 审核模式、审核模型与提供商定义是全局的；会话可以保存自己的模型选择、目录授权、始终允许规则与功能开关。
- 自动压缩默认关闭；开启后在历史超出已声明的上下文窗口时额外调用当前模型生成摘要，会产生相应费用。压缩失败不会丢弃原始记录或累计用量。
- 远程访问默认关闭；启用后监听局域网（默认 `0.0.0.0:8737`），默认明文 WebSocket，可启用自签 TLS 并由客户端按指纹钉扎；浏览器访问内置客户端时，自签 TLS 需先在浏览器中手动信任证书。跨网络访问建议配合隧道；设备令牌只保存 SHA-256 摘要，可在偏好设置「远程」中撤销。
- 远程协议 v1 的增量续接窗口为最近 1024 条通知，超出后回退全量同步；图片资源端点只提供已公布过的路径。
- 托盘、全局快捷键与语音播报目前仅在 Windows 上可用。语音识别可选云端模型（跨平台）或系统听写（Windows 与 macOS）。
- MCP 只支持 tools，不支持 resources、prompts 与 OAuth。
- 版本以 [Cargo.toml](Cargo.toml) 为准。

## 开发

需要支持 Rust 2024 edition 的 Rust 工具链和可用的图形环境。当前以 Windows 为主要目标平台。

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
cargo run
```

参考客户端：`cargo run --example remote-cli -- ws://<主机>:8737/v1 <令牌>`；TLS 服务追加 `--fp <证书指纹>`。也可以用浏览器打开 `http://<主机>:8737/`（启用 TLS 时用 `https://`），在配对表单中填写设备令牌；首屏同步完成后即可发送。令牌撤销后需重新配对。

Web 离线回归：用浏览器打开 [index.offline-test.html](remote/web/index.offline-test.html)，选择同目录的 `index.html`。用例模拟 WebSocket，不需要启动服务。

完成一个阶段前，应确保前三条命令全部通过。Release 构建以体积为先：`opt-level = "z"`、fat LTO、单一编译单元、`panic = "abort"` 与符号剥离，并通过 `windows_subsystem = "windows"` 隐藏控制台；Debug 构建保留控制台以便查看日志。

真实模型密钥通过 `HALOETH_TEST_KEYS_FILE` 传给被忽略的实网测试，不写入仓库。

## 参与贡献

欢迎参与改进。功能建议、问题反馈与代码改动都可以通过 Issue 或 Pull Request 提出；参与前请阅读仓库的 `CODE_OF_CONDUCT.md`。

1. 复刻（Fork）本仓库
2. 创建功能分支（`git checkout -b feature/your-feature`）
3. 提交改动（`git commit -m 'Add your feature'`）
4. 推送分支（`git push origin feature/your-feature`）
5. 发起 Pull Request

如果只是想提出建议，也可以直接创建带 `enhancement` 标签的 Issue。

### 贡献者

<a href="https://github.com/TrifingZW/haloeth/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=TrifingZW/haloeth" alt="贡献者" />
</a>

## 许可

本项目采用双许可，可在 MIT 与 Apache-2.0 之间选择。仓库根目录的 [`LICENSE-MIT`](LICENSE-MIT) 与 [`LICENSE-APACHE`](LICENSE-APACHE) 分别为对应许可文本；`Cargo.toml` 中的包声明为 `MIT OR Apache-2.0`。

## 联系

维护者：TrifingZW

- 邮箱：<TrifingZW@gmail.com>
- 仓库：[https://github.com/TrifingZW/haloeth](https://github.com/TrifingZW/haloeth)
- 问题反馈：优先使用仓库的 Issues
