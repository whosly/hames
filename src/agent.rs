use std::path::Path;
use std::sync::Arc;

use anyhow::Result;

use crate::context::{assemble, estimate_tools_tokens, plan_compaction, Budget};
use crate::event::Event;
pub use crate::event::TurnEnd;
use crate::provider::{ChatRequest, FinishReason, Provider};
use crate::session::{read_records, EventLog};
use crate::tools::ToolRegistry;

/// Static configuration of one agent.
/// 一个 agent 的静态配置。
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Hard cap on model calls in one turn.
    /// 单轮内模型调用的硬上限。
    pub max_steps: u32,
    /// Total context window of the model in estimated tokens.
    /// 模型上下文窗口的估算 token 总量。
    pub context_tokens: usize,
    /// Tokens reserved for the model's completion.
    /// 预留给模型补全的输出 token。
    pub output_reserve: usize,
}

impl Default for AgentConfig {
    /// Sensible learning-project defaults.
    /// 学习项目的合理默认值。
    fn default() -> Self {
        Self {
            max_steps: 16,
            context_tokens: 8192,
            output_reserve: 1024,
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
    /// Token budget derived from the config and tool definitions.
    /// 由配置与工具定义推导出的 token 预算。
    budget: Budget,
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
        let budget = Budget {
            context_tokens: config.context_tokens,
            output_reserve: config.output_reserve,
            tools_tokens: estimate_tools_tokens(&tools.specs()),
        };
        Self {
            provider,
            tools,
            log,
            config,
            budget,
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

        let mut final_text = String::new();
        let mut steps = 0u32;

        loop {
            // Stop before the next model call when the step budget is spent.
            // 步数预算用尽时在下次模型调用前停下。
            if steps >= self.config.max_steps {
                return self.finish(TurnEnd::MaxSteps, final_text);
            }
            steps += 1;

            // Rebuild the request from the event log; compact older completed turns when over budget.
            // 从事件日志重建请求；超出预算时先把较早的完整轮次压缩成摘要事件。
            let records = read_records(self.log.path())?;
            let records = match plan_compaction(&records, &self.budget) {
                Some(compaction) => {
                    self.log.append(&Event::ContextCompacted {
                        through_seq: compaction.through_seq,
                        summary: compaction.summary,
                    })?;
                    read_records(self.log.path())?
                }
                None => records,
            };
            let messages = assemble(&records, &self.budget);

            let request = ChatRequest {
                messages,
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
                    content,
                })?;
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
