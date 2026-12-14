//! 会话上下文的持久化表示。
//!
//! 代理本身不读写文件：它只把记忆中的步骤导出为 [`ContextSnapshot`]，由前端决定存到哪里。
//! 系统提示不入快照，每次构建代理时按当前工具与 Skill 重新生成。

use serde::{Deserialize, Serialize};

use super::summary::{PROMPT_VERSION, SummaryCache};
use crate::memory::{Memory, Step};

/// 当前快照格式版本。
pub const CONTEXT_VERSION: u32 = 1;

/// 一次运行的上下文快照：已完成的步骤序列与可选的摘要缓存。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextSnapshot {
    /// 格式版本。
    pub version: u32,
    /// 步骤序列。
    pub steps: Vec<Step>,
    /// 省略前缀的摘要缓存；旧快照没有该字段。
    ///
    /// 摘要属于可重建的派生数据：字段缺失、版本未知或结构畸形时都按无缓存处理，
    /// 不让整个会话读取失败。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_summary"
    )]
    pub summary: Option<SummaryCache>,
}

impl Default for ContextSnapshot {
    fn default() -> Self {
        Self {
            version: CONTEXT_VERSION,
            steps: Vec::new(),
            summary: None,
        }
    }
}

impl ContextSnapshot {
    /// 以步骤构造快照。
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            version: CONTEXT_VERSION,
            steps,
            summary: None,
        }
    }

    /// 附带摘要缓存。
    #[must_use]
    pub fn with_summary(mut self, summary: Option<SummaryCache>) -> Self {
        self.summary = summary;
        self
    }

    /// 快照是否为空。
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// 逐字段读取摘要，失败时丢弃；步骤仍按原样恢复。
fn deserialize_summary<'de, D>(deserializer: D) -> Result<Option<SummaryCache>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(value) = Option::<serde_json::Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    match serde_json::from_value::<SummaryCache>(value) {
        Ok(cache)
            if cache.prompt_version == PROMPT_VERSION
                && cache.covered_steps > 0
                && !cache.text.trim().is_empty() =>
        {
            Ok(Some(cache))
        }
        Ok(_) => {
            tracing::warn!("丢弃不可用的会话摘要缓存，继续读取步骤");
            Ok(None)
        }
        Err(error) => {
            tracing::warn!(%error, "丢弃畸形的会话摘要缓存，继续读取步骤");
            Ok(None)
        }
    }
}

impl Memory {
    /// 导出上下文快照。
    pub fn snapshot(&self) -> ContextSnapshot {
        ContextSnapshot::new(self.steps.clone())
    }

    /// 从快照恢复步骤；系统提示保持不变。
    pub fn restore(&mut self, snapshot: ContextSnapshot) {
        self.steps = snapshot.steps;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{ActionStep, TaskStep, ToolOutcome};
    use crate::message::ToolCall;
    use crate::metrics::Timing;
    use crate::runtime::summary::{PROMPT_VERSION, SummaryCache};
    use serde_json::json;

    fn sample() -> Memory {
        let mut memory = Memory::new("system");
        memory.push(Step::Task(TaskStep::from("任务")));
        memory.push(Step::Action(ActionStep {
            number: 1,
            timing: Timing::from_duration(std::time::Duration::from_millis(12)),
            model_output: None,
            outcomes: vec![ToolOutcome {
                call: ToolCall {
                    id: "call_1".into(),
                    name: "echo".into(),
                    arguments: json!({ "text": "hi" }),
                },
                result: Ok(json!("hi").into()),
            }],
            error: None,
            output: None,
            is_final_answer: false,
        }));
        memory
    }

    #[test]
    fn snapshots_round_trip_through_json() {
        let memory = sample();
        let snapshot = memory.snapshot();

        let json = serde_json::to_string(&snapshot).expect("snapshot should serialize");
        let restored: ContextSnapshot =
            serde_json::from_str(&json).expect("snapshot should deserialize");

        assert_eq!(restored.version, CONTEXT_VERSION);
        assert_eq!(restored.steps.len(), 2);
        assert!(restored.summary.is_none());
        // 计时以毫秒保存，比较序列化结果而不是 `Instant` 数值。
        let round_trip = serde_json::to_string(&restored).expect("snapshot should serialize");
        assert_eq!(round_trip, json);
        let replayed = serde_json::to_value(&restored).expect("snapshot should convert");
        assert_eq!(replayed["steps"][1]["Action"]["outcomes"][0]["call"]["name"], "echo");
        assert!(replayed.get("summary").is_none());
    }

    #[test]
    fn old_snapshots_without_a_summary_still_load() {
        let raw = r#"{"version":1,"steps":[]}"#;
        let snapshot: ContextSnapshot =
            serde_json::from_str(raw).expect("old snapshot should load");

        assert_eq!(snapshot.version, CONTEXT_VERSION);
        assert!(snapshot.steps.is_empty());
        assert!(snapshot.summary.is_none());
        let written = serde_json::to_value(&snapshot).expect("snapshot should convert");
        assert!(written.get("summary").is_none());
    }

    #[test]
    fn malformed_summary_is_dropped_without_losing_steps() {
        let mut value = serde_json::to_value(sample().snapshot()).expect("snapshot should convert");
        value["summary"] = json!({ "text": 7, "covered_steps": "two" });

        let restored: ContextSnapshot =
            serde_json::from_value(value).expect("steps should still load");

        assert_eq!(restored.steps.len(), 2);
        assert!(restored.summary.is_none());
        let written = serde_json::to_value(&restored).expect("snapshot should convert");
        assert!(written.get("summary").is_none());
    }

    #[test]
    fn a_valid_summary_cache_round_trips() {
        let cache = SummaryCache {
            text: "Earlier: read the file.".into(),
            covered_steps: 2,
            fingerprint: 0x1234_5678_9abc_def0,
            model: "test-model".into(),
            prompt_version: PROMPT_VERSION,
        };
        let snapshot = sample().snapshot().with_summary(Some(cache.clone()));

        let json = serde_json::to_string(&snapshot).expect("snapshot should serialize");
        let restored: ContextSnapshot =
            serde_json::from_str(&json).expect("snapshot should deserialize");

        assert_eq!(restored.summary, Some(cache));
    }

    #[test]
    fn a_summary_cache_from_an_unknown_prompt_version_is_dropped() {
        let cache = SummaryCache {
            text: "Earlier: read the file.".into(),
            covered_steps: 2,
            fingerprint: 0,
            model: "test-model".into(),
            prompt_version: PROMPT_VERSION + 1,
        };
        let snapshot = sample().snapshot().with_summary(Some(cache));

        let json = serde_json::to_string(&snapshot).expect("snapshot should serialize");
        let restored: ContextSnapshot =
            serde_json::from_str(&json).expect("snapshot should deserialize");

        assert!(restored.summary.is_none());
    }

    #[test]
    fn restoring_replaces_steps_and_keeps_the_system_prompt() {
        let mut memory = Memory::new("system");
        memory.push(Step::Task("old".into()));

        memory.restore(ContextSnapshot::new(vec![Step::Task("new".into())]));

        assert_eq!(memory.steps.len(), 1);
        assert_eq!(memory.system_prompt, "system");
        assert_eq!(memory.steps[0], Step::Task(TaskStep::from("new")));
    }

    #[test]
    fn timings_serialize_as_millis() {
        let timing = Timing::from_duration(std::time::Duration::from_millis(42));

        assert_eq!(serde_json::to_string(&timing).expect("timing should serialize"), "42");
    }
}
