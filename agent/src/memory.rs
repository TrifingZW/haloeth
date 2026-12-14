//! 会话记忆：步骤类型族与上下文构建。
//!
//! 该模块同时承担会话状态容器的职责：Haloeth 为单会话设计，记忆即会话状态的单点来源。
//!
//! 与 smolagents 的差异：
//! - 系统提示是记忆字段而非独立步骤类型：会话内不变，无需一个无行为的类型。
//! - 动作步骤不保存模型输入消息：避免记忆随步数平方增长；审计需求由事件流承担。

pub mod observation;

use std::collections::HashSet;

use serde_json::Value;

use crate::error::AgentError;
use crate::error::ToolError;
use crate::message::{ContentBlock, ImageSource, Message, Role, ToolCall};
use crate::metrics::{Timing, TokenUsage};

/// 错误回灌时附带的重试提示。
const RETRY_HINT: &str = "Now let's retry: take care not to repeat previous errors! If you have retried several times, try a completely different approach.";

/// 计划步骤之后用于制造角色切换的提示文本。
const PLAN_CONTINUATION: &str = "Now proceed and carry out this plan.";

/// 记忆中的一个步骤。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum Step {
    /// 任务。
    Task(TaskStep),
    /// 一次动作。
    Action(ActionStep),
    /// 一次计划。
    Planning(PlanningStep),
    /// 最终答案。
    FinalAnswer(FinalAnswerStep),
}

impl Step {
    /// 渲染为对话消息；摘要模式丢弃系统提示与计划步骤，并丢弃助手文本。
    pub fn to_messages(&self, summary_mode: bool) -> Vec<Message> {
        match self {
            Self::Task(step) => step.to_messages(summary_mode),
            Self::Action(step) => step.to_messages(summary_mode, &step.outcomes, render_outcome),
            Self::Planning(step) => step.to_messages(summary_mode),
            Self::FinalAnswer(step) => step.to_messages(summary_mode),
        }
    }

    /// 请求专用的整步投影。只对工具观测限量，历史与审核仍走原始渲染。
    pub(crate) fn projected_messages(&self, planning: bool) -> Vec<Message> {
        let Self::Action(step) = self else {
            return self.to_messages(planning);
        };

        // 旧快照中的空标识无法配对；同批重复标识只回放第一对，不跨步骤去重。
        let mut seen = HashSet::new();
        let paired = step
            .outcomes
            .iter()
            .filter(|&outcome| outcome.has_call_id() && seen.insert(outcome.call.id.as_str()));
        step.to_messages(planning, paired, observation::project)
    }

    /// 返回该步骤消耗的 **Token** 用量。
    pub fn usage(&self) -> Option<TokenUsage> {
        match self {
            Self::Action(step) => step.model_output.as_ref().and_then(|output| output.usage),
            Self::Planning(step) => step.usage,
            Self::Task(_) | Self::FinalAnswer(_) => None,
        }
    }
}

/// 任务步骤。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskStep {
    /// 任务文本。
    pub task: String,
    /// 任务附带的图像。
    pub images: Vec<ImageSource>,
}

impl From<&str> for TaskStep {
    fn from(task: &str) -> Self {
        Self {
            task: task.to_owned(),
            images: Vec::new(),
        }
    }
}

impl From<String> for TaskStep {
    fn from(task: String) -> Self {
        Self {
            task,
            images: Vec::new(),
        }
    }
}

impl TaskStep {
    /// 渲染为用户消息，前缀标记为任务，便于模型区分多轮输入。
    fn to_messages(&self, _summary_mode: bool) -> Vec<Message> {
        let mut content = vec![ContentBlock::text(format!("New task:\n{}", self.task))];
        content.extend(self.images.iter().cloned().map(ContentBlock::Image));
        vec![Message::new(Role::User, content)]
    }
}

/// 一次动作步骤。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ActionStep {
    /// 步号。
    pub number: u32,
    /// 计时。
    pub timing: Timing,
    /// 模型输出消息，保留助手文本与原始工具调用。
    pub model_output: Option<Message>,
    /// 工具调用及其执行结果，按调用顺序排列。
    pub outcomes: Vec<ToolOutcome>,
    /// 步骤级错误，仅用于无关联调用的失败。
    pub error: Option<AgentError>,
    /// 步骤产出的值。
    pub output: Option<Value>,
    /// 该步骤是否产出最终答案。
    pub is_final_answer: bool,
}

