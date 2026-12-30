use std::collections::BTreeMap;

use crate::event::Event;
use crate::provider::{Message, ToolSpec};
use crate::session::EventRecord;

/// Prefix placed in front of a compacted summary message.
/// 压缩摘要消息前面的固定前缀。
pub const SUMMARY_PREFIX: &str = "[context summary]\n";

/// Suffix appended to text truncated to fit the budget.
/// 文本因预算被截断时追加的后缀。
const TRUNCATION_MARKER: &str = "\n[... truncated]";

/// Fixed token overhead for message role and delimiters.
/// 消息角色与分隔符的固定 token 开销。
const MESSAGE_OVERHEAD_TOKENS: usize = 4;

/// Fixed token overhead for one tool call in an assistant message.
/// 一条 assistant 消息中单个工具调用的固定 token 开销。
const TOOL_CALL_OVERHEAD_TOKENS: usize = 6;

/// Fixed token overhead for one tool definition in a request.
/// 请求中单个工具定义的固定 token 开销。
const TOOL_SPEC_OVERHEAD_TOKENS: usize = 8;

/// Token budget for one model request.
/// 一次模型请求的 token 预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Total context window of the model.
    /// 模型的上下文窗口总量。
    pub context_tokens: usize,
    /// Tokens reserved for the model's completion.
    /// 预留给模型补全的输出 token。
    pub output_reserve: usize,
    /// Estimated tokens consumed by tool definitions.
    /// 工具定义占用的估算 token。
    pub tools_tokens: usize,
}

impl Budget {
    /// Tokens left for the assembled messages.
    /// 留给组装后消息的 token 数量。
    pub fn message_budget(&self) -> usize {
        self.context_tokens
            .saturating_sub(self.output_reserve)
            .saturating_sub(self.tools_tokens)
    }
}

impl Default for Budget {
    /// Default budget for the learning project.
    /// 学习项目的默认预算。
    fn default() -> Self {
        Self {
            context_tokens: 8192,
            output_reserve: 1024,
            tools_tokens: 0,
        }
    }
}

/// Planned compaction: replace events up to `through_seq` with `summary`.
/// 计划中的压缩：用 `summary` 取代 `through_seq` 之前的全部事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compaction {
    /// Sequence number of the last event covered by the summary.
    /// 被摘要覆盖的最后一条事件的序号。
    pub through_seq: u64,
    /// Deterministic summary text injected into the context.
    /// 注入上下文的确定性摘要文本。
    pub summary: String,
}

/// Estimate tokens for text without a tokenizer: ASCII uses 4 chars per token,
/// non-ASCII uses 1 char per token.
/// 不借助 tokenizer 估算文本 token：ASCII 约 4 字符 1 token，非 ASCII 约 1 字符 1 token。
pub fn estimate_tokens(text: &str) -> usize {
    let mut ascii = 0usize;
    let mut other = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii.div_ceil(4) + other
}

/// Estimate tokens for one message including role overhead and tool calls.
/// 估算一条消息的 token，包含角色开销与工具调用。
pub fn estimate_message_tokens(message: &Message) -> usize {
    match message {
        Message::System { content } | Message::User { content } => {
            MESSAGE_OVERHEAD_TOKENS + estimate_tokens(content)
        }
        Message::Assistant {
            content,
            tool_calls,
        } => {
            let calls: usize = tool_calls
                .iter()
                .map(|call| {
                    TOOL_CALL_OVERHEAD_TOKENS
                        + estimate_tokens(&call.id)
                        + estimate_tokens(&call.name)
                        + estimate_tokens(&call.args.to_string())
                })
                .sum();
            MESSAGE_OVERHEAD_TOKENS + estimate_tokens(content) + calls
        }
        Message::Tool { call_id, content } => {
            MESSAGE_OVERHEAD_TOKENS + estimate_tokens(call_id) + estimate_tokens(content)
        }
    }
}

/// Estimate tokens for a list of messages.
/// 估算一组消息的 token 总量。
pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

