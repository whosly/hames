use std::collections::VecDeque;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// One tool call requested by the model.
/// 模型请求的一次工具调用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned id that pairs the call with its result.
    /// provider 分配的 id，用来把调用和结果配对。
    pub id: String,
    /// Name of the tool to execute.
    /// 要执行的工具名称。
    pub name: String,
    /// Parsed arguments object from the model.
    /// 模型给出的、解析后的参数对象。
    pub args: Value,
}

/// Tool description sent to the model.
/// 发给模型的工具描述。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Tool name the model must call.
    /// 模型必须使用的工具名称。
    pub name: String,
    /// Human-readable description of what the tool does.
    /// 工具用途的自然语言描述。
    pub description: String,
    /// JSON Schema describing the tool arguments.
    /// 描述工具参数的 JSON Schema。
    pub parameters: Value,
}

/// A message in the conversation sent to the model.
/// 发给模型的一段对话消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    /// System instructions.
    /// 系统指令。
    System { content: String },
    /// User input.
    /// 用户输入。
    User { content: String },
    /// Model output, possibly with tool calls.
    /// 模型输出，可能带有工具调用。
    Assistant {
        content: String,
        tool_calls: Vec<ToolCall>,
    },
    /// Result of one tool call, matched by `call_id`.
    /// 一次工具调用的结果，通过 `call_id` 匹配。
    Tool { call_id: String, content: String },
}

/// Token usage reported by the provider.
/// provider 上报的 token 用量。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Tokens in the prompt.
    /// 提示词消耗的 token 数。
    pub prompt_tokens: u32,
    /// Tokens generated in the completion.
    /// 补全生成的 token 数。
    pub completion_tokens: u32,
}

/// Why the model stopped generating.
/// 模型停止生成的原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Natural end of the answer.
    /// 回答自然结束。
    Stop,
    /// Output token limit reached; the content may be cut off.
    /// 达到输出 token 上限，内容可能被截断。
    Length,
    /// The model wants tool calls executed before continuing.
    /// 模型要求先执行工具调用再继续。
    ToolCalls,
    /// Any other provider-specific reason.
    /// 其他 provider 特定的原因。
    Other(String),
}

impl FinishReason {
    /// Map a wire-level finish reason string into the enum.
    /// 把协议层的结束原因字符串映射为枚举。
    pub fn from_wire(s: &str) -> Self {
        match s {
            "stop" => FinishReason::Stop,
            "length" => FinishReason::Length,
            "tool_calls" => FinishReason::ToolCalls,
            other => FinishReason::Other(other.to_string()),
        }
    }
}

/// One model completion request.
/// 一次模型补全请求。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    /// Conversation sent to the model.
    /// 发给模型的对话消息。
    pub messages: Vec<Message>,
    /// Tools the model may call.
    /// 模型可调用的工具列表。
    pub tools: Vec<ToolSpec>,
}

/// One model completion response.
/// 一次模型补全响应。
#[derive(Debug, Clone, PartialEq)]
pub struct ChatResponse {
    /// Text content of the response.
    /// 响应的文本内容。
    pub content: String,
    /// Tool calls the model wants to run.
    /// 模型希望执行的工具调用。
    pub tool_calls: Vec<ToolCall>,
    /// Token usage reported by the provider.
    /// provider 上报的 token 用量。
    pub usage: Usage,
    /// Why the model stopped.
    /// 模型停止生成的原因。
    pub finish_reason: FinishReason,
}

/// Anything that can produce a model response.
/// 能产生模型响应的抽象。
#[async_trait]
pub trait Provider: Send + Sync {
    /// Complete one request without streaming.
    /// 以非流式方式完成一次请求。
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse>;
}

/// Scripted provider for offline tests and demos.
/// 用于离线测试和演示的脚本化 provider。
pub struct FauxProvider {
    /// Queued responses returned in order.
    /// 按顺序返回的预设响应队列。
    script: Mutex<VecDeque<ChatResponse>>,
    /// Requests received so far, for test assertions.
    /// 已收到的请求，供测试断言使用。
    requests: Mutex<Vec<ChatRequest>>,
}