impl ActionStep {
    /// 渲染为对话消息。
    ///
    /// 渲染顺序即上下文构建算法：助手文本 → 工具调用 → 逐条观测 → 错误与重试提示。
    /// 工具调用取自已执行的调用集合，保证每个调用都有对应的结果消息。
    fn to_messages<'a>(
        &self,
        summary_mode: bool,
        outcomes: impl IntoIterator<Item = &'a ToolOutcome>,
        observe: fn(&ToolOutcome) -> Vec<ContentBlock>,
    ) -> Vec<Message> {
        let mut messages = Vec::new();

        if let Some(output) = &self.model_output
            && !summary_mode
            && !output.content.is_empty()
        {
            messages.push(Message::new(Role::Assistant, output.content.clone()));
        }

        // 中途取消时模型可能还请求了未执行的调用。调用与响应必须来自同一条观测，
        // 先把原值借给渲染器，避免为限量投影复制完整的媒体块。
        let call_index = messages.len();
        let mut calls = Vec::new();
        for outcome in outcomes {
            calls.push(outcome.call.clone());
            messages.push(Message::tool_response_blocks(outcome.call.id.clone(), observe(outcome)));
        }
        if !calls.is_empty() {
            messages.insert(call_index, Message::tool_calls(calls));
        }

        if let Some(error) = &self.error {
            messages.push(Message::user(format!("Error: {error}\n{RETRY_HINT}")));
        }

        messages
    }
}

/// 一次工具调用的执行结果。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolOutcome {
    /// 被执行的调用。
    pub call: ToolCall,
    /// 执行结果；失败时为工具错误。
    pub result: Result<crate::tool::ToolOutput, ToolError>,
}

impl ToolOutcome {
    /// 投影与历史选择共用同一配对条件，不改写提供方的原始标识。
    pub(crate) fn has_call_id(&self) -> bool {
        !self.call.id.trim().is_empty()
    }
}

/// 计划步骤。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanningStep {
    /// 计划正文。
    pub plan: String,
    /// 计时。
    pub timing: Timing,
    /// **Token** 用量。
    pub usage: Option<TokenUsage>,
}

impl PlanningStep {
    /// 渲染为「助手计划 + 用户继续执行」两条消息；后一条消息制造角色切换，
    /// 防止模型把计划视为未完成的输出而继续续写。
    fn to_messages(&self, summary_mode: bool) -> Vec<Message> {
        if summary_mode {
            return Vec::new();
        }
        vec![Message::assistant(self.plan.clone()), Message::user(PLAN_CONTINUATION)]
    }
}

/// 最终答案步骤。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FinalAnswerStep {
    /// 输出值。
    pub output: Value,
}

impl FinalAnswerStep {
    /// 不产生消息。
    fn to_messages(&self, _summary_mode: bool) -> Vec<Message> {
        Vec::new()
    }
}

/// 会话记忆：系统提示与全部步骤。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Memory {
    /// 系统提示。
    pub system_prompt: String,
    /// 步骤序列。
    pub steps: Vec<Step>,
}

impl Memory {
    /// 以系统提示构造空记忆。
    pub fn new(system_prompt: impl Into<String>) -> Self {
        Self {
            system_prompt: system_prompt.into(),
            steps: Vec::new(),
        }
    }

    /// 追加步骤。
    pub fn push(&mut self, step: Step) {
        self.steps.push(step);
    }

    /// 清空步骤，保留系统提示。
    pub fn reset(&mut self) {
        self.steps.clear();
    }

    /// 渲染完整上下文，供动作步骤使用。
    pub fn context(&self) -> Vec<Message> {
        self.render(false)
    }

    /// 渲染摘要上下文，供计划更新与汇报使用：丢弃系统提示、计划步骤与助手文本。
    pub fn summary(&self) -> Vec<Message> {
        self.render(true)
    }

    /// 渲染全部步骤，不含系统提示。
    pub fn history(&self) -> Vec<Message> {
        self.steps.iter().flat_map(|step| step.to_messages(false)).collect()
    }