/// Estimate tokens consumed by tool definitions attached to every request.
/// 估算每次请求附带工具定义的 token 占用。
pub fn estimate_tools_tokens(specs: &[ToolSpec]) -> usize {
    specs
        .iter()
        .map(|spec| {
            TOOL_SPEC_OVERHEAD_TOKENS
                + estimate_tokens(&spec.name)
                + estimate_tokens(&spec.description)
                + estimate_tokens(&spec.parameters.to_string())
        })
        .sum()
}

/// Assemble the next request's messages from the event log under a token budget.
/// 在 token 预算内从事件日志组装下一次请求的消息，纯函数。
pub fn assemble(records: &[EventRecord], budget: &Budget) -> Vec<Message> {
    let existing = latest_compaction(records);
    let composed = compose(records, existing);
    enforce_budget(composed, budget.message_budget())
}

/// Plan a compaction when the unbudgeted context exceeds the message budget.
/// 未裁剪上下文超出消息预算时，规划一次压缩。
pub fn plan_compaction(records: &[EventRecord], budget: &Budget) -> Option<Compaction> {
    let limit = budget.message_budget();
    let existing = latest_compaction(records);
    let raw = compose(records, existing);
    let raw_tokens = raw.tokens();
    if raw_tokens <= limit {
        return None;
    }

    // The current turn starts at the last user message; only earlier completed turns
    // have TurnEnded boundaries that are safe to cut at.
    // 当前轮从最后一条用户消息开始；只有更早且已结束的轮次才有可安全切分的 TurnEnded 边界。
    let last_user_seq = records
        .iter()
        .rev()
        .find_map(|record| match &record.event {
            Event::UserMessage { .. } => Some(record.seq),
            _ => None,
        })?;
    let existing_through = existing.map(|(through_seq, _)| through_seq);
    let candidates: Vec<u64> = records
        .iter()
        .filter_map(|record| {
            let is_boundary = matches!(record.event, Event::TurnEnded { .. });
            let after_existing = existing_through.is_none_or(|through| record.seq > through);
            if is_boundary && after_existing && record.seq < last_user_seq {
                Some(record.seq)
            } else {
                None
            }
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let mut best: Option<(u64, String, usize)> = None;
    for through_seq in candidates {
        let summary = summarize_prefix(records, through_seq);
        let candidate = compose(records, Some((through_seq, summary.as_str())));
        let tokens = candidate.tokens();
        if tokens <= limit {
            return Some(Compaction {
                through_seq,
                summary,
            });
        }
        if tokens < raw_tokens
            && best
                .as_ref()
                .is_none_or(|(_, _, best_tokens)| tokens < *best_tokens)
        {
            best = Some((through_seq, summary, tokens));
        }
    }
    best.map(|(through_seq, summary, _)| Compaction {
        through_seq,
        summary,
    })
}

/// Messages grouped by fixed system prompt, optional summary and turn blocks.
/// 按固定系统提示词、可选摘要和轮次块分组后的消息。
struct Composed {
    system: Vec<Message>,
    summary: Option<Message>,
    turns: Vec<Vec<Message>>,
}

impl Composed {
    /// Estimated tokens across system, summary and all turns.
    /// 系统提示词、摘要与全部轮次的估算 token 总量。
    fn tokens(&self) -> usize {
        let mut total = estimate_messages_tokens(&self.system);
        if let Some(summary) = &self.summary {
            total += estimate_message_tokens(summary);
        }
        for turn in &self.turns {
            total += estimate_messages_tokens(turn);
        }
        total
    }

    /// Flatten kept blocks into one message list.
    /// 把保留的块摊平成一条消息列表。
    fn flatten(&self, drop_summary: bool, dropped_turns: usize) -> Vec<Message> {
        let mut messages = self.system.clone();
        if !drop_summary {
            if let Some(summary) = &self.summary {
                messages.push(summary.clone());
            }
        }
        for turn in self.turns.iter().skip(dropped_turns) {
            messages.extend(turn.iter().cloned());
        }
        messages
    }
}

/// Latest compaction applied to the log, if any.
/// 日志中最近生效的压缩事件。
fn latest_compaction(records: &[EventRecord]) -> Option<(u64, &str)> {
    records
        .iter()
        .filter_map(|record| match &record.event {
            Event::ContextCompacted {
                through_seq,
                summary,
            } => Some((*through_seq, summary.as_str())),
            _ => None,
        })
        .max_by_key(|(through_seq, _)| *through_seq)
}

/// Convert event records into grouped messages, honoring one compaction boundary.
/// 把事件记录转换成分组消息，并应用一个压缩边界。
fn compose(records: &[EventRecord], compaction: Option<(u64, &str)>) -> Composed {
    let mut system = Vec::new();
    for record in records {
        if let Event::SessionStarted { system_prompt, .. } = &record.event {
            if !system_prompt.is_empty() {
                system.push(Message::System {
                    content: system_prompt.clone(),
                });
            }
            break;
        }
    }

    let through_seq = compaction.map(|(through_seq, _)| through_seq);
    let summary = compaction.map(|(_, summary)| Message::User {
        content: format!("{SUMMARY_PREFIX}{summary}"),
    });

    let mut turns: Vec<Vec<Message>> = Vec::new();
    for record in records {
        if let Some(through_seq) = through_seq {
            if record.seq <= through_seq {
                continue;
            }
        }
        match &record.event {
            Event::UserMessage { text } => {
                turns.push(vec![Message::User {
                    content: text.clone(),
                }]);
            }
            Event::ModelResponded {
                content,
                tool_calls,
                ..
            } => {
                push_to_current_turn(
                    &mut turns,
                    Message::Assistant {
                        content: content.clone(),
                        tool_calls: tool_calls.clone(),
                    },
                );
            }
            Event::ToolReturned {
                call_id, content, ..
            } => {
                push_to_current_turn(
                    &mut turns,
                    Message::Tool {
                        call_id: call_id.clone(),
                        content: content.clone(),
                    },
                );
            }
            Event::SessionStarted { .. }
            | Event::ToolInvoked { .. }
            | Event::TurnEnded { .. }
            | Event::ContextCompacted { .. } => {}
        }
    }

    Composed {
        system,
        summary,
        turns,
    }
}

/// Append a message to the latest turn block, creating one when absent.
/// 把消息追加到当前轮次块，没有时先创建一个。
fn push_to_current_turn(turns: &mut Vec<Vec<Message>>, message: Message) {
    if turns.is_empty() {
        turns.push(Vec::new());
    }
    turns
        .last_mut()
        .expect("turns has at least one entry")
        .push(message);
}

/// Enforce the hard budget by dropping oldest context, then truncating oversized content.
/// 通过丢弃最旧上下文、再截断超长文本的方式强制满足预算。
fn enforce_budget(composed: Composed, limit: usize) -> Vec<Message> {
    if composed.tokens() <= limit {
        return composed.flatten(false, 0);
    }

    let mut drop_summary = false;
    let mut dropped_turns = 0usize;
    let mut total = composed.tokens();

    // The summary represents the oldest history, so it is the first removable block.
    // 摘要代表最旧的历史，因此是第一个可移除的块。
    if let Some(summary) = &composed.summary {
        drop_summary = true;
        total -= estimate_message_tokens(summary);
    }
    // Drop whole oldest turns; always keep the latest turn block.
    // 丢弃最旧的完整轮次；始终保留最后一个轮次块。
    while total > limit && dropped_turns + 1 < composed.turns.len() {
        total -= estimate_messages_tokens(&composed.turns[dropped_turns]);
        dropped_turns += 1;
    }

    let mut messages = composed.flatten(drop_summary, dropped_turns);
    if estimate_messages_tokens(&messages) > limit {
        shrink_messages_to_budget(&mut messages, limit);
    }
    messages
}

/// Shrink message content until the list fits the budget, then drop oldest messages as a last resort.
/// 收缩消息文本直到满足预算，实在放不下时再丢弃最旧消息兜底。
fn shrink_messages_to_budget(messages: &mut Vec<Message>, limit: usize) {
    loop {
        let total = estimate_messages_tokens(messages);
        if total <= limit {
            return;
        }
        let excess = total - limit;
        let target = messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                content_ref(message).map(|content| (estimate_tokens(content), index))
            })
            .max_by_key(|(tokens, index)| (*tokens, *index));
        let Some((content_tokens, index)) = target else {
            break;
        };
        if content_tokens == 0 {
            break;
        }
        let new_budget = content_tokens.saturating_sub(excess);
        let content = content_ref(&messages[index]).expect("content exists for target index");
        let new_content = truncate_text_to_tokens(content, new_budget);
        set_content(&mut messages[index], new_content);
    }

    // If only per-message overhead remains, drop oldest messages so the hard budget still holds.
    // 如果只剩每条消息的固定开销，丢弃最旧消息以保证硬预算仍然成立。
    while estimate_messages_tokens(messages) > limit && !messages.is_empty() {
        messages.remove(0);
    }
}

