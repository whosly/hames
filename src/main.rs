use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};

use hames::agent::{Agent, AgentConfig};
use hames::event::Event;
use hames::provider::{
    ChatResponse, FauxProvider, FinishReason, OpenAiCompatProvider, Provider, ToolCall, Usage,
};
use hames::session::{default_log_path, EventLog};
use hames::tools::ToolRegistry;

/// System prompt for the CLI agent.
/// CLI agent 使用的系统提示词。
const SYSTEM_PROMPT: &str = "You are a coding agent working in the current directory. \
Use the bash or read_file tools to inspect files and run commands. Answer with text when the task is done.";

/// Parsed command-line arguments.
/// 解析后的命令行参数。
struct Args {
    /// The user prompt for this run.
    /// 本次运行的用户提示词。
    prompt: String,
    /// Read one prompt per line from stdin and run a turn for each.
    /// 从 stdin 每行读取一条提示词，并为每行运行一轮。
    interactive: bool,
    /// Use the scripted offline provider instead of a real one.
    /// 使用脚本化的离线 provider，而不是真实 provider。
    faux: bool,
    /// Where to write the session log; defaults to `.hames/sessions/...`.
    /// 会话日志的写入位置，默认在 `.hames/sessions/...`。
    log: Option<PathBuf>,
    /// Step budget for the turn.
    /// 本轮的步数预算。
    max_steps: u32,
    /// Model context window in tokens.
    /// 模型上下文窗口的 token 数。
    context_tokens: usize,
    /// Tokens reserved for the model's completion.
    /// 预留给模型补全的输出 token。
    output_reserve: usize,
}

/// Print CLI usage to stderr.
/// 把 CLI 用法打印到 stderr。
fn print_usage() {
    eprintln!(
        "usage: hames [prompt] [--interactive] [--faux] [--log <path>] [--max-steps <n>]
              [--context-tokens <n>] [--output-reserve <n>]

  --interactive, -i  Read one prompt per line from stdin; each line is one turn
  --context-tokens   Model context window size in tokens (default 8192)
  --output-reserve   Tokens reserved for the completion (default 1024)

Environment for real models (OpenAI-compatible):
  HAMES_BASE_URL   default https://api.openai.com/v1
  HAMES_API_KEY    falls back to OPENAI_API_KEY
  HAMES_MODEL      default gpt-4o-mini"
    );
}

/// Parse arguments manually; flags may appear anywhere, the rest joins into the prompt.
/// 手动解析参数；flag 可以出现在任意位置，其余部分拼成提示词。
fn parse_args() -> Result<Args> {
    let mut args = Args {
        prompt: String::new(),
        interactive: false,
        faux: false,
        log: None,
        max_steps: 16,
        context_tokens: 8192,
        output_reserve: 1024,
    };
    let mut words = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--interactive" | "-i" => args.interactive = true,
            "--faux" => args.faux = true,
            "--log" => {
                args.log = Some(PathBuf::from(it.next().context("--log needs a path")?));
            }
            "--max-steps" => {
                let value = it.next().context("--max-steps needs a number")?;
                args.max_steps = value.parse().context("--max-steps must be a number")?;
            }
            "--context-tokens" => {
                let value = it.next().context("--context-tokens needs a number")?;
                args.context_tokens = value.parse().context("--context-tokens must be a number")?;
            }
            "--output-reserve" => {
                let value = it.next().context("--output-reserve needs a number")?;
                args.output_reserve = value.parse().context("--output-reserve must be a number")?;
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            _ if arg.starts_with("--") => bail!("unknown flag: {arg}"),
            _ => words.push(arg),
        }
    }
    args.prompt = words.join(" ");
    if args.prompt.trim().is_empty() && !args.interactive {
        print_usage();
        bail!("no prompt given");
    }
    Ok(args)
}

/// Number of turns the offline faux provider can serve in one session.
/// 离线 faux provider 在一次会话中可以提供的轮数。
const FAUX_TURNS: usize = 16;

/// Offline demo script: each turn runs one tool call, then gives a final answer.
/// 离线演示脚本：每一轮先执行一次工具调用，再给出最终回答。
fn faux_script() -> Vec<ChatResponse> {
    let mut script = Vec::new();
    for turn in 1..=FAUX_TURNS {
        script.push(ChatResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: format!("faux-{turn}"),
                name: "bash".to_string(),
                args: serde_json::json!({ "command": "echo hello from faux tool" }),
            }],
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
            },
            finish_reason: FinishReason::ToolCalls,
        });
        script.push(ChatResponse {
            content: "done: the faux tool ran".to_string(),
            tool_calls: Vec::new(),
            usage: Usage {
                prompt_tokens: 20,
                completion_tokens: 8,
            },
            finish_reason: FinishReason::Stop,
        });
    }
    script
}

/// Entry point: pick a provider, open a session log, run turns and print the result.
/// 入口：选择 provider，打开会话日志，运行一轮或多轮并打印结果。
#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;

    // Choose the provider and remember its model name for the session header.
    // 选择 provider，并记下模型名称用于会话头部记录。
    let (provider, model_name): (Arc<dyn Provider>, String) = if args.faux {
        (
            Arc::new(FauxProvider::new(faux_script())),
            "faux".to_string(),
        )
    } else {
        let provider = OpenAiCompatProvider::from_env()?;
        let model = provider.model().to_string();
        (Arc::new(provider), model)
    };

    let log_path = args.log.unwrap_or_else(default_log_path);
    let mut log = EventLog::create(&log_path)?;
    log.append(&Event::SessionStarted {
        model: model_name,
        system_prompt: SYSTEM_PROMPT.to_string(),
    })?;

    let config = AgentConfig {
        max_steps: args.max_steps,
        context_tokens: args.context_tokens,
        output_reserve: args.output_reserve,
    };
    let mut agent = Agent::new(provider, ToolRegistry::with_builtins(), log, config);

    let mut turn_number = 0usize;
    if !args.prompt.trim().is_empty() {
        turn_number += 1;
        let outcome = agent.run_turn(&args.prompt).await?;
        println!("{}", outcome.final_text);
        eprintln!("[turn {turn_number} ended: {:?}]", outcome.end);
    }

    // Interactive loop: each line is one independent run_turn on the same agent and log.
    // 多轮循环：每一行都在同一个 agent 和同一份日志上运行一次独立的 run_turn。
    if args.interactive {
        let stdin = io::stdin();
        let mut line = String::new();
        loop {
            eprint!("hames> ");
            io::stderr().flush()?;
            line.clear();
            if stdin.read_line(&mut line)? == 0 {
                eprintln!();
                break;
            }
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            if matches!(text, "exit" | "quit") {
                break;
            }
            turn_number += 1;
            match agent.run_turn(text).await {
                Ok(outcome) => {
                    println!("{}", outcome.final_text);
                    eprintln!("[turn {turn_number} ended: {:?}]", outcome.end);
                }
                Err(err) => {
                    eprintln!("[turn {turn_number} error: {err:#}]");
                }
            }
        }
    }

    eprintln!("[log: {}]", agent.log_path().display());
    Ok(())
}