    /// 返回累计 **Token** 用量。
    pub fn usage(&self) -> TokenUsage {
        self.steps
            .iter()
            .filter_map(Step::usage)
            .fold(TokenUsage::default(), |total, usage| total + usage)
    }

    /// 按模式渲染全部消息。
    fn render(&self, summary_mode: bool) -> Vec<Message> {
        let mut messages = Vec::new();
        if !summary_mode {
            messages.push(Message::system(self.system_prompt.clone()));
        }
        messages.extend(self.steps.iter().flat_map(|step| step.to_messages(summary_mode)));
        messages
    }
}

/// 完整观测只用于原始记忆视图，不经过请求限量或标识过滤。
fn render_outcome(outcome: &ToolOutcome) -> Vec<ContentBlock> {
    match &outcome.result {
        Ok(output) => render_output(output),
        Err(error) => vec![ContentBlock::text(render_failure(error))],
    }
}

/// 渲染工具输出为内容块；结构化值转成文本块，媒体块原样保留。
fn render_output(output: &crate::tool::ToolOutput) -> Vec<crate::message::ContentBlock> {
    match output {
        crate::tool::ToolOutput::Json(value) => {
            vec![crate::message::ContentBlock::text(render_value(value))]
        }
        crate::tool::ToolOutput::Blocks(blocks) => blocks.clone(),
    }
}

