//! 编排循环：驱动「动作—观测」循环直至产出最终答案。
//!
//! 循环骨架固定，行为差异由构造配置决定：最大步数、计划间隔与附加指令。
//! 计划步骤默认关闭，设置间隔后在第 1 步及之后每间隔步生成一次。
//! 系统提示与上下文快照分别由子模块 [`prompt`] 与 [`persist`] 负责。

pub mod persist;
pub mod prompt;
mod select;
pub mod summary;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::approval::{AllowAll, ApprovalGate, ApprovalRequest, DirectoryGrant};
use crate::error::{AgentError, ModelError, ToolError};
use crate::memory::{
    ActionStep, FinalAnswerStep, Memory, PlanningStep, Step, TaskStep, ToolOutcome,
};
use crate::message::{ContentBlock, Message, StreamDelta, ToolCall};
use crate::metrics::{RunMeter, Timing, TokenUsage, UsageRecord};
use crate::model::budget::RequestBudget;
use crate::model::{GenerateRequest, Model, ToolChoice};
use crate::tool::{
    ApprovalRequirement, FunctionTool, InputSpec, InputType, Tool, ToolSet, ToolSpec,
};

/// 最终答案工具的名称。
pub const FINAL_ANSWER: &str = "final_answer";

/// 默认最大步数。
pub const DEFAULT_MAX_STEPS: u32 = 20;

/// 运行期事件。
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// 模型输出的文本增量。
    Delta(String),
    /// 一个步骤完成并入记忆。
    Step(Step),
    /// 提供商实报的一次用量；轮次由运行通道提供。
    Usage(UsageRecord),
    /// 本次请求的预算估算与上下文窗口。
    Budget(RequestBudget),
    /// 运行过程中的细粒度活动，供界面实时展示。
    Activity(Activity),
}

/// 运行过程中的细粒度活动。
#[derive(Debug, Clone, PartialEq)]
pub enum Activity {
    /// 开始一次模型调用。
    Thinking {
        /// 步号。
        step: u32,
    },
    /// 推理过程增量。
    ReasoningDelta(String),
    /// 开始执行一次工具调用。
    ToolStarted {
        /// 步号。
        step: u32,
        /// 被执行的调用。
        call: ToolCall,
    },
    /// 工具调用结束。
    ToolFinished {
        /// 步号。
        step: u32,
        /// 调用标识符。
        call_id: String,
        /// 是否成功。
        ok: bool,
        /// 输出或错误的短摘要。
        preview: String,
        /// 耗时毫秒数。
        elapsed_ms: u64,
    },
    /// 请求人工审批。
    ApprovalRequested(ApprovalRequest),
    /// 审批完成。
    ApprovalResolved {
        /// 审批标识符。
        id: String,
        /// 决策。
        decision: crate::approval::ApprovalDecision,
        /// 原因。
        reason: String,
    },
    /// 加载了一个 Skill。
    SkillLoaded {
        /// Skill 名称。
        name: String,
    },
    /// 开始生成计划。
    PlanStarted {
        /// 步号。
        step: u32,
    },
    /// 计划生成完成。
    PlanFinished {
        /// 步号。
        step: u32,
        /// 计划正文。
        plan: String,
    },
    /// 工具产出了可以在对话中展示的本地图片。
    Images(Vec<String>),
    /// 工具调用自身消耗的 **Token**（例如生成类模型）。
    ToolUsage {
        /// 模型标识。
        model: String,
        /// 本次消耗。
        usage: TokenUsage,
    },
}

/// 运行结束状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// 由最终答案工具正常结束。
    Success,
    /// 步数耗尽，输出为兜底答案。
    MaxSteps,
    /// 被调用方请求停止，输出为空值。
    Cancelled,
}

/// 一次运行的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    /// 最终答案。
    pub output: Value,
    /// 结束状态。
    pub state: RunState,
    /// 本次运行的 **Token** 用量；记忆在运行前已清空时等于会话累计量。
    pub usage: TokenUsage,
    /// 总耗时。
    pub timing: Timing,
}

/// 中断标记：由调用方持有，用于请求停止运行。
///
/// [`Agent::run`] 在开始时清除陈旧的取消请求，因此句柄可跨运行复用。
/// 需要从准备阶段起绑定单轮取消时，使用 [`Agent::run_with_cancel`]。
#[derive(Clone, Default)]
pub struct Interrupt {
    current: Arc<Mutex<CancellationToken>>,
}

impl Interrupt {
    /// 请求停止运行。已经开始的工具调用仍会完成并记录观测。
    pub fn cancel(&self) {
        let token = self.current.lock().unwrap_or_else(PoisonError::into_inner).clone();
        token.cancel();
    }

    /// 是否已请求停止。
    pub fn is_cancelled(&self) -> bool {
        self.current.lock().unwrap_or_else(PoisonError::into_inner).is_cancelled()
    }

    fn begin_run(&self) -> CancellationToken {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        *current = CancellationToken::new();
        current.clone()
    }
}

/// 代理：以工具调用为动作空间的编排循环。
pub struct Agent<M> {
    model: M,
    tools: ToolSet,
    memory: Memory,
    max_steps: u32,
    planning_interval: Option<u32>,
    instructions: Option<String>,
    skills: Vec<crate::skill::Skill>,
    /// 当前会话授权的目录；写进系统提示，让模型知道工作区边界。
    workspace: Vec<DirectoryGrant>,
    interrupt: Interrupt,
    gate: Arc<dyn ApprovalGate>,
    /// 被省略历史前缀的摘要缓存；属于可重建的派生状态。
    summary: summary::SummaryStore,
    /// 摘要生成的输入上限。
    compactor: summary::Compactor,
    /// 是否在历史超出预算时自动生成摘要。
    auto_compact: bool,
    /// 本轮共享的实耗计量器；媒体工具不经过模型生成入口。
    meter: Option<RunMeter>,
}

impl<M: Model> Agent<M> {
    /// 以模型与工具集构造代理；工具集缺失最终答案工具时自动注入。
    ///
    /// # Errors
    ///
    /// 注入最终答案工具失败（元数据不合法或名称冲突）时返回 [`AgentError`]。
    pub fn new(model: M, mut tools: ToolSet) -> Result<Self, AgentError> {
        if tools.get(FINAL_ANSWER).is_none() {
            tools.insert(final_answer_tool())?;
        }
        let system_prompt = prompt::system_prompt(&tools, None);
        Ok(Self {
            model,
            tools,
            memory: Memory::new(system_prompt),
            max_steps: DEFAULT_MAX_STEPS,
            planning_interval: None,
            instructions: None,
            skills: Vec::new(),
            workspace: Vec::new(),
            interrupt: Interrupt::default(),
            gate: Arc::new(AllowAll),
            summary: summary::SummaryStore::default(),
            compactor: summary::Compactor::default(),
            auto_compact: false,
            meter: None,
        })
    }

