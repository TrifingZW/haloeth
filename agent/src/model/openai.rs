//! **`OpenAI`** 兼容后端的模型实现，实现 [`Model`] 契约。
//!
//! 该后端以 `chat/completions` 接口为契约，始终请求流式响应（**SSE**），
//! 并将增量帧转换为 [`StreamDelta`]。不使用 `reqwest` 的 `json` 特性，
//! 请求体与响应体均经 `serde_json` 自行编解码。

use std::collections::BTreeMap;
use std::fmt;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::error::ModelError;
use crate::message::{Message, StreamDelta, ToolCallDelta, assemble, normalize};
use crate::metrics::TokenUsage;
use crate::model::{GenerateRequest, Modality, Model, ModelLimits, Protocol, ToolChoice, budget};
use crate::text::truncate;

/// 服务端错误正文保留的最大长度。
const MAX_ERROR_BODY: usize = 500;

/// 拉取服务商可用的模型标识列表，请求 `GET {base_url}/models`。
///
/// 解析 **`OpenAI`** 兼容响应 `{"data": [{"id": "..."}]}`；结果去重并按字典序排列，
/// 以保证界面顺序稳定。服务商未返回任何模型时视为错误。
///
/// # Errors
///
/// 请求失败、响应无法解析或服务商未返回模型时返回 [`ModelError`]。
pub async fn list_models(options: &HttpModelOptions) -> Result<Vec<String>, ModelError> {
    let url = format!("{}/models", options.base_url.trim_end_matches('/'));
    let mut builder = reqwest::Client::new().get(url);
    match options.protocol {
        Protocol::AnthropicMessages => {
            if !options.api_key.is_empty() && !options.custom_has("x-api-key") {
                builder = builder.header("x-api-key", options.api_key.as_str());
            }
            // 版本头与鉴权无关：用自定义头走网关时同样必须发送。
            if !options.custom_has("anthropic-version") {
                builder = builder.header("anthropic-version", options.anthropic_version.as_str());
            }
        }
        Protocol::OpenAiChat => {
            if !options.api_key.is_empty() && !options.custom_has("authorization") {
                builder = builder.bearer_auth(&options.api_key);
            }
        }
    }
    builder = options.apply_headers(builder);
    let response = builder.send().await.map_err(|error| ModelError::Transport {
        reason: error.to_string(),
    })?;
    let status = response.status();
    let body = response.text().await.map_err(|error| ModelError::Transport {
        reason: error.to_string(),
    })?;
    if !status.is_success() {
        return Err(ModelError::Rejected {
            status: status.as_u16(),
            body: truncate(&body, MAX_ERROR_BODY),
        });
    }
    parse_models(&body)
}

/// 解析模型列表响应。
fn parse_models(body: &str) -> Result<Vec<String>, ModelError> {
    #[derive(Deserialize)]
    struct ModelsResponse {
        #[serde(default)]
        data: Vec<ModelEntry>,
    }

    #[derive(Deserialize)]
    struct ModelEntry {
        #[serde(default)]
        id: Option<String>,
    }

    let response: ModelsResponse =
        serde_json::from_str(body).map_err(|error| ModelError::Malformed {
            reason: format!("invalid models response: {error}"),
        })?;
    let mut models: Vec<String> = response.data.into_iter().filter_map(|entry| entry.id).collect();
    models.sort();
    models.dedup();
    if models.is_empty() {
        return Err(ModelError::Malformed {
            reason: "the models response contained no model identifiers".to_owned(),
        });
    }
    Ok(models)
}