/// 渲染工具输出为观测文本；字符串直接使用其内容，其余值使用 **JSON** 文本。
fn render_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// 渲染失败的工具调用为观测文本。
///
/// 已拒绝与已取消是终态：不附重试提示，避免模型把用户拒绝当成临时故障反复尝试。
fn render_failure(error: &ToolError) -> String {
    match error {
        ToolError::Denied {
            ..
        }
        | ToolError::Cancelled {
            ..
        } => format!("Error: {error}"),
        _ => format!("Error: {error}\n{RETRY_HINT}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::normalize;
    use crate::message::wire::WireRole;
    use serde_json::json;

    fn search_call() -> ToolCall {
        ToolCall {
            id: "call_1".into(),
            name: "search".into(),
            arguments: json!({ "query": "rust" }),
        }
    }

    fn trivial_action(number: u32) -> ActionStep {
        ActionStep {
            number,
            timing: Timing::start(),
            model_output: Some(Message::assistant("thinking")),
            outcomes: Vec::new(),
            error: None,
            output: None,
            is_final_answer: false,
        }
    }

    #[test]
    fn task_step_renders_user_message_with_images() {
        let step = Step::Task(TaskStep {
            task: "Find the answer.".into(),
            images: vec![ImageSource::Url("https://example.com/a.png".into())],
        });

        let messages = step.to_messages(false);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[0].content[0], ContentBlock::text("New task:\nFind the answer."));
        assert_eq!(messages[0].content[1], ContentBlock::image_url("https://example.com/a.png"));
    }

    #[test]
    fn task_step_accepts_string_into() {
        let step: TaskStep = "Answer this.".into();

        assert_eq!(step.task, "Answer this.");
        assert!(step.images.is_empty());
    }

    #[test]
    fn action_step_renders_output_calls_and_observations() {
        let call = search_call();
        let step = Step::Action(ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: Some(Message::assistant("I will search.")),
            outcomes: vec![ToolOutcome {
                call: call.clone(),
                result: Ok(json!("42 results").into()),
            }],
            error: None,
            output: None,
            is_final_answer: false,
        });

        let messages = step.to_messages(false);

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].role, Role::Assistant);
        assert_eq!(messages[0].content, vec![ContentBlock::text("I will search.")]);
        assert_eq!(messages[1].role, Role::ToolCall);
        assert_eq!(messages[1].tool_calls, vec![call]);
        assert_eq!(messages[2].role, Role::ToolResponse);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(messages[2].content, vec![ContentBlock::text("42 results")]);
    }

    #[test]
    fn action_step_renders_object_output_as_json_text() {
        let call = search_call();
        let step = Step::Action(ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: None,
            outcomes: vec![ToolOutcome {
                call,
                result: Ok(json!({ "hits": 2 }).into()),
            }],
            error: None,
            output: None,
            is_final_answer: false,
        });

        let messages = step.to_messages(false);

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::ToolCall);
        assert_eq!(messages[1].content, vec![ContentBlock::text(r#"{"hits":2}"#)]);
    }

    #[test]
    fn action_step_renders_tool_failures_with_retry_hint() {
        let call = search_call();
        let step = Step::Action(ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: None,
            outcomes: vec![ToolOutcome {
                call,
                result: Err(ToolError::UnknownTool {
                    name: "search".into(),
                }),
            }],
            error: None,
            output: None,
            is_final_answer: false,
        });

        let messages = step.to_messages(false);
        let observation = match &messages[1].content[0] {
            ContentBlock::Text(text) => text,
            other => panic!("expected text content, got {other:?}"),
        };

        assert!(observation.starts_with("Error: unknown tool: 'search'"));
        assert!(observation.contains("Now let's retry"));
    }

    #[test]
    fn action_step_renders_step_error_as_user_message() {
        let step = Step::Action(ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: Some(Message::assistant("no call")),
            outcomes: Vec::new(),
            error: Some(AgentError::Parsing {
                reason: "no tool call was provided".into(),
            }),
            output: None,
            is_final_answer: false,
        });

        let messages = step.to_messages(false);

        assert_eq!(messages[0].role, Role::Assistant);
        assert_eq!(messages[1].role, Role::User);
        let text = match &messages[1].content[0] {
            ContentBlock::Text(text) => text,
            other => panic!("expected text content, got {other:?}"),
        };
        assert!(
            text.starts_with("Error: failed to parse the model output: no tool call was provided")
        );
    }

    #[test]
    fn planning_step_renders_plan_and_continuation() {
        let step = Step::Planning(PlanningStep {
            plan: "1. Search".into(),
            timing: Timing::start(),
            usage: None,
        });

        let messages = step.to_messages(false);

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::Assistant);
        assert_eq!(messages[0].content, vec![ContentBlock::text("1. Search")]);
        assert_eq!(messages[1].role, Role::User);
        assert_eq!(messages[1].content, vec![ContentBlock::text(PLAN_CONTINUATION)]);
    }

    #[test]
    fn final_answer_step_renders_nothing() {
        let step = Step::FinalAnswer(FinalAnswerStep {
            output: json!(42),
        });

        assert!(step.to_messages(false).is_empty());
    }

    #[test]
    fn summary_mode_drops_system_prompt_plans_and_assistant_text() {
        let call = search_call();
        let mut memory = Memory::new("system prompt");
        memory.push(Step::Planning(PlanningStep {
            plan: "1. Search".into(),
            timing: Timing::start(),
            usage: None,
        }));
        memory.push(Step::Action(ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: Some(Message::assistant("thinking")),
            outcomes: vec![ToolOutcome {
                call,
                result: Ok(json!("42 results").into()),
            }],
            error: None,
            output: None,
            is_final_answer: false,
        }));

        let context = memory.context();
        let summary = memory.summary();

        assert_eq!(context.len(), 6);
        assert_eq!(context[0].role, Role::System);
        assert_eq!(summary.len(), 2);
        assert!(summary.iter().all(|message| message.role != Role::System));
        assert!(summary.iter().all(|message| message.role != Role::Assistant));
        assert!(summary.iter().all(|message| message.role != Role::User));
    }

    #[test]
    fn history_renders_steps_without_system_prompt() {
        let mut memory = Memory::new("system prompt");
        memory.push(Step::Task("task".into()));

        let history = memory.history();

        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, Role::User);
    }

    #[test]
    fn memory_accumulates_usage_across_steps() {
        let mut memory = Memory::new("system prompt");
        memory.push(Step::Action(ActionStep {
            model_output: Some(Message::assistant("a").with_usage(TokenUsage::new(10, 5))),
            ..trivial_action(1)
        }));
        memory.push(Step::Planning(PlanningStep {
            plan: "1. Search".into(),
            timing: Timing::start(),
            usage: Some(TokenUsage::new(3, 2)),
        }));

        assert_eq!(memory.usage(), TokenUsage::new(13, 7));
    }

    #[test]
    fn reset_clears_steps_and_keeps_system_prompt() {
        let mut memory = Memory::new("system prompt");
        memory.push(Step::Task("task".into()));

        memory.reset();

        assert!(memory.steps.is_empty());
        assert_eq!(memory.system_prompt, "system prompt");
    }

    #[test]
    fn projected_observations_do_not_replace_raw_history() {
        let mut memory = Memory::new("system");
        let blocks = vec![
            ContentBlock::text("x".repeat(1024 * 1024)),
            ContentBlock::Image(ImageSource::Base64 {
                media_type: "image/png".into(),
                data: "AAAA".repeat(1024),
            }),
        ];
        let outcome = ToolOutcome {
            call: search_call(),
            result: Ok(crate::tool::ToolOutput::Blocks(blocks.clone())),
        };
        let expected = observation::project(&outcome);
        memory.push(Step::Action(ActionStep {
            outcomes: vec![outcome],
            ..trivial_action(1)
        }));

        for planning in [false, true] {
            let messages = memory.steps[0].projected_messages(planning);
            let response = messages.last().expect("tool response");
            assert_eq!(response.content, expected);
            assert_ne!(response.content, blocks);
            assert_eq!(messages, memory.steps[0].projected_messages(planning));
        }
        assert_eq!(memory.history()[2].content, blocks);
        assert_eq!(memory.context()[3].content, blocks);
        assert_eq!(memory.summary()[1].content, blocks);
    }

    #[test]
    fn projection_pairs_only_recorded_results_even_after_cancellation() {
        let first = search_call();
        let mut cancelled = search_call();
        cancelled.id = "cancelled".into();
        let mut missing = search_call();
        missing.id = "never_started".into();
        let mut output = Message::assistant("Looking up both sources.");
        output.tool_calls = vec![first.clone(), cancelled.clone(), missing];
        let step = Step::Action(ActionStep {
            model_output: Some(output),
            outcomes: vec![
                ToolOutcome {
                    call: first.clone(),
                    result: Ok(json!("found").into()),
                },
                ToolOutcome {
                    call: cancelled.clone(),
                    result: Err(ToolError::Cancelled {
                        name: "search".into(),
                    }),
                },
            ],
            ..trivial_action(1)
        });

        let messages = step.projected_messages(false);
        assert_eq!(messages.len(), 4);
        assert!(messages[0].tool_calls.is_empty());
        assert_eq!(messages[1].tool_calls, [first, cancelled]);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("cancelled"));
        assert!(matches!(&messages[3].content[0], ContentBlock::Text(text)
            if !text.contains(RETRY_HINT)));
        assert_eq!(step.projected_messages(true), messages[1..]);
    }

    #[test]
    fn projection_does_not_invent_results_or_reuse_ambiguous_ids() {
        let mut action = trivial_action(1);
        action.model_output = Some(Message::tool_calls(vec![search_call()]));
        assert!(Step::Action(action.clone()).projected_messages(false).is_empty());

        action.model_output = None;
        for id in ["", "same", "same"] {
            let mut call = search_call();
            call.id = id.into();
            action.outcomes.push(ToolOutcome {
                call,
                result: Ok(json!("result").into()),
            });
        }
        let step = Step::Action(action);
        let messages = step.projected_messages(false);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].tool_calls.len(), 1);
        assert_eq!(messages[0].tool_calls[0].id, "same");
        assert_eq!(messages[1].tool_call_id.as_deref(), Some("same"));
        assert_eq!(step.to_messages(false)[0].tool_calls.len(), 3);
    }

    #[test]
    fn rendered_context_projects_to_protocol_messages() {
        let call = search_call();
        let mut memory = Memory::new("You are an agent.");
        memory.push(Step::Task("Find the answer.".into()));
        memory.push(Step::Action(ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: Some(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::text("Searching.")],
                tool_calls: vec![call.clone()],
                tool_call_id: None,
                usage: None,
            }),
            outcomes: vec![ToolOutcome {
                call,
                result: Ok(json!("ok").into()),
            }],
            error: None,
            output: None,
            is_final_answer: false,
        }));

        let wire = normalize(&memory.context());

        let roles: Vec<WireRole> = wire.iter().map(|message| message.role).collect();
        assert_eq!(roles, [WireRole::System, WireRole::User, WireRole::Assistant, WireRole::Tool]);
        let calls = wire[2].tool_calls.as_ref().expect("calls should be projected once");
        assert_eq!(calls.len(), 1);
        assert_eq!(wire[3].tool_call_id.as_deref(), Some("call_1"));
    }
}
