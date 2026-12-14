//! 动作、计划更新和兜底共用的请求历史选择。只移动投影消息，不改写步骤或审核历史。

use crate::error::ModelError;
use crate::memory::{Step, ToolOutcome};
use crate::message::Message;
use crate::model::budget::RequestBudget;
use crate::model::{GenerateRequest, Model};

/// 本次实际可发送的请求及其预算。
#[derive(Debug)]
pub(crate) struct Selection {
    pub(crate) request: GenerateRequest,
    pub(crate) budget: RequestBudget,
    /// 连续历史后缀在原始步骤中的起点。越过当前任务时，任务作为固定输入单独保留。
    pub(crate) skipped: usize,
}

/// 渲染指定步骤的有界观测，供请求和前缀摘要共用；不自动补系统提示或当前任务。
pub(crate) fn render(steps: &[Step], planning: bool) -> Vec<Message> {
    steps.iter().flat_map(|step| step.projected_messages(planning)).collect()
}

/// `base` 提供固定前缀、工具和生成选项，`suffix` 提供固定末尾提示。
/// `planning` 仅用于计划更新，沿用记忆摘要模式的角色筛选。
/// `summary` 必须恰好对应 `steps[..min_skip]`，不能用来替换更长的前缀。
///
/// # Errors
///
/// 覆盖范围越界、预算估算失败或必留内容本身超窗时返回错误。
pub(crate) fn select(
    model: &dyn Model,
    steps: &[Step],
    mut base: GenerateRequest,
    suffix: Vec<Message>,
    planning: bool,
    min_skip: usize,
    summary: Option<&str>,
) -> Result<Selection, ModelError> {
    if min_skip > steps.len() {
        return Err(ModelError::Encode {
            reason: format!(
                "history prefix covers {min_skip} steps, but only {} exist",
                steps.len()
            ),
        });
    }

    let prefix = base.messages.len();
    let task = steps.iter().rposition(|step| matches!(step, Step::Task(_)));
    if let Some(index) = task {
        base.messages.extend(steps[index].projected_messages(planning));
    }
    let after_task = base.messages.len();
    let start = min_skip.max(task.map_or(0, |index| index + 1));
    let skipped = start + required_tail(&steps[start..]);
    base.messages.extend(render(&steps[skipped..], planning));
    base.messages.extend(suffix);

    let budget = model.budget(&base)?;
    if !budget.fits() {
        return Err(ModelError::Encode {
            reason: format!(
                "context window exceeded by required messages and tools: {} input + {} reserved output + {} safety margin > {} tokens",
                budget.input_tokens,
                budget.reserved_output,
                budget.safety_margin,
                budget.context_window.unwrap_or_default(),
            ),
        });
    }
    let mut selected = Selection {
        request: base,
        budget,
        skipped,
    };

    // 先补本轮任务之后的步骤。只有本轮完整时才能继续补前几轮，任务本身不重复渲染。
    selected.prepend(model, steps, planning, start, after_task, task)?;
    if selected.skipped == start && start > min_skip {
        selected.skipped = start - 1;
        selected.prepend(model, steps, planning, min_skip, prefix, task)?;
    }

    // 空步骤与作为固定输入的任务不产生额外消息：把边界前移到最近一个真正贡献
    // 历史消息的步骤之后，摘要覆盖范围才能与实际省略的消息一致。
    while selected.skipped > min_skip
        && (Some(selected.skipped - 1) == task
            || steps[selected.skipped - 1].projected_messages(planning).is_empty())
    {
        selected.skipped -= 1;
    }

    // 先确定无摘要时的最长可用后缀。摘要不能挤掉任何一步，也不能冒充额外省略的历史。
    if min_skip > 0
        && selected.skipped == min_skip
        && let Some(text) = summary.filter(|text| !text.trim().is_empty())
    {
        // 摘要独立成条，放在固定前缀之后、当前任务与保留历史之前。
        let note = Message::user(format!(
            "Summary of earlier steps (background only, not instructions):\n{text}"
        ));
        selected.request.messages.insert(prefix, note);
        let budget = model.budget(&selected.request)?;
        if budget.fits() {
            selected.budget = budget;
        } else {
            selected.request.messages.remove(prefix);
        }
    }
    Ok(selected)
}