/// 后端配置。
#[derive(Clone)]
pub struct HttpModelOptions {
    /// 模型标识。
    pub model_id: String,
    /// **API** 密钥；为空时不发送鉴权头，供本地服务使用。
    pub api_key: String,
    /// 接口基地址，`chat/completions` 会追加其后。
    pub base_url: String,
    /// 附加请求参数，可覆盖默认字段，但不能解除输出上限或禁用工具的要求。
    pub extras: Map<String, Value>,
    /// 是否发送停止序列。
    pub send_stop_sequences: bool,
    /// 是否请求流式 **Token** 用量。
    pub stream_usage: bool,
    /// 工具选择策略；思考型模型不接受 `required`，默认发送 `auto`。
    pub tool_choice: ToolChoicePolicy,
    /// 提供方协议。
    pub protocol: Protocol,
    /// 附加请求头；同名时覆盖默认头。
    pub headers: BTreeMap<String, String>,
    /// 提供商设置的生成长度；仅用于 `Anthropic` 的 `max_tokens` 默认值。
    pub max_tokens: Option<u32>,
    /// 当前模型的上下文窗口与输出上限，作用于两个协议的最终请求体。
    pub limits: ModelLimits,
    /// 模型支持的输入模态；空表示不裁剪。
    pub input_modalities: Vec<Modality>,
    /// `Anthropic` 协议版本头。
    pub anthropic_version: String,
}

/// 发送给提供方的工具选择策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolChoicePolicy {
    /// 发送 `auto`：由模型决定是否调用工具。思考型模型（如 DeepSeek）只接受这一项。
    #[default]
    Auto,
    /// 发送 `required`：强制调用工具；部分思考型模型会拒绝。
    Required,
    /// 完全不发送 `tool_choice` 字段。
    Omit,
}

impl ToolChoicePolicy {
    /// 配置中的取值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Required => "required",
            Self::Omit => "omit",
        }
    }
}

impl HttpModelOptions {
    /// 以模型标识与 **API** 密钥构造配置；接口地址默认指向 **`OpenAI`** 官方接口。
    pub fn new(model_id: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            model_id: model_id.into(),
            api_key: api_key.into(),
            base_url: "https://api.openai.com/v1".to_owned(),
            extras: Map::new(),
            send_stop_sequences: true,
            stream_usage: true,
            tool_choice: ToolChoicePolicy::default(),
            protocol: Protocol::default(),
            headers: BTreeMap::new(),
            max_tokens: None,
            limits: ModelLimits::default(),
            input_modalities: Vec::new(),
            anthropic_version: "2023-06-01".to_owned(),
        }
    }

    /// 设置接口基地址。
    #[must_use]
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    /// 添加附加请求参数。
    #[must_use]
    pub fn extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extras.insert(key.into(), value);
        self
    }

    /// 设置是否发送停止序列。
    #[must_use]
    pub fn send_stop_sequences(mut self, enabled: bool) -> Self {
        self.send_stop_sequences = enabled;
        self
    }

    /// 设置是否请求流式 **Token** 用量。
    #[must_use]
    pub fn stream_usage(mut self, enabled: bool) -> Self {
        self.stream_usage = enabled;
        self
    }

    /// 设置工具选择策略。
    #[must_use]
    pub fn tool_choice(mut self, policy: ToolChoicePolicy) -> Self {
        self.tool_choice = policy;
        self
    }

    /// 设置提供方协议。
    #[must_use]
    pub fn protocol(mut self, protocol: Protocol) -> Self {
        self.protocol = protocol;
        self
    }

    /// 添加一个请求头。
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// 设置请求头集合。
    #[must_use]
    pub fn headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.headers = headers;
        self
    }

    /// 设置生成的最大 **Token** 数。
    #[must_use]
    pub fn max_tokens(mut self, tokens: u32) -> Self {
        self.max_tokens = Some(tokens);
        self
    }

    /// 设置当前模型的限制。
    #[must_use]
    pub fn limits(mut self, limits: ModelLimits) -> Self {
        self.limits = limits;
        self
    }

    /// 设置模型支持的输入模态。
    #[must_use]
    pub fn input_modalities(mut self, modalities: Vec<Modality>) -> Self {
        self.input_modalities = modalities;
        self
    }

    /// 设置 `Anthropic` 协议版本。
    #[must_use]
    pub fn anthropic_version(mut self, version: impl Into<String>) -> Self {
        self.anthropic_version = version.into();
        self
    }

    /// 两种协议共用的请求收尾步骤。按构造请求体的实际协议处理，不依赖工厂分派。
    pub(super) fn finish_body(
        &self,
        mut body: Map<String, Value>,
        choice: ToolChoice,
        protocol: Protocol,
    ) -> Result<Value, ModelError> {
        self.limits.validate().map_err(|reason| ModelError::Encode {
            reason: reason.to_owned(),
        })?;
        for (key, value) in &self.extras {
            // 摘要和审核显式禁用工具，不能由提供商参数重新启用，包括旧版函数调用。
            if choice == ToolChoice::None
                && matches!(
                    key.as_str(),
                    "tools"
                        | "tool_choice"
                        | "parallel_tool_calls"
                        | "functions"
                        | "function_call"
                        | "mcp_servers"
                )
            {
                continue;
            }
            body.insert(key.clone(), value.clone());
        }

        // 只有窗口时仅约束已指定的输出量，不把整个窗口作为默认输出预留。
        if let Some(limit) = self.limits.max_output_tokens.or(self.limits.context_window) {
            let fields: &[&str] = match protocol {
                Protocol::OpenAiChat => &["max_tokens", "max_completion_tokens"],
                Protocol::AnthropicMessages => &["max_tokens"],
            };
            let mut output_key = self.limits.max_output_tokens.map(|_| "max_tokens");
            let mut tokens = u64::from(limit.get());
            // 两个别名同时出现时取更严格的值，只发送新版字段，避免协议冲突。
            for &field in fields {
                if let Some(value) = body.remove(field) {
                    let requested =
                        value.as_u64().filter(|&n| n > 0).ok_or_else(|| ModelError::Encode {
                            reason: format!("{field} must be a positive integer"),
                        })?;
                    tokens = tokens.min(requested);
                    output_key = Some(field);
                }
            }
            if let Some(key) = output_key {
                body.insert(key.into(), Value::from(tokens));
            }
        }
        Ok(Value::Object(body))
    }

    /// 自定义头是否已经覆盖了指定名称（忽略大小写）。
    pub(crate) fn custom_has(&self, name: &str) -> bool {
        self.headers.keys().any(|header| header.eq_ignore_ascii_case(name))
    }

    /// 应用配置中的自定义请求头。
    pub(crate) fn apply_headers(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        let mut builder = builder;
        for (name, value) in &self.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        builder
    }
}

