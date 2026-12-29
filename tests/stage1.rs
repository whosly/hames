use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use hames::agent::{Agent, AgentConfig, TurnEnd};
use hames::event::Event;
use hames::provider::{ChatResponse, FauxProvider, FinishReason, Message, ToolCall, Usage};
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
