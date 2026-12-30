use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Result};
use async_trait::async_trait;
use hames::agent::{Agent, AgentConfig, TurnEnd};
use hames::event::Event;
use hames::provider::{
    ChatRequest, ChatResponse, FauxProvider, FinishReason, Message, Provider, ToolCall, Usage,
};
use hames::session::{read_records, EventLog};
use hames::tools::ToolRegistry;

fn tmp_log_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("hames-test-{}-{}.jsonl", std::process::id(), n))
}

fn bash_call(id: &str, command: &str) -> ToolCall {
    ToolCall {
        id: id.to_string(),
        name: "bash".to_string(),
        args: serde_json::json!({ "command": command }),
    }
}

fn tool_response(calls: Vec<ToolCall>) -> ChatResponse {
    ChatResponse {
        content: String::new(),
        tool_calls: calls,
        usage: Usage::default(),
        finish_reason: FinishReason::ToolCalls,
    }
}

fn text_response(text: &str) -> ChatResponse {
    ChatResponse {
        content: text.to_string(),
        tool_calls: Vec::new(),
        usage: Usage::default(),
        finish_reason: FinishReason::Stop,
    }
}

fn new_agent(provider: Arc<FauxProvider>, log_path: &PathBuf, max_steps: u32) -> Agent {
    let log = EventLog::create(log_path).expect("create log");
    Agent::new(
        provider,
        ToolRegistry::with_builtins(),
        log,
        AgentConfig {
            system_prompt: "You are a test agent.".to_string(),
            max_steps,
        },
    )
}

/// Verify that appended events are written as JSONL with monotonic seq numbers and read back intact.
/// 验证追加的事件按 JSONL 写入，seq 单调递增，并能完整读回。
#[test]
fn events_are_appended_as_numbered_jsonl() {
    let path = tmp_log_path();
    let mut log = EventLog::create(&path).unwrap();
    log.append(&Event::UserMessage { text: "hi".into() })
        .unwrap();
    log.append(&Event::TurnEnded {
        reason: TurnEnd::Completed,
    })
    .unwrap();

    let records = read_records(&path).unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].seq, 0);
    assert_eq!(records[1].seq, 1);
    assert!(matches!(records[0].event, Event::UserMessage { ref text } if text == "hi"));
}

/// Verify a two-step faux turn runs a tool, pairs the tool result by call_id, and finishes cleanly.
/// 验证两段式 faux 轮次会执行工具、按 call_id 配对结果并正常结束。
#[tokio::test]
async fn faux_two_step_loop_runs_tool_and_finishes() {
    let provider = Arc::new(FauxProvider::new(vec![
        tool_response(vec![bash_call("c1", "echo hi")]),
        text_response("done"),
    ]));
    let path = tmp_log_path();
    let mut agent = new_agent(provider.clone(), &path, 8);

    let outcome = agent.run_turn("say hi").await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);
    assert_eq!(outcome.final_text, "done");

    let records = read_records(&path).unwrap();
    let kinds: Vec<&str> = records.iter().map(|r| r.event.kind()).collect();
    assert_eq!(
        kinds,
        vec![
            "user_message",
            "model_responded",
            "tool_invoked",
            "tool_returned",
            "model_responded",
            "turn_ended",
        ]
    );

    // In the second request, the assistant tool_call must be followed by a tool message with the same call_id.
    // 第二个请求里，assistant 的 tool_call 后面必须跟着同一个 call_id 的 tool 消息。
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let msgs = &requests[1].messages;
    let tool_pos = msgs
        .iter()
        .position(|m| matches!(m, Message::Tool { call_id, .. } if call_id == "c1"))
        .expect("tool result message present");
    assert!(matches!(
        &msgs[tool_pos - 1],
        Message::Assistant { tool_calls, .. } if tool_calls[0].id == "c1"
    ));
    assert!(matches!(&msgs[tool_pos], Message::Tool { content, .. } if content.contains("hi")));
}

/// Verify an unknown tool call becomes a failed ToolReturned event that the model can recover from.
/// 验证未知工具调用会变成失败的 ToolReturned 事件，模型可以据此恢复。
#[tokio::test]
async fn unknown_tool_is_returned_to_model_as_error_result() {
    let provider = Arc::new(FauxProvider::new(vec![
        tool_response(vec![ToolCall {
            id: "c1".into(),
            name: "nope".into(),
            args: serde_json::json!({}),
        }]),
        text_response("recovered"),
    ]));
    let path = tmp_log_path();
    let mut agent = new_agent(provider.clone(), &path, 8);

    let outcome = agent.run_turn("do the thing").await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Completed);

    let records = read_records(&path).unwrap();
    let returned = records.iter().find_map(|r| match &r.event {
        Event::ToolReturned { ok, content, .. } => Some((*ok, content.clone())),
        _ => None,
    });
    let (ok, content) = returned.expect("tool result logged");
    assert!(!ok);
    assert!(content.contains("unknown tool"), "got: {content}");
}

/// Verify the step budget stops a runaway loop with TurnEnd::MaxSteps before another model call.
/// 验证步数预算会在下一次模型调用前以 TurnEnd::MaxSteps 终止失控循环。
#[tokio::test]
async fn max_steps_terminates_runaway_loop() {
    let provider = Arc::new(FauxProvider::new(vec![
        tool_response(vec![bash_call("c1", "echo 1")]),
        tool_response(vec![bash_call("c2", "echo 2")]),
        tool_response(vec![bash_call("c3", "echo 3")]),
    ]));
    let path = tmp_log_path();
    let mut agent = new_agent(provider.clone(), &path, 2);

    let outcome = agent.run_turn("loop forever").await.unwrap();
    assert_eq!(outcome.end, TurnEnd::MaxSteps);
    assert_eq!(provider.requests().len(), 2);
}