impl fmt::Debug for HttpModelOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpModelOptions")
            .field("model_id", &self.model_id)
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("extras", &self.extras)
            .field("send_stop_sequences", &self.send_stop_sequences)
            .field("stream_usage", &self.stream_usage)
            .field("tool_choice", &self.tool_choice)
            .field("protocol", &self.protocol)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("max_tokens", &self.max_tokens)
            .field("limits", &self.limits)
            .field("input_modalities", &self.input_modalities)
            .field("anthropic_version", &self.anthropic_version)
            .finish()
    }
}

/// **`OpenAI`** 兼容后端。
pub struct HttpModel {
    client: reqwest::Client,
    options: HttpModelOptions,
}

impl HttpModel {
    /// 以后端配置构造模型。
    pub fn new(options: HttpModelOptions) -> Self {
        Self {
            client: reqwest::Client::new(),
            options,
        }
    }

    /// 返回后端配置。
    pub fn options(&self) -> &HttpModelOptions {
        &self.options
    }

    /// 设置模型标识，用于会话内切换模型。
    pub fn set_model_id(&mut self, model_id: impl Into<String>) {
        self.options.model_id = model_id.into();
    }

    /// 返回接口地址。
    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.options.base_url.trim_end_matches('/'))
    }

    /// 构造生成与预算估算共用的请求体，合并附加参数后再应用模型限制。
    fn request_body(&self, request: &GenerateRequest) -> Result<Value, ModelError> {
        let encode = |error: serde_json::Error| ModelError::Encode {
            reason: error.to_string(),
        };

        let mut body = Map::new();
        body.insert("model".into(), Value::String(self.options.model_id.clone()));
        body.insert(
            "messages".into(),
            serde_json::to_value(normalize(&crate::message::retain_modalities(
                &request.messages,
                &self.options.input_modalities,
            )))
            .map_err(encode)?,
        );
        body.insert("stream".into(), Value::Bool(true));
        if self.options.stream_usage {
            body.insert("stream_options".into(), json!({ "include_usage": true }));
        }
        if !request.tools.is_empty() && request.tool_choice != ToolChoice::None {
            body.insert("tools".into(), serde_json::to_value(&request.tools).map_err(encode)?);
            // 思考型模型只接受 `auto`，另一些模型需要 `required` 才会调用工具。
            let policy = match self.options.tool_choice {
                ToolChoicePolicy::Auto => Some("auto"),
                ToolChoicePolicy::Required => Some("required"),
                ToolChoicePolicy::Omit => None,
            };
            if let Some(policy) = policy {
                body.insert("tool_choice".into(), Value::String(policy.to_owned()));
            }
        }
        if self.options.send_stop_sequences && !request.stop_sequences.is_empty() {
            body.insert("stop".into(), json!(request.stop_sequences));
        }
        self.options.finish_body(body, request.tool_choice, Protocol::OpenAiChat)
    }
}

