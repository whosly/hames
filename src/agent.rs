use std::path::Path;
use std::sync::Arc;

use anyhow::Result;

use crate::event::Event;
pub use crate::event::TurnEnd;
use crate::provider::{ChatRequest, FinishReason, Message, Provider};
use crate::session::EventLog;
use crate::tools::ToolRegistry;

/// Static configuration of one agent.
/// 一个 agent 的静态配置。
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// System prompt placed first in every request.
    /// 每次请求最前面的系统提示词。
    pub system_prompt: String,
    /// Hard cap on model calls in one turn.
    /// 单轮内模型调用的硬上限。
    pub max_steps: u32,
}

impl Default for AgentConfig {
    /// Sensible learning-project defaults.
    /// 学习项目的合理默认值。
    fn default() -> Self {
        Self {
            system_prompt: "You are a helpful coding assistant.".to_string(),
            max_steps: 16,
        }
    }
}

/// Result of running one turn.
/// 运行一轮的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// Why the turn ended.
    /// 本轮结束的原因。
    pub end: TurnEnd,
    /// Last text content produced by the model.
    /// 模型最后产出的文本内容。
    pub final_text: String,
}

/// One agent: a provider, a tool registry, a session log and a step budget.
/// 一只 agent：一个 provider、一个工具注册表、一份会话日志和一份步数预算。
pub struct Agent {
    /// Model backend.
    /// 模型后端。
    provider: Arc<dyn Provider>,
    /// Tools available to the model.
    /// 模型可用的工具。
    tools: ToolRegistry,
    /// Append-only session log.
    /// 只追加的会话日志。
    log: EventLog,
    /// Static configuration.
    /// 静态配置。
    config: AgentConfig,
}

impl Agent {
    /// Assemble an agent from its parts.
    /// 用各部分部件组装一个 agent。
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: ToolRegistry,
        log: EventLog,
        config: AgentConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            log,
            config,
        }
    }

    /// Path of the session log this agent writes.
    /// 该 agent 写入的会话日志路径。
    pub fn log_path(&self) -> &Path {
        self.log.path()
    }

    /// Drives one turn: user message in, loop until the model stops calling tools
    /// or a limit is hit. Every step is appended to the session log.
    /// 驱动一轮：输入用户消息，循环直到模型停止调用工具或触达限制。
    /// 每一步都会追加到会话日志中。
    pub async fn run_turn(&mut self, user_text: &str) -> Result<TurnOutcome> {
        self.log.append(&Event::UserMessage {
            text: user_text.to_string(),
        })?;

        // Stage 1: messages live in memory for one turn.
        // Stage 2 replaces this with a pure `assemble(events, budget)` function.
        // 第一站：消息列表只在一轮之内保存在内存里。
        // 第二站会用纯函数 `assemble(events, budget)` 替换它。
        let mut messages = vec![
            Message::System {
                content: self.config.system_prompt.clone(),
            },
            Message::User {
                content: user_text.to_string(),
            },
        ];

        let mut final_text = String::new();
        let mut steps = 0u32;

        loop {
            // Stop before the next model call when the step budget is spent.
            // 步数预算用尽时在下次模型调用前停下。
            if steps >= self.config.max_steps {
                return self.finish(TurnEnd::MaxSteps, final_text);
            }
            steps += 1;

            let request = ChatRequest {
                messages: messages.clone(),
                tools: self.tools.specs(),
            };
            let response = match self.provider.complete(request).await {
                Ok(response) => response,
                Err(err) => {
                    self.log.append(&Event::TurnEnded {
                        reason: TurnEnd::Error,
                    })?;
                    return Err(err);
                }
            };

            self.log.append(&Event::ModelResponded {
                content: response.content.clone(),
                tool_calls: response.tool_calls.clone(),
                usage: response.usage,
                finish_reason: response.finish_reason.clone(),
            })?;
            messages.push(Message::Assistant {
                content: response.content.clone(),
                tool_calls: response.tool_calls.clone(),
            });
            final_text = response.content;

            // A truncated response may contain cut-off tool calls; do not run them.
            // 被截断的响应里可能有残缺的工具调用，不执行它们。
            if matches!(response.finish_reason, FinishReason::Length) {
                return self.finish(TurnEnd::Truncated, final_text);
            }
            // No tool calls means the model considers the turn done.
            // 没有工具调用说明模型认为这一轮可以结束了。
            if response.tool_calls.is_empty() {
                return self.finish(TurnEnd::Completed, final_text);
            }

            // Every tool call must get a result message, even when it fails,
            // otherwise the next model request is rejected for an unmatched call id.
            // 每个工具调用都必须有结果消息，失败时也一样，
            // 否则下一次模型请求会因为 call_id 未配对而被拒绝。
            for call in response.tool_calls {
                self.log.append(&Event::ToolInvoked {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    args: call.args.clone(),
                })?;
                let (ok, content) = match self.tools.execute(&call.name, call.args).await {
                    Ok(output) => (true, output),
                    Err(err) => (false, format!("{err:#}")),
                };
                self.log.append(&Event::ToolReturned {
                    call_id: call.id.clone(),
                    ok,
                    content: content.clone(),
                })?;
                messages.push(Message::Tool {
                    call_id: call.id,
                    content,
                });
            }
        }
    }

    /// Log the turn end and return the outcome.
    /// 记录本轮结束事件并返回结果。
    fn finish(&mut self, reason: TurnEnd, final_text: String) -> Result<TurnOutcome> {
        self.log.append(&Event::TurnEnded { reason })?;
        Ok(TurnOutcome {
            end: reason,
            final_text,
        })
    }
}