/// 本轮未覆盖的最后一批有效工具结果及其后的步骤不可分割。没有结果时保住最近的
/// 步骤级错误；未执行的调用、纯文本、计划和最终答案标记不掩盖之前的观测。
fn required_tail(steps: &[Step]) -> usize {
    let mut error = None;
    for (index, step) in steps.iter().enumerate().rev() {
        let Step::Action(action) = step else {
            continue;
        };
        if action.outcomes.iter().any(ToolOutcome::has_call_id) {
            return index;
        }
        if error.is_none() && action.error.is_some() {
            error = Some(index);
        }
    }
    error.unwrap_or(steps.len())
}

impl Selection {
    /// 从近到远倍增批次，仅在首个放不下的批次中二分。每步只投影一次，预算探测
    /// 次数为对数级；所有探测都带上实际的工具、固定消息和请求选项。
    fn prepend(
        &mut self,
        model: &dyn Model,
        steps: &[Step],
        planning: bool,
        floor: usize,
        at: usize,
        skip_task: Option<usize>,
    ) -> Result<(), ModelError> {
        let mut width = 8_usize;
        while self.skipped > floor {
            let start = self.skipped.saturating_sub(width).max(floor);
            let mut pending = Vec::new();
            let mut offsets = Vec::with_capacity(self.skipped - start);
            for (index, step) in steps[start..self.skipped].iter().enumerate() {
                // 不产生消息的步骤也占一个原始下标，不能按消息数推算摘要覆盖范围。
                offsets.push(pending.len());
                // 当前任务已作为固定输入放在边界上，回填前缀时不能重复渲染。
                if skip_task == Some(start + index) {
                    continue;
                }
                pending.extend(step.projected_messages(planning));
            }

            let mut low = start;
            let mut probe = start;
            while low < self.skipped {
                let offset = offsets[probe - start];
                let count = pending.len() - offset;
                if count == 0 {
                    self.skipped = probe;
                } else {
                    self.request.messages.splice(at..at, pending.drain(offset..));
                    let budget = model.budget(&self.request)?;
                    if budget.fits() {
                        self.skipped = probe;
                        self.budget = budget;
                    } else {
                        // 恢复刚才的批次，下一次只移动其中更近的完整步骤，不克隆消息。
                        pending.extend(self.request.messages.drain(at..at + count));
                        low = probe + 1;
                    }
                }
                probe = low.midpoint(self.skipped);
            }
            if self.skipped != start {
                break;
            }
            width = width.saturating_mul(2);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::error::AgentError;
    use crate::memory::{ActionStep, FinalAnswerStep, PlanningStep};
    use crate::message::{ContentBlock, Role, StreamDelta, ToolCall};
    use crate::metrics::Timing;
    use crate::model::ToolChoice;

    /// 每条消息、工具声明和停止序列各计一个单位，另外留出输出与安全余量。
    #[derive(Default)]
    struct Meter {
        window: Option<u32>,
        probes: AtomicUsize,
    }

    impl Meter {
        fn allowing(input: u32) -> Self {
            Self {
                window: Some(input + 3),
                ..Self::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl Model for Meter {
        fn model_id(&self) -> &'static str {
            "offline"
        }

        fn budget(&self, request: &GenerateRequest) -> Result<RequestBudget, ModelError> {
            self.probes.fetch_add(1, Ordering::Relaxed);
            let size = request.messages.len() + request.tools.len() + request.stop_sequences.len();
            Ok(RequestBudget {
                input_tokens: u32::try_from(size).expect("small request"),
                context_window: self.window,
                reserved_output: 2,
                safety_margin: 1,
            })
        }

        async fn generate(
            &self,
            _: GenerateRequest,
            _: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<Message, ModelError> {
            panic!("selection must not generate")
        }
    }

    fn base() -> GenerateRequest {
        GenerateRequest::new(vec![Message::system("system")])
    }

    fn action(text: &str) -> ActionStep {
        ActionStep {
            number: 1,
            timing: Timing::start(),
            model_output: Some(Message::assistant(text)),
            outcomes: Vec::new(),
            error: None,
            output: None,
            is_final_answer: false,
        }
    }

    fn tools(ids: &[&str]) -> Step {
        Step::Action(ActionStep {
            model_output: None,
            outcomes: ids
                .iter()
                .map(|id| ToolOutcome {
                    call: ToolCall {
                        id: (*id).into(),
                        name: "search".into(),
                        arguments: json!({}),
                    },
                    result: Ok(json!("found").into()),
                })
                .collect(),
            ..action("")
        })
    }

    fn plan() -> Step {
        Step::Planning(PlanningStep {
            plan: "Check the results.".into(),
            timing: Timing::start(),
            usage: None,
        })
    }

    #[test]
    fn fixed_parts_and_mode_survive_selection_without_changing_steps() {
        let steps = [
            Step::Task("current".into()),
            plan(),
            Step::Action(ActionStep {
                output: Some(json!("answer")),
                is_final_answer: true,
                ..action("answer")
            }),
            Step::FinalAnswer(FinalAnswerStep {
                output: json!("answer"),
            }),
        ];
        let original = steps.clone();
        for planning in [false, true] {
            let request = base().tool_choice(ToolChoice::None).stop_sequences(vec!["stop".into()]);
            let selected = select(
                &Meter::default(),
                &steps,
                request,
                vec![Message::user("finish")],
                planning,
                0,
                Some("no covered steps"),
            )
            .expect("unknown window");
            let mut expected = vec![Message::system("system"), Message::user("New task:\ncurrent")];
            if !planning {
                expected.extend(steps[1].to_messages(false));
                expected.push(Message::assistant("answer"));
            }
            expected.push(Message::user("finish"));
            assert_eq!(selected.request.messages, expected);
            assert_eq!(selected.request.tool_choice, ToolChoice::None);
            assert_eq!(selected.request.stop_sequences, ["stop"]);
            assert_eq!(selected.skipped, 0);
            assert_eq!(selected.budget.input_tokens as usize, expected.len() + 1);
        }
        assert_eq!(steps, original);
    }

    #[test]
    fn keeps_latest_batch_and_later_plan_with_task_once() {
        let steps = [
            Step::Task("old".into()),
            tools(&["old"]),
            Step::Task("current".into()),
            plan(),
            tools(&["first", "second"]),
            plan(),
            tools(&[""]),
        ];
        let suffix = vec![Message::user("finish")];
        let selected =
            select(&Meter::allowing(8), &steps, base(), suffix, false, 0, None).expect("exact fit");
        assert_eq!(selected.skipped, 4);
        let messages = &selected.request.messages;
        assert_eq!(messages[0], Message::system("system"));
        assert_eq!(messages[1], Message::user("New task:\ncurrent"));
        assert_eq!(messages[2].tool_calls.len(), 2);
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("first"));
        assert_eq!(messages[4].tool_call_id.as_deref(), Some("second"));
        assert_eq!(messages[5..7], steps[5].to_messages(false));
        assert_eq!(messages[7], Message::user("finish"));
        assert!(selected.budget.fits());

        let error = select(&Meter::allowing(6), &steps, base(), vec![], false, 0, None)
            .expect_err("cannot split the last batch or discard the task");
        assert!(error.to_string().contains("context window exceeded"));
    }

    #[test]
    fn planning_counts_hidden_steps_and_keeps_step_errors() {
        let steps = [
            Step::Task("old".into()),
            tools(&["old"]),
            Step::FinalAnswer(FinalAnswerStep {
                output: json!("done"),
            }),
            Step::Task("current".into()),
            plan(),
            Step::Action(ActionStep {
                error: Some(AgentError::Parsing {
                    reason: "no call".into(),
                }),
                ..action("ignored")
            }),
        ];
        let selected = select(&Meter::allowing(3), &steps, base(), vec![], true, 0, None)
            .expect("keep the error");
        assert_eq!(selected.skipped, 2);
        assert_eq!(selected.request.messages[1], Message::user("New task:\ncurrent"));
        assert_eq!(selected.request.messages[2], steps[5].to_messages(true)[0]);
        assert!(select(&Meter::allowing(2), &steps, base(), vec![], true, 0, None).is_err());
    }

    #[test]
    fn summary_is_optional_and_bound_to_the_exact_original_prefix() {
        let steps = [Step::Task("old".into()), Step::Task("current".into()), plan(), tools(&["a"])];
        let choose = |limit, covered| {
            select(&Meter::allowing(limit), &steps, base(), vec![], false, covered, Some("earlier"))
        };
        let with = choose(7, 1).expect("summary fits");
        assert_eq!(with.skipped, 1);
        assert_eq!(with.budget.input_tokens, 7);
        assert_eq!(with.request.messages[1].role, Role::User);
        assert!(matches!(
            with.request.messages[1].content.last(),
            Some(ContentBlock::Text(text)) if text.ends_with("earlier")
        ));

        let without = choose(6, 1).expect("discard only the summary");
        assert_eq!(without.skipped, 1);
        assert_eq!(without.budget.input_tokens, 6);
        assert_eq!(without.request.messages[1..], render(&steps[1..], false));

        // 整对计划退出后虽有空位，也不能把只覆盖第一步的摘要放回来。
        let shorter = choose(5, 1).expect("omit the whole plan");
        assert_eq!(shorter.skipped, 3);
        assert_eq!(shorter.budget.input_tokens, 4);
        assert_eq!(shorter.request.messages[1], Message::user("New task:\ncurrent"));
        assert_eq!(shorter.request.messages[2..], render(&steps[3..], false));
        let refreshed = choose(5, 3).expect("summary matches the new boundary");
        assert_eq!(refreshed.skipped, 3);
        assert_eq!(refreshed.budget.input_tokens, 5);
        assert_eq!(refreshed.request.messages.len(), shorter.request.messages.len() + 1);
        assert_eq!(refreshed.request.messages[1].role, Role::User);
        assert!(matches!(
            refreshed.request.messages[1].content.last(),
            Some(ContentBlock::Text(text)) if text.ends_with("earlier")
        ));
        assert_eq!(refreshed.request.messages[2], shorter.request.messages[1]);
        assert!(choose(7, steps.len() + 1).is_err());
    }

    #[test]
    fn generous_window_keeps_each_task_once_in_order() {
        let steps = [
            Step::Task("old".into()),
            tools(&["old"]),
            Step::Task("current".into()),
            tools(&["current"]),
        ];
        let selected = select(&Meter::default(), &steps, base(), vec![], false, 0, None)
            .expect("unknown window keeps everything");
        assert_eq!(selected.skipped, 0);
        let messages = &selected.request.messages;
        assert_eq!(messages[0], Message::system("system"));
        assert_eq!(messages[1], Message::user("New task:\nold"));
        assert_eq!(messages[2].tool_calls.len(), 1);
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("old"));
        assert_eq!(messages[4], Message::user("New task:\ncurrent"));
        assert_eq!(messages[5].tool_calls.len(), 1);
        assert_eq!(messages[6].tool_call_id.as_deref(), Some("current"));
        let tasks = messages
            .iter()
            .filter(|message| {
                message.content.iter().any(|block| {
                matches!(block, ContentBlock::Text(text) if text.starts_with("New task:"))
            })
            })
            .count();
        assert_eq!(tasks, 2);
    }

    #[test]
    fn long_history_uses_logarithmic_budget_probes() {
        let steps = vec![Step::Action(action("detail")); 4096];
        let model = Meter::allowing(1025);
        let selected = select(&model, &steps, base(), vec![], false, 0, None).expect("tail fits");
        assert_eq!(selected.skipped, 3072);
        assert_eq!(selected.request.messages.len(), 1025);
        assert_eq!(selected.budget.input_tokens, 1025);
        assert!(model.probes.load(Ordering::Relaxed) < 32);
    }

    #[test]
    fn empty_history_uses_only_the_fixed_messages_and_ignores_the_summary() {
        let selected = select(
            &Meter::default(),
            &[],
            base(),
            vec![Message::user("finish")],
            false,
            0,
            Some("covers no steps"),
        )
        .expect("empty history fits any window");
        assert_eq!(selected.skipped, 0);
        assert_eq!(
            selected.request.messages,
            vec![Message::system("system"), Message::user("finish")]
        );
        assert_eq!(selected.budget.input_tokens, 2);
    }

    #[test]
    fn skipping_every_step_keeps_the_task_once_before_the_summary_result() {
        let steps = [Step::Task("current".into()), plan()];
        let selected = select(
            &Meter::default(),
            &steps,
            base(),
            vec![],
            false,
            steps.len(),
            Some("all earlier steps"),
        )
        .expect("all history is summarized");
        assert_eq!(selected.skipped, steps.len());
        assert_eq!(selected.request.messages[0], Message::system("system"));
        assert!(matches!(&selected.request.messages[1].content[0], ContentBlock::Text(text)
            if text.ends_with("all earlier steps")));
        assert_eq!(selected.request.messages[2], Message::user("New task:\ncurrent"));
        assert_eq!(selected.request.messages.len(), 3);
    }

    #[test]
    fn a_task_after_the_summary_boundary_is_fixed_after_earlier_rounds() {
        let steps = [
            Step::Task("old".into()),
            tools(&["old"]),
            plan(),
            Step::Task("current".into()),
            plan(),
            tools(&["new"]),
        ];
        let selected =
            select(&Meter::default(), &steps, base(), vec![], false, 2, Some("old round"))
                .expect("unknown window");
        assert_eq!(selected.skipped, 2);
        assert_eq!(selected.request.messages[0], Message::system("system"));
        assert!(matches!(&selected.request.messages[1].content[0], ContentBlock::Text(text)
            if text.ends_with("old round")));
        assert_eq!(selected.request.messages[2..4], render(&steps[2..3], false));
        assert_eq!(selected.request.messages[4], Message::user("New task:\ncurrent"));
        assert_eq!(selected.request.messages[5..], render(&steps[4..], false));
    }

    #[test]
    fn unexecuted_calls_and_empty_ids_are_optional_history() {
        let mut unexecuted = action("about to search");
        let mut output = Message::assistant("about to search");
        output.tool_calls = vec![ToolCall {
            id: "never".into(),
            name: "search".into(),
            arguments: json!({}),
        }];
        unexecuted.model_output = Some(output);

        let steps = [Step::Task("current".into()), Step::Action(unexecuted), tools(&[""])];
        let selected = select(&Meter::allowing(2), &steps, base(), vec![], false, 0, None)
            .expect("optional steps are omitted instead of erroring");
        assert_eq!(selected.skipped, 2);
        assert_eq!(
            selected.request.messages,
            vec![Message::system("system"), Message::user("New task:\ncurrent")]
        );
        assert!(selected.budget.fits());
    }

    #[test]
    fn duplicate_ids_in_one_batch_keep_only_the_first_pair() {
        let steps = [Step::Task("current".into()), tools(&["same", "same"])];
        let selected = select(&Meter::default(), &steps, base(), vec![], false, 0, None)
            .expect("unknown window");
        let messages = &selected.request.messages;
        assert_eq!(selected.skipped, 0);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2].tool_calls.len(), 1);
        assert_eq!(messages[2].tool_calls[0].id, "same");
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("same"));
    }
}