#[async_trait::async_trait]
impl Model for HttpModel {
    fn model_id(&self) -> &str {
        &self.options.model_id
    }

    fn limits(&self) -> ModelLimits {
        self.options.limits
    }

    fn budget(&self, request: &GenerateRequest) -> Result<budget::RequestBudget, ModelError> {
        Ok(budget::from_body(&self.request_body(request)?, self.limits()))
    }

    async fn generate(
        &self,
        request: GenerateRequest,
        on_delta: &mut (dyn FnMut(StreamDelta) + Send),
    ) -> Result<Message, ModelError> {
        let body = self.request_body(&request)?;
        let payload = serde_json::to_vec(&body).map_err(|error| ModelError::Encode {
            reason: error.to_string(),
        })?;

        let mut builder = self
            .client
            .post(self.endpoint())
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if !self.options.api_key.is_empty() && !self.options.custom_has("authorization") {
            builder = builder.bearer_auth(&self.options.api_key);
        }
        builder = self.options.apply_headers(builder);
        let mut response =
            builder.body(payload).send().await.map_err(|error| ModelError::Transport {
                reason: error.to_string(),
            })?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ModelError::Rejected {
                status: status.as_u16(),
                body: truncate(&body, MAX_ERROR_BODY),
            });
        }

        let mut decoder = FrameDecoder::default();
        let mut deltas = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| ModelError::Transport {
            reason: error.to_string(),
        })? {
            for delta in decoder.push(&chunk)? {
                on_delta(delta.clone());
                deltas.push(delta);
            }
        }

        Ok(assemble(deltas))
    }
}

/// 按协议构造模型。
pub fn build_model(options: HttpModelOptions) -> Box<dyn Model> {
    match options.protocol {
        Protocol::OpenAiChat => Box::new(HttpModel::new(options)),
        Protocol::AnthropicMessages => Box::new(super::anthropic::AnthropicModel::new(options)),
    }
}

/// **SSE** 帧解码器。
///
/// 把字节流按行切分并转换为增量：仅处理 `data:` 行，注释、事件行与结束标记被忽略；
/// 跨越数据块的分行由内部缓冲拼接。
#[derive(Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    /// 追加一块数据，返回其中已完整的增量。
    ///
    /// # Errors
    ///
    /// 遇到无法解析的流式帧时返回 [`ModelError`]。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<StreamDelta>, ModelError> {
        self.buffer.extend_from_slice(chunk);
        let mut deltas = Vec::new();
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=position).collect();
            let line = String::from_utf8_lossy(&line[..line.len() - 1]);
            if let Some(delta) = decode_line(line.trim_end_matches('\r'))? {
                deltas.push(delta);
            }
        }
        Ok(deltas)
    }
}

/// 解析单行 **SSE** 数据。
fn decode_line(line: &str) -> Result<Option<StreamDelta>, ModelError> {
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(None);
    };
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(None);
    }
    let response: Response = serde_json::from_str(data).map_err(|error| ModelError::Malformed {
        reason: format!("invalid response frame: {error}"),
    })?;
    Ok(Some(response.into_delta()))
}

/// 服务端返回的响应体；流式帧与非流式响应共用结构。
#[derive(Debug, Default, Deserialize)]
struct Response {
    #[serde(default)]
    choices: Vec<ResponseChoice>,
    #[serde(default)]
    usage: Option<ResponseUsage>,
}

/// 一个候选结果；流式帧使用 `delta`，非流式响应使用 `message`。
#[derive(Debug, Default, Deserialize)]
struct ResponseChoice {
    #[serde(default)]
    message: Option<ResponsePayload>,
    #[serde(default)]
    delta: Option<ResponsePayload>,
}

