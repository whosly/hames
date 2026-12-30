use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use hames::agent::{Agent, AgentConfig, TurnEnd};
use hames::context::{
    assemble, estimate_messages_tokens, estimate_tokens, estimate_tools_tokens, plan_compaction,
    Budget, SUMMARY_PREFIX,
};
use hames::event::Event;
use hames::provider::{ChatResponse, FauxProvider, FinishReason, Message, ToolCall, Usage};
use hames::session::{read_records, EventLog, EventRecord};
use hames::tools::ToolRegistry;

fn tmp_log_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("hames-stage2-{}-{}.jsonl", std::process::id(), n))
}

fn record(seq: u64, event: Event) -> EventRecord {
    EventRecord { seq, event }
}

fn session_started(system_prompt: &str) -> Event {
    Event::SessionStarted {
        model: "test-model".into(),
        system_prompt: system_prompt.into(),
    }
}

fn assistant_tool_call(call_id: &str, name: &str) -> Event {
    Event::ModelResponded {
        content: String::new(),
        tool_calls: vec![ToolCall {
            id: call_id.into(),
            name: name.into(),
            args: serde_json::json!({ "command": "echo hi" }),
        }],
        usage: Usage::default(),
        finish_reason: FinishReason::ToolCalls,
    }
}

fn assistant_text(text: &str) -> Event {
    Event::ModelResponded {
        content: text.into(),
        tool_calls: Vec::new(),
        usage: Usage::default(),
        finish_reason: FinishReason::Stop,
    }
}

fn tool_pair(seq: u64, call_id: &str, name: &str, output: &str) -> Vec<EventRecord> {
    vec![
        record(seq, assistant_tool_call(call_id, name)),
        record(
            seq + 1,
            Event::ToolInvoked {
                call_id: call_id.into(),
                name: name.into(),
                args: serde_json::json!({}),
            },
        ),
        record(
            seq + 2,
            Event::ToolReturned {
                call_id: call_id.into(),
                ok: true,
                content: output.into(),
            },
        ),
    ]
}

fn assert_tool_pairs(messages: &[Message]) {
    for (i, message) in messages.iter().enumerate() {
        if let Message::Assistant { tool_calls, .. } = message {
            for call in tool_calls {
                let has_result = messages[i + 1..]
                    .iter()
                    .any(|m| matches!(m, Message::Tool { call_id, .. } if call_id == &call.id));
                assert!(has_result, "missing tool result for call {}", call.id);
            }
        }
        if let Message::Tool { call_id, .. } = message {
            let has_call = messages[..i]
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::Assistant { tool_calls, .. } => {
                        Some(tool_calls.iter().any(|c| &c.id == call_id))
                    }
                    Message::User { .. } => Some(false),
                    _ => None,
                })
                .unwrap_or(false);
            assert!(has_call, "orphan tool result for call {call_id}");
        }
    }
}

fn generous_budget() -> Budget {
    Budget {
        context_tokens: 100_000,
        output_reserve: 0,
        tools_tokens: 0,
    }
}

/// Verify event records map to a paired message list across turns and the function is deterministic.
/// 验证事件记录能跨轮映射成配对的消息列表，且纯函数结果确定。
#[test]
fn assemble_derives_paired_messages_across_turns() {
    let mut records = vec![record(0, session_started("sys prompt"))];
    records.push(record(
        1,
        Event::UserMessage {
            text: "first".into(),
        },
    ));
    records.extend(tool_pair(2, "c1", "bash", "tool out"));
    records.push(record(5, assistant_text("first answer")));
    records.push(record(
        6,
        Event::TurnEnded {
            reason: TurnEnd::Completed,
        },
    ));
    records.push(record(
        7,
        Event::UserMessage {
            text: "second".into(),
        },
    ));
    records.push(record(8, assistant_text("second answer")));
    records.push(record(
        9,
        Event::TurnEnded {
            reason: TurnEnd::Completed,
        },
    ));

    let call = ToolCall {
        id: "c1".into(),
        name: "bash".into(),
        args: serde_json::json!({ "command": "echo hi" }),
    };
    let expected = vec![
        Message::System {
            content: "sys prompt".into(),
        },
        Message::User {
            content: "first".into(),
        },
        Message::Assistant {
            content: String::new(),
            tool_calls: vec![call],
        },
        Message::Tool {
            call_id: "c1".into(),
            content: "tool out".into(),
        },
        Message::Assistant {
            content: "first answer".into(),
            tool_calls: Vec::new(),
        },
        Message::User {
            content: "second".into(),
        },
        Message::Assistant {
            content: "second answer".into(),
            tool_calls: Vec::new(),
        },
    ];

    let first = assemble(&records, &generous_budget());
    let second = assemble(&records, &generous_budget());
    assert_eq!(first, expected);
    assert_eq!(first, second);
    assert_tool_pairs(&first);
}

