//! 会话：代理运行时、运行状态，以及事件到界面的桥接。
//!
//! 运行在专用的 **Tokio** 运行时上执行：**HTTP** 客户端需要该运行时驱动 **I/O**，
//! 而界面执行器不提供。运行期间代理从会话移入运行任务，只允许串行运行；
//! 事件经无界通道回送到界面执行器上的任务，再写入对话区。
//!
//! 审核：每次运行创建独立的审批门与挂起表，人工决策由界面通过
//! [`Session::resolve_approval`] 回传；取消时把所有挂起审批解析为拒绝。

use std::collections::HashMap;
use std::sync::Arc;

use agent::approval::{
    AllowRule, ApprovalDecision, ApprovalHandle, ApprovalPolicy, ApprovalRequest, DirectoryGrant,
    PolicyGate, allow_rule_for,
};
use agent::mcp::McpServerConfig;
use agent::memory::Step;
use agent::metrics::{RunMeter, TokenUsage, UsageLedger};
use agent::model::openai::{HttpModelOptions, list_models};
use agent::model::{Model, ModelBuilder};
use agent::runtime::persist::ContextSnapshot;
use agent::runtime::summary::SummaryCache;
use agent::skill::{self, LoadSkillTool, Skill};
use agent::tools::{BuiltinOptions, ImageOptions, JobOptions, SearchOptions, builtin_tools};
use agent::{Agent, Event, RunState};
use gpui_kit::*;
use serde_json::Value;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{Config, FeatureKind, Provider};
use crate::remote::{RemoteStatus, RemoteTap};
use crate::session_store::SessionFile;
use crate::ui::conversation::{ChatRole, Conversation};

/// 会话运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 空闲
    Idle,
    /// 正在准备运行（装配工具、连接外部能力）
    Preparing,
    /// 正在运行
    Running,
    /// 等待用户审批
    AwaitingApproval,
    /// 已请求停止，等待当前步骤结束
    Cancelling,
    /// 缺少提供商密钥
    Unconfigured,
    /// 尚未选择模型
    Unselected,
    /// 最近一次运行失败
    Failed,
}

impl Status {
    /// 状态栏展示文本
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "就绪",
            Self::Preparing => "准备中",
            Self::Running => "运行中",
            Self::AwaitingApproval => "等待确认",
            Self::Cancelling => "正在取消",
            Self::Unconfigured => "未配置密钥",
            Self::Unselected => "未选择模型",
            Self::Failed => "运行失败",
        }
    }

    /// 是否处于运行中或正在取消
    pub fn is_busy(self) -> bool {
        matches!(self, Self::Preparing | Self::Running | Self::AwaitingApproval | Self::Cancelling)
    }
}

/// 手动压缩的执行状态，仅用于界面提示。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CompactState {
    /// 尚未压缩
    #[default]
    Idle,
    /// 正在压缩
    Running,
    /// 已生成或更新摘要
    Done,
    /// 历史尚不需要压缩
    Unchanged,
    /// 压缩失败
    Failed,
}

impl CompactState {
    /// 状态栏展示文本。
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "未压缩",
            Self::Running => "压缩中…",
            Self::Done => "已压缩",
            Self::Unchanged => "无需压缩",
            Self::Failed => "压缩失败",
        }
    }
}

impl CompactState {
    /// 远程协议中的阶段；空闲与无需压缩时不发送。
    pub(crate) fn remote(self) -> Option<remote::proto::dto::CompactStateDto> {
        use remote::proto::dto::CompactStateDto;
        match self {
            Self::Idle | Self::Unchanged => None,
            Self::Running => Some(CompactStateDto::Running),
            Self::Done => Some(CompactStateDto::Done),
            Self::Failed => Some(CompactStateDto::Failed),
        }
    }
}

/// 每个已启动的运行只派发一次；订阅方不必从可能合并的状态通知推断结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RunFinished {
    pub(crate) session_id: String,
    pub(crate) run_id: u64,
    pub(crate) result: Result<RunState, String>,
}

impl EventEmitter<RunFinished> for Session {}

/// 会话：持有代理与运行状态
pub struct Session {
    config: Config,
    conversation: Entity<Conversation>,
    /// 运行时代理所在运行时，首次运行前为 [`None`]
    runtime: Option<Runtime>,
    /// 不随会话文件恢复的轮次编号，用于丢弃迟到事件。
    run_id: u64,
    /// 活动轮次的停止信号与人工审批入口。
    approval: Option<ApprovalHandle>,
    /// 挂起中的审批请求
    pending: HashMap<String, ApprovalRequest>,
    /// 当前会话的目录授权（后续随会话持久化）
    grants: Vec<DirectoryGrant>,
    /// 当前会话的「始终允许」规则
    always_allow: Vec<AllowRule>,
    /// 当前会话的功能状态；键为 `tool:name` 等。
    features: std::collections::BTreeMap<String, bool>,
    /// 本次会话的累计实耗；不从上下文步骤重算。
    ledger: UsageLedger,
    /// 最近一次请求的估算输入 **Token**。
    estimate: Option<u32>,
    /// 最近一次请求使用的上下文窗口；未知时回退配置声明。
    window: Option<u32>,
    /// 手动压缩状态。
    compact: CompactState,
    /// 最近一次运行是否正常完成（用于语音播报等收尾动作）。
    last_run_ok: bool,
    /// 当前细粒度活动描述（思考、调用工具等）。
    activity: Option<String>,
    status: Status,
    /// 当前会话标识符
    session_id: String,
    /// 会话级提供商覆盖；为空时跟随全局配置
    provider: Option<String>,
    /// 会话级模型覆盖；为空时跟随全局配置
    model: Option<String>,
    /// 已完成的执行上下文
    context: ContextSnapshot,
    /// 是否把配置写回磁盘（测试禁用，避免污染本机配置）
    persist_config: bool,
    /// 测试注入的模型构造器
    model_builder: Option<ModelBuilder>,
    /// 远程通知投影；`None` 时不产生通知。
    remote_tap: Option<RemoteTap>,
}

/// 一次运行或压缩所需的配置快照；准备阶段在运行时上消费。
struct RunSetup {
    model_options: HttpModelOptions,
    reviewer: Option<HttpModelOptions>,
    model_builder: Option<ModelBuilder>,
    builtin: BuiltinOptions,
    servers: Vec<McpServerConfig>,
    skill_dirs: Vec<std::path::PathBuf>,
    prefs: crate::config::FeaturePrefs,
    features: std::collections::BTreeMap<String, bool>,
    instructions: String,
    workspace: Vec<DirectoryGrant>,
    policy: ApprovalPolicy,
    auto_compact: bool,
}

impl Session {
    /// 构造会话；此时不创建运行时与代理
    pub fn new(config: Config, conversation: Entity<Conversation>) -> Self {
        let mut config = config;
        config.normalise();
        Self {
            config,
            conversation,
            runtime: None,
            run_id: 0,
            approval: None,
            pending: HashMap::new(),
            grants: Vec::new(),
            always_allow: Vec::new(),
            features: std::collections::BTreeMap::new(),
            ledger: UsageLedger::default(),
            estimate: None,
            window: None,
            compact: CompactState::Idle,
            last_run_ok: false,
            activity: None,
            status: Status::Idle,
            session_id: String::new(),
            provider: None,
            model: None,
            context: ContextSnapshot::default(),
            persist_config: true,
            model_builder: None,
            remote_tap: None,
        }
    }

    /// 当前会话标识符。
    #[allow(dead_code)]
    pub fn id(&self) -> &str {
        &self.session_id
    }

    /// 会话当前使用的提供商与模型；优先会话级覆盖，不可用时退回全局选择。
    pub fn selection(&self) -> Option<(&str, &str)> {
        if let (Some(provider), Some(model)) = (&self.provider, &self.model)
            && let Some(entry) = self.config.provider_named(provider)
            && entry.models.iter().any(|candidate| candidate.name == *model && candidate.enabled)
        {
            return Some((provider.as_str(), model.as_str()));
        }
        self.config.selection()
    }

    /// 运行前提缺失时的状态：缺少密钥或未选择模型。
    ///
    /// 以 [`Self::selection`] 的结果为准，避免预检与真正使用的模型不是同一个；
    /// 会话级提供商被删除或模型被停用时，selection 已经退回全局选择。
    fn blocking_reason(&self) -> Option<Status> {
        let Some((provider, _model)) = self.selection() else {
            return Some(config_blocking_reason(&self.config).unwrap_or(Status::Unselected));
        };
        match self.config.provider_named(provider) {
            Some(entry) if entry.is_configured() => None,
            _ => Some(Status::Unconfigured),
        }
    }

    /// 导出执行上下文，供会话文件保存。
    pub fn context(&self) -> &ContextSnapshot {
        &self.context
    }

    /// 用会话文件中的状态替换当前会话；代理在下一次运行前重建。
    pub fn load_state(&mut self, file: &SessionFile, cx: &mut Context<Self>) {
        self.retire_run(cx);
        self.session_id = file.id.clone();
        self.provider = file.provider.clone();
        self.model = file.model.clone();
        self.grants = file.grants.clone();
        self.always_allow = file.rules.clone();
        self.features = file.features.clone();
        self.context = file.context.clone();
        // 累计用量按存储值恢复；分模型明细缺失时保持缺失，不反向推测。
        self.ledger = UsageLedger::restore(file.usage, file.usage_by_model.clone());
        self.estimate = None;
        self.window = None;
        self.compact = if self.context.summary.is_some() {
            CompactState::Done
        } else {
            CompactState::Idle
        };
        self.status = Status::Idle;
        cx.notify();
    }