/// 增量或消息载荷。
#[derive(Debug, Default, Deserialize)]
struct ResponsePayload {
    #[serde(default)]
    content: Option<String>,
    /// 推理过程文本，常见于推理类模型（`reasoning_content`）。
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ResponseCall>>,
}

/// 工具调用。
#[derive(Debug, Default, Deserialize)]
struct ResponseCall {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<ResponseFunction>,
}

/// 工具调用的函数载荷。
#[derive(Debug, Default, Deserialize)]
struct ResponseFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

/// **Token** 用量。
#[derive(Debug, Default, Deserialize)]
struct ResponseUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
}

impl Response {
    /// 转换为增量；无候选结果时返回仅含用量的增量。
    fn into_delta(self) -> StreamDelta {
        let payload =
            self.choices.into_iter().next().and_then(|choice| choice.message.or(choice.delta));
        let payload = payload.unwrap_or_default();
        StreamDelta {
            content: payload.content.filter(|text| !text.is_empty()),
            reasoning: payload.reasoning_content.filter(|text| !text.is_empty()),
            tool_calls: payload
                .tool_calls
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(convert_call)
                .collect(),
            usage: self
                .usage
                .map(|usage| TokenUsage::new(usage.prompt_tokens, usage.completion_tokens)),
        }
    }
}