/// Verify over-budget assembly drops oldest whole turns and keeps tool calls paired with results.
/// 验证超预算时裁剪最旧的整轮历史，并保持工具调用与结果配对。
#[test]
fn assemble_drops_oldest_turns_without_breaking_tool_pairs() {
    let mut records = vec![record(0, session_started("sys"))];
    let mut seq = 1;
    for turn in 1..=3 {
        records.push(record(
            seq,
            Event::UserMessage {
                text: format!("question {turn}"),
            },
        ));
        let call_id = format!("c{turn}");
        records.extend(tool_pair(seq + 1, &call_id, "bash", "tool output"));
        records.push(record(seq + 4, assistant_text(&format!("answer {turn}"))));
        records.push(record(
            seq + 5,
            Event::TurnEnded {
                reason: TurnEnd::Completed,
            },
        ));
        seq += 6;
    }

    let full = assemble(&records, &generous_budget());
    assert_eq!(full.len(), 1 + 3 * 4);

    let last_turn = &full[full.len() - 4..];
    let mut minimal = vec![full[0].clone()];
    minimal.extend_from_slice(last_turn);
    let minimal_tokens = estimate_messages_tokens(&minimal);
    let budget = Budget {
        context_tokens: minimal_tokens + 5,
        output_reserve: 0,
        tools_tokens: 0,
    };

    let assembled = assemble(&records, &budget);
    assert_eq!(assembled, minimal);
    assert!(estimate_messages_tokens(&assembled) <= budget.message_budget());
    assert_tool_pairs(&assembled);
}

/// Verify an oversized tool result is truncated so the assembled request stays within budget.
/// 验证超长工具结果会被截断，使组装后的请求不超过预算。
#[test]
fn assemble_truncates_oversized_tool_result_to_fit_budget() {
    let long_output = "x".repeat(4_000);
    let mut records = vec![
        record(0, session_started("sys")),
        record(
            1,
            Event::UserMessage {
                text: "run big".into(),
            },
        ),
    ];
    records.extend(tool_pair(2, "c1", "bash", &long_output));
    records.push(record(5, assistant_text("done")));
    records.push(record(
        6,
        Event::TurnEnded {
            reason: TurnEnd::Completed,
        },
    ));

    let budget = Budget {
        context_tokens: 150,
        output_reserve: 0,
        tools_tokens: 0,
    };
    let messages = assemble(&records, &budget);

    assert!(estimate_messages_tokens(&messages) <= budget.message_budget());
    assert_tool_pairs(&messages);
    assert_eq!(messages.len(), 5);
    let tool_content = messages
        .iter()
        .find_map(|m| match m {
            Message::Tool { call_id, content } if call_id == "c1" => Some(content),
            _ => None,
        })
        .expect("tool result message present");
    assert!(tool_content.len() < long_output.len());
    assert!(tool_content.contains("truncated"));
    assert!(messages
        .iter()
        .any(|m| matches!(m, Message::System { content } if content == "sys")));
    assert!(messages
        .iter()
        .any(|m| matches!(m, Message::User { content } if content == "run big")));
    assert!(messages
        .iter()
        .any(|m| matches!(m, Message::Assistant { content, .. } if content == "done")));
}

