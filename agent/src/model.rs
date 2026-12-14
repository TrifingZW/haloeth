//! 模型抽象：屏蔽提供方差异，向编排循环提供统一的生成接口。
//!
//! 具体协议后端在子模块 [`openai`]（`OpenAI` Chat）与 [`anthropic`]（Anthropic Messages）。
//!
//! 与 smolagents 的差异：
//! - 不实现从文本中解析工具调用的回退路径，仅采用提供方原生的工具调用字段。
//! - 停止序列与流式用量的发送由后端配置显式控制，取代按模型名判断的兼容性开关。
//!
//! 生成接口以 `&mut dyn FnMut` 交付增量并返回装箱 future：这样 [`Model`] 保持对象安全，
//! 会话可以用 `Box<dyn Model>` 持有生产模型，在测试中换成脚本模型。

pub mod anthropic;
pub mod budget;
pub mod openai;

use std::num::NonZeroU32;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::ModelError;
use crate::message::{Message, StreamDelta};
use crate::tool::wire::WireTool;

/// 模型的 Token 限制；两项可独立配置，缺省表示未知。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelLimits {
    /// 输入与输出共用的上下文窗口。
    pub context_window: Option<NonZeroU32>,
    /// 单次生成允许的最大输出量。
    pub max_output_tokens: Option<NonZeroU32>,
}

impl ModelLimits {
    /// 两项限制是否均未知。
    pub fn is_unknown(&self) -> bool {
        *self == Self::default()
    }

    /// 检查两项限制之间的关系。
    ///
    /// # Errors
    ///
    /// 最大输出量大于已知上下文窗口时返回错误。
    pub fn validate(self) -> Result<(), &'static str> {
        if let (Some(window), Some(output)) = (self.context_window, self.max_output_tokens)
            && output > window
        {
            return Err("最大输出 Token 数不能超过上下文窗口");
        }
        Ok(())
    }
}

// 读写均检查字段关系，防止直接构造的无效限制写回后导致下次启动无法加载配置。
#[derive(Serialize, Deserialize)]
struct StoredLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    context_window: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<NonZeroU32>,
}

impl Serialize for ModelLimits {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        StoredLimits {
            context_window: self.context_window,
            max_output_tokens: self.max_output_tokens,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ModelLimits {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let fields = StoredLimits::deserialize(deserializer)?;
        let limits = Self {
            context_window: fields.context_window,
            max_output_tokens: fields.max_output_tokens,
        };
        limits.validate().map_err(serde::de::Error::custom)?;
        Ok(limits)
    }
}

/// 模型支持的输入 / 输出模态。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    /// 文本。
    Text,
    /// 图像。
    Image,
    /// 音频。
    Audio,
    /// 视频。
    Video,
}

impl Modality {
    /// 界面与配置中的名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }

    /// 中文展示名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "文本",
            Self::Image => "图像",
            Self::Audio => "音频",
            Self::Video => "视频",
        }
    }
}

/// 提供方协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Protocol {
    /// **`OpenAI`** Chat Completions，兼容面最广。
    #[default]
    #[serde(rename = "openai-chat")]
    OpenAiChat,
    /// **Anthropic** Messages。
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
}

impl Protocol {
    /// 配置中的取值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-chat",
            Self::AnthropicMessages => "anthropic-messages",
        }
    }

    /// 界面展示文本。
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiChat => "OpenAI Chat",
            Self::AnthropicMessages => "Anthropic Messages",
        }
    }
}

/// 工具选择策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolChoice {
    /// 必须调用工具。
    #[default]
    Required,
    /// 由模型决定是否调用工具。
    Auto,
    /// 禁止调用工具。
    None,
}

impl ToolChoice {
    /// 返回协议中的取值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Auto => "auto",
            Self::None => "none",
        }
    }
}

/// 一次生成请求。
#[derive(Debug, Clone, PartialEq)]
pub struct GenerateRequest {
    /// 上下文消息。
    pub messages: Vec<Message>,
    /// 可调用的工具声明。
    pub tools: Vec<WireTool>,
    /// 工具选择策略。
    pub tool_choice: ToolChoice,
    /// 停止序列。
    pub stop_sequences: Vec<String>,
}

impl GenerateRequest {
    /// 以上下文消息构造请求；默认不携带工具，策略为 [`ToolChoice::Required`]。
    pub fn new(messages: Vec<Message>) -> Self {
        Self {
            messages,
            tools: Vec::new(),
            tool_choice: ToolChoice::Required,
            stop_sequences: Vec::new(),
        }
    }

    /// 设置可调用的工具声明。
    #[must_use]
    pub fn tools(mut self, tools: Vec<WireTool>) -> Self {
        self.tools = tools;
        self
    }