    /// 设置审核门；不设置时全部放行。
    #[must_use]
    pub fn with_approval_gate(mut self, gate: Arc<dyn ApprovalGate>) -> Self {
        self.gate = gate;
        self
    }

    /// 设置是否在历史超出预算时自动生成前缀摘要。
    #[must_use]
    pub fn with_auto_compact(mut self, enabled: bool) -> Self {
        self.auto_compact = enabled;
        self
    }

    /// 注入本轮实耗计量器，供生成类工具登记用量。
    #[must_use]
    pub fn with_meter(mut self, meter: RunMeter) -> Self {
        self.meter = Some(meter);
        self
    }

    /// 运行结束：释放审核门持有的事件发送端。
    pub fn close_events(&mut self) {
        self.gate.close();
    }

    /// 设置最大步数。
    #[must_use]
    pub fn with_max_steps(mut self, max_steps: u32) -> Self {
        self.max_steps = max_steps;
        self
    }

    /// 设置计划间隔；零与 [`None`] 均表示不生成计划。
    #[must_use]
    pub fn with_planning_interval(mut self, interval: Option<u32>) -> Self {
        self.planning_interval = interval.filter(|interval| *interval > 0);
        self
    }

    /// 设置已启用的 Skill；系统提示会列出它们的元数据。
    #[must_use]
    pub fn with_skills(mut self, skills: Vec<crate::skill::Skill>) -> Self {
        self.skills = skills;
        self.refresh_system_prompt();
        self
    }

    /// 设置当前会话授权的目录；系统提示会说明工作区与相对路径基准。
    #[must_use]
    pub fn with_workspace(mut self, workspace: Vec<DirectoryGrant>) -> Self {
        self.workspace = workspace;
        self.refresh_system_prompt();
        self
    }