/// Verify a compaction event replaces the covered prefix with a summary while later events stay intact.
/// 验证压缩事件用摘要替换被覆盖的前缀，同时保留之后的事件；也验证压缩前日志仍可重放出原上下文。
#[test]
fn compaction_event_replaces_prefix_with_summary_and_replay_keeps_before() {
    let records = vec![
        record(0, session_started("sys")),
        record(
            1,
            Event::UserMessage {
                text: "old question".into(),
            },
        ),
        record(2, assistant_text("old answer")),
        record(
            3,
            Event::TurnEnded {
                reason: TurnEnd::Completed,
            },
        ),
        record(
            4,
            Event::ContextCompacted {
                through_seq: 3,
                summary: "summary of old question".into(),
            },
        ),
        record(
            5,
            Event::UserMessage {
                text: "new question".into(),
            },
        ),
        record(6, assistant_text("new answer")),
        record(
            7,
            Event::TurnEnded {
                reason: TurnEnd::Completed,
            },
        ),
    ];

    let messages = assemble(&records, &generous_budget());
    assert_eq!(
        messages,
        vec![
            Message::System {
                content: "sys".into()
            },
            Message::User {
                content: format!("{SUMMARY_PREFIX}summary of old question"),
            },
            Message::User {
                content: "new question".into()
            },
            Message::Assistant {
                content: "new answer".into(),
                tool_calls: Vec::new(),
            },
        ]
    );

    // Replaying the prefix before compaction still reconstructs the pre-compaction context.
    // 压缩前的前缀日志仍能重放出压缩前的上下文。
    let before = assemble(&records[..4], &generous_budget());
    assert_eq!(
        before,
        vec![
            Message::System {
                content: "sys".into()
            },
            Message::User {
                content: "old question".into()
            },
            Message::Assistant {
                content: "old answer".into(),
                tool_calls: Vec::new(),
            },
        ]
    );
    assert!(records.iter().any(
        |r| matches!(&r.event, Event::ContextCompacted { through_seq, .. } if *through_seq == 3)
    ));
}

/// Verify plan_compaction cuts at a completed-turn boundary and keeps the most recent history.
/// 验证 plan_compaction 在已结束轮次的边界切分，并尽量保留最近的上下文。
#[test]
fn plan_compaction_cuts_at_completed_turn_boundary() {
    let first_user = format!("first {}", "a".repeat(400));
    let first_answer = "b".repeat(400);
    let records = vec![
        record(0, session_started("sys")),
        record(
            1,
            Event::UserMessage {
                text: first_user.clone(),
            },
        ),
        record(2, assistant_text(&first_answer)),
        record(
            3,
            Event::TurnEnded {
                reason: TurnEnd::Completed,
            },
        ),
        record(
            4,
            Event::UserMessage {
                text: "second question".into(),
            },
        ),
        record(5, assistant_text("second answer")),
        record(
            6,
            Event::TurnEnded {
                reason: TurnEnd::Completed,
            },
        ),
        record(
            7,
            Event::UserMessage {
                text: "current question".into(),
            },
        ),
    ];

    let raw_tokens = estimate_messages_tokens(&assemble(&records, &generous_budget()));
    let budget = Budget {
        context_tokens: raw_tokens - 50,
        output_reserve: 0,
        tools_tokens: 0,
    };

    assert!(plan_compaction(&records, &generous_budget()).is_none());
    assert!(
        estimate_messages_tokens(&assemble(
            &records,
            &Budget {
                context_tokens: 100_000,
                output_reserve: 0,
                tools_tokens: 0,
            }
        )) > budget.message_budget()
    );

    let plan = plan_compaction(&records, &budget).expect("compaction planned");
    assert_eq!(plan.through_seq, 3);
    assert!(plan.summary.contains("Summary of 1 earlier turn"));
    assert!(plan.summary.contains("first"));

    let mut compacted_records = records.clone();
    let next_seq = compacted_records.len() as u64;
    compacted_records.push(record(
        next_seq,
        Event::ContextCompacted {
            through_seq: plan.through_seq,
            summary: plan.summary,
        },
    ));
    let assembled = assemble(&compacted_records, &budget);
    assert!(estimate_messages_tokens(&assembled) <= budget.message_budget());
    assert_tool_pairs(&assembled);
    assert!(assembled
        .iter()
        .any(|m| matches!(m, Message::User { content } if content == "second question")));
    assert!(assembled
        .iter()
        .any(|m| matches!(m, Message::Assistant { content, .. } if content == "second answer")));
    assert!(assembled
        .iter()
        .any(|m| matches!(m, Message::User { content } if content == "current question")));
    assert!(!assembled
        .iter()
        .any(|m| matches!(m, Message::Assistant { content, .. } if content == &first_answer)));
    assert!(assembled
        .iter()
        .any(|m| matches!(m, Message::User { content } if content.contains("first aaaa"))));
}