    /// 设置工具选择策略。
    #[must_use]
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.tool_choice = choice;
        self
    }

    /// 设置停止序列。
    #[must_use]
    pub fn stop_sequences(mut self, sequences: Vec<String>) -> Self {
        self.stop_sequences = sequences;
        self
    }
}

/// 模型契约。
///
/// 要求 [`Send`] 与 [`Sync`]：模型由代理持有，其生成过程可能在任意线程上执行。
/// 流式是唯一路径：非流式响应等价于单帧流式响应，因此实现统一以增量回调交付输出，
/// 并返回聚合后的完整消息。
#[async_trait]
pub trait Model: Send + Sync {
    /// 返回模型标识。
    fn model_id(&self) -> &str;

    /// 返回当前模型的限制；默认两项均未知。
    fn limits(&self) -> ModelLimits {
        ModelLimits::default()
    }

    /// 估算本次请求的预算；协议后端按最终请求体估算，不发起网络请求。
    ///
    /// # Errors
    ///
    /// 后端无法构造请求体时返回与生成时相同的错误。
    fn budget(&self, request: &GenerateRequest) -> Result<budget::RequestBudget, ModelError> {
        Ok(budget::estimate(request, self.limits()))
    }

    /// 生成回复；`on_delta` 在增量到达时被调用。
    async fn generate(
        &self,
        request: GenerateRequest,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> Result<Message, ModelError>;
}

#[async_trait]
impl Model for Box<dyn Model> {
    fn model_id(&self) -> &str {
        self.as_ref().model_id()
    }

    fn limits(&self) -> ModelLimits {
        self.as_ref().limits()
    }

    fn budget(&self, request: &GenerateRequest) -> Result<budget::RequestBudget, ModelError> {
        self.as_ref().budget(request)
    }

    async fn generate(
        &self,
        request: GenerateRequest,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> Result<Message, ModelError> {
        self.as_ref().generate(request, on_delta).await
    }
}

/// 模型工厂：会话在每次运行前用它构建模型，测试可注入脚本模型。
pub type ModelBuilder = Arc<dyn Fn() -> Box<dyn Model> + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    /// 记录调用的模型，用于验证 `dyn Model` 的对象安全性。
    struct Echo;

    #[async_trait]
    impl Model for Echo {
        fn model_id(&self) -> &'static str {
            "echo"
        }

        async fn generate(
            &self,
            request: GenerateRequest,
            on_delta: &mut (dyn FnMut(StreamDelta) + Send),
        ) -> Result<Message, ModelError> {
            on_delta(StreamDelta {
                content: Some(format!("{} messages", request.messages.len())),
                ..Default::default()
            });
            Ok(Message::assistant("ok"))
        }
    }

    #[test]
    fn limits_allow_partial_knowledge_and_reject_invalid_ranges() {
        for (window, output) in [(None, None), (Some(8), None), (None, Some(8)), (Some(8), Some(8))]
        {
            let limits = ModelLimits {
                context_window: window.and_then(NonZeroU32::new),
                max_output_tokens: output.and_then(NonZeroU32::new),
            };
            let value = serde_json::to_value(limits).expect("有效限制");
            assert_eq!(serde_json::from_value::<ModelLimits>(value).expect("读取限制"), limits);
        }
        for value in [
            serde_json::json!({ "context_window": 0 }),
            serde_json::json!({ "max_output_tokens": 0 }),
            serde_json::json!({ "context_window": 8, "max_output_tokens": 9 }),
        ] {
            assert!(serde_json::from_value::<ModelLimits>(value).is_err());
        }
        let invalid = ModelLimits {
            context_window: NonZeroU32::new(8),
            max_output_tokens: NonZeroU32::new(9),
        };
        assert!(serde_json::to_value(invalid).is_err());
    }

    #[tokio::test]
    async fn boxed_models_dispatch_through_the_trait_object() {
        let model: Box<dyn Model> = Box::new(Echo);
        assert_eq!(model.model_id(), "echo");
        assert!(model.limits().is_unknown());
        assert!(model.budget(&GenerateRequest::new(vec![Message::user("hi")])).is_ok());

        let mut streamed = String::new();
        let mut sink = |delta: StreamDelta| {
            if let Some(text) = delta.content {
                streamed.push_str(&text);
            }
        };
        let message = model
            .generate(GenerateRequest::new(vec![Message::user("hi")]), &mut sink)
            .await
            .expect("generation should succeed");

        assert_eq!(message.content, vec![crate::message::ContentBlock::text("ok")]);
        assert_eq!(streamed, "1 messages");
    }
}