/// Verify a finish_reason of Length ends the turn as Truncated without executing truncated tool calls.
/// 验证 finish_reason 为 Length 时以 Truncated 结束，并且不执行被截断的工具调用。
#[tokio::test]
async fn truncated_response_ends_turn_without_running_tools() {
    let provider = Arc::new(FauxProvider::new(vec![ChatResponse {
        content: "half a thought".into(),
        tool_calls: vec![bash_call("c1", "echo never")],
        usage: Usage::default(),
        finish_reason: FinishReason::Length,
    }]));
    let path = tmp_log_path();
    let mut agent = new_agent(provider.clone(), &path, 8);

    let outcome = agent.run_turn("be long").await.unwrap();
    assert_eq!(outcome.end, TurnEnd::Truncated);
    assert_eq!(provider.requests().len(), 1);

    let records = read_records(&path).unwrap();
    assert!(records
        .iter()
        .all(|r| !matches!(r.event, Event::ToolInvoked { .. })));
}

/// Verify the read_file tool is registered, returns file contents, and errors when the file is missing.
/// 验证 read_file 工具已注册，能返回文件内容，并在文件缺失时返回错误。
#[tokio::test]
async fn read_file_tool_reads_file_contents() {
    let path = tmp_log_path().with_extension("txt");
    std::fs::write(&path, "hello from file\n").unwrap();

    let registry = ToolRegistry::with_builtins();
    assert!(registry.specs().iter().any(|spec| spec.name == "read_file"));

    let output = registry
        .execute(
            "read_file",
            serde_json::json!({ "path": path.to_str().unwrap() }),
        )
        .await
        .unwrap();
    assert_eq!(output, "hello from file\n");

    std::fs::remove_file(&path).unwrap();
    let missing = tmp_log_path().with_extension("missing");
    let result = registry
        .execute(
            "read_file",
            serde_json::json!({ "path": missing.to_str().unwrap() }),
        )
        .await;
    assert!(result.is_err());
}

/// Verify token usage totals can be derived by summing ModelResponded events from the log.
/// 验证可以从日志累加 ModelResponded 事件，派生 token 用量总计。
#[tokio::test]
async fn usage_totals_can_be_derived_from_log() {
    let provider = Arc::new(FauxProvider::new(vec![
        ChatResponse {
            content: String::new(),
            tool_calls: vec![bash_call("c1", "echo hi")],
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
            },
            finish_reason: FinishReason::ToolCalls,
        },
        ChatResponse {
            content: "done".into(),
            tool_calls: Vec::new(),
            usage: Usage {
                prompt_tokens: 20,
                completion_tokens: 8,
            },
            finish_reason: FinishReason::Stop,
        },
    ]));
    let path = tmp_log_path();
    let mut agent = new_agent(provider, &path, 8);
    agent.run_turn("say hi").await.unwrap();

    let records = read_records(&path).unwrap();
    let mut responses = 0;
    let mut prompt_tokens = 0u32;
    let mut completion_tokens = 0u32;
    for record in records {
        if let Event::ModelResponded { usage, .. } = record.event {
            responses += 1;
            prompt_tokens += usage.prompt_tokens;
            completion_tokens += usage.completion_tokens;
        }
    }

    assert_eq!(responses, 2);
    assert_eq!(prompt_tokens, 30);
    assert_eq!(completion_tokens, 13);
}

struct ErrorProvider;

#[async_trait]
impl Provider for ErrorProvider {
    async fn complete(&self, _request: ChatRequest) -> Result<ChatResponse> {
        bail!("provider exploded")
    }
}

/// Verify a provider failure makes run_turn return Err and logs TurnEnded with reason Error.
/// 验证 provider 失败时 run_turn 返回 Err，并记录 reason 为 Error 的 TurnEnded 事件。
#[tokio::test]
async fn provider_error_is_logged_and_returned() {
    let path = tmp_log_path();
    let log = EventLog::create(&path).unwrap();
    let mut agent = Agent::new(
        Arc::new(ErrorProvider),
        ToolRegistry::with_builtins(),
        log,
        AgentConfig {
            system_prompt: "You are a test agent.".to_string(),
            max_steps: 8,
        },
    );

    let err = agent.run_turn("will fail").await.unwrap_err();
    assert!(err.to_string().contains("provider exploded"));

    let records = read_records(&path).unwrap();
    assert_eq!(records.last().unwrap().event.kind(), "turn_ended");
    assert!(matches!(
        records.last().unwrap().event,
        Event::TurnEnded {
            reason: TurnEnd::Error
        }
    ));
}

/// Verify consecutive run_turn calls append every turn's events to the same session log in order.
/// 验证连续调用 run_turn 时，每一轮事件都按顺序追加到同一份会话日志。
#[tokio::test]
async fn consecutive_turns_are_all_recorded_in_one_log() {
    let provider = Arc::new(FauxProvider::new(vec![
        text_response("first answer"),
        text_response("second answer"),
    ]));
    let path = tmp_log_path();
    let mut agent = new_agent(provider.clone(), &path, 8);

    let first = agent.run_turn("first question").await.unwrap();
    assert_eq!(first.final_text, "first answer");
    let second = agent.run_turn("second question").await.unwrap();
    assert_eq!(second.final_text, "second answer");

    let kinds: Vec<&str> = read_records(&path)
        .unwrap()
        .iter()
        .map(|record| record.event.kind())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "user_message",
            "model_responded",
            "turn_ended",
            "user_message",
            "model_responded",
            "turn_ended",
        ]
    );
    assert_eq!(provider.requests().len(), 2);
}
