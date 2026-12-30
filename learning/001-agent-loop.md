# 第一站：一只 agent 怎么转起来

## 要回答的问题

模型怎么决定调用工具、工具结果怎么回到模型、循环什么时候停。

调度逻辑的地基：
* tool_call 和 tool 结果消息的配对规则
* finish_reason 为 length 时该重试还是停
* 为什么循环必须设步数上限
* 取消请求怎么在两次模型调用之间生效。

## 目标

目标是让一只 agent 真正转起来：用户给一条消息，模型可以连续调用工具，工具结果回到模型，最后在明确的条件下结束。

整个实现围绕一条主链路：

main.rs 选择 provider → Agent::run_turn 驱动循环 → Provider::complete 请求模型 → ToolRegistry 执行工具 → 每一步写入 EventLog

## 产出文件

- `Cargo.toml`、`src/lib.rs`：crate 名 `hames`，依赖 tokio、reqwest、serde、async-trait、anyhow。

- `src/event.rs`：定义会话中的六种事件，SessionStarted、UserMessage、ModelResponded、ToolInvoked、ToolReturned、TurnEnded，以及结束原因 TurnEnd(Completed、MaxSteps、Truncated、Error)。事件是唯一真相源，后续的展示、重放、上下文组装都从它派生。

- `src/session.rs`：EventLog 以 JSONL 追加写事件，每条记录带单调递增的 seq，每次追加后立即 flush，所以运行过程中就能读到日志；read_records 可以按行读回并解析为 EventRecord。

- `src/provider.rs`：`Provider` trait 只暴露一个非流式方法 complete(ChatRequest) -> ChatResponse。FauxProvider 按脚本返回预设响应并记录收到的请求，供离线测试断言。`OpenAiCompatProvider` 把内部 Message 转换成 OpenAI 的 messages，把 ToolSpec 转成 tools，解析响应的 content、tool_calls、usage 和 finish_reason；它从 HAMES_API_KEY 或 OPENAI_API_KEY、HAMES_BASE_URL、HAMES_MODEL 读取配置。

- `src/tools.rs`：`Tool` trait 包含 spec 和 execute，ToolRegistry 按名称查找并分发，未知工具返回错误；内置 `BashTool` 用 bash -c 执行命令，超时 60 秒，合并 stdout 和 stderr，非零退出码作为 Err 返回。新增 `ReadFileTool`，参数 `path`，读取 UTF-8 文本文件，文件不存在或不是 UTF-8 时返回 Err。

- `src/agent.rs`：run_turn 是核心状态机。它先记录 UserMessage，在内存里构造 [System, User] 消息列表，然后进入循环：
  1. 步数达到 max_steps 就记录 TurnEnded { MaxSteps } 并结束。
  2. 构造 ChatRequest 调用 provider。provider 出错时记录 TurnEnded { Error } 并把错误返回给调用方。
  3. 记录 ModelResponded，把 assistant 消息加入消息列表。
  4. 如果 finish_reason 是 Length，直接以 Truncated 结束，不执行任何工具，因为截断响应里的工具调用可能不完整。
  5. 如果没有 tool_calls，以 Completed 结束。
  6. 对每个工具调用记录 ToolInvoked，执行工具，成功或失败都转成 ToolReturned { ok, content }，并把一条带相同 call_id 的 Message::Tool 加入消息列表。这样下一次模型请求中每个 tool_call 都有配对的结果消息。

- `src/main.rs`：命令行入口，CLI，支持 `--interactive`（`-i`）、`--faux`、`--log`、`--max-steps <n>`。默认日志写入 .hames/sessions/session-<epoch_ms>.jsonl。启动时写入 SessionStarted，打印每轮最终文本、结束原因和日志路径。`--interactive` 从 stdin 每行读取一条提示词，在同一个 agent 和同一份日志上循环调用 `run_turn`，输入 `exit` 或 `quit` 结束；faux 脚本提供 16 轮演示响应。真实模型走 `HAMES_API_KEY`、`HAMES_BASE_URL`、`HAMES_MODEL`。

- `tests/stage1.rs`：9 个离线测试，分别覆盖事件编号、两轮工具调用闭环与消息配对、未知工具的错误回传、步数上限、截断响应不执行工具、`read_file` 读取文件、从日志累加 usage、provider 错误写入 `TurnEnded { Error }` 并返回 Err、同一日志记录连续多轮。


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

# 多轮交互：每行一条消息，每次调用 run_turn 都追加到同一份日志
printf 'first\nsecond\n' | cargo run -- --interactive --faux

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


## 第二轮补充问题

1. `finish_reason` 为 `length` 时除了停下还能怎么做，各自代价是什么？

- 停下并标记 `Truncated`：当前实现，安全且不追加成本，但这一轮拿不到完整结果。
- 带更小的 max tokens 重试：多花一次完整 prompt 的 token 和一轮延迟，强制模型输出更短但完整的回答，代价是信息量减少，且仍可能再次 length。
- 带更大的 max tokens 重试：只在自己设置的上限低于模型硬上限时有效；如果已经撞到模型输出硬上限，仍会 length，还多花一次调用。
- 追加提示让模型接着被截断的内容继续：保留已生成部分，但要多花 token 做拼接和去重，截断在工具调用中间时同样不能执行残缺调用。
- 直接执行截断响应里的工具调用：不可取，参数 JSON 可能不完整或语义失真，所以当前实现不执行。

2. 用户连续发两条消息时，第二次请求应该带什么？

应该带完整历史：System、第一条 UserMessage、第一轮所有 Assistant（含 tool_calls）和配对的 Tool 结果、第一条 TurnEnded，再接第二条 UserMessage。当前 `run_turn` 每轮只构造 `[System, 当前 user_text]`，所以第二次请求只带第二条消息，第一轮上下文会丢失。截断或失败的轮次也要按事件日志里的真实记录决定是否带入。

3. 第二站为什么把消息组装改成从事件日志推导的纯函数 `assemble(events, budget)`？

- 事件日志是唯一真相源；内存里的 messages 和日志会随着多轮、错误、截断分叉，从日志推导能保证重放结果一致。
- 多轮历史本来就在日志里，`assemble` 可以直接把 UserMessage、ModelResponded、ToolInvoked/ToolReturned 映射成带配对的 Message 序列，不会像当前实现那样每轮重新开始。
- 预算控制放在纯函数里，输入相同的事件和 budget 就得到相同的消息数组，方便单测覆盖裁剪和压缩规则；压缩本身也作为事件记录，重放能还原压缩前后上下文。
- 进程崩溃或恢复后可以从日志重建请求，不需要额外的内存状态。

## 设计笔记

- 日志只记最终完整响应，流式增量以后只进 UI，不进日志。
- 事件日志是追加写的 JSONL，每条带 seq 和事件类型，便于后面做成纯函数式重放。
- provider 抽象只有 `complete` 一个方法，先跑通非流式；流式是后面的增强。
- BashTool 的失败用 `Err` 返回，由 agent 统一转换成 `ok: false` 的 `ToolReturned`，保证配对不破。
- 消息列表目前存在内存里，第二站会改成 `assemble(events, budget)` 纯函数，从事件日志推导。
- main.rs 的多轮循环只复用同一个 Agent 和同一份 EventLog，每次 `run_turn` 都会追加 `UserMessage`、模型响应和 `TurnEnded`；上下文丢失问题留给第二站的 `assemble` 解决。

## 遗留

- 取消机制未实现，留给第四站。
- 真实 OpenAI 兼容接口还没有实际联调过，只写了请求与响应映射。