/// Verify compaction in a turn with tool calls never separates a tool call from its result.
/// 验证含工具调用的轮次被压缩时，不会拆散工具调用与它的结果。
#[test]
fn compaction_never_splits_tool_call_from_result() {
    let mut records = vec![record(0, session_started("sys"))];
    records.push(record(
        1,
        Event::UserMessage {
            text: "run known tool".into(),
        },
    ));
    records.extend(tool_pair(2, "c1", "bash", &"y".repeat(2_000)));
    records.push(record(5, assistant_text("finished tool turn")));
    records.push(record(
        6,
        Event::TurnEnded {
            reason: TurnEnd::Completed,
        },
    ));
    records.push(record(
        7,
        Event::UserMessage {
            text: "current question".into(),
        },
    ));

    let raw_tokens = estimate_messages_tokens(&assemble(&records, &generous_budget()));
    let budget = Budget {
        context_tokens: raw_tokens / 2,
        output_reserve: 0,
        tools_tokens: 0,
    };
    let plan = plan_compaction(&records, &budget).expect("compaction planned");
    assert_eq!(plan.through_seq, 6);

    let mut compacted = records.clone();
    compacted.push(record(
        8,
        Event::ContextCompacted {
            through_seq: plan.through_seq,
            summary: plan.summary,
        },
    ));
    let messages = assemble(&compacted, &budget);
    assert_tool_pairs(&messages);
    assert!(!messages
        .iter()
        .any(|m| matches!(m, Message::Tool { call_id, .. } if call_id == "c1")));
    assert!(!messages.iter().any(
        |m| matches!(m, Message::Assistant { content, .. } if content == "finished tool turn")
    ));
    assert!(messages
        .iter()
        .any(|m| matches!(m, Message::User { content } if content == "current question")));
}

/// Verify the token budget splits context window into output reserve, tool definitions and messages.
/// 验证 token 预算把上下文窗口切成输出预留、工具定义和消息三部分。
#[test]
fn budget_splits_window_into_output_tools_and_messages() {
    let budget = Budget {
        context_tokens: 100,
        output_reserve: 20,
        tools_tokens: 30,
    };
    assert_eq!(budget.message_budget(), 50);
    let tiny = Budget {
        context_tokens: 10,
        output_reserve: 20,
        tools_tokens: 30,
    };
    assert_eq!(tiny.message_budget(), 0);

    assert_eq!(estimate_tokens(""), 0);
    assert_eq!(estimate_tokens("abcd"), 1);
    assert_eq!(estimate_tokens("abcde"), 2);
    assert_eq!(estimate_tokens("中文"), 2);
    assert_eq!(estimate_tokens("abcd中文"), 3);
    assert!(estimate_tools_tokens(&ToolRegistry::with_builtins().specs()) > 0);
}

/// Verify the agent includes prior turns in later requests and takes the system prompt from the log.
/// 验证 agent 在后续请求中带上之前的轮次历史，系统提示词来自日志。
#[tokio::test]
async fn agent_assembles_multi_turn_history_into_next_request() {
    let provider = Arc::new(FauxProvider::new(vec![
        text_response("first answer"),
        text_response("second answer"),
    ]));
    let path = tmp_log_path();
    let mut log = EventLog::create(&path).unwrap();
    log.append(&session_started("sys")).unwrap();
    let mut agent = Agent::new(
        provider.clone(),
        ToolRegistry::with_builtins(),
        log,
        AgentConfig {
            max_steps: 8,
            ..AgentConfig::default()
        },
    );

    agent.run_turn("first question").await.unwrap();
    agent.run_turn("second question").await.unwrap();

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].messages,
        vec![
            Message::System {
                content: "sys".into()
            },
            Message::User {
                content: "first question".into()
            },
        ]
    );
    assert_eq!(
        requests[1].messages,
        vec![
            Message::System {
                content: "sys".into()
            },
            Message::User {
                content: "first question".into()
            },
            Message::Assistant {
                content: "first answer".into(),
                tool_calls: Vec::new(),
            },
            Message::User {
                content: "second question".into()
            },
        ]
    );
}