    /// 记住当前会话，供下次启动恢复。
    pub fn remember_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.config.storage.last_session == id {
            return;
        }
        self.config.storage.last_session = id.to_owned();
        if self.persist_config {
            let _ = self.config.save();
        }
        cx.notify();
    }

    /// 清空执行上下文、对话以外的会话状态保持不变。
    pub fn clear_context(&mut self, cx: &mut Context<Self>) {
        self.retire_run(cx);
        self.context = ContextSnapshot::default();
        self.ledger = UsageLedger::default();
        self.estimate = None;
        self.window = None;
        self.compact = CompactState::Idle;
        self.status = Status::Idle;
        cx.notify();
    }

    /// 设置是否把配置写回磁盘。
    pub fn set_config_persistence(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.persist_config = enabled;
        cx.notify();
    }

    /// 是否把配置写回磁盘；测试注入的会话不会污染真实配置。
    pub fn persists_config(&self) -> bool {
        self.persist_config
    }

    /// 替换模型构造器；供测试注入脚本模型。
    #[cfg(test)]
    pub fn set_model_builder(&mut self, builder: ModelBuilder, cx: &mut Context<Self>) {
        self.model_builder = Some(builder);
        cx.notify();
    }

    /// 注入远程通知投影；`None` 时不产生通知。
    pub fn set_remote_tap(&mut self, tap: Option<RemoteTap>, cx: &mut Context<Self>) {
        self.remote_tap = tap;
        cx.notify();
    }

    /// 当前细粒度活动文案。
    pub fn activity_label(&self) -> Option<&str> {
        self.activity.as_deref()
    }

    /// 远程状态快照：状态与活动文案。
    pub(crate) fn remote_status(&self) -> RemoteStatus {
        RemoteStatus {
            status: self.status,
            activity: self.activity.clone(),
        }
    }

    /// 把状态与活动文案变化推给远程端。
    fn publish_remote_status(&self) {
        if let Some(tap) = &self.remote_tap {
            tap.status(crate::remote::status_dto(self.status), self.activity.clone());
        }
    }

    /// 把用量与当前上下文推给远程端。
    fn publish_remote_usage(&self) {
        if let Some(tap) = &self.remote_tap {
            tap.usage_with_context(self.usage(), self.usage_by_model(), self.remote_context());
        }
    }

    /// 远程可见的上下文状态：不包含草稿、摘要正文或原始步骤。
    pub(crate) fn remote_context(&self) -> Option<remote::proto::dto::ContextDto> {
        let compact = self.compact.remote();
        let window = self.context_window();
        if self.estimate.is_none() && window.is_none() && compact.is_none() {
            return None;
        }
        Some(crate::remote::context_dto(self.session_id.clone(), self.estimate, window, compact))
    }

    /// 把一个运行事件投影为远程通知。
    fn publish_remote(&self, event: &Event, before: RemoteStatus) {
        let Some(tap) = &self.remote_tap else {
            return;
        };
        let step_text = match event {
            Event::Step(step) => render_step(step),
            _ => None,
        };
        crate::remote::project_event(tap, event, step_text);
        let after = self.remote_status();
        if before != after {
            tap.status(crate::remote::status_dto(after.status), after.activity);
        }
        if matches!(event, Event::Step(_) | Event::Budget(_))
            || matches!(event, Event::Activity(agent::Activity::ToolUsage { .. }))
        {
            self.publish_remote_usage();
        }
    }

    /// 当前运行状态
    pub fn status(&self) -> Status {
        self.status
    }

    /// 仅供测试：直接设置状态，用来构造「运行中」的界面场景。
    #[cfg(test)]
    pub(crate) fn set_status_for_test(&mut self, status: Status, cx: &mut Context<Self>) {
        self.status = status;
        cx.notify();
    }

    /// 当前配置
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 会话累计 **Token** 用量。
    pub fn usage(&self) -> TokenUsage {
        self.ledger.total()
    }

    /// 按模型拆分的 **Token** 用量。
    pub fn usage_by_model(&self) -> &std::collections::BTreeMap<String, TokenUsage> {
        self.ledger.by_model()
    }

    /// 最近一次提供商实报；会话恢复后没有内存实报时为空。
    pub fn latest_usage(&self) -> Option<TokenUsage> {
        self.ledger.latest().map(|(_, record)| record.usage)
    }

    /// 最近一次请求的估算输入 **Token**。
    pub fn context_estimate(&self) -> Option<u32> {
        self.estimate
    }

    /// 当前模型的上下文窗口；优先使用最近一次请求的实际值。
    pub fn context_window(&self) -> Option<u32> {
        self.window.or_else(|| {
            let (provider, model) = self.selection()?;
            let entry = self
                .config
                .provider_named(provider)?
                .models
                .iter()
                .find(|entry| entry.name == model)?;
            entry.limits.context_window.map(std::num::NonZeroU32::get)
        })
    }

    /// 手动压缩状态。
    pub fn compact_state(&self) -> CompactState {
        self.compact
    }

    /// 当前上下文是否已有可展示的摘要。
    pub fn has_summary(&self) -> bool {
        self.context.summary.is_some()
    }

    /// 当前摘要缓存；供桌面端展示覆盖范围与正文。
    pub fn summary(&self) -> Option<&SummaryCache> {
        self.context.summary.as_ref()
    }

    /// 最近一次运行是否正常完成。
    pub fn last_run_ok(&self) -> bool {
        self.last_run_ok
    }

    /// 状态栏展示文本：运行中优先显示当前活动。
    pub fn status_text(&self) -> String {
        match self.status {
            Status::Preparing | Status::Running => {
                self.activity.clone().unwrap_or_else(|| self.status.label().to_owned())
            }
            _ => self.status.label().to_owned(),
        }
    }

    /// 当前会话的目录授权
    pub fn grants(&self) -> &[DirectoryGrant] {
        &self.grants
    }

    /// 当前会话的「始终允许」规则
    pub fn always_allow(&self) -> &[AllowRule] {
        &self.always_allow
    }

    /// 替换目录授权；下一轮运行生效。
    pub fn set_grants(&mut self, grants: Vec<DirectoryGrant>, cx: &mut Context<Self>) {
        self.grants = grants;
        cx.notify();
    }

    /// 当前会话的功能状态集合。
    pub fn feature_overrides(&self) -> &std::collections::BTreeMap<String, bool> {
        &self.features
    }

    /// 解析功能当前是否启用：隐藏 → 禁用；会话记录优先；否则用全局默认值。
    pub fn feature_state(&self, kind: crate::config::FeatureKind, name: &str) -> bool {
        if kind == crate::config::FeatureKind::Tool
            && let Some(tool) = crate::config::MediaTool::from_tool_name(name)
            && !self.config.media.ready(&self.config, tool)
        {
            return false;
        }
        feature_selected(&self.config.feature_prefs, &self.features, kind, name)
    }

    /// 清除会话级覆盖，让全局默认值重新生效（用于重新显示功能）。
    pub fn clear_feature_override(
        &mut self,
        kind: crate::config::FeatureKind,
        name: &str,
        cx: &mut Context<Self>,
    ) {
        let key = format!("{}:{name}", kind.prefix());
        if self.features.remove(&key).is_some() {
            cx.notify();
        }
    }

    /// 设置会话级功能状态；与全局默认值相同时删除记录，让后续修改默认值立即生效。
    pub fn set_feature_state(
        &mut self,
        kind: crate::config::FeatureKind,
        name: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let key = format!("{}:{name}", kind.prefix());
        if enabled == self.config.feature_prefs.default_state(kind, name) {
            self.features.remove(&key);
        } else {
            self.features.insert(key, enabled);
        }
        cx.notify();
    }

    /// 替换「始终允许」规则；下一轮运行生效。
    #[allow(dead_code)]
    pub fn set_always_allow(&mut self, rules: Vec<AllowRule>, cx: &mut Context<Self>) {
        self.always_allow = rules;
        cx.notify();
    }

    /// 修改配置并立即生效；会按持久化开关写回配置文件。
    pub fn update_config(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Config)) {
        let mut config = self.config.clone();
        f(&mut config);
        config.normalise();
        if self.persist_config {
            let _ = config.save();
        }
        self.apply_config(config, cx);
    }

    /// 保存表单草稿，保留由远程页和会话切换独立维护的配置。
    pub(crate) fn apply_preferences(
        &mut self,
        mut draft: Config,
        cx: &mut Context<Self>,
    ) -> std::io::Result<()> {
        draft.remote = self.config.remote.clone();
        draft.storage.last_session = self.config.storage.last_session.clone();
        self.save_and_apply_config(draft, cx)
    }

    /// 在持久化成功后应用配置；测试会话不写入用户配置文件。
    pub(crate) fn save_and_apply_config(
        &mut self,
        mut config: Config,
        cx: &mut Context<Self>,
    ) -> std::io::Result<()> {
        config.normalise();
        if self.persists_config() {
            config.save()?;
        }
        self.apply_config(config, cx);
        Ok(())
    }

    /// 应用配置，并同步到已构建的代理
    pub fn apply_config(&mut self, config: Config, cx: &mut Context<Self>) {
        let mut config = config;
        config.normalise();
        self.config = config;
        // 配置可能改变了模型限制；下一次请求前不沿用旧的预算结果。
        self.estimate = None;
        self.window = None;
        if !self.status.is_busy()
            && self.blocking_reason().is_none()
            && matches!(self.status, Status::Unconfigured | Status::Unselected)
        {
            self.status = Status::Idle;
        }
        cx.notify();
    }

    /// 拉取指定提供商的模型列表；结果由调用方决定去向
    pub fn fetch_models(
        &mut self,
        provider: Provider,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<String>, String>> {
        if self.runtime.is_none() {
            match Runtime::new() {
                Ok(runtime) => self.runtime = Some(runtime),
                Err(error) => {
                    let reason = error.to_string();
                    return cx.spawn(async move |_, _| Err(reason));
                }
            }
        }
        // 列表接口不使用模型标识
        let options = options_of(&provider, "");
        let (sender, receiver) = tokio::sync::oneshot::channel();
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.handle().spawn(async move {
                let _ = sender.send(list_models(&options).await);
            });
        }

        cx.spawn(async move |_, _| match receiver.await {
            Ok(result) => result.map_err(|error| error.to_string()),
            Err(_) => Err("拉取任务被中断".to_owned()),
        })
    }

    /// 切换模型：更新配置；下一轮运行生效。
    /// 只切换当前会话使用的模型；全局默认模型在偏好里修改。
    pub fn select_model(&mut self, provider: &str, model: &str, cx: &mut Context<Self>) {
        let Some(entry) = self.config.provider_named(provider) else {
            return;
        };
        if !entry.models.iter().any(|candidate| candidate.name == model && candidate.enabled) {
            return;
        }
        self.provider = Some(provider.to_owned());
        self.model = Some(model.to_owned());
        self.estimate = None;
        self.window = None;
        cx.notify();
    }

    /// 请求停止当前运行；不抢占已经开始的工具，也不提前发布终态。
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &self.approval else {
            return;
        };
        if self.status == Status::Cancelling {
            return;
        }
        run.cancel();
        self.activity = None;
        self.status = Status::Cancelling;
        cx.notify();
        self.publish_remote_status();
    }

    /// 将决定交给待处理的人工审批；返回是否成功送达。
    pub fn resolve_approval(&self, id: &str, decision: ApprovalDecision) -> bool {
        if self.status == Status::Cancelling || !self.pending.get(id).is_some_and(|r| r.manual) {
            return false;
        }
        self.approval.as_ref().is_some_and(|approval| approval.resolve(id, decision))
    }

    /// 清空代理记忆，开始新的会话上下文
    #[allow(dead_code)]
    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.clear_context(cx);
    }

    /// 提交任务：空闲且具备运行前提时启动一次运行，否则只更新状态。
    ///
    /// 运行准备（构建模型、连接 MCP、装配工具）在运行时上异步完成，界面不会阻塞。
    pub fn submit(&mut self, task: String, cx: &mut Context<Self>) {
        if self.status.is_busy() {
            return;
        }
        if let Some(status) = self.blocking_reason() {
            self.status = status;
            cx.notify();
            return;
        }
        let Some(setup) = self.run_setup() else {
            self.status = Status::Failed;
            cx.notify();
            return;
        };
        let Some(runtime) = self.runtime_handle() else {
            self.status = Status::Failed;
            cx.notify();
            return;
        };
        let model_id = setup.model_options.model_id.clone();
        self.start_run(
            &runtime,
            model_id,
            task,
            move |run, events| assemble(setup, run, events),
            cx,
        );
    }

    /// 汇总一次运行或压缩所需的配置快照。
    fn run_setup(&self) -> Option<RunSetup> {
        let model_options = self.model_options()?;
        // 会话级启停：隐藏的功能不加载，其余按「会话记录 → 全局默认值」解析。
        let servers: Vec<McpServerConfig> = self
            .config
            .mcp_servers
            .iter()
            .filter(|server| self.feature_state(FeatureKind::Mcp, &server.name))
            .cloned()
            .map(|mut server| {
                // 会话级状态已经过滤过；`enabled` 只是旧配置字段，连接时不再参与判断。
                server.enabled = true;
                server
            })
            .collect();
        Some(RunSetup {
            model_options,
            reviewer: self.reviewer_options(),
            model_builder: self.model_builder.clone(),
            builtin: self.builtin_options(),
            servers,
            skill_dirs: self.config.skill_dirs(),
            prefs: self.config.feature_prefs.clone(),
            features: self.features.clone(),
            // 通用提示词：跟随系统提示进入上下文，每次运行重建一次。
            instructions: self.config.ui.system_prompt.trim().to_owned(),
            // 工作区是会话级授权：每次运行重建代理时告诉模型当前目录边界。
            workspace: self.grants.clone(),
            policy: self.approval_policy(),
            auto_compact: self.config.auto_compact,
        })
    }

    /// 取得运行时会话；首次使用时创建。
    fn runtime_handle(&mut self) -> Option<Handle> {
        if let Some(runtime) = &self.runtime {
            return Some(runtime.handle().clone());
        }
        Runtime::new().ok().map(|runtime| self.runtime.insert(runtime).handle().clone())
    }

    /// 手动压缩已省略的历史前缀；空闲时可调用。
    ///
    /// `regenerate` 为真时丢弃已有摘要后重新生成。返回是否已开始压缩。
    pub fn compact_context(&mut self, regenerate: bool, cx: &mut Context<Self>) -> bool {
        if self.status.is_busy() {
            return false;
        }
        if let Some(status) = self.blocking_reason() {
            self.status = status;
            cx.notify();
            return false;
        }
        let Some(setup) = self.run_setup() else {
            self.status = Status::Failed;
            cx.notify();
            return false;
        };
        let Some(runtime) = self.runtime_handle() else {
            self.status = Status::Failed;
            cx.notify();
            return false;
        };

        self.run_id += 1;
        let id = self.run_id;
        let handle = ApprovalHandle::new();
        self.approval = Some(handle.clone());
        self.pending.clear();
        self.status = Status::Preparing;
        self.compact = CompactState::Running;
        self.last_run_ok = false;
        self.activity = Some("压缩上下文…".to_owned());
        self.ledger.begin_run(id);
        cx.notify();
        self.publish_remote_status();
        self.publish_remote_usage();

        let context = self.context.clone();
        let worker = handle.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let run = runtime.spawn(async move {
            let prepare = assemble(setup, worker.clone(), sender.clone());
            let mut agent = match during_preparation(&worker, prepare).await {
                None => return (context, Err("压缩已取消".to_owned())),
                Some(Err(error)) => return (context, Err(error)),
                Some(Ok(agent)) => agent,
            };
            agent.restore_context(context);
            let result = agent.compact(&worker.token(), regenerate).await;
            agent.close_events();
            let snapshot = agent.snapshot();
            (
                snapshot,
                result
                    .map(|changed| {
                        if changed {
                            CompactState::Done
                        } else {
                            CompactState::Unchanged
                        }
                    })
                    .map_err(|error| error.to_string()),
            )
        });

        cx.spawn(async move |this, cx| {
            while let Some(event) = receiver.recv().await {
                if this
                    .update(cx, |session, cx| session.receive_compaction(id, &event, cx))
                    .is_err()
                {
                    handle.cancel();
                    return;
                }
            }
            let (snapshot, result) = match run.await {
                Ok((snapshot, result)) => (snapshot, result),
                Err(error) => (ContextSnapshot::default(), Err(format!("压缩任务中断：{error}"))),
            };
            this.update(cx, |session, cx| session.finish_compaction(id, snapshot, result, cx)).ok();
        })
        .detach();
        true
    }

    /// 压缩任务只接收实耗与预算事件；不写入对话区。
    fn receive_compaction(&mut self, id: u64, event: &Event, cx: &mut Context<Self>) {
        if !self.owns_run(id) {
            return;
        }
        match event {
            Event::Usage(record) => {
                if self.ledger.apply(id, record) {
                    self.publish_remote_usage();
                    cx.notify();
                }
            }
            Event::Budget(budget) => {
                self.estimate = Some(budget.input_tokens);
                self.window = budget.context_window;
                cx.notify();
            }
            _ => {}
        }
    }

    /// 提交压缩结果；失败时保留原有上下文与摘要。
    fn finish_compaction(
        &mut self,
        id: u64,
        snapshot: ContextSnapshot,
        result: Result<CompactState, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.owns_run(id) {
            return;
        }
        self.approval = None;
        if result.is_ok() {
            self.context = snapshot;
        }
        self.compact = result.as_ref().map_or(CompactState::Failed, |state| *state);
        self.ledger.finish_run(id);
        self.close_pending(cx);
        self.status = if result.is_ok() {
            Status::Idle
        } else {
            Status::Failed
        };
        self.activity = None;
        self.publish_remote_usage();
        self.publish_remote_status();
        cx.notify();
    }

    /// 准备、事件订阅和收尾共享本轮身份。只有准备工作可以整体丢弃。
    fn start_run<P, F>(
        &mut self,
        runtime: &Handle,
        _model: String,
        task: String,
        prepare: P,
        cx: &mut Context<Self>,
    ) where
        P: FnOnce(ApprovalHandle, UnboundedSender<Event>) -> F + Send + 'static,
        F: Future<Output = Result<Agent<Box<dyn Model>>, String>> + Send + 'static,
    {
        self.run_id += 1;
        let id = self.run_id;
        self.ledger.begin_run(id);
        let handle = ApprovalHandle::new();
        self.approval = Some(handle.clone());
        self.pending.clear();
        self.status = Status::Preparing;
        self.last_run_ok = false;
        self.compact = CompactState::Idle;
        self.activity = Some("连接中…".to_owned());
        cx.notify();
        self.publish_remote_status();

        let context = self.context.clone();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let worker = handle.clone();
        let run = runtime.spawn(async move {
            let prepare = async { prepare(worker.clone(), sender.clone()).await };
            let mut agent = match during_preparation(&worker, prepare).await {
                None => return (context, Ok(RunState::Cancelled)),
                Some(Err(error)) => return (context, Err(error)),
                Some(Ok(agent)) => agent,
            };
            agent.restore_context(context);
            let result = agent
                .run_with_cancel(task, &worker.token(), move |event| {
                    let _ = sender.send(event);
                })
                .await;
            agent.close_events();
            (agent.snapshot(), result.map(|run| run.state).map_err(|error| error.to_string()))
        });

        cx.spawn(async move |this, cx| {
            while let Some(event) = receiver.recv().await {
                if this.update(cx, |session, cx| session.receive(id, &event, cx)).is_err() {
                    handle.cancel();
                    return;
                }
            }
            let (snapshot, result) = match run.await {
                Ok((snapshot, result)) => (Some(snapshot), result),
                Err(error) => (None, Err(format!("运行任务中断：{error}"))),
            };
            this.update(cx, |session, cx| session.finish(id, snapshot, result, cx)).ok();
        })
        .detach();
    }

    /// 最近启动的轮次；订阅者可用它和会话 ID 判断终态是否仍属于当前对话。
    pub(crate) fn run_id(&self) -> u64 {
        self.run_id
    }

    fn owns_run(&self, id: u64) -> bool {
        self.approval.is_some() && self.run_id() == id
    }

    fn receive(&mut self, id: u64, event: &Event, cx: &mut Context<Self>) {
        if !self.owns_run(id) {
            return;
        }
        // 实报不进入对话与远程消息流，只更新累计用量与上下文。
        if let Event::Usage(record) = event {
            if self.ledger.apply(id, record) {
                self.publish_remote_usage();
                cx.notify();
            }
            return;
        }
        // 停止前已展示的审批仍接收真实结论；队列中尚未展示的请求不再产生按钮。
        if self.status == Status::Cancelling {
            match event {
                Event::Activity(agent::Activity::ApprovalRequested(_)) => return,
                Event::Activity(agent::Activity::ApprovalResolved {
                    id,
                    ..
                }) if !self.pending.contains_key(id) => return,
                _ => {}
            }
        }
        let before = self.remote_status();
        apply(&self.conversation, event, cx);
        self.handle_effect(event, cx);
        if self.status == Status::Cancelling {
            self.activity = None;
        }
        self.publish_remote(event, before);
    }

    /// 根据事件更新会话状态与挂起表。
    fn handle_effect(&mut self, event: &Event, cx: &mut Context<Self>) {
        if let Event::Budget(budget) = event {
            self.estimate = Some(budget.input_tokens);
            self.window = budget.context_window;
        }
        if self.status == Status::Preparing {
            self.status = Status::Running;
            if self.activity.as_deref().is_none_or(|value| value == "连接中…") {
                self.activity = Some("思考中…".to_owned());
            }
        }
        if let Event::Step(_) = event {
            self.activity = Some("思考中…".to_owned());
        }
        if let Event::Activity(activity) = event {
            match activity {
                agent::Activity::Thinking {
                    ..
                }
                | agent::Activity::ReasoningDelta(_) => {
                    self.activity = Some("思考中…".to_owned());
                }
                agent::Activity::ToolStarted {
                    call,
                    ..
                } => {
                    self.activity = Some(format!("调用 {} 中…", call.name));
                }
                agent::Activity::ToolFinished {
                    ..
                } => {
                    self.activity = Some("整理结果…".to_owned());
                }
                agent::Activity::ApprovalRequested(request) => {
                    self.pending.insert(request.id.clone(), request.clone());
                    if request.manual {
                        self.status = Status::AwaitingApproval;
                    } else {
                        self.activity = Some("AI 审核中…".to_owned());
                    }
                }
                agent::Activity::ApprovalResolved {
                    id,
                    decision,
                    ..
                } => {
                    let request = self.pending.remove(id);
                    if *decision == ApprovalDecision::AllowAlways
                        && self.status != Status::Cancelling
                        && let Some(request) = request.filter(|request| request.manual)
                        && let Some(rule) = allow_rule_for(&request)
                        && !self.always_allow.contains(&rule)
                    {
                        self.always_allow.push(rule);
                    }
                    if self.status == Status::AwaitingApproval && self.pending.is_empty() {
                        self.status = Status::Running;
                    }
                    self.activity = Some("继续运行…".to_owned());
                }
                agent::Activity::SkillLoaded {
                    name,
                } => {
                    self.activity = Some(format!("加载技能 {name}…"));
                }
                agent::Activity::PlanStarted {
                    ..
                } => {
                    self.activity = Some("规划中…".to_owned());
                }
                agent::Activity::PlanFinished {
                    ..
                } => {
                    self.activity = Some("执行计划…".to_owned());
                }
                agent::Activity::Images(_) => {}
                agent::Activity::ToolUsage {
                    ..
                } => {
                    // 用量由 `Event::Usage` 记账；这条活动只用于界面提示。
                }
            }
        }
        cx.notify();
    }

    /// 审核模型选项：复用当前模型，或单独指定。
    fn reviewer_options(&self) -> Option<HttpModelOptions> {
        let reviewer = &self.config.approval.reviewer;
        if reviewer.use_current || reviewer.provider.trim().is_empty() {
            return self.model_options();
        }
        if reviewer.model.trim().is_empty() {
            return self.model_options();
        }
        let Some(provider) = self.config.provider_named(reviewer.provider.trim()) else {
            // 单独指定的提供商被删掉时退回当前模型，而不是让审核模型凭空消失。
            tracing::warn!(
                "审核模型 {} · {} 已不存在，退回当前对话模型",
                reviewer.provider,
                reviewer.model
            );
            return self.model_options();
        };
        Some(options_of(provider, reviewer.model.trim()))
    }

    /// 组装本次运行的审核策略。
    fn approval_policy(&self) -> ApprovalPolicy {
        let mut grants = self.grants.clone();
        // Skill 目录始终以只读方式授权，正文与资源不需要逐次审批。
        for dir in self.config.skill_dirs() {
            grants.push(DirectoryGrant::new(dir, agent::tool::Access::Read));
        }
        ApprovalPolicy {
            mode: self.config.approval.mode,
            grants,
            allow_network: self.config.approval.allow_network,
            rules: self.always_allow.clone(),
            base_dir: None,
        }
    }

    /// 组装本次运行的工具选项。
    fn builtin_options(&self) -> BuiltinOptions {
        let search = self.search_options();
        // 内置工具按会话级状态禁用；隐藏的工具也视为禁用。
        let mut names: Vec<String> = builtin_tools(&BuiltinOptions::default())
            .iter()
            .map(|tool| tool.spec().name.clone())
            .collect();
        // 搜索与生成工具只在配置后注册，这里单独补上它们的开关。
        for name in [
            "web_search",
            agent::tools::media::GENERATE_IMAGE,
            agent::tools::media::GENERATE_VIDEO,
            agent::tools::media::GENERATE_MUSIC,
        ] {
            if !names.iter().any(|existing| existing == name) {
                names.push(name.to_owned());
            }
        }
        let disabled: Vec<String> =
            names.into_iter().filter(|name| !self.feature_state(FeatureKind::Tool, name)).collect();
        BuiltinOptions {
            search,
            disabled,
            image: self.image_options(),
            image_job: self.image_job_options(),
            video: self.job_options(crate::config::MediaTool::Video),
            music: self.job_options(crate::config::MediaTool::Music),
        }
    }

    /// 绘图工具配置（OpenAI 兼容同步接口）；百炼与显式轮询配置走异步。
    fn image_options(&self) -> Option<ImageOptions> {
        let media = &self.config.media.image;
        if !media.is_configured() {
            return None;
        }
        let provider = self.config.provider_named(media.provider.trim())?;
        if !provider.is_configured() {
            return None;
        }
        if is_dashscope(provider) || !media.poll_url.trim().is_empty() {
            return None;
        }
        let endpoint = if media.endpoint.trim().is_empty() {
            format!("{}/images/generations", provider.endpoint().trim_end_matches('/'))
        } else {
            media.endpoint.trim().to_owned()
        };
        let mut headers = provider.headers.clone();
        for (key, value) in &media.headers {
            headers.insert(key.clone(), value.clone());
        }
        Some(ImageOptions {
            endpoint,
            api_key: provider.api_key.clone(),
            model: media.model.clone(),
            headers,
        })
    }

    /// 异步绘图配置：百炼原生接口或显式轮询配置。
    fn image_job_options(&self) -> Option<JobOptions> {
        let media = &self.config.media.image;
        if !media.is_configured() {
            return None;
        }
        let provider = self.config.provider_named(media.provider.trim())?;
        let dashscope = is_dashscope(provider);
        if !dashscope && media.poll_url.trim().is_empty() {
            return None;
        }
        let defaults = dashscope.then(|| dashscope_image_defaults(provider, &media.model));
        Some(self.media_job(provider, media, "AI 绘图", defaults))
    }

    /// 视频 / 音乐任务配置。
    fn job_options(&self, kind: crate::config::MediaTool) -> Option<JobOptions> {
        let media = self.config.media.tool(kind);
        if !media.is_configured() {
            return None;
        }
        let provider = self.config.provider_named(media.provider.trim())?;
        let dashscope = is_dashscope(provider);
        if media.endpoint.trim().is_empty() && !dashscope {
            return None;
        }
        let defaults = if dashscope && matches!(kind, crate::config::MediaTool::Video) {
            Some(dashscope_video_defaults(provider, &media.model))
        } else {
            None
        };
        Some(self.media_job(provider, media, kind.label(), defaults))
    }

    /// 由配置与默认适配器组装异步任务选项。
    fn media_job(
        &self,
        provider: &Provider,
        media: &crate::config::MediaToolConfig,
        name: &str,
        defaults: Option<MediaDefaults>,
    ) -> JobOptions {
        let mut headers = provider.headers.clone();
        for (key, value) in &media.headers {
            headers.insert(key.clone(), value.clone());
        }
        let (endpoint, poll_url, body, id_path, status_path, done_value, result_path) =
            match defaults {
                Some(defaults) => {
                    headers.insert("X-DashScope-Async".to_owned(), "enable".to_owned());
                    (
                        if media.endpoint.trim().is_empty() {
                            defaults.endpoint
                        } else {
                            media.endpoint.trim().to_owned()
                        },
                        if media.poll_url.trim().is_empty() {
                            defaults.poll_url
                        } else {
                            media.poll_url.trim().to_owned()
                        },
                        media.body_template.clone().or(Some(defaults.body)),
                        defaults.id_path,
                        defaults.status_path,
                        defaults.done_value,
                        defaults.result_path,
                    )
                }
                None => (
                    media.endpoint.trim().to_owned(),
                    media.poll_url.clone(),
                    media.body_template.clone(),
                    media.id_path.clone(),
                    media.status_path.clone(),
                    media.done_value.clone(),
                    media.result_path.clone(),
                ),
            };
        JobOptions {
            name: name.to_owned(),
            endpoint,
            api_key: provider.api_key.clone(),
            model: media.model.clone(),
            body_template: body,
            poll_url,
            id_path,
            status_path,
            done_value,
            result_path,
            interval: std::time::Duration::from_millis(media.interval_ms.max(200)),
            timeout: std::time::Duration::from_secs(media.timeout_s.max(5)),
            headers,
        }
    }

    /// 由搜索设置与提供商推导搜索接口配置。
    fn search_options(&self) -> Option<SearchOptions> {
        let search = &self.config.search;
        if !search.enabled {
            return None;
        }
        let provider = if search.provider.trim().is_empty() {
            self.config.provider()?
        } else {
            self.config.provider_named(search.provider.trim())?
        };
        let endpoint = if search.endpoint.trim().is_empty() {
            format!("{}/tools/search", provider.endpoint().trim_end_matches('/'))
        } else {
            search.endpoint.trim().to_owned()
        };
        let api_key = if search.api_key.trim().is_empty() {
            provider.api_key.clone()
        } else {
            search.api_key.trim().to_owned()
        };
        Some(SearchOptions {
            endpoint,
            api_key,
            max_results: search.max_results,
        })
    }

    /// 由当前配置构造模型选项；缺少提供商或模型时返回 [`None`]
    fn model_options(&self) -> Option<HttpModelOptions> {
        let (provider, model) = self.selection()?;
        let provider = self.config.provider_named(provider)?;
        Some(options_of(provider, model))
    }

    /// 先消费完本轮事件，再一次性提交快照、用量和终态。已提交的答案不受迟到停止影响。
    fn finish(
        &mut self,
        id: u64,
        snapshot: Option<ContextSnapshot>,
        result: Result<RunState, String>,
        cx: &mut Context<Self>,
    ) {
        if !self.owns_run(id) {
            return;
        }
        self.approval = None;
        if let Some(snapshot) = snapshot {
            self.context = snapshot;
        }
        // 自动压缩可能在运行中生成摘要；终态据此展示已压缩状态。
        if self.context.summary.is_some() {
            self.compact = CompactState::Done;
        }
        // 实耗已在事件泵排空时入账；终态不再从步骤或上下文反算。
        self.ledger.finish_run(id);
        self.close_pending(cx);
        let note = match &result {
            Ok(RunState::Cancelled) => Some("（已取消）".to_owned()),
            Ok(_) => None,
            Err(error) => Some(format!("运行失败：{error}")),
        };
        self.conversation.update(cx, |conversation, cx| {
            conversation.end_stream();
            conversation.end_reasoning(cx);
            if let Some(text) = &note {
                conversation.push(ChatRole::Assistant, text.clone(), cx);
            }
        });
        if let Some(text) = note
            && let Some(tap) = &self.remote_tap
        {
            tap.publish(remote::Notification::MessageCompleted(
                remote::proto::notify::MessageCompleted {
                    text: Some(text),
                },
            ));
        }
        self.publish_remote_usage();
        self.publish_finished(result, cx);
    }

    /// 仅处理已展示而没有收到结论的审批（例如运行任务异常退出）。
    fn close_pending(&mut self, cx: &mut Context<Self>) {
        for id in std::mem::take(&mut self.pending).into_keys() {
            let event = Event::Activity(agent::Activity::ApprovalResolved {
                id,
                decision: ApprovalDecision::Deny,
                reason: "运行已结束".to_owned(),
            });
            apply(&self.conversation, &event, cx);
            if let Some(tap) = &self.remote_tap {
                crate::remote::project_event(tap, &event, None);
            }
        }
    }

    /// 显式清空或替换上下文时交还本轮的界面所有权；旧任务仍可收集已启动工具的结果，
    /// 但不能把旧快照或取消提示写进替换后的对话。
    fn retire_run(&mut self, cx: &mut Context<Self>) {
        self.last_run_ok = false;
        self.activity = None;
        if let Some(run) = self.approval.take() {
            run.cancel();
            self.close_pending(cx);
            self.publish_finished(Ok(RunState::Cancelled), cx);
        }
    }

    fn publish_finished(&mut self, result: Result<RunState, String>, cx: &mut Context<Self>) {
        self.status = if result.is_ok() {
            Status::Idle
        } else {
            Status::Failed
        };
        self.activity = None;
        self.last_run_ok = matches!(result, Ok(RunState::Success | RunState::MaxSteps));
        self.publish_remote_status();
        cx.emit(RunFinished {
            session_id: self.session_id.clone(),
            run_id: self.run_id,
            result,
        });
        cx.notify();
    }
}