/// Borrow the text content of a message.
/// 借用一条消息的文本内容。
fn content_ref(message: &Message) -> Option<&str> {
    match message {
        Message::System { content }
        | Message::User { content }
        | Message::Assistant { content, .. }
        | Message::Tool { content, .. } => Some(content),
    }
}

/// Replace the text content of a message.
/// 替换一条消息的文本内容。
fn set_content(message: &mut Message, new_content: String) {
    match message {
        Message::System { content }
        | Message::User { content }
        | Message::Assistant { content, .. }
        | Message::Tool { content, .. } => *content = new_content,
    }
}

/// Truncate text so its estimated tokens do not exceed `max_tokens`, adding a marker when cut.
/// 截断文本使其估算 token 不超过 `max_tokens`，被截断时追加标记。
fn truncate_text_to_tokens(text: &str, max_tokens: usize) -> String {
    if estimate_tokens(text) <= max_tokens {
        return text.to_string();
    }
    if max_tokens == 0 {
        return String::new();
    }
    let marker_tokens = estimate_tokens(TRUNCATION_MARKER);
    if max_tokens <= marker_tokens {
        return String::new();
    }
    let available = max_tokens - marker_tokens;
    let mut ascii = 0usize;
    let mut other = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let (next_ascii, next_other) = if ch.is_ascii() {
            (ascii + 1, other)
        } else {
            (ascii, other + 1)
        };
        let tokens = next_ascii.div_ceil(4) + next_other;
        if tokens > available {
            break;
        }
        ascii = next_ascii;
        other = next_other;
        out.push(ch);
    }
    out.push_str(TRUNCATION_MARKER);
    out
}