/// Verify the agent logs a compaction event and sends the summary when history exceeds the budget.
/// 验证历史超出预算时，agent 记录压缩事件并在下一次请求中发送摘要。
#[tokio::test]
async fn agent_compacts_history_when_budget_is_tight() {
    let long_answer = "a".repeat(400);
    let provider = Arc::new(FauxProvider::new(vec![
        text_response(&long_answer),
        text_response("second answer"),
    ]));
    let path = tmp_log_path();
    let mut log = EventLog::create(&path).unwrap();
    log.append(&session_started("sys")).unwrap();
    let config = AgentConfig {
        max_steps: 8,
        context_tokens: 60,
        output_reserve: 5,
    };
    let budget = Budget {
        context_tokens: config.context_tokens,
        output_reserve: config.output_reserve,
        tools_tokens: 0,
    };
    let mut agent = Agent::new(provider.clone(), ToolRegistry::new(), log, config);

    agent.run_turn("first question").await.unwrap();
    let second = agent.run_turn("second question").await.unwrap();
    assert_eq!(second.end, TurnEnd::Completed);

    let records = read_records(&path).unwrap();
    let compaction = records
        .iter()
        .find_map(|r| match &r.event {
            Event::ContextCompacted {
                through_seq,
                summary,
            } => Some((*through_seq, summary.clone())),
            _ => None,
        })
        .expect("compaction event logged");
    assert_eq!(compaction.0, 3);
    assert!(compaction.1.contains("Summary of 1 earlier turn"));

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second_messages = &requests[1].messages;
    assert!(estimate_messages_tokens(second_messages) <= budget.message_budget());
    assert_eq!(
        second_messages[0],
        Message::System {
            content: "sys".into()
        }
    );
    assert!(matches!(
        &second_messages[1],
        Message::User { content } if content == &format!("{SUMMARY_PREFIX}{}", compaction.1)
    ));
    assert_eq!(
        second_messages.last(),
        Some(&Message::User {
            content: "second question".into()
        })
    );
    assert!(!second_messages
        .iter()
        .any(|m| matches!(m, Message::Assistant { content, .. } if content == &long_answer)));
}

/// Verify ContextCompacted round-trips through the JSONL log and old SessionStarted lines still parse.
/// 验证 ContextCompacted 能经 JSONL 日志往返，旧的 SessionStarted 行仍能解析。
#[test]
fn compaction_event_round_trips_and_old_logs_parse() {
    let path = tmp_log_path();
    let mut log = EventLog::create(&path).unwrap();
    log.append(&Event::ContextCompacted {
        through_seq: 3,
        summary: "old summary".into(),
    })
    .unwrap();
    let records = read_records(&path).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].event.kind(), "context_compacted");
    assert!(matches!(
        &records[0].event,
        Event::ContextCompacted { through_seq: 3, summary } if summary == "old summary"
    ));

    let old_path = tmp_log_path();
    std::fs::write(
        &old_path,
        "{\"seq\":0,\"type\":\"session_started\",\"model\":\"m\"}\n",
    )
    .unwrap();
    let old_records = read_records(&old_path).unwrap();
    assert!(matches!(
        &old_records[0].event,
        Event::SessionStarted { model, system_prompt } if model == "m" && system_prompt.is_empty()
    ));
}

fn text_response(text: &str) -> ChatResponse {
    ChatResponse {
        content: text.to_string(),
        tool_calls: Vec::new(),
        usage: Usage::default(),
        finish_reason: FinishReason::Stop,
    }
}
