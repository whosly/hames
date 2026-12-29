# 第一站：一只 agent 怎么转起来

## 要回答的问题

模型怎么决定调用工具、工具结果怎么回到模型、循环什么时候停。

调度逻辑的地基：
* tool_call 和 tool 结果消息的配对规则
* finish_reason 为 length 时该重试还是停
* 为什么循环必须设步数上限
* 取消请求怎么在两次模型调用之间生效。

## 产出文件

- `Cargo.toml`、`src/lib.rs`：crate 名 `hames`，依赖 tokio、reqwest、serde、async-trait、anyhow。
- `src/event.rs`：六种事件和 `TurnEnd`，`TurnEnd` 分别是 Completed、MaxSteps、Truncated、Error。
- `src/session.rs`：追加写 JSONL，每条记录带单调递增的 seq，`read_records` 可以读回。
- `src/provider.rs`：`Provider` trait、脚本化假 provider `FauxProvider`、非流式 OpenAI 兼容客户端 `OpenAiCompatProvider`。
- `src/tools.rs`：`Tool` trait、工具注册表、`BashTool`，超时 60 秒，stdout 和 stderr 合并返回。
- `src/agent.rs`：turn 状态机，用户消息进、工具循环、三种终止条件、每条 tool_call 都保证有对应的结果事件。
- `src/main.rs`：CLI，支持 `--faux`、`--log`、`--max-steps`，真实模型走 `HAMES_API_KEY`、`HAMES_BASE_URL`、`HAMES_MODEL`。
- `tests/stage1.rs`：5 个离线测试，分别覆盖事件编号、两轮工具调用闭环与消息配对、未知工具的错误回传、步数上限、截断响应不执行工具。


## 模块

| 模块 | 职责 |
|------|------|
| `src/event.rs` | 事件枚举与 `TurnEnd` |
| `src/session.rs` | 追加写 JSONL、事件记录与读取 |
| `src/provider.rs` | `Provider` trait、`FauxProvider`、`OpenAiCompatProvider` |
| `src/tools.rs` | `Tool` trait、注册表、`BashTool` |
| `src/agent.rs` | turn 状态机、工具调用与结果配对 |
| `src/main.rs` | CLI 参数与环境变量 |



## 运行

```bash
# 离线演示：假 provider 脚本会先调一次 bash，再给出最终回答
cargo run -- "hello" --faux

# 接真实模型（OpenAI 兼容接口）
export HAMES_API_KEY=...
export HAMES_BASE_URL=https://api.openai.com/v1   # 可选
export HAMES_MODEL=gpt-4o-mini                     # 可选
cargo run -- "列出当前目录的文件"

# 测试
cargo test
```

每次运行的会话日志写在 `.hames/sessions/session-<epoch_ms>.jsonl`，目录是在项目级别下。可以用 `--log` 指定路径。日志是唯一真相源，事件追加写入，seq 单调递增。

离线演示的事件流：

```
$ cargo run -- "hello" --faux
done: the faux tool ran
[turn ended: Completed]

# 每条带 seq
session_started -> user_message -> model_responded（带 bash 调用）(tool_calls) -> tool_invoked
-> tool_returned -> model_responded(stop) -> turn_ended
```

## 四个问题与答案

1. tool_call 和 tool 结果消息的配对规则是什么？

每个 call_id 必须有一条 tool 消息紧跟其后，失败也必须有，见 `agent.rs` 的循环；否则下一次请求会被 provider 拒绝。测试 `unknown_tool_is_returned_to_model_as_error_result` 覆盖。

2. `finish_reason` 为 `length` 时该重试还是停？

停。finish_reason 为 length 时直接结束 turn，不执行可能被截断的工具调用。
截断的响应里 tool_call 可能不完整，代码在 `run_turn` 里对 `FinishReason::Length` 直接结束 turn，不执行工具。测试 `truncated_response_ends_turn_without_running_tools` 覆盖。

3. 为什么循环必须设步数上限？

模型可以连续调用工具，没有上限就会无限消耗 token，步数上限防止无限循环；`max_steps` 到点以 `TurnEnd::MaxSteps` 结束。测试 `max_steps_terminates_runaway_loop` 覆盖。

4. 取消请求怎么在两次模型调用之间生效？

第一站未实现。现在只能进程级取消，日志停在中断处；等第四站做恢复时，从日志重建状态再继续。


## 设计笔记

- 日志只记最终完整响应，流式增量以后只进 UI，不进日志。
- 事件日志是追加写的 JSONL，每条带 seq 和事件类型，便于后面做成纯函数式重放。
- provider 抽象只有 `complete` 一个方法，先跑通非流式；流式是后面的增强。
- BashTool 的失败用 `Err` 返回，由 agent 统一转换成 `ok: false` 的 `ToolReturned`，保证配对不破。
- 消息列表目前存在内存里，第二站会改成 `assemble(events, budget)` 纯函数，从事件日志推导。

## 遗留

- 取消机制未实现，留给第四站。
- 真实 OpenAI 兼容接口还没有实际联调过，只写了请求与响应映射。
