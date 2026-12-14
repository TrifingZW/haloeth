//! 单次模型请求的离线预算，不累计历史用量，也不修改请求。
//!
//! 提供方的分词器、聊天模板和媒体编码方式各异。这里估算的是上下文占用，
//! 不是计费用量；代码、罕见字符、高分辨率图像和长音频仍可能被低估。

use std::num::NonZeroU32;

use serde_json::Value;

use super::{GenerateRequest, ModelLimits, ToolChoice};
use crate::message::ContentBlock;

// 缺少尺寸和时长，按块占位。传输用的 Base64 长度不能代表模型看到的 Token 数。
const MEDIA_TOKENS: u32 = 1024;

/// 本次请求的输入估算与输出预留，单位均为 Token。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestBudget {
    /// 包括系统提示、消息、工具声明和结构开销的输入量。
    pub input_tokens: u32,
    /// 输入与输出共用的上下文窗口，未知时不拦截。
    pub context_window: Option<u32>,
    /// 为本次生成保留的输出量。
    pub reserved_output: u32,
    /// 为分词与提供方模板差异保留的余量。
    pub safety_margin: u32,
}

impl RequestBudget {
    /// 输入、输出和安全余量之和是否未超出已知窗口。
    pub fn fits(&self) -> bool {
        // 饱和到 u32 上限会把超出最大窗口的请求误判为刚好放得下。
        self.context_window.is_none_or(|window| {
            u64::from(self.input_tokens)
                + u64::from(self.reserved_output)
                + u64::from(self.safety_margin)
                <= u64::from(window)
        })
    }
}

/// 按每三个 UTF-8 字节约一个 Token 向上取整，供请求与界面草稿共用。
/// 仅计文本，不含消息边界；常见汉字约为每字一个 Token。
pub fn text_tokens(text: &str) -> u32 {
    u32::try_from(text.len().div_ceil(3)).unwrap_or(u32::MAX)
}

/// 未提供协议投影的模型使用此估算。直接借用内容，避免为计数复制媒体载荷。
pub fn estimate(request: &GenerateRequest, limits: ModelLimits) -> RequestBudget {
    let mut input = Input::default();
    for message in &request.messages {
        input.add(4); // 角色与消息边界，包含系统消息。
        for block in &message.content {
            match block {
                ContentBlock::Text(text) => input.text(text),
                ContentBlock::Image(_) | ContentBlock::Audio(_) => input.add(MEDIA_TOKENS),
            }
        }
        for call in &message.tool_calls {
            input.add(4); // 工具调用的外层结构。
            input.text(&call.id);
            input.text(&call.name);
            input.json(&call.arguments, Section::Data);
        }
        if let Some(id) = &message.tool_call_id {
            input.text(id);
        }
    }
    if !request.tools.is_empty() && request.tool_choice != ToolChoice::None {
        input.text(request.tool_choice.as_str());
        for tool in &request.tools {
            input.add(8); // 函数声明的外层结构与字段名。
            input.text(&tool.function.name);
            input.text(&tool.function.description);
            input.json(&tool.function.parameters, Section::Data);
        }
    }
    for stop in &request.stop_sequences {
        input.text(stop);
    }
    input.finish(limits, None)
}

/// 按协议后端裁剪模态、投影消息、合并附加参数并应用输出限制后的请求体估算。
/// 整体计入字段名和结构，可能高估仅用于控制传输的字段；不再叠加原始请求。
pub fn from_body(body: &Value, limits: ModelLimits) -> RequestBudget {
    let mut input = Input::default();
    input.json(body, Section::Body);
    let requested = ["max_tokens", "max_completion_tokens"]
        .into_iter()
        .filter_map(|key| body.get(key)?.as_u64())
        .filter(|&tokens| tokens > 0)
        .min()
        .map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX));
    input.finish(limits, requested)
}

// 只有消息内容块使用媒体语义。工具参数、Schema 示例和附加参数可含同名字段。
#[derive(Clone, Copy)]
enum Section {
    Body,
    Message,
    Block,
    Data,
}

#[derive(Default)]
struct Input(u32);

impl Input {
    fn add(&mut self, tokens: u32) {
        self.0 = self.0.saturating_add(tokens);
    }

    fn text(&mut self, text: &str) {
        self.add(1); // 即使文本为空，字段或内容块仍有边界。
        self.add(text_tokens(text));
    }

    fn json(&mut self, value: &Value, section: Section) {
        use Section::{Block, Body, Data, Message};

        match value {
            Value::Null | Value::Bool(_) => self.add(1),
            Value::Number(number) => self.add(text_tokens(&number.to_string())),
            Value::String(text) => self.text(text),
            Value::Array(items) => {
                self.add(2);
                for item in items {
                    self.add(1);
                    self.json(item, section);
                }
            }
            Value::Object(fields) => {
                self.add(2);
                let kind = fields.get("type").and_then(Value::as_str);
                for (key, child) in fields {
                    self.text(key);
                    match (section, kind, key.as_str()) {
                        (Body, _, "messages") => self.json(child, Message),
                        (Body, _, "system")
                        | (Message, _, "content")
                        | (Block, Some("tool_result"), "content") => self.json(child, Block),
                        (Block, Some("image_url"), "image_url")
                        | (Block, Some("input_audio"), "input_audio")
                        | (Block, Some("image"), "source") => self.add(MEDIA_TOKENS),
                        _ => self.json(child, Data),
                    }
                }
            }
        }
    }