/// 只对可以安全丢弃的准备工作使用；连接或枚举 MCP 一直没有响应也能结束等待。
async fn during_preparation<F: Future>(run: &ApprovalHandle, prepare: F) -> Option<F::Output> {
    let token = run.token();
    tokio::select! {
        biased;
        () = token.cancelled() => None,
        result = prepare => (!token.is_cancelled()).then_some(result),
    }
}

fn feature_selected(
    prefs: &crate::config::FeaturePrefs,
    overrides: &std::collections::BTreeMap<String, bool>,
    kind: FeatureKind,
    name: &str,
) -> bool {
    prefs.is_visible(kind, name)
        && overrides
            .get(&format!("{}:{name}", kind.prefix()))
            .copied()
            .unwrap_or_else(|| prefs.default_state(kind, name))
}

/// 装配运行所需的代理；主模型、审核模型与摘要共用同一实耗计量器。
async fn assemble(
    setup: RunSetup,
    handle: ApprovalHandle,
    events: UnboundedSender<Event>,
) -> Result<Agent<Box<dyn Model>>, String> {
    let RunSetup {
        model_options,
        reviewer,
        model_builder,
        builtin,
        servers,
        skill_dirs,
        prefs,
        features,
        instructions,
        workspace,
        policy,
        auto_compact,
    } = setup;
    let skills = tokio::task::spawn_blocking(move || {
        skill::discover(&skill_dirs)
            .into_iter()
            .filter(|s| feature_selected(&prefs, &features, FeatureKind::Skill, &s.name))
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| format!("读取技能目录失败：{error}"))?;

    let meter = RunMeter::new({
        let events = events.clone();
        move |record| {
            let _ = events.send(Event::Usage(record));
        }
    });
    let reported = model_options.model_id.clone();
    let model = match model_builder {
        Some(builder) => builder(),
        None => agent::model::openai::build_model(model_options),
    };
    let model = meter.wrap_as(model, reported);
    let mut gate = PolicyGate::new(policy, handle.clone(), Some(events));
    if let Some(options) = reviewer {
        let reviewer_id = options.model_id.clone();
        gate = gate
            .with_reviewer(meter.wrap_as(agent::model::openai::build_model(options), reviewer_id));
    }
    let tools = prepare_tools(&handle, &builtin, &servers, &skills).await;
    let mut agent = Agent::new(model, tools)
        .map_err(|error| error.to_string())?
        .with_skills(skills)
        .with_workspace(workspace)
        .with_approval_gate(Arc::new(gate))
        .with_auto_compact(auto_compact)
        .with_meter(meter);
    if !instructions.is_empty() {
        agent = agent.with_instructions(instructions);
    }
    Ok(agent)
}

/// 装配本次运行的工具：内置工具 + 已连接的 MCP 工具。
async fn prepare_tools(
    run: &ApprovalHandle,
    options: &BuiltinOptions,
    servers: &[McpServerConfig],
    skills: &[Skill],
) -> agent::tool::ToolSet {
    let mut tools = builtin_tools(options);
    if !skills.is_empty() {
        let _ = tools.insert(LoadSkillTool::new(skills.to_vec()));
    }
    for server in servers {
        if run.is_cancelled() {
            break;
        }
        let connected = agent::mcp::connect(std::slice::from_ref(server)).await;
        for tool in connected.tools {
            let _ = tools.insert(tool);
        }
        for status in connected.statuses {
            if !status.connected {
                tracing::warn!("MCP 服务器 {} 不可用：{:?}", status.name, status.error);
            }
        }
    }
    tools
}

/// 运行前提缺失时的状态：缺少密钥或未选择模型。
fn config_blocking_reason(config: &Config) -> Option<Status> {
    if !config.provider().is_some_and(Provider::is_configured) {
        return Some(Status::Unconfigured);
    }
    if config.model().is_none() {
        return Some(Status::Unselected);
    }
    None
}

/// 百炼原生异步任务的默认字段。
struct MediaDefaults {
    endpoint: String,
    poll_url: String,
    body: serde_json::Value,
    id_path: String,
    status_path: String,
    done_value: String,
    result_path: String,
}

/// 是否百炼（DashScope）提供商。
fn is_dashscope(provider: &Provider) -> bool {
    provider.endpoint().contains("dashscope.aliyuncs.com")
}

/// 接口的服务根地址（scheme + host）。
fn service_root(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    let Some(scheme) = trimmed.find("://") else {
        return trimmed.to_owned();
    };
    let rest = &trimmed[scheme + 3..];
    match rest.find('/') {
        Some(path) => trimmed[..scheme + 3 + path].to_owned(),
        None => trimmed.to_owned(),
    }
}

/// 百炼文生图默认适配。
fn dashscope_image_defaults(provider: &Provider, model: &str) -> MediaDefaults {
    let root = service_root(&provider.endpoint());
    MediaDefaults {
        endpoint: format!("{root}/api/v1/services/aigc/text2image/image-synthesis"),
        poll_url: format!("{root}/api/v1/tasks/{{{{id}}}}"),
        body: serde_json::json!({
            "model": model,
            "input": { "prompt": "{{prompt}}" },
            "parameters": { "size": "1024*1024", "n": 1 },
        }),
        id_path: "output.task_id".to_owned(),
        status_path: "output.task_status".to_owned(),
        done_value: "SUCCEEDED".to_owned(),
        result_path: "output.results.0.url".to_owned(),
    }
}

/// 百炼文生视频默认适配。
fn dashscope_video_defaults(provider: &Provider, model: &str) -> MediaDefaults {
    let root = service_root(&provider.endpoint());
    MediaDefaults {
        endpoint: format!("{root}/api/v1/services/aigc/video-generation/video-synthesis"),
        poll_url: format!("{root}/api/v1/tasks/{{{{id}}}}"),
        body: serde_json::json!({
            "model": model,
            "input": { "prompt": "{{prompt}}" },
            "parameters": { "size": "1280*720" },
        }),
        id_path: "output.task_id".to_owned(),
        status_path: "output.task_status".to_owned(),
        done_value: "SUCCEEDED".to_owned(),
        result_path: "output.video_url".to_owned(),
    }
}

/// 由服务商与模型标识构造模型选项。
fn options_of(provider: &Provider, model: &str) -> HttpModelOptions {
    let entry = provider.models.iter().find(|entry| entry.name == model);
    let mut options = HttpModelOptions::new(model.to_owned(), provider.api_key.clone())
        .base_url(provider.endpoint())
        .tool_choice(provider.tool_choice)
        .protocol(provider.protocol)
        .headers(provider.headers.clone());
    for (key, value) in &provider.extra_body {
        options = options.extra(key.clone(), value.clone());
    }
    if let Some(max_tokens) = provider.max_tokens {
        options = options.max_tokens(max_tokens);
    }
    // 按模型声明的输入模态裁剪消息，纯文本模型不会被塞进图片或音频块。
    if let Some(entry) = entry {
        options = options.input_modalities(entry.input.clone()).limits(entry.limits);
    }
    options
}

/// 把运行事件应用到对话区。
fn apply<C: AppContext>(conversation: &Entity<Conversation>, event: &Event, cx: &mut C) {
    match event {
        Event::Delta(text) => {
            conversation
                .update(cx, |conversation, cx| conversation.stream(ChatRole::Assistant, text, cx));
        }
        Event::Step(step) => {
            let text = render_step(step);
            conversation.update(cx, |conversation, cx| {
                conversation.end_stream();
                if let Some(text) = text {
                    conversation.push(ChatRole::Assistant, text, cx);
                }
            });
        }
        Event::Activity(activity) => {
            apply_activity(conversation, activity, cx);
        }
        // 用量与预算不产生对话内容；分别由会话账本与状态栏消费。
        Event::Usage(_) | Event::Budget(_) => {}
    }
}

/// 把一条细粒度活动应用到对话区。
fn apply_activity<C: AppContext>(
    conversation: &Entity<Conversation>,
    activity: &agent::Activity,
    cx: &mut C,
) {
    use agent::Activity;
    match activity {
        Activity::ReasoningDelta(text) => {
            conversation.update(cx, |conversation, cx| conversation.reasoning(text, cx));
        }
        Activity::ToolStarted {
            call,
            ..
        } => {
            conversation.update(cx, |conversation, cx| {
                conversation.end_reasoning(cx);
                conversation.end_stream();
                conversation.tool_activity(
                    call.id.clone(),
                    call.name.clone(),
                    compact(&call.arguments),
                    cx,
                );
            });
        }
        Activity::ToolFinished {
            call_id,
            ok,
            preview,
            elapsed_ms,
            ..
        } => {
            conversation.update(cx, |conversation, cx| {
                conversation.finish_activity(call_id, *ok, preview.clone(), *elapsed_ms, cx);
            });
        }
        Activity::ApprovalRequested(request) => {
            conversation.update(cx, |conversation, cx| {
                conversation.approval_requested(request, cx);
            });
        }
        Activity::ApprovalResolved {
            id,
            decision,
            reason,
        } => {
            conversation.update(cx, |conversation, cx| {
                conversation.approval_resolved(id, *decision, reason.clone(), cx);
            });
        }
        Activity::Images(paths) => {
            conversation.update(cx, |conversation, cx| {
                conversation.push_images(paths, cx);
            });
        }
        Activity::PlanFinished {
            plan,
            ..
        } => {
            conversation.update(cx, |conversation, cx| conversation.plan(plan.clone(), cx));
        }
        // 这些活动只由活动卡片展示，对话区不追加文本。
        Activity::ToolUsage {
            ..
        }
        | Activity::Thinking {
            ..
        }
        | Activity::PlanStarted {
            ..
        }
        | Activity::SkillLoaded {
            ..
        } => {}
    }
}

/// 把 JSON 参数压成一行摘要。
pub(crate) fn compact(value: &Value) -> String {
    let text = value.to_string();
    agent::text::truncate(&text, 400)
}

/// 步骤文本的行分隔：Markdown 硬换行，逐行保留，避免被解析器折叠为一段
const LINE_BREAK: &str = "  \n";

/// 把一个记忆步骤渲染为对话文本；无需展示的步骤返回 [`None`]
///
/// 工具调用与计划由活动卡片实时展示，这里只负责兜底答案与步骤级错误。
pub(crate) fn render_step(step: &Step) -> Option<String> {
    match step {
        // 任务文本已由输入区写入对话
        Step::Task(_) => None,
        // 最终答案由产出它的动作步骤展示
        Step::FinalAnswer(_) => None,
        // 计划由活动卡片展示
        Step::Planning(_) => None,
        Step::Action(step) => {
            let mut lines = Vec::new();
            if let Some(error) = &step.error {
                lines.push(format!("错误 {error}"));
            }
            if step.is_final_answer
                && let Some(output) = &step.output
                && !answer_was_streamed(step)
            {
                // 最终答案是模型给出的 Markdown，与标题分行后按 Markdown 渲染
                lines.push(format!("最终答案：{LINE_BREAK}{}", render_value(output)));
            }
            (!lines.is_empty()).then(|| lines.join(LINE_BREAK))
        }
    }
}

/// 模型直接用文本作答时，答案已经随流式增量显示在对话里，不再重复一遍。
fn answer_was_streamed(step: &agent::memory::ActionStep) -> bool {
    step.model_output.as_ref().is_some_and(|message| {
        message.content.iter().any(|block| match block {
            agent::message::ContentBlock::Text(text) => !text.trim().is_empty(),
            agent::message::ContentBlock::Image(_) | agent::message::ContentBlock::Audio(_) => {
                false
            }
        })
    })
}

/// 渲染工具输出：字符串直接使用，其余使用 **JSON** 文本
fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod cancellation_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use agent::approval::{ApprovalDecision, ApprovalMode, ApprovalPolicy, PolicyGate};
    use agent::error::ModelError;
    use agent::message::{Message, StreamDelta, ToolCall};
    use agent::metrics::TokenUsage;
    use agent::model::{GenerateRequest, Model};
    use agent::runtime::persist::ContextSnapshot;
    use agent::tool::{InputType, Tool, ToolEffect, ToolFuture, ToolSet, ToolSpec};
    use agent::{Agent, Event, RunState};
    use gpui_kit::{AppContext as _, Context, TestAppContext};
    use remote::Notification;
    use remote::proto::dto::SessionStatusDto;
    use tokio::runtime::Runtime;
    use tokio::sync::Notify;
    use tokio::sync::mpsc::{self, UnboundedSender};

    use serde_json::Value;

    use super::{RunFinished, Session, Status};
    use crate::config::Config;
    use crate::remote::RemoteBridge;
    use crate::ui::conversation::Conversation;

    enum ScriptedModel {
        Reply(Message, Arc<AtomicUsize>),
        Wait(UnboundedSender<()>),
    }

    #[async_trait::async_trait]
    impl Model for ScriptedModel {
        fn model_id(&self) -> &str {
            "scripted"
        }

        async fn generate(
            &self,
            _: GenerateRequest,
            on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<Message, ModelError> {
            match self {
                Self::Wait(entered) => {
                    entered.send(()).expect("等待审核模型");
                    std::future::pending().await
                }
                Self::Reply(reply, count) => {
                    assert_eq!(count.fetch_add(1, Ordering::SeqCst), 0, "多余的模型请求");
                    if let [agent::message::ContentBlock::Text(text)] = reply.content.as_slice() {
                        on_delta(StreamDelta {
                            content: Some(text.clone()),
                            ..Default::default()
                        });
                    }
                    Ok(reply.clone())
                }
            }
        }
    }

    struct CountTool {
        spec: ToolSpec,
        count: Arc<AtomicUsize>,
        pause: Option<(UnboundedSender<()>, Arc<Notify>)>,
    }

    impl Tool for CountTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn invoke<'a>(&'a self, _: &'a serde_json::Map<String, Value>) -> ToolFuture<'a> {
            Box::pin(async move {
                self.count.fetch_add(1, Ordering::SeqCst);
                if let Some((entered, release)) = &self.pause {
                    entered.send(()).expect("等待工具");
                    release.notified().await;
                }
                Ok("completed".into())
            })
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        Preparation,
        Manual,
        Reviewer,
        LastTool,
        Answer,
    }

    #[gpui_kit::test]
    fn stops_close_the_current_run_once_on_both_projections(cx: &mut TestAppContext) {
        // 场景主体放在普通 async fn 里，同步入口负责驱动：
        // 异步测试宏的展开在大型模块里会逼近编译递归上限。
        let executor = cx.foreground_executor.clone();
        executor.block_test(run_stop_projections(cx));
    }

    async fn run_stop_projections(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let runtime = Runtime::new().expect("运行时");
        let (bridge, _commands) = RemoteBridge::new();
        let mut notifications = bridge.subscribe();
        let session = cx.update(|cx| {
            let conversation = cx.new(Conversation::new);
            cx.new(|cx| {
                let mut session = Session::new(Config::default(), conversation);
                session.session_id = "test".to_owned();
                session.set_config_persistence(false, cx);
                session.set_remote_tap(Some(bridge.tap()), cx);
                session
            })
        });
        let (tx, mut finished) = mpsc::unbounded_channel();
        let _listener = cx.update(|cx| {
            cx.new(|cx: &mut Context<()>| {
                cx.subscribe(&session, move |_, _, event: &RunFinished, _| {
                    tx.send(event.clone()).expect("等待终态");
                })
                .detach();
            })
        });

        use Phase::*;
        for phase in [Preparation, Manual, Reviewer, LastTool, Answer] {
            let (entered, mut waiting) = mpsc::unbounded_channel();
            let release = Arc::new(Notify::new());
            let generated = Arc::new(AtomicUsize::new(0));
            let invoked = Arc::new(AtomicUsize::new(0));
            let prepare = {
                let pause = (phase == LastTool).then(|| (entered.clone(), release.clone()));
                let generated = generated.clone();
                let count = invoked.clone();
                move |run, events| async move {
                    if phase == Preparation {
                        // 代替永不返回的 MCP 发现；只有停止能让准备阶段结束。
                        entered.send(()).expect("等待准备");
                        return std::future::pending().await;
                    }
                    let mode = match phase {
                        Manual => ApprovalMode::Manual,
                        Reviewer => ApprovalMode::Model,
                        _ => ApprovalMode::Off,
                    };
                    let mut gate = PolicyGate::new(
                        ApprovalPolicy {
                            mode,
                            ..Default::default()
                        },
                        run,
                        Some(events),
                    );
                    if phase == Reviewer {
                        gate = gate.with_reviewer(Box::new(ScriptedModel::Wait(entered)));
                    }
                    let mut reply = Message::assistant("Done.");
                    if phase != Answer {
                        reply.content.clear();
                        reply.tool_calls.push(ToolCall {
                            id: "count-1".into(),
                            name: "count".into(),
                            arguments: serde_json::json!({}),
                        });
                    }
                    let model: Box<dyn Model> = Box::new(ScriptedModel::Reply(reply, generated));
                    let mut tools = ToolSet::new();
                    tools
                        .insert(CountTool {
                            spec: ToolSpec::new("count", "Counts calls.", InputType::String)
                                .effect(ToolEffect::Unknown),
                            count,
                            pause,
                        })
                        .expect("计数工具");
                    Ok(Agent::new(model, tools)
                        .expect("代理")
                        .with_max_steps(1)
                        .with_approval_gate(Arc::new(gate)))
                }
            };
            let id = cx.update(|cx| {
                session.update(cx, |session, cx| {
                    session.start_run(
                        runtime.handle(),
                        "scripted".into(),
                        "Wait.".into(),
                        prepare,
                        cx,
                    );
                    session.run_id()
                })
            });
            if matches!(phase, Preparation | Reviewer | LastTool) {
                waiting.recv().await.expect("已进入等待点");
            }
            let approval = if matches!(phase, Manual | Reviewer) {
                loop {
                    if let Notification::ApprovalRequested(request) =
                        notifications.recv().await.expect("通知").notification
                    {
                        assert_eq!(request.manual, phase == Manual);
                        break Some(request.id);
                    }
                }
            } else {
                None
            };

            if phase != Answer {
                cx.update(|cx| {
                    session.update(cx, |session, cx| {
                        if let Some(req) = &approval {
                            // 旧轮即使携带当前审批的 ID，也不能清表、写对话或计费。
                            let watermark = bridge.watermark();
                            let rows = session.conversation.read(cx).row_count();
                            session.receive(id - 1, &Event::Delta("late".into()), cx);
                            session.receive(
                                id - 1,
                                &Event::Activity(agent::Activity::ApprovalResolved {
                                    id: req.clone(),
                                    decision: ApprovalDecision::AllowAlways,
                                    reason: "late".into(),
                                }),
                                cx,
                            );
                            session.receive(
                                id - 1,
                                &Event::Activity(agent::Activity::ToolUsage {
                                    model: "late".into(),
                                    usage: TokenUsage::new(99, 0),
                                }),
                                cx,
                            );
                            session.finish(
                                id - 1,
                                Some(ContextSnapshot::default()),
                                Ok(RunState::Success),
                                cx,
                            );
                            assert_eq!(bridge.watermark(), watermark);
                            assert_eq!(session.conversation.read(cx).row_count(), rows);
                            assert!(session.pending.contains_key(req));
                            assert!(!session.usage_by_model().contains_key("late"));
                        }
                        session.cancel(cx);
                        session.cancel(cx);
                        assert_eq!(session.status(), Status::Cancelling);
                        if let Some(req) = &approval {
                            assert!(!session.resolve_approval(req, ApprovalDecision::AllowOnce));
                        }
                    })
                });
                release.notify_one();
            }

            let state = if phase == Answer {
                RunState::Success
            } else {
                RunState::Cancelled
            };
            let end = finished.recv().await.expect("界面订阅收到终态");
            assert_eq!((end.session_id.as_str(), end.run_id, end.result), ("test", id, Ok(state)));
            cx.update(|cx| {
                session.update(cx, |session, cx| {
                    session.finish(id, None, Err("迟到的失败".into()), cx);
                    assert_eq!(session.status(), Status::Idle);
                    assert_eq!(session.last_run_ok(), phase == Answer);
                    assert!(session.approval.is_none() && session.pending.is_empty());
                    let conversation = session.conversation.read(cx);
                    assert!(conversation.pending_approval(cx).is_none());
                    assert!(conversation.remote_snapshot(cx).1.is_none());
                    assert_eq!(
                        conversation.last_message_source(),
                        Some(if phase == Answer {
                            "Done."
                        } else {
                            "（已取消）"
                        })
                    );
                })
            });
            assert!(finished.try_recv().is_err());
            let (mut idle, mut stopping, mut denials, mut notes) = (0, 0, 0, 0);
            while let Ok(published) = notifications.try_recv() {
                match published.notification {
                    Notification::StatusChanged(change)
                        if change.status == SessionStatusDto::Idle =>
                    {
                        idle += 1
                    }
                    Notification::StatusChanged(change)
                        if change.status == SessionStatusDto::Cancelling =>
                    {
                        stopping += 1
                    }
                    Notification::ApprovalResolved(done) if Some(&done.id) == approval.as_ref() => {
                        assert_eq!(done.decision, remote::proto::dto::ApprovalDecisionDto::Deny);
                        denials += 1;
                    }
                    Notification::MessageCompleted(done)
                        if done.text.as_deref() == Some("（已取消）") =>
                    {
                        notes += 1
                    }
                    _ => {}
                }
            }
            assert_eq!(idle, 1);
            assert_eq!(stopping, usize::from(phase != Answer));
            assert_eq!(notes, stopping);
            assert_eq!(denials, usize::from(approval.is_some()));
            assert_eq!(generated.load(Ordering::SeqCst), usize::from(phase != Preparation));
            assert_eq!(invoked.load(Ordering::SeqCst), usize::from(phase == LastTool));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LINE_BREAK, Session, Status, config_blocking_reason, dashscope_image_defaults,
        dashscope_video_defaults, is_dashscope, options_of, render_step, service_root,
    };
    use gpui_kit::AppContext as _;

    use crate::config::{Config, Provider};
    use agent::error::{AgentError, ToolError};
    use agent::memory::{ActionStep, FinalAnswerStep, PlanningStep, Step, TaskStep, ToolOutcome};
    use agent::message::ToolCall;
    use agent::metrics::Timing;
    use serde_json::{Value, json};

    /// 按步骤文本的行分隔拼接期望值
    fn lines(lines: &[&str]) -> String {
        lines.join(LINE_BREAK)
    }

    fn provider(name: &str, models: &[&str], api_key: &str) -> Provider {
        let mut provider = Provider::new(name, "https://example.com/v1", api_key);
        provider.models =
            models.iter().map(|model| crate::config::ModelEntry::text(*model)).collect();
        provider
    }

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: format!("call_{name}"),
            name: name.to_owned(),
            arguments,
        }
    }

    fn action(outcomes: Vec<ToolOutcome>) -> ActionStep {
        ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: None,
            outcomes,
            error: None,
            output: None,
            is_final_answer: false,
        }
    }

    #[test]
    fn status_labels_are_stable() {
        assert_eq!(Status::Idle.label(), "就绪");
        assert_eq!(Status::Preparing.label(), "准备中");
        assert_eq!(Status::Running.label(), "运行中");
        assert_eq!(Status::AwaitingApproval.label(), "等待确认");
        assert_eq!(Status::Cancelling.label(), "正在取消");
        assert_eq!(Status::Unconfigured.label(), "未配置密钥");
        assert_eq!(Status::Unselected.label(), "未选择模型");
        assert_eq!(Status::Failed.label(), "运行失败");
    }

    #[test]
    fn busy_statuses_cover_every_running_state() {
        assert!(Status::Preparing.is_busy());
        assert!(Status::Running.is_busy());
        assert!(Status::AwaitingApproval.is_busy());
        assert!(Status::Cancelling.is_busy());
        assert!(!Status::Idle.is_busy());
        assert!(!Status::Unconfigured.is_busy());
        assert!(!Status::Unselected.is_busy());
        assert!(!Status::Failed.is_busy());
    }

    #[test]
    fn blocking_reasons_distinguish_missing_key_and_missing_model() {
        let mut config = Config::default();
        assert_eq!(config_blocking_reason(&config), Some(Status::Unconfigured));

        config.add_provider(provider("空目录", &[], "secret")).expect("新增应当成功");
        assert_eq!(config_blocking_reason(&config), Some(Status::Unselected));

        config.add_provider(provider("无密钥", &["m1"], "  ")).expect("新增应当成功");
        config.select_model("无密钥", "m1").expect("选中应当成功");
        assert_eq!(config_blocking_reason(&config), Some(Status::Unconfigured));

        config.add_provider(provider("就绪", &["m1"], "secret")).expect("新增应当成功");
        config.select_model("就绪", "m1").expect("选中应当成功");
        assert_eq!(config_blocking_reason(&config), None);
    }

    #[gpui_kit::test]
    fn blocking_reason_follows_the_session_model(cx: &mut gpui_kit::TestAppContext) {
        let conversation = cx.update(|cx| cx.new(crate::ui::conversation::Conversation::new));
        cx.update(|_| {
            let mut config = Config::default();
            config.add_provider(provider("a", &["m-a"], "key")).expect("a");
            config.add_provider(provider("b", &["m-b"], "  ")).expect("b");
            let mut session = Session::new(config, conversation);

            // 会话内切到没有密钥的提供商时，预检必须按会话的选择判断。
            session.provider = Some("b".into());
            session.model = Some("m-b".into());
            assert_eq!(session.blocking_reason(), Some(Status::Unconfigured));

            session.provider = Some("a".into());
            session.model = Some("m-a".into());
            assert_eq!(session.blocking_reason(), None);

            // 会话里的提供商或模型不可用时退回全局选择，而不是把消息挡在门外。
            let global = session
                .config
                .selection()
                .map(|(provider, model)| (provider.to_owned(), model.to_owned()));
            session.provider = Some("deleted".into());
            session.model = Some("m-x".into());
            assert_eq!(session.selection().map(|(p, m)| (p.to_owned(), m.to_owned())), global);
            assert_eq!(session.blocking_reason(), None);

            session.provider = Some("a".into());
            session.model = Some("missing".into());
            assert_eq!(session.selection().map(|(p, m)| (p.to_owned(), m.to_owned())), global);
            assert_eq!(session.blocking_reason(), None);
        });
    }

    #[gpui_kit::test]
    fn reloading_a_session_keeps_recorded_usage(cx: &mut gpui_kit::TestAppContext) {
        let conversation = cx.update(|cx| cx.new(crate::ui::conversation::Conversation::new));
        let mut file = crate::session_store::SessionFile::new(None, None);
        // 累计用量按存储值恢复，不再从上下文步骤重算，也不推测缺失的分模型明细。
        file.context.steps.push(Step::Action(ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: Some(agent::message::Message {
                role: agent::message::Role::Assistant,
                content: vec![agent::message::ContentBlock::Text("ok".into())],
                tool_calls: Vec::new(),
                tool_call_id: None,
                usage: Some(agent::metrics::TokenUsage::new(10, 0)),
            }),
            outcomes: Vec::new(),
            error: None,
            output: Some(json!("ok")),
            is_final_answer: true,
        }));
        file.usage = agent::metrics::TokenUsage::new(30, 0);

        let session = cx.update(|cx| {
            cx.new(|cx| {
                let mut session = Session::new(Config::default(), conversation.clone());
                session.load_state(&file, cx);
                session
            })
        });
        cx.update(|cx| {
            let session = session.read(cx);
            assert_eq!(session.usage().total(), 30);
            assert!(session.usage_by_model().is_empty());
        });
    }

    #[gpui_kit::test]
    fn dashscope_image_uses_the_async_job(cx: &mut gpui_kit::TestAppContext) {
        let conversation = cx.update(|cx| cx.new(crate::ui::conversation::Conversation::new));
        cx.update(|_| {
            let mut config = Config::default();
            let mut provider = Provider::new(
                "bailian",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "key",
            );
            provider.models = vec![crate::config::ModelEntry {
                name: "wanx2.1-t2i-turbo".into(),
                enabled: true,
                input: vec![agent::model::Modality::Text],
                output: vec![agent::model::Modality::Image],
                limits: Default::default(),
            }];
            config.add_provider(provider).expect("provider");
            config.media.image.provider = "bailian".into();
            config.media.image.model = "wanx2.1-t2i-turbo".into();
            let session = Session::new(config, conversation);
            assert!(session.image_options().is_none(), "百炼不应走同步接口");
            let job = session.image_job_options().expect("async image job");
            assert!(job.endpoint.ends_with("/text2image/image-synthesis"));
            assert_eq!(job.id_path, "output.task_id");
            assert_eq!(job.result_path, "output.results.0.url");
            assert_eq!(job.headers.get("X-DashScope-Async").map(String::as_str), Some("enable"));
        });
    }

    #[test]
    fn dashscope_defaults_use_native_async_endpoints() {
        let provider =
            Provider::new("bailian", "https://dashscope.aliyuncs.com/compatible-mode/v1", "key");
        assert!(is_dashscope(&provider));
        assert_eq!(service_root(&provider.endpoint()), "https://dashscope.aliyuncs.com");

        let image = dashscope_image_defaults(&provider, "wanx2.1-t2i-turbo");
        assert!(image.endpoint.ends_with("/services/aigc/text2image/image-synthesis"));
        assert!(image.poll_url.ends_with("/api/v1/tasks/{{id}}"));
        assert_eq!(image.result_path, "output.results.0.url");
        assert_eq!(image.done_value, "SUCCEEDED");

        let video = dashscope_video_defaults(&provider, "wan2.1-t2v-turbo");
        assert!(video.endpoint.ends_with("/services/aigc/video-generation/video-synthesis"));
        assert_eq!(video.result_path, "output.video_url");
    }

    #[test]
    fn model_options_follow_the_provider() {
        let options = options_of(&provider("local", &[], "secret"), "m1");

        assert_eq!(options.model_id, "m1");
        assert_eq!(options.api_key, "secret");
        assert_eq!(options.base_url, "https://example.com/v1");
    }

    #[test]
    fn model_options_carry_protocol_headers_and_modalities() {
        let mut provider = Provider::new("local", "https://api.example.com/v1", "secret");
        provider.protocol = agent::model::Protocol::AnthropicMessages;
        provider.headers.insert("X-Org".into(), "team".into());
        provider.extra_body.insert("top_p".into(), json!(0.9));
        provider.max_tokens = Some(2048);
        provider.models = vec![crate::config::ModelEntry {
            name: "m1".into(),
            enabled: true,
            input: vec![agent::model::Modality::Text],
            output: vec![agent::model::Modality::Text],
            limits: Default::default(),
        }];

        let options = options_of(&provider, "m1");

        assert_eq!(options.protocol, agent::model::Protocol::AnthropicMessages);
        assert_eq!(options.headers.get("X-Org").map(String::as_str), Some("team"));
        assert_eq!(options.extras.get("top_p"), Some(&json!(0.9)));
        assert_eq!(options.max_tokens, Some(2048));
        assert_eq!(options.input_modalities, vec![agent::model::Modality::Text]);
    }

    #[test]
    fn model_options_fall_back_to_the_default_endpoint() {
        let provider = Provider::new("local", "  ", "secret");

        assert_eq!(options_of(&provider, "m1").base_url, crate::config::DEFAULT_BASE_URL);
    }

    #[test]
    fn task_and_final_answer_steps_are_not_rendered() {
        assert_eq!(render_step(&Step::Task(TaskStep::from("任务"))), None);
        assert_eq!(
            render_step(&Step::FinalAnswer(FinalAnswerStep {
                output: json!(1)
            })),
            None
        );
    }

    #[test]
    fn tool_calls_are_left_to_the_activity_cards() {
        let step = Step::Action(action(vec![ToolOutcome {
            call: call("search", json!({ "query": "rust" })),
            result: Ok(json!("12 results").into()),
        }]));

        assert_eq!(render_step(&step), None);
    }

    #[test]
    fn tool_failures_are_left_to_the_activity_cards() {
        let step = Step::Action(action(vec![ToolOutcome {
            call: call("search", json!({})),
            result: Err(ToolError::UnknownTool {
                name: "search".into(),
            }),
        }]));

        assert_eq!(render_step(&step), None);
    }

    #[test]
    fn final_answer_is_rendered_within_its_action_step() {
        let mut step = action(Vec::new());
        step.is_final_answer = true;
        step.output = Some(json!("42"));

        assert_eq!(render_step(&Step::Action(step)), Some(lines(&["最终答案：", "42"])));
    }

    #[test]
    fn streamed_text_reply_is_not_repeated_as_the_final_answer() {
        let mut step = action(Vec::new());
        step.is_final_answer = true;
        step.output = Some(json!("你好，我是 Haloeth"));
        step.model_output = Some(agent::message::Message::assistant("你好，我是 Haloeth"));

        // 文本已经随流式增量显示，步骤里不再重复。
        assert_eq!(render_step(&Step::Action(step)), None);
    }

    #[test]
    fn fallback_answer_reports_the_maximum_step_error() {
        let mut step = action(Vec::new());
        step.error = Some(AgentError::MaxSteps);
        step.is_final_answer = true;
        step.output = Some(json!("partial answer"));

        let rendered = render_step(&Step::Action(step)).expect("fallback step should render");

        assert!(rendered.starts_with("错误 reached the maximum number of steps"));
        assert!(rendered.ends_with(&lines(&["最终答案：", "partial answer"])));
    }

    #[test]
    fn steps_without_activity_are_skipped() {
        assert_eq!(render_step(&Step::Action(action(Vec::new()))), None);
    }

    #[test]
    fn planning_step_is_displayed_by_the_activity_card() {
        let step = Step::Planning(PlanningStep {
            plan: "1. 检索".into(),
            timing: Timing::start(),
            usage: None,
        });

        assert_eq!(render_step(&step), None);
    }
}