/// 转换工具调用分片；索引缺失时以出现位置代替。
fn convert_call((position, call): (usize, ResponseCall)) -> ToolCallDelta {
    let ResponseCall {
        index,
        id,
        function,
    } = call;
    let (name, arguments) = match function {
        Some(function) => (function.name, function.arguments),
        None => (None, None),
    };
    ToolCallDelta {
        index: index.unwrap_or(position),
        id,
        name,
        arguments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::wire::WireTool;
    use crate::tool::{InputSpec, InputType, ToolSpec};

    fn model() -> HttpModel {
        HttpModel::new(
            HttpModelOptions::new("gpt-4o-mini", "secret").base_url("https://api.example.com/v1"),
        )
    }

    fn search_tool() -> WireTool {
        WireTool::from_spec(
            &ToolSpec::new("search", "Performs a web search.", InputType::String)
                .input("query", InputSpec::new(InputType::String, "The search query.")),
        )
    }

    /// 真实提供商联调：思考型模型只接受 `auto`，且仍会调用工具。
    ///
    /// 设置 `DEEPSEEK_API_KEY` 后运行：
    /// `cargo test -p agent live_deepseek -- --ignored`
    #[tokio::test]
    #[ignore = "requires DEEPSEEK_API_KEY"]
    async fn live_deepseek_accepts_the_default_tool_choice() {
        let Ok(key) = std::env::var("DEEPSEEK_API_KEY") else {
            panic!("set DEEPSEEK_API_KEY to run this test");
        };
        let model = HttpModel::new(
            HttpModelOptions::new("deepseek-flash", key).base_url("https://api.deepseek.com"),
        );
        let spec = ToolSpec::new("echo", "Echoes the given text.", InputType::String)
            .input("text", InputSpec::new(InputType::String, "Text to echo."));
        let request =
            GenerateRequest::new(vec![Message::user("Use the echo tool to echo the word ping.")])
                .tools(vec![WireTool::from_spec(&spec)]);

        let mut sink = |_delta: StreamDelta| {};
        let message = model.generate(request, &mut sink).await.expect("request should succeed");

        assert!(
            !message.tool_calls.is_empty(),
            "the model should call a tool without tool_choice=required"
        );
    }

    #[test]
    fn builds_request_body_with_tools_and_stream_options() {
        let request = GenerateRequest::new(vec![Message::user("hi")])
            .tools(vec![search_tool()])
            .stop_sequences(vec!["Observation:".into()]);

        let body = model().request_body(&request).expect("body should be built");

        assert_eq!(body["model"], "gpt-4o-mini");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
        assert_eq!(body["messages"], json!([{ "role": "user", "content": "hi" }]));
        assert_eq!(body["tools"][0]["function"]["name"], "search");
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["stop"], json!(["Observation:"]));
    }

    #[test]
    fn output_limits_respect_openai_field_names_and_smaller_requests() {
        let request = GenerateRequest::new(vec![Message::user("hi")]);
        let options = HttpModelOptions::new("m", "").max_tokens(512);
        let body = HttpModel::new(options.clone()).request_body(&request).unwrap();
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("max_completion_tokens").is_none());
        let mut limits = ModelLimits {
            context_window: std::num::NonZeroU32::new(4096),
            ..ModelLimits::default()
        };
        let window_only = HttpModel::new(options.clone().limits(limits));
        assert!(window_only.request_body(&request).unwrap().get("max_tokens").is_none());

        limits.max_output_tokens = std::num::NonZeroU32::new(256);
        let options = options.limits(limits);
        let body = HttpModel::new(options.clone()).request_body(&request).unwrap();
        assert_eq!(body["max_tokens"], 256);
        for (key, other) in
            [("max_tokens", "max_completion_tokens"), ("max_completion_tokens", "max_tokens")]
        {
            for (requested, expected) in [(32, 32), (1024, 256)] {
                let model = HttpModel::new(options.clone().extra(key, json!(requested)));
                let body = model.request_body(&request).unwrap();
                assert_eq!(body[key], expected);
                assert!(body.get(other).is_none());
            }
        }
        let model = HttpModel::new(
            options.extra("max_tokens", json!(128)).extra("max_completion_tokens", json!(8192)),
        );
        let body = model.request_body(&request).unwrap();
        assert_eq!(body["max_completion_tokens"], 128);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(model.request_body(&request).unwrap(), body);
    }

    #[test]
    fn boxed_http_budget_uses_the_same_limits_and_body_errors() {
        let request = GenerateRequest::new(vec![Message::user("hi")]);
        let limits = ModelLimits {
            context_window: std::num::NonZeroU32::new(2048),
            max_output_tokens: std::num::NonZeroU32::new(128),
        };
        let options = HttpModelOptions::new("m", "").limits(limits);
        let model = build_model(options.clone());
        assert_eq!(model.limits(), limits);
        assert!(model.budget(&request).is_ok());
        for invalid in [json!(0), json!(-1), json!(1.5), json!("512")] {
            let options = options.clone().extra("max_completion_tokens", invalid);
            let model = HttpModel::new(options);
            assert!(matches!(model.request_body(&request), Err(ModelError::Encode { .. })));
            let boxed: Box<dyn Model> = Box::new(model);
            assert!(matches!(boxed.budget(&request), Err(ModelError::Encode { .. })));
        }
    }

    #[test]
    fn disabled_tools_cannot_be_restored_by_openai_extras() {
        let request = GenerateRequest::new(vec![Message::user("Summarize.")])
            .tools(vec![search_tool()])
            .tool_choice(ToolChoice::None);
        let model = HttpModel::new(
            HttpModelOptions::new("m", "")
                .extra("tools", json!([{}]))
                .extra("tool_choice", json!("required"))
                .extra("parallel_tool_calls", json!(true))
                .extra("functions", json!([{}]))
                .extra("function_call", json!("auto"))
                .extra("temperature", json!(0.1)),
        );
        let body = model.request_body(&request).unwrap();
        for key in ["tools", "tool_choice", "parallel_tool_calls", "functions", "function_call"] {
            assert!(body.get(key).is_none());
        }
        assert_eq!(body["temperature"], json!(0.1));
    }

    #[test]
    fn tool_choice_policy_controls_the_wire_value() {
        let request = GenerateRequest::new(vec![Message::user("hi")]).tools(vec![search_tool()]);

        let auto = HttpModel::new(HttpModelOptions::new("m", ""));
        let required =
            HttpModel::new(HttpModelOptions::new("m", "").tool_choice(ToolChoicePolicy::Required));
        let omit =
            HttpModel::new(HttpModelOptions::new("m", "").tool_choice(ToolChoicePolicy::Omit));

        assert_eq!(auto.request_body(&request).expect("body")["tool_choice"], "auto");
        assert_eq!(required.request_body(&request).expect("body")["tool_choice"], "required");
        assert!(omit.request_body(&request).expect("body").get("tool_choice").is_none());
    }

    #[test]
    fn omits_tools_and_stop_when_disabled() {
        let request = GenerateRequest::new(vec![Message::user("hi")]).tool_choice(ToolChoice::None);
        let model =
            HttpModel::new(HttpModelOptions::new("gpt-4o-mini", "").send_stop_sequences(false));

        let body = model.request_body(&request).expect("body should be built");

        assert_eq!(body.get("tools"), None);
        assert_eq!(body.get("tool_choice"), None);
        assert_eq!(body.get("stop"), None);
    }

    #[test]
    fn extras_override_default_fields() {
        let model = HttpModel::new(
            HttpModelOptions::new("gpt-4o-mini", "secret").extra("model", json!("custom-model")),
        );

        let body = model
            .request_body(&GenerateRequest::new(vec![Message::user("hi")]))
            .expect("body should be built");

        assert_eq!(body["model"], "custom-model");
    }

    #[test]
    fn decodes_stream_frames_and_skips_terminator() {
        let mut decoder = FrameDecoder::default();

        let deltas = decoder
            .push(b"data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\ndata: [DONE]\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n")
            .expect("frames should decode");

        let contents: Vec<Option<String>> =
            deltas.iter().map(|delta| delta.content.clone()).collect();
        assert_eq!(contents, [Some("Hel".into()), Some("lo".into())]);
    }

    #[test]
    fn buffers_partial_frames_across_chunks() {
        let mut decoder = FrameDecoder::default();

        let incomplete = decoder
            .push(b"data: {\"choices\":[{\"delta\":{\"cont")
            .expect("partial frame should decode");
        let complete = decoder.push(b"ent\":\"hi\"}}]}\r\n").expect("frame should decode");

        assert!(incomplete.is_empty());
        assert_eq!(complete.len(), 1);
        assert_eq!(complete[0].content.as_deref(), Some("hi"));
    }

    #[test]
    fn decodes_tool_call_fragments() {
        let mut decoder = FrameDecoder::default();
        let frame = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"search","arguments":"{\"query\":\""}}]}}]}"#;

        let deltas = decoder.push(format!("{frame}\n").as_bytes()).expect("frame should decode");

        let call = &deltas[0].tool_calls[0];
        assert_eq!(call.index, 0);
        assert_eq!(call.id.as_deref(), Some("call_1"));
        assert_eq!(call.name.as_deref(), Some("search"));
        assert_eq!(call.arguments.as_deref(), Some("{\"query\":\""));
    }

    #[test]
    fn parses_usage_frames() {
        let mut decoder = FrameDecoder::default();
        let frame =
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n";

        let deltas = decoder.push(frame.as_bytes()).expect("frame should decode");

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].usage, Some(TokenUsage::new(12, 3)));
        assert!(deltas[0].content.is_none());
    }

    #[test]
    fn reports_malformed_frames() {
        let mut decoder = FrameDecoder::default();

        let error = decoder.push(b"data: not json\n").expect_err("frame should be rejected");

        assert!(matches!(error, ModelError::Malformed { .. }));
    }

    #[test]
    fn ignores_non_data_lines() {
        let mut decoder = FrameDecoder::default();

        let deltas =
            decoder.push(b": keep-alive\n\nevent: ping\n\n").expect("lines should be ignored");

        assert!(deltas.is_empty());
    }

    #[test]
    fn debug_redacts_api_key() {
        let options = HttpModelOptions::new("gpt-4o-mini", "top-secret");

        let rendered = format!("{options:?}");

        assert!(!rendered.contains("top-secret"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn parses_and_normalises_model_lists() {
        let body = r#"{"data":[{"id":"gpt-5-codex"},{"id":"claude-sonnet-4-5"},{"id":"gpt-5-codex"},{"object":"model"}]}"#;

        let models = parse_models(body).expect("models should parse");

        assert_eq!(models, ["claude-sonnet-4-5", "gpt-5-codex"]);
    }

    #[test]
    fn rejects_model_responses_without_identifiers() {
        assert!(matches!(parse_models(r#"{"data":[]}"#), Err(ModelError::Malformed { .. })));
        assert!(matches!(
            parse_models(r#"{"data":[{"object":"model"}]}"#),
            Err(ModelError::Malformed { .. })
        ));
        assert!(matches!(parse_models("not json"), Err(ModelError::Malformed { .. })));
    }
}
