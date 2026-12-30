use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::{FinishReason, ToolCall, Usage};

/// Everything that happens in a session is one of these, in order.
/// The session log is the single source of truth; UI and replay derive from it.
/// 会话中发生的一切按顺序都是其中一种事件。
/// 会话日志是唯一真相源，UI 和重放都从它派生。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The model that owns this session, recorded once at start.
    /// 会话所属的模型，开始时记录一次。
    SessionStarted {
        /// Model identifier as configured in the provider.
        /// provider 中配置的模型标识。
        model: String,
        /// System prompt placed first in every assembled request.
        /// 每次组装请求时放在最前面的系统提示词。
        #[serde(default)]
        system_prompt: String,
    },
    /// The user's input for this turn.
    /// 用户在本轮输入的内容。
    UserMessage { text: String },
    /// One complete model response, including usage and finish reason.
    /// 一次完整的模型响应，包含用量和结束原因。
    ModelResponded {
        content: String,
        tool_calls: Vec<ToolCall>,
        usage: Usage,
        finish_reason: FinishReason,
    },
    /// A tool call has started; its result arrives as `ToolReturned`.
    /// 工具调用已开始，结果以 `ToolReturned` 到达。
    ToolInvoked {
        call_id: String,
        name: String,
        args: Value,
    },
    /// The result of a tool call; `ok` is false when execution failed.
    /// 工具调用的结果；执行失败时 `ok` 为 false。
    ToolReturned {
        call_id: String,
        ok: bool,
        content: String,
    },
    /// The turn is over; the reason tells why.
    /// 本轮结束，reason 说明结束的原因。
    TurnEnded { reason: TurnEnd },
    /// Older history up to `through_seq` was compacted into `summary`.
    /// 截至 `through_seq` 的旧历史已被压缩成 `summary`。
    ContextCompacted { through_seq: u64, summary: String },
}

impl Event {
    /// Stable short name used in logs and tests.
    /// 日志和测试中使用的稳定短名称。
    pub fn kind(&self) -> &'static str {
        match self {
            Event::SessionStarted { .. } => "session_started",
            Event::UserMessage { .. } => "user_message",
            Event::ModelResponded { .. } => "model_responded",
            Event::ToolInvoked { .. } => "tool_invoked",
            Event::ToolReturned { .. } => "tool_returned",
            Event::TurnEnded { .. } => "turn_ended",
            Event::ContextCompacted { .. } => "context_compacted",
        }
    }
}

/// Why a turn stopped.
/// 一轮为什么停止。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEnd {
    /// The model produced a final answer with no pending tool calls.
    /// 模型给出了最终回答，且没有待执行的工具调用。
    Completed,
    /// The step budget ran out before the model finished.
    /// 模型完成前步数预算已经用完。
    MaxSteps,
    /// The model response hit the output token limit; tool calls are not trustworthy.
    /// 模型响应触发了输出 token 上限，其中的工具调用不可信。
    Truncated,
    /// The provider call failed.
    /// provider 调用失败。
    Error,
}