impl FauxProvider {
    /// Build a provider that pops one scripted response per call.
    /// 构造一个每次调用都弹出一条脚本响应的 provider。
    pub fn new(script: Vec<ChatResponse>) -> Self {
        Self {
            script: Mutex::new(script.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Copy of all requests received so far.
    /// 迄今收到的全部请求的副本。
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for FauxProvider {
    /// Record the request and return the next scripted response.
    /// 记录请求并返回下一条脚本响应。
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.requests.lock().unwrap().push(request);
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .context("faux provider script exhausted")
    }
}

/// Minimal OpenAI-compatible chat completions client (non-streaming).
/// 最小化的 OpenAI 兼容 chat completions 客户端，非流式。
pub struct OpenAiCompatProvider {
    /// HTTP client reused across requests.
    /// 跨请求复用的 HTTP 客户端。
    client: reqwest::Client,
    /// Base URL of the API, without `/chat/completions`.
    /// API 的基础地址，不含 `/chat/completions`。
    base_url: String,
    /// Bearer token for the API.
    /// API 的 bearer 令牌。
    api_key: String,
    /// Model name sent in each request.
    /// 每个请求中携带的模型名称。
    model: String,
}

impl OpenAiCompatProvider {
    /// Build the provider from environment variables; fails when no key is set.
    /// 从环境变量构造 provider，缺少 key 时报错。
    pub fn from_env() -> Result<Self> {
        let api_key = std::env::var("HAMES_API_KEY")
            .or_else(|_| std::env::var("OPENAI_API_KEY"))
            .context("set HAMES_API_KEY or OPENAI_API_KEY")?;
        let base_url = std::env::var("HAMES_BASE_URL")
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
        let model = std::env::var("HAMES_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
        Ok(Self {
            client: reqwest::Client::new(),
            base_url,
            api_key,
            model,
        })
    }

    /// Model name this provider talks to.
    /// 该 provider 对话的模型名称。
    pub fn model(&self) -> &str {
        &self.model
    }
}

/// Convert an internal message into the OpenAI chat message shape.
/// 把内部消息转换成 OpenAI 的 chat 消息结构。
fn wire_message(message: &Message) -> Value {
    match message {
        Message::System { content } => json!({ "role": "system", "content": content }),
        Message::User { content } => json!({ "role": "user", "content": content }),
        Message::Assistant {
            content,
            tool_calls,
        } => {
            let mut v = json!({ "role": "assistant", "content": content });
            // Omit tool_calls entirely when empty; the API expects the field only when present.
            // 没有工具调用时整个字段省略；API 只在有调用时期望该字段。
            if !tool_calls.is_empty() {
                let calls: Vec<Value> = tool_calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": c.args.to_string() }
                        })
                    })
                    .collect();
                v["tool_calls"] = Value::Array(calls);
            }
            v
        }
        Message::Tool { call_id, content } => {
            json!({ "role": "tool", "tool_call_id": call_id, "content": content })
        }
    }
}

#[async_trait]
impl Provider for OpenAiCompatProvider {
    /// POST the conversation and parse the first choice into a `ChatResponse`.
    /// 提交对话并把第一个 choice 解析为 `ChatResponse`。
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse> {
        let messages: Vec<Value> = request.messages.iter().map(wire_message).collect();
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters
                    }
                })
            })
            .collect();

        let mut body = json!({ "model": self.model, "messages": messages });
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools);
        }

        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let response = self
            .client
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .context("send chat completion request")?;
        let status = response.status();
        let text = response
            .text()
            .await
            .context("read provider response body")?;
        if !status.is_success() {
            bail!("provider returned {status}: {text}");
        }

        let v: Value = serde_json::from_str(&text)
            .with_context(|| format!("provider returned invalid JSON: {text}"))?;
        let choice = v
            .get("choices")
            .and_then(|c| c.get(0))
            .context("provider response has no choices")?;
        let message = choice.get("message").context("choice has no message")?;
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        // Tool arguments arrive as a JSON-encoded string; parse them into values.
        // 工具参数以 JSON 字符串形式到达，需要解析成值。
        let mut tool_calls = Vec::new();
        if let Some(arr) = message.get("tool_calls").and_then(Value::as_array) {
            for tc in arr {
                let id = tc
                    .get("id")
                    .and_then(Value::as_str)
                    .context("tool_call has no id")?
                    .to_string();
                let function = tc.get("function").context("tool_call has no function")?;
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .context("tool_call has no function name")?
                    .to_string();
                let raw_args = function
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                let args = if raw_args.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(raw_args)
                        .with_context(|| format!("invalid arguments for tool {name}: {raw_args}"))?
                };
                tool_calls.push(ToolCall { id, name, args });
            }
        }

        let usage = Usage {
            prompt_tokens: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0) as u32,
            completion_tokens: v["usage"]["completion_tokens"].as_u64().unwrap_or(0) as u32,
        };
        let finish_reason = FinishReason::from_wire(
            choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .unwrap_or(""),
        );

        Ok(ChatResponse {
            content,
            tool_calls,
            usage,
            finish_reason,
        })
    }
}