/// Build a deterministic, bounded summary of events up to `through_seq`.
/// 为 `through_seq` 之前的事件生成确定性、有界的摘要。
fn summarize_prefix(records: &[EventRecord], through_seq: u64) -> String {
    let mut turns = 0usize;
    let mut users: Vec<String> = Vec::new();
    let mut tools: BTreeMap<String, usize> = BTreeMap::new();
    for record in records {
        if record.seq > through_seq {
            break;
        }
        match &record.event {
            Event::UserMessage { text } => users.push(snippet(text, 60)),
            Event::ToolInvoked { name, .. } => *tools.entry(name.clone()).or_default() += 1,
            Event::TurnEnded { .. } => turns += 1,
            _ => {}
        }
    }

    let mut parts = vec![format!("Summary of {turns} earlier turn(s).")];
    if !users.is_empty() {
        let start = users.len().saturating_sub(5);
        let joined = users[start..]
            .iter()
            .map(|text| format!("\"{text}\""))
            .collect::<Vec<_>>()
            .join("; ");
        parts.push(format!("User asked: {joined}."));
    }
    if !tools.is_empty() {
        let list = tools
            .iter()
            .map(|(name, count)| format!("{name}x{count}"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("Tools called: {list}."));
    }
    parts.join(" ")
}

/// Collapse whitespace and cap text at `max_chars` characters with an ellipsis.
/// 压缩空白并把文本限制在 `max_chars` 个字符以内，超出时加省略号。
fn snippet(text: &str, max_chars: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max_chars {
        cleaned
    } else {
        let mut out: String = cleaned.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}