    /// 设置附加指令，追加到系统提示末尾。
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self.refresh_system_prompt();
        self
    }

    /// 返回记忆。
    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    /// 返回工具集。
    pub fn tools(&self) -> &ToolSet {
        &self.tools
    }

    /// 返回模型标识。
    pub fn model_id(&self) -> &str {
        self.model.model_id()
    }

    /// 返回模型。
    pub fn model(&self) -> &M {
        &self.model
    }

    /// 返回模型的可变引用，用于调整模型配置。
    pub fn model_mut(&mut self) -> &mut M {
        &mut self.model
    }

    /// 返回旧式 [`Self::run`] 的可复用中断句柄。使用 [`Self::run_with_cancel`] 时，
    /// 调用方持有的单轮令牌就是停止入口。
    pub fn interrupt(&self) -> Interrupt {
        self.interrupt.clone()
    }

    /// 清空会话步骤，保留系统提示。
    pub fn reset(&mut self) {
        self.memory.reset();
    }

    /// 返回已完成的步骤，供会话持久化。
    pub fn steps(&self) -> &[Step] {
        &self.memory.steps
    }

    /// 取出已完成的步骤；代理随后从空上下文开始。
    pub fn take_steps(&mut self) -> Vec<Step> {
        std::mem::take(&mut self.memory.steps)
    }

    /// 以既有步骤恢复上下文；系统提示在下次运行时按当前工具重建。
    pub fn restore_steps(&mut self, steps: Vec<Step>) {
        self.memory.steps = steps;
    }

    /// 导出上下文快照，供前端持久化。
    pub fn snapshot(&self) -> persist::ContextSnapshot {
        self.memory.snapshot().with_summary(self.summary.cache().cloned())
    }

    /// 从快照恢复上下文；系统提示保持不变。
    pub fn restore_context(&mut self, snapshot: persist::ContextSnapshot) {
        let summary = snapshot.summary.clone();
        self.memory.restore(snapshot);
        self.summary = summary::SummaryStore::new(summary);
    }

    /// 当前摘要缓存；供前端展示已压缩的历史范围。
    pub fn summary_cache(&self) -> Option<&summary::SummaryCache> {
        self.summary.cache()
    }

    /// 手动压缩历史：以当前工具与系统提示确定预算边界，生成或复用前缀摘要。
    ///
    /// `regenerate` 为假时复用仍然有效的缓存；为真时丢弃缓存后重新生成。
    ///
    /// # Errors
    ///
    /// 预算估算失败、摘要生成失败或运行被取消时返回错误。
    pub async fn compact(
        &mut self,
        cancel: &CancellationToken,
        regenerate: bool,
    ) -> Result<bool, AgentError> {
        if regenerate {
            self.summary.clear();
        }
        let base = GenerateRequest::new(vec![Message::system(self.memory.system_prompt.clone())])
            .tools(self.tools.schemas())
            .tool_choice(ToolChoice::Required);
        let selection = self.select_request(base, Vec::new(), false, None, 0)?;
        if selection.skipped == 0 {
            return Ok(false);
        }
        self.ensure_summary(selection.skipped, cancel).await?;
        Ok(true)
    }

    /// 按预算选择请求；摘要文本由调用方决定是否提供。
    fn select_request(
        &self,
        base: GenerateRequest,
        suffix: Vec<Message>,
        planning: bool,
        summary: Option<&str>,
        min_skip: usize,
    ) -> Result<select::Selection, AgentError> {
        select::select(&self.model, &self.memory.steps, base, suffix, planning, min_skip, summary)
            .map_err(AgentError::Generation)
    }

    /// 取得可用于指定边界的摘要：已有缓存始终复用，仅新生成受自动压缩开关控制。
    async fn summary_for(
        &mut self,
        covered: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, AgentError> {
        if covered == 0 {
            return Ok(None);
        }
        if !self.auto_compact {
            return Ok(self.cached_summary(covered));
        }
        self.ensure_summary(covered, cancel).await
    }

    /// 只复用覆盖该边界的缓存，不触发新生成；供计划更新使用。
    fn cached_summary(&self, covered: usize) -> Option<String> {
        if covered == 0 {
            return None;
        }
        let model_id = self.model.model_id();
        self.summary
            .cache()
            .filter(|cache| cache.covers(&self.memory.steps, covered, model_id))
            .map(|cache| cache.text.clone())
    }

    /// 生成或复用被省略前缀的摘要。
    async fn ensure_summary(
        &mut self,
        covered: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, AgentError> {
        if covered == 0 {
            return Ok(None);
        }
        let compactor = self.compactor;
        let cache = self
            .summary
            .ensure(&compactor, &self.model, "", &self.memory.steps, covered, cancel)
            .await
            .map_err(AgentError::Generation)?;
        Ok(Some(cache.text.clone()))
    }

    /// 运行一次任务。
    ///
    /// `on_event` 在运行过程中接收文本增量与完成的步骤，运行结束后返回结果。
    ///
    /// # Errors
    ///
    /// 模型请求、工具执行或步数上限导致的失败返回 [`AgentError`]。
    pub async fn run<F>(
        &mut self,
        task: impl Into<TaskStep>,
        on_event: F,
    ) -> Result<RunResult, AgentError>
    where
        F: FnMut(Event) + Send,
    {
        let cancel = self.interrupt.begin_run();
        self.run_with_cancel(task, &cancel, on_event).await
    }

    /// 使用调用方的单轮令牌，不清除准备阶段已经发出的停止请求。
    /// 令牌只中止尚在等待的生成与审核，不丢弃正在执行的工具。
    ///
    /// # Errors
    ///
    /// 未被取消的模型请求失败时返回 [`AgentError`]。
    pub async fn run_with_cancel<F>(
        &mut self,
        task: impl Into<TaskStep>,
        cancel: &CancellationToken,
        mut on_event: F,
    ) -> Result<RunResult, AgentError>
    where
        F: FnMut(Event) + Send,
    {
        let mut timing = Timing::start();
        let mut terminal = None;
        if !cancel.is_cancelled() {
            self.refresh_system_prompt();
            let task = task.into();
            let task_text = task.task.clone();
            self.register(Step::Task(task), &mut on_event);
            for number in 1..=self.max_steps {
                if cancel.is_cancelled() {
                    break;
                }
                if self.should_plan(number) {
                    let Some(step) =
                        self.planning_step(&task_text, number, cancel, &mut on_event).await?
                    else {
                        break;
                    };
                    self.register(Step::Planning(step), &mut on_event);
                    if cancel.is_cancelled() {
                        break;
                    }
                }
                self.gate.set_context(self.review_context());
                let Some(mut step) = self.action_step(number, cancel, &mut on_event).await? else {
                    break;
                };
                // 最终动作入记忆即提交答案。之前收到的取消保留观测，不提交答案；
                // 之后收到的取消不再把已经发出的答案改成第二个终态。
                if cancel.is_cancelled() {
                    step.is_final_answer = false;
                    step.output = None;
                }
                let finished = step.is_final_answer;
                if finished {
                    terminal = step.output.clone().map(|output| (RunState::Success, output));
                }
                self.register(Step::Action(step), &mut on_event);
                if finished {
                    break;
                }
            }
            if terminal.is_none()
                && !cancel.is_cancelled()
                && let Some(step) = self.fallback_step(&task_text, cancel, &mut on_event).await?
                && !cancel.is_cancelled()
            {
                terminal = Some((RunState::MaxSteps, step.output.clone().unwrap_or(Value::Null)));
                self.register(Step::Action(step), &mut on_event);
            }
            self.register(
                Step::FinalAnswer(FinalAnswerStep {
                    output: terminal.as_ref().map_or(Value::Null, |(_, output)| output.clone()),
                }),
                &mut on_event,
            );
        }
        let (state, output) = terminal.unwrap_or((RunState::Cancelled, Value::Null));
        timing.finish();

        Ok(RunResult {
            output,
            state,
            usage: self.memory.usage(),
            timing,
        })
    }

    /// 审核模型可见的上下文：最近 16 条带文本的消息，且只保留文本，避免把图片与音频整段复制。
    fn review_context(&self) -> Vec<crate::message::Message> {
        let mut context: Vec<crate::message::Message> = self
            .memory
            .history()
            .into_iter()
            .filter(|message| {
                message
                    .content
                    .iter()
                    .any(|block| matches!(block, crate::message::ContentBlock::Text(_)))
            })
            .collect();
        let skip = context.len().saturating_sub(16);
        context.drain(..skip);
        for message in &mut context {
            message.content.retain(|block| matches!(block, crate::message::ContentBlock::Text(_)));
        }
        context
    }

    /// 判断当前步号是否应生成计划。
    fn should_plan(&self, number: u32) -> bool {
        self.planning_interval
            .is_some_and(|interval| number == 1 || (number - 1).is_multiple_of(interval))
    }

    /// 用当前工具集、指令、Skill 与工作区刷新系统提示。
    fn refresh_system_prompt(&mut self) {
        self.memory.system_prompt = prompt::system_prompt_with_context(
            &self.tools,
            self.instructions.as_deref(),
            &self.skills,
            &self.workspace,
        );
    }

    /// 将步骤写入记忆并派发事件。
    fn register<F: FnMut(Event)>(&mut self, step: Step, on_event: &mut F) {
        self.memory.push(step.clone());
        on_event(Event::Step(step));
    }

    /// 执行一次动作步骤。
    ///
    /// 无工具调用、或最终答案工具与其他调用同时出现时，记录可恢复错误并返回，
    /// 由下一轮的上下文把错误回灌给模型。
    async fn action_step<F>(
        &mut self,
        number: u32,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> Result<Option<ActionStep>, AgentError>
    where
        F: FnMut(Event) + Send,
    {
        let timing = Timing::start();
        on_event(Event::Activity(Activity::Thinking {
            step: number,
        }));
        let request =
            GenerateRequest::new(vec![Message::system(self.memory.system_prompt.clone())])
                .tools(self.tools.schemas())
                .tool_choice(ToolChoice::Required);
        let mut selection = self.select_request(request.clone(), Vec::new(), false, None, 0)?;
        if selection.skipped > 0 {
            match self.summary_for(selection.skipped, cancel).await {
                Ok(Some(summary)) => {
                    selection = self.select_request(
                        request,
                        Vec::new(),
                        false,
                        Some(&summary),
                        selection.skipped,
                    )?;
                }
                Ok(None) => {}
                Err(error) if cancel.is_cancelled() => {
                    tracing::debug!(%error, "summary cancelled");
                    return Ok(None);
                }
                Err(error) => {
                    tracing::warn!(%error, "summary generation failed; using trimmed history");
                }
            }
        }
        on_event(Event::Budget(selection.budget));
        let Some(message) = self.generate(selection.request, cancel, on_event).await? else {
            return Ok(None);
        };

        let calls = message.tool_calls.clone();
        let has_final_answer = calls.iter().any(|call| call.name == FINAL_ANSWER);
        let mut step = ActionStep {
            number,
            timing,
            model_output: Some(message),
            outcomes: Vec::new(),
            error: None,
            output: None,
            is_final_answer: false,
        };

        if calls.is_empty() {
            // 并非所有提供商都会遵守 `tool_choice`（思考型模型只接受 `auto`），
            // 此时模型常常直接用文本作答。文本回复本身就是合法的最终答案，
            // 当成解析失败会把同一轮对话重试到最大步数，日志与界面里全是错误。
            let text = step.model_output.as_ref().map_or_default(message_text);
            if text.trim().is_empty() {
                step.error = Some(AgentError::Parsing {
                    reason: "the model replied without calling any tool".into(),
                });
            } else {
                step.output = Some(Value::String(text));
                step.is_final_answer = true;
            }
            step.timing.finish();
            return Ok(Some(step));
        }
        if has_final_answer && calls.len() > 1 {
            step.error = Some(AgentError::Parsing {
                reason: format!("'{FINAL_ANSWER}' must be the only tool call of its step"),
            });
            step.timing.finish();
            return Ok(Some(step));
        }

        for call in calls {
            if cancel.is_cancelled() {
                break;
            }
            let is_final_answer = call.name == FINAL_ANSWER;
            let result = self.execute_call(number, &call, cancel, on_event).await;
            if is_final_answer && let Ok(output) = &result {
                step.output = output.json().cloned();
                step.is_final_answer = true;
            }
            step.outcomes.push(ToolOutcome {
                call,
                result,
            });
        }

        step.timing.finish();
        Ok(Some(step))
    }

    /// 执行一次工具调用：查找 → 校验 → 审核 → 执行，并在两侧派发活动事件。
    async fn execute_call<F>(
        &self,
        number: u32,
        call: &ToolCall,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> Result<crate::tool::ToolOutput, ToolError>
    where
        F: FnMut(Event) + Send,
    {
        let Some(tool) = self.tools.get(&call.name) else {
            return Err(ToolError::UnknownTool {
                name: call.name.clone(),
            });
        };
        let spec = tool.spec();
        // 参数不合法时不产生审批请求。
        let resolved = spec.resolve(&call.arguments)?;

        on_event(Event::Activity(Activity::ToolStarted {
            step: number,
            call: call.clone(),
        }));
        let started = Instant::now();

        let decision = if spec.approval == ApprovalRequirement::Policy {
            self.gate.decide_cancellable(spec, call, cancel).await
        } else {
            crate::approval::ApprovalDecision::AllowOnce
        };

        // 通过最后一次检查即开始调用，此后不再用取消信号竞争工具的 future。
        let result = if cancel.is_cancelled() {
            Err(ToolError::Cancelled {
                name: call.name.clone(),
            })
        } else if !decision.is_allowed() {
            Err(ToolError::Denied {
                name: call.name.clone(),
                reason: "the approval policy rejected this call".to_owned(),
            })
        } else {
            tool.invoke(&resolved).await
        };

        let elapsed_ms = started.elapsed().as_millis() as u64;
        let preview = match &result {
            Ok(output) => preview_text(&output.observation()),
            Err(error) => preview_text(&error.to_string()),
        };
        on_event(Event::Activity(Activity::ToolFinished {
            step: number,
            call_id: call.id.clone(),
            ok: result.is_ok(),
            preview,
            elapsed_ms,
        }));
        if let Ok(output) = &result {
            if let Some(path) = displayed_image(&call.name, &call.arguments) {
                on_event(Event::Activity(Activity::Images(vec![path])));
            }
            if let Some((model, usage)) = output_usage(output) {
                if let Some(meter) = &self.meter {
                    meter.record(&model, usage);
                }
                on_event(Event::Activity(Activity::ToolUsage {
                    model,
                    usage,
                }));
            }
        }
        result
    }

    /// 生成一次计划步骤。
    async fn planning_step<F>(
        &mut self,
        task: &str,
        number: u32,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> Result<Option<PlanningStep>, AgentError>
    where
        F: FnMut(Event) + Send,
    {
        let mut timing = Timing::start();
        on_event(Event::Activity(Activity::PlanStarted {
            step: number,
        }));
        let (request, budget) = if number == 1 {
            let request =
                GenerateRequest::new(vec![Message::user(prompt::initial_plan(task, &self.tools))])
                    .tool_choice(ToolChoice::None)
                    .stop_sequences(vec![prompt::PLAN_STOP_SEQUENCE.to_owned()]);
            let budget = self.model.budget(&request)?;
            if !budget.fits() {
                return Err(AgentError::Generation(ModelError::Encode {
                    reason: String::from("initial plan exceeds the context window"),
                }));
            }
            (request, budget)
        } else {
            let remaining = self.max_steps.saturating_sub(number);
            let request =
                GenerateRequest::new(vec![Message::system(prompt::plan_update_preamble(task))])
                    .tool_choice(ToolChoice::None)
                    .stop_sequences(vec![prompt::PLAN_STOP_SEQUENCE.to_owned()]);
            let suffix = vec![Message::user(prompt::plan_update_request(&self.tools, remaining))];
            let mut selection =
                self.select_request(request.clone(), suffix.clone(), true, None, 0)?;
            if selection.skipped > 0
                && let Some(summary) = self.cached_summary(selection.skipped)
            {
                selection =
                    self.select_request(request, suffix, true, Some(&summary), selection.skipped)?;
            }
            (selection.request, selection.budget)
        };
        on_event(Event::Budget(budget));

        let Some(message) = self.generate(request, cancel, on_event).await? else {
            return Ok(None);
        };
        timing.finish();

        let plan = message_text(&message);
        on_event(Event::Activity(Activity::PlanFinished {
            step: number,
            plan: plan.clone(),
        }));
        Ok(Some(PlanningStep {
            plan,
            timing,
            usage: message.usage,
        }))
    }

    /// 步数耗尽后请求一次兜底答案，结果记录为带最大步数错误标签的动作步骤。
    async fn fallback_step<F>(
        &mut self,
        task: &str,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> Result<Option<ActionStep>, AgentError>
    where
        F: FnMut(Event) + Send,
    {
        let mut timing = Timing::start();
        let base = GenerateRequest::new(vec![Message::system(prompt::final_answer_preamble())])
            .tool_choice(ToolChoice::None);
        let suffix = vec![Message::user(prompt::final_answer_request(task))];
        let mut selection = self.select_request(base.clone(), suffix.clone(), false, None, 0)?;
        if selection.skipped > 0 {
            match self.summary_for(selection.skipped, cancel).await {
                Ok(Some(summary)) => {
                    selection = self.select_request(
                        base,
                        suffix,
                        false,
                        Some(&summary),
                        selection.skipped,
                    )?;
                }
                Ok(None) => {}
                Err(error) if cancel.is_cancelled() => {
                    tracing::debug!(%error, "summary cancelled");
                    return Ok(None);
                }
                Err(error) => {
                    tracing::warn!(%error, "summary generation failed; using trimmed history");
                }
            }
        }
        on_event(Event::Budget(selection.budget));

        let Some(message) = self.generate(selection.request, cancel, on_event).await? else {
            return Ok(None);
        };
        timing.finish();

        Ok(Some(ActionStep {
            number: self.max_steps + 1,
            timing,
            output: Some(Value::String(message_text(&message))),
            model_output: Some(message),
            outcomes: Vec::new(),
            error: Some(AgentError::MaxSteps),
            is_final_answer: true,
        }))
    }

    /// 等待完整回复。模型可在同一次轮询中触发停止并返回，因此返回侧也要判断。
    async fn generate<F>(
        &self,
        request: GenerateRequest,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> Result<Option<Message>, AgentError>
    where
        F: FnMut(Event) + Send,
    {
        let mut sink = |delta| {
            if !cancel.is_cancelled() {
                forward(on_event, delta);
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Ok(None),
            reply = self.model.generate(request, &mut sink) => {
                if cancel.is_cancelled() {
                    Ok(None)
                } else {
                    reply.map(Some).map_err(AgentError::Generation)
                }
            }
        }
    }
}

/// 构造最终答案工具，原样返回参数中的答案。
fn final_answer_tool() -> impl Tool + 'static {
    let spec = ToolSpec::new(
        FINAL_ANSWER,
        "Provides the final answer to the task. It must be the only tool call of its step.",
        InputType::Any,
    )
    .input("answer", InputSpec::new(InputType::Any, "The final answer to the task."))
    .approval(ApprovalRequirement::Never);
    FunctionTool::new(spec, |arguments: &Map<String, Value>| {
        Ok(arguments.get("answer").cloned().unwrap_or(Value::Null))
    })
}

/// 转发流式增量：文本与推理过程分别派发。
fn forward<F: FnMut(Event)>(on_event: &mut F, delta: StreamDelta) {
    if let Some(text) = delta.content {
        on_event(Event::Delta(text));
    }
    if let Some(reasoning) = delta.reasoning {
        on_event(Event::Activity(Activity::ReasoningDelta(reasoning)));
    }
}

/// 从工具输出里读取提供商报告的用量：`{"model": "...", "usage": {...}}`。
fn output_usage(output: &crate::tool::ToolOutput) -> Option<(String, TokenUsage)> {
    // 内容块输出把用量放在以 `__usage__` 开头的文本块里。
    let embedded = match output {
        crate::tool::ToolOutput::Blocks(blocks) => blocks.iter().find_map(|block| {
            let crate::message::ContentBlock::Text(text) = block else {
                return None;
            };
            let rest = text.strip_prefix("__usage__")?;
            serde_json::from_str::<Value>(rest).ok()
        }),
        crate::tool::ToolOutput::Json(_) => None,
    };
    let value = output.json().cloned().or(embedded)?;
    let model = value.get("model")?.as_str()?.to_owned();
    let usage = value.get("usage")?;
    let input = usage
        .get("input_tokens")
        .and_then(Value::as_u64)
        .map_or(0, |value| u32::try_from(value).unwrap_or(u32::MAX));
    let output_tokens = usage
        .get("output_tokens")
        .and_then(Value::as_u64)
        .map_or(0, |value| u32::try_from(value).unwrap_or(u32::MAX));
    let total = usage
        .get("total_tokens")
        .and_then(Value::as_u64)
        .map_or(0, |value| u32::try_from(value).unwrap_or(u32::MAX));
    let usage = if input == 0 && output_tokens == 0 && total > 0 {
        TokenUsage::new(total, 0)
    } else {
        TokenUsage::new(input, output_tokens)
    };
    (usage.total() > 0).then_some((model, usage))
}

/// 返回工具调用可以展示的本地图片路径。
fn displayed_image(tool: &str, arguments: &Value) -> Option<String> {
    if !matches!(tool, "generate_image" | "show_image") {
        return None;
    }
    let argument = if tool == "show_image" {
        "path"
    } else {
        "output_path"
    };
    let path = arguments.get(argument)?.as_str()?;
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(|value| value.to_str())?
        .to_ascii_lowercase();
    if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp") {
        return None;
    }
    std::path::Path::new(path).is_file().then(|| path.to_owned())
}

/// 活动预览的最大字符数。
const MAX_PREVIEW: usize = 240;

/// 截断活动预览，保持单行。
fn preview_text(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let compact: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::text::truncate(&compact, MAX_PREVIEW)
}

/// 提取消息中的文本内容。
fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            ContentBlock::Image(_) | ContentBlock::Audio(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    use serde_json::json;

    use super::*;
    use crate::error::{ModelError, ToolError};
    use crate::message::Role;
    use crate::tool::{FunctionTool, InputSpec, InputType, ToolSpec};

    /// 按脚本依次返回回复的模型，并记录收到的请求。
    struct ScriptedModel {
        replies: Mutex<Vec<Result<Message, ModelError>>>,
        requests: Mutex<Vec<GenerateRequest>>,
        // 同一次轮询中既返回回复又停止，用来检查生成的返回边界。
        interrupt: Option<Interrupt>,
        /// 令指定序号的请求永不返回，测试可分别停在计划、动作与兜底的等待中。
        pending_request: Option<usize>,
    }

    impl ScriptedModel {
        fn new(replies: Vec<Message>) -> Self {
            Self {
                replies: Mutex::new(replies.into_iter().map(Ok).collect()),
                requests: Mutex::new(Vec::new()),
                interrupt: None,
                pending_request: None,
            }
        }

        fn failing(error: ModelError) -> Self {
            Self {
                replies: Mutex::new(vec![Err(error)]),
                ..Self::new(Vec::new())
            }
        }

        fn requests(&self) -> Vec<GenerateRequest> {
            self.requests.lock().expect("lock should not be poisoned").clone()
        }
    }

    #[async_trait::async_trait]
    impl Model for ScriptedModel {
        fn model_id(&self) -> &'static str {
            "scripted"
        }

        async fn generate(
            &self,
            request: GenerateRequest,
            on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<Message, ModelError> {
            let number = {
                let mut requests = self.requests.lock().expect("requests");
                requests.push(request);
                requests.len()
            };
            if self.pending_request == Some(number) {
                return std::future::pending().await;
            }
            let reply = self.replies.lock().expect("lock should not be poisoned").remove(0);
            if let Some(interrupt) = &self.interrupt {
                interrupt.cancel();
            }
            if let Ok(message) = &reply {
                let text = message_text(message);
                if !text.is_empty() {
                    on_delta(StreamDelta {
                        content: Some(text),
                        ..Default::default()
                    });
                }
            }
            reply
        }
    }

    fn call(name: &str, arguments: Value) -> crate::message::ToolCall {
        crate::message::ToolCall {
            id: format!("call_{name}"),
            name: name.to_owned(),
            arguments,
        }
    }

    #[allow(clippy::type_complexity)]
    fn echo_tool() -> FunctionTool<fn(&Map<String, Value>) -> Result<Value, ToolError>> {
        fn echo(arguments: &Map<String, Value>) -> Result<Value, ToolError> {
            Ok(arguments.get("text").cloned().unwrap_or(Value::Null))
        }
        FunctionTool::new(
            ToolSpec::new("echo", "Echoes the given text.", InputType::String)
                .input("text", InputSpec::new(InputType::String, "Text to echo.")),
            echo,
        )
    }

    fn tools() -> ToolSet {
        let mut tools = ToolSet::new();
        tools.insert(echo_tool()).expect("insertion should succeed");
        tools
    }

    fn assistant_calling(name: &str, arguments: Value) -> Message {
        Message {
            role: Role::Assistant,
            content: Vec::new(),
            tool_calls: vec![call(name, arguments)],
            tool_call_id: None,
            usage: None,
        }
    }

    fn final_answer(value: Value) -> Message {
        assistant_calling(FINAL_ANSWER, json!({ "answer": value }))
    }

    #[tokio::test]
    async fn run_executes_tools_and_returns_the_final_answer() {
        let model = ScriptedModel::new(vec![
            assistant_calling("echo", json!({ "text": "hello" })),
            final_answer(json!("hello")),
        ]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");
        let mut events = Vec::new();

        let result =
            agent.run("Echo hello.", |event| events.push(event)).await.expect("run should succeed");

        assert_eq!(result.output, json!("hello"));
        assert_eq!(result.state, RunState::Success);
        assert_eq!(agent.memory().steps.len(), 4);
        let steps: Vec<&Step> = events
            .iter()
            .filter_map(|event| match event {
                Event::Step(step) => Some(step),
                Event::Delta(_) | Event::Activity(_) | Event::Usage(_) | Event::Budget(_) => None,
            })
            .collect();
        assert_eq!(steps.len(), 4);
    }

    #[tokio::test]
    async fn a_text_reply_ends_the_run_as_the_final_answer() {
        // 思考型模型在 `tool_choice: auto` 下常常直接用文本作答；
        // 这必须是最终答案，而不是反复重试的解析错误。
        let model = ScriptedModel::new(vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Text("这里是最终回答".into())],
            tool_calls: Vec::new(),
            tool_call_id: None,
            usage: None,
        }]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");

        let result = agent.run("Answer.", |_| {}).await.expect("run should succeed");

        assert_eq!(result.output, json!("这里是最终回答"));
        assert_eq!(result.state, RunState::Success);
        assert_eq!(agent.model().requests().len(), 1);
        let steps = agent.memory().steps.clone();
        let action = steps.iter().find_map(|step| match step {
            Step::Action(action) => Some(action),
            _ => None,
        });
        let action = action.expect("the reply should be recorded as an action step");
        assert!(action.error.is_none());
        assert!(action.is_final_answer);
    }

    #[tokio::test]
    async fn requests_carry_the_system_prompt_and_tool_schemas() {
        let model = ScriptedModel::new(vec![final_answer(json!(1))]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");

        agent.run("Answer.", |_| {}).await.expect("run should succeed");

        let requests = agent.model().requests();
        let first = &requests[0];
        assert_eq!(first.messages[0].role, Role::System);
        let names: Vec<&str> = first.tools.iter().map(|tool| tool.function.name.as_str()).collect();
        assert_eq!(names, ["echo", FINAL_ANSWER]);
        assert_eq!(first.tool_choice, ToolChoice::Required);
    }

    #[test]
    fn displayed_images_require_existing_image_files() {
        let dir = std::env::temp_dir().join(format!("haloeth-image-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("a.png");
        std::fs::write(&path, b"png").expect("file");

        let arguments = json!({ "output_path": path.display().to_string() });
        assert!(displayed_image("generate_image", &arguments).is_some());
        let arguments = json!({ "path": path.display().to_string() });
        assert!(displayed_image("show_image", &arguments).is_some());
        assert!(displayed_image("shell", &arguments).is_none());
        let arguments = json!({ "path": dir.join("a.txt").display().to_string() });
        assert!(displayed_image("show_image", &arguments).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_tool_is_recovered_from() {
        let model = ScriptedModel::new(vec![
            assistant_calling("missing", json!({})),
            final_answer(json!("done")),
        ]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");

        let result = agent.run("Use a missing tool.", |_| {}).await.expect("run should succeed");

        assert_eq!(result.state, RunState::Success);
        let Step::Action(first) = &agent.memory().steps[1] else {
            panic!("expected an action step");
        };
        assert!(matches!(
            &first.outcomes[0].result,
            Err(crate::error::ToolError::UnknownTool { .. })
        ));

        let second_request = &agent.model().requests()[1];
        let observation = crate::message::normalize(&second_request.messages)
            .into_iter()
            .find(|message| message.role == crate::message::wire::WireRole::Tool)
            .expect("the failure should be sent back as a tool message");
        assert!(observation.content.is_some());
    }

    #[tokio::test]
    async fn empty_reply_without_tool_calls_is_a_parsing_error() {
        let model = ScriptedModel::new(vec![
            Message {
                role: Role::Assistant,
                content: Vec::new(),
                tool_calls: Vec::new(),
                tool_call_id: None,
                usage: None,
            },
            final_answer(json!("ok")),
        ]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");

        let result = agent.run("Answer.", |_| {}).await.expect("run should succeed");

        assert_eq!(result.state, RunState::Success);
        let Step::Action(first) = &agent.memory().steps[1] else {
            panic!("expected an action step");
        };
        assert!(matches!(first.error, Some(AgentError::Parsing { .. })));
    }

    #[tokio::test]
    async fn final_answer_alongside_other_calls_is_rejected() {
        let model = ScriptedModel::new(vec![
            Message {
                role: Role::Assistant,
                content: Vec::new(),
                tool_calls: vec![
                    call("echo", json!({ "text": "x" })),
                    call(FINAL_ANSWER, json!({ "answer": 1 })),
                ],
                tool_call_id: None,
                usage: None,
            },
            final_answer(json!(1)),
        ]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");

        let result = agent.run("Answer.", |_| {}).await.expect("run should succeed");

        assert_eq!(result.state, RunState::Success);
        let Step::Action(first) = &agent.memory().steps[1] else {
            panic!("expected an action step");
        };
        assert!(matches!(first.error, Some(AgentError::Parsing { .. })));
        assert!(first.outcomes.is_empty());
    }

    #[tokio::test]
    async fn max_steps_produces_a_fallback_answer() {
        let model = ScriptedModel::new(vec![
            assistant_calling("echo", json!({ "text": "once" })),
            Message::assistant("Final answer from memory."),
        ]);
        let mut agent =
            Agent::new(model, tools()).expect("agent should be constructed").with_max_steps(1);
        let mut events = Vec::new();

        let result =
            agent.run("Answer.", |event| events.push(event)).await.expect("run should succeed");

        assert_eq!(result.state, RunState::MaxSteps);
        assert_eq!(result.output, json!("Final answer from memory."));
        assert!(events.contains(&Event::Delta("Final answer from memory.".into())));
        let Step::Action(last) = &agent.memory().steps[2] else {
            panic!("expected an action step");
        };
        assert_eq!(last.error, Some(AgentError::MaxSteps));
        assert!(last.is_final_answer);
    }

    fn counting_tool(name: &str, count: &Arc<AtomicUsize>) -> impl Tool + 'static {
        let count = Arc::clone(count);
        FunctionTool::new(
            ToolSpec::new(name, "Counts completed calls.", InputType::Any),
            move |_: &Map<String, Value>| Ok(json!(count.fetch_add(1, Ordering::SeqCst) + 1)),
        )
    }

    #[tokio::test]
    async fn stop_after_first_result_skips_second_tool_and_last_step_fallback() {
        let first = Arc::new(AtomicUsize::new(0));
        let second = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolSet::new();
        tools.insert(counting_tool("first", &first)).expect("first");
        tools.insert(counting_tool("second", &second)).expect("second");
        let mut batch = assistant_calling("first", json!({}));
        batch.tool_calls.push(call("second", json!({})));
        let model = ScriptedModel::new(vec![batch, Message::assistant("Next answer.")]);
        let mut agent = Agent::new(model, tools).expect("agent").with_max_steps(1);
        let cancel = CancellationToken::new();
        let mut started = Vec::new();
        let result = agent
            .run_with_cancel("Count twice.", &cancel, |event| match event {
                Event::Activity(Activity::ToolStarted {
                    call,
                    ..
                }) => started.push(call.id),
                Event::Activity(Activity::ToolFinished {
                    call_id,
                    ok: true,
                    ..
                }) if call_id == "call_first" => cancel.cancel(),
                _ => {}
            })
            .await
            .expect("run");
        assert_eq!(result.state, RunState::Cancelled);
        assert_eq!(result.output, Value::Null);
        assert_eq!(agent.model().requests().len(), 1);
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 0);
        assert_eq!(started, ["call_first"]);
        let Step::Action(step) = &agent.steps()[1] else {
            panic!("expected action")
        };
        assert_eq!(step.outcomes.len(), 1);
        let outcome = &step.outcomes[0];
        assert_eq!(outcome.call.id, "call_first");
        assert_eq!(outcome.result.as_ref().expect("completed tool").json(), Some(&json!(1)));

        let next = CancellationToken::new();
        let result = agent.run_with_cancel("Next.", &next, |_| cancel.cancel()).await.expect("run");
        assert_eq!((result.state, result.output), (RunState::Success, json!("Next answer.")));
    }

    #[tokio::test]
    async fn prepared_run_never_resets_a_stop_or_generates_a_fallback() {
        let mut agent = Agent::new(ScriptedModel::new(Vec::new()), tools()).expect("agent");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = agent.run_with_cancel("Stop.", &cancel, |_| panic!("late event")).await;
        assert_eq!(result.expect("run").state, RunState::Cancelled);
        assert!(agent.steps().is_empty());
        assert!(agent.model().requests().is_empty());
    }

    #[tokio::test]
    async fn stop_drops_pending_planning_action_and_fallback_generations() {
        for (plan, pending) in [(Some(1), 1), (None, 1), (None, 2)] {
            let model = ScriptedModel {
                pending_request: Some(pending),
                ..ScriptedModel::new(vec![assistant_calling("echo", json!({ "text": "once" }))])
            };
            let mut agent = Agent::new(model, tools())
                .expect("agent")
                .with_planning_interval(plan)
                .with_max_steps(1);
            let cancel = CancellationToken::new();
            let mut final_steps = 0;
            let result = {
                let mut run = std::pin::pin!(agent.run_with_cancel("Wait.", &cancel, |event| {
                    if matches!(event, Event::Step(Step::FinalAnswer(_))) {
                        final_steps += 1;
                    }
                }));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(run.as_mut().poll(&mut cx).is_pending());
                cancel.cancel();
                let Poll::Ready(result) = run.as_mut().poll(&mut cx) else {
                    panic!("cancellation must not need a model reply");
                };
                result.expect("run")
            };
            assert_eq!(result.state, RunState::Cancelled);
            assert_eq!(agent.model().requests().len(), pending);
            assert_eq!(final_steps, 1);
        }
    }

    #[tokio::test]
    async fn stop_during_invoke_waits_for_the_real_observation() {
        struct InFlight {
            spec: ToolSpec,
            started: Arc<AtomicUsize>,
            release: Arc<tokio::sync::Notify>,
        }

        impl Tool for InFlight {
            fn spec(&self) -> &ToolSpec {
                &self.spec
            }

            fn invoke<'a>(&'a self, _: &'a Map<String, Value>) -> crate::tool::ToolFuture<'a> {
                Box::pin(async move {
                    self.started.fetch_add(1, Ordering::SeqCst);
                    self.release.notified().await;
                    Ok(json!("completed").into())
                })
            }
        }

        let started = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let mut tools = ToolSet::new();
        tools
            .insert(InFlight {
                spec: ToolSpec::new("work", "Completes a job.", InputType::String),
                started: started.clone(),
                release: release.clone(),
            })
            .expect("tool");
        let model = ScriptedModel::new(vec![assistant_calling("work", json!({}))]);
        let mut agent = Agent::new(model, tools).expect("agent").with_max_steps(1);
        let cancel = CancellationToken::new();
        let mut finished = Vec::new();
        {
            let mut run = std::pin::pin!(agent.run_with_cancel("Work.", &cancel, |event| {
                if let Event::Activity(Activity::ToolFinished {
                    call_id,
                    ok,
                    ..
                }) = event
                {
                    finished.push((call_id, ok));
                }
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(run.as_mut().poll(&mut cx).is_pending());
            assert_eq!(started.load(Ordering::SeqCst), 1);
            cancel.cancel();
            assert!(run.as_mut().poll(&mut cx).is_pending());
            release.notify_one();
            assert_eq!(run.await.expect("run").state, RunState::Cancelled);
        }
        assert_eq!(finished, [("call_work".to_owned(), true)]);
        let Step::Action(step) = &agent.steps()[1] else {
            panic!("expected action")
        };
        assert_eq!(step.outcomes[0].call.id, "call_work");
        assert_eq!(step.outcomes[0].result.as_ref().expect("result").as_str(), Some("completed"));
        assert_eq!(agent.model().requests().len(), 1);
    }

    #[tokio::test]
    async fn stopping_at_the_last_registered_action_has_one_terminal_result() {
        for (reply, state, output) in [
            (
                assistant_calling("echo", json!({ "text": "once" })),
                RunState::Cancelled,
                Value::Null,
            ),
            (Message::assistant("Done."), RunState::Success, json!("Done.")),
        ] {
            let mut agent = Agent::new(ScriptedModel::new(vec![reply]), tools())
                .expect("agent")
                .with_max_steps(1);
            let cancel = CancellationToken::new();
            let mut answers = Vec::new();
            let result = agent
                .run_with_cancel("Answer.", &cancel, |event| match event {
                    Event::Step(Step::Action(_)) => cancel.cancel(),
                    Event::Step(Step::FinalAnswer(step)) => answers.push(step.output),
                    _ => {}
                })
                .await
                .expect("run");
            assert_eq!(result.state, state);
            assert_eq!(result.output, output);
            assert_eq!(answers, [output]);
            assert_eq!(agent.model().requests().len(), 1);
        }
    }

    #[tokio::test]
    async fn cancellation_as_the_gate_returns_allow_does_not_invoke_the_tool() {
        struct StopAtApproval(CancellationToken);
        #[async_trait::async_trait]
        impl ApprovalGate for StopAtApproval {
            async fn decide(
                &self,
                _: &ToolSpec,
                _: &ToolCall,
            ) -> crate::approval::ApprovalDecision {
                self.0.cancel();
                crate::approval::ApprovalDecision::AllowOnce
            }
        }
        let cancel = CancellationToken::new();
        let count = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolSet::new();
        tools.insert(counting_tool("count", &count)).expect("tool");
        let model = ScriptedModel::new(vec![assistant_calling("count", json!({}))]);
        let mut agent = Agent::new(model, tools)
            .expect("agent")
            .with_max_steps(1)
            .with_approval_gate(Arc::new(StopAtApproval(cancel.clone())));
        let result = agent.run_with_cancel("Count.", &cancel, |_| {}).await.expect("run");
        assert_eq!(result.state, RunState::Cancelled);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        let Step::Action(step) = &agent.steps()[1] else {
            panic!("expected action")
        };
        assert!(matches!(&step.outcomes[0].result, Err(ToolError::Cancelled { .. })));
        assert_eq!(agent.model().requests().len(), 1);
    }

    #[tokio::test]
    async fn cancellation_stops_the_run_without_a_fallback_call() {
        let model = ScriptedModel::new(vec![assistant_calling("echo", json!({ "text": "one" }))]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");
        let interrupt = agent.interrupt();
        agent.model_mut().interrupt = Some(interrupt);

        let mut calls = Vec::new();
        let result = agent
            .run("Answer.", |event| {
                if let Event::Activity(Activity::ToolStarted {
                    call,
                    ..
                }) = event
                {
                    calls.push(call);
                }
            })
            .await
            .expect("run should succeed");

        assert_eq!(result.state, RunState::Cancelled);
        assert_eq!(result.output, Value::Null);
        assert!(calls.is_empty(), "a stop in the model's returning poll precedes dispatch");
        // 取消不触发兜底调用：仅第一次生成发生
        assert_eq!(agent.model().requests().len(), 1);
    }

    #[tokio::test]
    async fn cancellation_flag_resets_for_the_next_run() {
        let model = ScriptedModel::new(vec![
            assistant_calling("echo", json!({ "text": "one" })),
            final_answer(json!("done")),
        ]);
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");
        let interrupt = agent.interrupt();
        agent.model_mut().interrupt = Some(interrupt.clone());

        let cancelled = agent.run("First.", |_| {}).await.expect("run should succeed");
        assert_eq!(cancelled.state, RunState::Cancelled);

        // 移除模型的取消行为并预置一个陈旧标记：运行开始时应被清除
        agent.model_mut().interrupt = None;
        interrupt.cancel();
        let result = agent.run("Second.", |_| {}).await.expect("run should succeed");

        assert_eq!(result.state, RunState::Success);
        assert_eq!(result.output, json!("done"));
    }

    #[tokio::test]
    async fn generation_failure_aborts_the_run() {
        let model = ScriptedModel::failing(ModelError::Transport {
            reason: "offline".into(),
        });
        let mut agent = Agent::new(model, tools()).expect("agent should be constructed");

        let error = agent.run("Answer.", |_| {}).await.expect_err("run should fail");

        assert!(matches!(error, AgentError::Generation(_)));
        assert!(error.is_fatal());
    }

    #[tokio::test]
    async fn planning_runs_at_the_configured_interval() {
        let model = ScriptedModel::new(vec![
            Message::assistant("Initial plan <end_plan>"),
            assistant_calling("echo", json!({ "text": "one" })),
            assistant_calling("echo", json!({ "text": "two" })),
            Message::assistant("Updated plan <end_plan>"),
            assistant_calling("echo", json!({ "text": "three" })),
            final_answer(json!("done")),
        ]);
        let mut agent = Agent::new(model, tools())
            .expect("agent should be constructed")
            .with_planning_interval(Some(2))
            .with_max_steps(5);

        let result = agent.run("Plan twice.", |_| {}).await.expect("run should succeed");

        assert_eq!(result.state, RunState::Success);
        let planning: Vec<&PlanningStep> = agent
            .memory()
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Planning(planning) => Some(planning),
                _ => None,
            })
            .collect();
        assert_eq!(planning.len(), 2);
        assert_eq!(planning[0].plan, "Initial plan <end_plan>");
        assert_eq!(planning[1].plan, "Updated plan <end_plan>");

        let requests = agent.model().requests();
        let update = &requests[3];
        assert_eq!(update.stop_sequences, vec![prompt::PLAN_STOP_SEQUENCE.to_owned()]);
        assert_eq!(update.messages[0].role, Role::System);
        assert!(update.tools.is_empty());
    }

    #[tokio::test]
    async fn planning_can_be_disabled() {
        let model = ScriptedModel::new(vec![final_answer(json!(1))]);
        let mut agent = Agent::new(model, tools())
            .expect("agent should be constructed")
            .with_planning_interval(Some(0));

        agent.run("Answer.", |_| {}).await.expect("run should succeed");

        assert!(agent.memory().steps.iter().all(|step| !matches!(step, Step::Planning(_))));
    }

    #[tokio::test]
    async fn final_answer_tool_is_injected_only_when_absent() {
        let mut tools = tools();
        tools
            .insert(FunctionTool::new(
                ToolSpec::new(FINAL_ANSWER, "Custom final answer tool.", InputType::Any)
                    .input("answer", InputSpec::new(InputType::Any, "The answer.")),
                |arguments: &Map<String, Value>| {
                    Ok(arguments.get("answer").cloned().unwrap_or(Value::Null))
                },
            ))
            .expect("insertion should succeed");
        let model = ScriptedModel::new(vec![final_answer(json!("custom"))]);
        let agent = Agent::new(model, tools).expect("agent should be constructed");

        let spec = agent.tools().get(FINAL_ANSWER).expect("tool should exist").spec();
        assert_eq!(spec.description, "Custom final answer tool.");
    }
}