    fn finish(self, limits: ModelLimits, requested: Option<u32>) -> RequestBudget {
        let context_window = limits.context_window.map(NonZeroU32::get);
        let maximum = limits.max_output_tokens.map(NonZeroU32::get);
        // 仅在请求和模型均未指定输出量时按窗口的四分之一预留，最多 4096。
        // 协议实际写入的默认值属于明确请求，不能在估算时擅自缩小。
        let reserved_output = requested
            .into_iter()
            .chain(maximum)
            .min()
            .unwrap_or_else(|| context_window.map_or(0, |window| window.div_ceil(4).min(4096)));
        RequestBudget {
            input_tokens: self.0,
            context_window,
            reserved_output,
            safety_margin: context_window.map_or(0, |window| window.div_ceil(20)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{Message, Role, ToolCall};
    use crate::tool::wire::{WireFunction, WireTool, WireToolKind};
    use serde_json::json;

    #[test]
    fn text_counts_utf8_bytes_and_messages_add_structure() {
        assert_eq!(text_tokens(""), 0);
        assert_eq!(text_tokens("abc"), 1);
        assert_eq!(text_tokens("中文"), 2);
        assert_eq!(text_tokens("a中"), 2);
        let system = "Be concise. ".repeat(100);
        let request = GenerateRequest::new(vec![Message::system(&system), Message::user("")]);
        let budget = estimate(&request, ModelLimits::default());
        assert!(budget.input_tokens > text_tokens(&system));
        assert_eq!(budget.context_window, None);
        assert!(budget.fits());
    }

    #[test]
    fn disabling_tools_omits_declarations_but_keeps_call_history() {
        let text = "query ".repeat(100);
        let mut request = GenerateRequest::new(vec![
            Message::tool_calls([ToolCall {
                id: "call-1".into(),
                name: "find".into(),
                arguments: json!({ "query": text }),
            }]),
            Message::tool_response("call-1", "No matches."),
        ]);
        let count =
            |request: &GenerateRequest| estimate(request, ModelLimits::default()).input_tokens;
        let history = count(&request);
        assert!(history > text_tokens(&text));
        request.tools.push(WireTool {
            kind: WireToolKind::Function,
            function: WireFunction {
                name: "find".into(),
                description: "Find matches.".into(),
                parameters: json!({ "properties": { "query": { "description": text } } }),
            },
        });
        assert!(count(&request) > history + text_tokens(&text));
        request.tool_choice = ToolChoice::None;
        assert_eq!(count(&request), history);
    }

    #[test]
    fn projected_system_schema_and_extra_fields_count_as_input() {
        let text = "example ".repeat(1000);
        let body = json!({
            "system": text,
            "messages": [{ "role": "user", "content": text }],
            "tools": [{ "name": "find", "input_schema": { "description": text } }],
            "metadata": { "type": "image", "source": { "data": text } }
        });
        let budget = from_body(&body, ModelLimits::default());
        assert!(budget.input_tokens > 4 * text_tokens(&text));
        assert_eq!(from_body(&body, ModelLimits::default()), budget);
    }

    #[test]
    fn media_cost_is_per_block_not_per_encoded_byte() {
        let counts = |data: &str| {
            let request = GenerateRequest::new(vec![Message::new(
                Role::User,
                [
                    ContentBlock::image_base64("image/png", data),
                    ContentBlock::audio_base64("audio/wav", data),
                ],
            )]);
            let url = format!("data:image/png;base64,{data}");
            let chat = json!({ "messages": [{ "role": "user", "content": [
                { "type": "image_url", "image_url": { "url": url } },
                { "type": "input_audio", "input_audio": { "format": "wav", "data": data } }
            ] }] });
            let messages = json!({ "messages": [{ "role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "call-1", "content": [{
                    "type": "image",
                    "source": { "type": "base64", "media_type": "image/png", "data": data }
                }]
            }] }] });
            let limits = ModelLimits::default();
            [
                estimate(&request, limits).input_tokens,
                from_body(&chat, limits).input_tokens,
                from_body(&messages, limits).input_tokens,
            ]
        };
        let short = counts("YQ==");
        assert_eq!(short, counts(&"A".repeat(65_536)));
        assert!(short[0] >= 2 * MEDIA_TOKENS);
        assert!(short[1] >= 2 * MEDIA_TOKENS);
        assert!(short[2] >= MEDIA_TOKENS);
    }

    #[test]
    fn small_windows_scale_only_unspecified_output() {
        let mut limits = ModelLimits {
            context_window: NonZeroU32::new(512),
            max_output_tokens: None,
        };
        let body = json!({ "messages": [{ "role": "user", "content": "Hi" }] });
        let budget = from_body(&body, limits);
        assert_eq!(budget.reserved_output, 128);
        assert_eq!(budget.safety_margin, 26);
        assert!(budget.fits());
        assert!(!from_body(&json!({ "max_tokens": 512 }), limits).fits());

        limits.max_output_tokens = NonZeroU32::new(256);
        assert_eq!(from_body(&body, limits).reserved_output, 256);
        for key in ["max_tokens", "max_completion_tokens"] {
            assert_eq!(from_body(&json!({ (key): 32 }), limits).reserved_output, 32);
            assert_eq!(from_body(&json!({ (key): 400 }), limits).reserved_output, 256);
        }
    }

    #[test]
    fn exact_fit_and_overflow_are_distinct_even_at_the_largest_window() {
        let mut budget = RequestBudget {
            input_tokens: u32::MAX - 2,
            context_window: Some(u32::MAX),
            reserved_output: 1,
            safety_margin: 1,
        };
        assert!(budget.fits());
        budget.input_tokens += 1;
        assert!(!budget.fits());
        budget.context_window = None;
        assert!(budget.fits());

        let unknown = from_body(&json!({ "max_tokens": u64::MAX }), ModelLimits::default());
        assert_eq!(unknown.reserved_output, u32::MAX);
        assert!(unknown.fits());
    }
}
