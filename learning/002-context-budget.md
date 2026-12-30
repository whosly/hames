# 第二站：上下文怎么不爆

## 要回答的问题

多轮之后，下一次请求的 messages 数组是怎么算出来的。

* token 预算怎么切：输出预留、工具定义、历史各占多少
* 超预算时先丢什么，怎么不拆散 tool_call 和它的结果
* 压缩本身为什么记成事件，重放时怎么还原压缩前后的上下文
* token 数没有 tokenizer 时怎么估算

## 目标

多轮对话共享一份事件日志，每次请求的消息数组都由纯函数 `assemble(records, budget)` 从日志推导；组装后的消息估算 token 不超过预算；压缩只发生在完整轮次边界，不会把 assistant 的 tool_call 与对应的 tool 结果拆开；压缩动作写成 `ContextCompacted` 事件，日志保留原始事件，所以压缩前后都能重放。

## 产出文件

- `src/context.rs`：第二站核心模块。
  - `Budget { context_tokens, output_reserve, tools_tokens }`，`message_budget()` 把上下文窗口减去输出预留和工具定义占用，剩下的才是 system、摘要和历史消息可用的 token。
  - `estimate_tokens`：ASCII 约 4 字符 1 token，非 ASCII 约 1 字符 1 token；`estimate_message_tokens` 加上每条消息固定开销、tool_call 参数与 call_id/name 的估算；`estimate_messages_tokens` 累加；`estimate_tools_tokens` 计算工具规格的 token 开销。
  - `assemble(records, budget)`：纯函数。扫描事件记录，`SessionStarted` 生成 System，`UserMessage` 生成 User，`ModelResponded` 生成 Assistant（含 tool_calls），`ToolReturned` 生成 Tool；`ToolInvoked`、`TurnEnded`、`ContextCompacted` 本身不产生消息。存在最新 `ContextCompacted` 时跳过 `seq <= through_seq` 的事件，在 System 之后注入摘要 User 消息。
  - 预算裁剪分三层：先丢弃摘要（它代表最旧历史），再从最旧轮次开始整轮丢弃并始终保留最后一轮；仍超预算时逐步截断文本最长的消息内容并加 `[... truncated]` 标记，通常命中的是超长工具结果；最后兜底才丢最旧消息，保证结果不超过预算。
  - `plan_compaction(records, budget)`：未裁剪上下文超预算时，只在最后一条用户消息之前的 `TurnEnded` 边界中寻找切点；从最早的切点开始试，优先保留尽量多的近期轮次；都不够放时退回估算 token 最少的切点。返回 `Compaction { through_seq, summary }`。
  - `summarize_prefix`：确定性摘要，统计被压缩轮数、最近最多 5 条用户消息片段（每条 60 字符）和各工具调用次数。
- `src/event.rs`：`SessionStarted` 增加 `system_prompt`，并用 `#[serde(default)]` 兼容旧日志；新增 `ContextCompacted { through_seq, summary }` 事件和 `context_compacted` 短名称。
- `src/agent.rs`：去掉内存消息列表。`run_turn` 每次调用模型前读取日志，先用 `plan_compaction` 判断是否需要追加 `ContextCompacted` 事件，再 `assemble` 出本次请求的 messages。`AgentConfig` 去掉 `system_prompt`，增加 `context_tokens`（默认 8192）和 `output_reserve`（默认 1024）；`Agent::new` 根据 `tools.specs()` 计算 `tools_tokens` 并组成 `Budget`。
- `src/main.rs`：`SessionStarted` 写入系统提示词；新增 `--context-tokens` 和 `--output-reserve` 命令行参数。
- `tests/stage2.rs`：10 个离线测试，覆盖事件到消息的跨轮映射、裁剪不破配对、超长工具结果截断、压缩事件前缀替换与压缩前重放、切点选择、工具轮次压缩、预算三分项、估算函数、agent 多轮历史和自动压缩、日志兼容。
- `tests/stage1.rs`：只同步 `AgentConfig` 新字段，9 个第一站测试保持通过。

## 模块

| 模块 | 职责 |
|------|------|
| `src/context.rs` | 预算、token 估算、`assemble`、`plan_compaction` 与确定性摘要 |
| `src/event.rs` | 新增系统提示词字段与压缩事件 |
| `src/agent.rs` | 每次模型调用从日志组装上下文并记录压缩事件 |
| `src/main.rs` | 会话头写入系统提示词、预算参数 |

## 实现走读

### 整体数据流

第一站里消息数组存在 `run_turn` 的内存变量中，每轮只从 `[System, 当前用户消息]` 开始。第二站把这段逻辑拆成下面这条链路：

```text
EventLog JSONL
  -> read_records
  -> plan_compaction(records, budget)
       有需要就先 append ContextCompacted
  -> assemble(records, budget) -> Vec<Message>
  -> ChatRequest
```

关键点是每次模型调用前都重新走这条链路。`run_turn` 不再保存 `messages: Vec<Message>`，模型响应和工具结果只负责追加事件。下一轮或下一个工具步骤重新读日志、重新组装，所以多轮历史、工具配对关系和压缩效果都只依赖日志。

### 事件层改动

`src/event.rs` 有两个变化。

第一，`SessionStarted` 增加 `system_prompt` 字段，并加上 `#[serde(default)]`。这样 `assemble(records, budget)` 只靠事件和预算就能拿到系统提示词，不需要额外参数；旧日志里没有这个字段时反序列化成空字符串，不会读失败。

第二，新增压缩事件：

```rust
ContextCompacted { through_seq: u64, summary: String }
```

`through_seq` 表示“seq 小于等于这个值的事件都已经被摘要取代”。旧事件仍然留在追加日志里，`assemble` 读到时跳过这段前缀并注入摘要。这也让重放很自然：看完整日志得到压缩后的上下文，去掉压缩事件或只看 `through_seq` 之前的前缀，就能还原压缩前的上下文。

### 预算怎么切

`src/context.rs` 里定义了：

```rust
pub struct Budget {
    pub context_tokens: usize,
    pub output_reserve: usize,
    pub tools_tokens: usize,
}
```

`message_budget()` 返回：

```text
context_tokens - output_reserve - tools_tokens
```

三个部分分别对应模型上下文窗口、留给模型回答的输出预留、以及工具定义本身占用的 token。工具定义每次请求都会一起发给模型，所以它必须先扣掉；剩下的额度才由 system、摘要和历史消息共享。`Agent::new` 里用 `estimate_tools_tokens(&tools.specs())` 算一次工具开销，因为运行期间工具注册表不变。

例如 `context_tokens = 100`、`output_reserve = 20`、`tools_tokens = 30`，留给消息的只有 50。测试 `budget_splits_window_into_output_tools_and_messages` 固定了这个计算方式。

### token 估算

没有引入 tokenizer，`estimate_tokens` 用启发式：

```text
ASCII 字符数除以 4 向上取整 + 非 ASCII 字符数
```

再给消息加固定开销：每条消息 4 token，每个工具调用 6 token，每个工具规格 8 token。工具调用的 id、name 和参数 JSON 也按同样规则估算。

这个数字不等于真实模型的 token 数，所以实现把它当作统一度量：预算判断、裁剪、压缩切点都用同一个估算函数。以后接真实 tokenizer 时，只需要替换估算函数，预算和压缩逻辑不用改；`context_tokens` 和 `output_reserve` 要留出安全余量吸收误差。

### assemble 纯函数

`assemble` 的输入只有事件记录和预算，没有 IO、没有模型调用、没有全局状态，同样输入必然得到同样消息。内部分三步。

第一步，找最新压缩事件。`latest_compaction` 在所有 `ContextCompacted` 里取 `through_seq` 最大的那个。

第二步，把事件转换成消息并分组。`compose` 做这些映射：

- `SessionStarted` 生成最前面的 `Message::System`
- 压缩摘要生成一条带 `[context summary]` 前缀的 `Message::User`，放在 System 之后
- `UserMessage` 生成 `Message::User`
- `ModelResponded` 生成 `Message::Assistant`，并带上 `tool_calls`
- `ToolReturned` 生成 `Message::Tool`，保留相同的 `call_id`
- `ToolInvoked`、`TurnEnded`、`ContextCompacted` 本身不生成消息

转换时按轮次分组：一条 `UserMessage` 开启一个 turn 块，后面的 Assistant 和 Tool 消息都归到这个块里。分组的意义在于裁剪时可以整轮丢弃，而不是在消息列表中间切一刀。

第三步，`enforce_budget` 强制满足预算，顺序是：

1. 总 token 没超就直接返回。
2. 超了先丢摘要，因为摘要代表最旧的历史。
3. 还超就从最旧 turn 开始整轮丢弃，始终保留最后一个 turn。
4. 只剩 system 和当前 turn 仍超预算时，反复找文本内容最长的消息，按超出量截断它的文本并加 `[... truncated]` 标记，通常被截的是超长工具结果。
5. 极端情况下只剩固定消息开销也放不下，才从最旧消息开始丢弃。

这个过程不会删除 assistant 消息里的某一条 tool_call，也不会删除单个 Tool 消息，所以工具调用和结果的配对关系不会被打断。

### plan_compaction 怎么选压缩点

`assemble` 的裁剪会直接丢历史，但学习目标是既控制预算又保留旧信息，所以有 `plan_compaction`。

它先按当前已有压缩事件组装一次，如果未裁剪上下文已经超过 `message_budget`，就寻找压缩切点：

- 当前轮从最后一条 `UserMessage` 开始。
- 候选切点只取 `seq` 小于当前用户消息的 `TurnEnded` 事件，且要晚于已生效的 `through_seq`。
- 候选按时间从早到晚逐个尝试，每个候选都生成一份确定性摘要，模拟组装后看是否放得下。
- 第一个放得下的切点被选中，这样能保留尽量多的近期轮次。
- 如果所有候选都放不下，就选估算 token 最少的候选，前提是它确实比不压缩更省；否则返回 `None`。

只在 `TurnEnded` 边界切分是关键设计：一轮里的 assistant tool_call 和对应的 tool 结果是绑定的，切在轮次结束才保证整个轮次要么保留、要么一起进摘要，不会出现孤立的 tool_call 或孤立的 Tool 消息。

摘要由 `summarize_prefix` 确定性生成，内容包括被压缩轮数、最近最多 5 条用户消息片段、每条最多 60 字符、以及按工具名排序的调用次数。它不额外调用模型，方便测试和重放。

### Agent 怎么接上

`Agent::run_turn` 的循环每个模型步骤做三件事：

```rust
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
```

之后构造 `ChatRequest { messages, tools: self.tools.specs() }`。拿到响应后只追加 `ModelResponded`，执行工具后只追加 `ToolInvoked` 和 `ToolReturned`，不再往内存消息列表里 push。下一次循环重新读日志并 `assemble`，工具调用和结果自然出现在正确位置。

这样多轮对话的历史就自动带上了。第一站的第二个请求只有 `[System, 第二条用户消息]`；第二站第二个请求会包含 System、第一轮用户消息、第一轮 assistant 回复、第二条用户消息。测试 `agent_assembles_multi_turn_history_into_next_request` 验证了这一点。

预算紧张时，`plan_compaction` 触发并写入 `ContextCompacted`，下一次 `assemble` 读到的就是摘要加近期事件。测试 `agent_compacts_history_when_budget_is_tight` 验证压缩事件被写入日志、摘要进入下一次请求、旧的长回答不再出现在请求里。

### 测试在说明什么

`tests/stage2.rs` 的 10 个测试分别固定了一个机制：

- `assemble_derives_paired_messages_across_turns`：事件映射成消息、跨轮顺序、纯函数确定性。
- `assemble_drops_oldest_turns_without_breaking_tool_pairs`：预算不够时丢最旧整轮，配对不破。
- `assemble_truncates_oversized_tool_result_to_fit_budget`：超长工具结果被截断，结果 token 不超预算。
- `compaction_event_replaces_prefix_with_summary_and_replay_keeps_before`：压缩事件用摘要替换前缀，压缩前前缀仍可重放。
- `plan_compaction_cuts_at_completed_turn_boundary`：切点落在已结束轮次，优先保留近期历史。
- `compaction_never_splits_tool_call_from_result`：含工具的轮次压缩后不留下孤立消息。
- `budget_splits_window_into_output_tools_and_messages`：预算三分公式和 token 估算规则。
- `agent_assembles_multi_turn_history_into_next_request`：agent 多轮请求包含历史。
- `agent_compacts_history_when_budget_is_tight`：agent 自动写压缩事件并发送摘要。
- `compaction_event_round_trips_and_old_logs_parse`：事件 JSONL 往返和旧日志兼容。

## 运行

```bash
# 离线运行
cargo run -- "hello" --faux

# 显式指定上下文窗口与输出预留
cargo run -- "hello" --faux --context-tokens 4096 --output-reserve 512

# 测试
cargo test
```

## 问题与答案

1. 多轮之后，下一次请求的 messages 是怎么算出来的？

每次模型调用前 `run_turn` 从会话日志读回全部记录，调用 `assemble(records, budget)` 推导消息数组。第一站的 `run_turn` 只组装 `[System, 当前 user_text]`，第二站把用户消息、assistant 回复、工具调用与工具结果都按时间顺序还原，因此第二轮请求会包含第一轮完整历史。测试 `assemble_derives_paired_messages_across_turns` 和 `agent_assembles_multi_turn_history_into_next_request` 覆盖。

2. token 预算怎么切？

`Budget` 有三个字段：`context_tokens` 是模型上下文窗口，`output_reserve` 留给模型补全输出，`tools_tokens` 是工具定义占用的估算值。`message_budget()` 返回 `context_tokens - output_reserve - tools_tokens`，才是 system、摘要与历史消息共享的额度。`tools_tokens` 在 `Agent::new` 里用 `estimate_tools_tokens(&tools.specs())` 算出来。测试 `budget_splits_window_into_output_tools_and_messages` 覆盖。

3. 超预算时先丢什么，怎么不拆散 tool_call 与结果？

`plan_compaction` 先判断未裁剪上下文是否超预算。如果超了，只在最后一条 `UserMessage` 之前的 `TurnEnded` 边界选切点，因为一轮里 assistant 的 tool_call 和随后的 `ToolReturned` 属于同一个轮次块；压缩切点落在轮次结束时，整个轮次一起变成摘要，不会留下没有结果的 tool_call 或没有调用的 tool 结果。`assemble` 的兜底裁剪同样按整轮丢弃，最后只截断消息文本内容，不删除单条工具消息。测试 `plan_compaction_cuts_at_completed_turn_boundary`、`compaction_never_splits_tool_call_from_result`、`assemble_drops_oldest_turns_without_breaking_tool_pairs` 覆盖。

4. 压缩为什么记成事件，重放怎么还原压缩前后？

`ContextCompacted { through_seq, summary }` 追加在日志里，旧事件仍保留。`assemble` 读到它后跳过 `seq <= through_seq` 的旧事件并注入摘要消息，因此同一份完整日志重放得到压缩后的上下文；去掉这个事件、只看 `through_seq` 之前的前缀记录，又能重放出压缩前的原始上下文。压缩不依赖内存状态，进程重启后依然一致。测试 `compaction_event_replaces_prefix_with_summary_and_replay_keeps_before` 覆盖。

5. 没有 tokenizer 时 token 怎么估算，误差怎么办？

`estimate_tokens` 用 ASCII 4 字符约 1 token、非 ASCII 1 字符约 1 token 的启发式，加上消息、tool_call、工具定义的固定开销。这个估算不等于某个模型 tokenizer 的真实值，所以 `context_tokens` 和 `output_reserve` 应留安全余量；后续接真实模型时可以只替换 `estimate_tokens` 等估算函数，其余预算、压缩和裁剪逻辑不变。测试 `budget_splits_window_into_output_tools_and_messages` 固定了估算规则。

6. 为什么摘要是确定性拼接，而不是再调一次模型？

确定性摘要不额外消耗模型调用、不引入新的失败路径，也方便单测；它保留轮数、用户请求片段和工具调用统计，足够验证压缩事件、切点选择和重放机制。真实产品里通常让模型生成语义摘要，那一步属于 agent 的非纯逻辑：生成结果写进 `ContextCompacted.summary` 后，`assemble` 仍然只读事件，纯函数性质不变。

## 设计取舍和遗留

这次刻意做了三个取舍。token 估算用启发式而不是真实 tokenizer，保证纯函数和零依赖，代价是有误差，需要预算余量。压缩摘要用确定性拼接而不是模型生成，保证不增加模型调用和失败路径，代价是信息量有限；以后可以让模型生成摘要，只要把结果写进 `ContextCompacted.summary`，`assemble` 仍然保持纯函数。压缩边界约定必须落在轮次末尾，由 `plan_compaction` 保证；手工构造一个切在轮次中部的压缩事件可能拆散配对。

- 每条 `ModelResponded` 都映射成 `Message::Assistant`，即使 content 为空且只有 tool_calls；每个 `ToolReturned` 映射成同 call_id 的 `Message::Tool`，保持第一站的配对规则。
- 摘要作为带 `[context summary]` 前缀的 User 消息注入 System 之后，兼容 OpenAI 风格消息角色，同时让模型和测试都能识别这是压缩摘要。
- `enforce_budget` 的裁剪顺序是先摘要、再最旧整轮、再截断最长文本；摘要代表最旧历史，按时间新旧顺序丢弃符合“最近信息优先保留”的策略。

仍待处理的部分：

- token 估算仍是启发式，没有接入具体模型的 tokenizer；不同模型中文/代码的偏差需要靠安全余量吸收。
- 确定性摘要只保留有限信息，不包含 assistant 回答与工具输出细节；后续可以改成模型生成摘要，事件格式不变。
- 进程在 `ToolInvoked` 与 `ToolReturned` 之间崩溃时日志会有残缺配对，`assemble` 目前不修补，留给第四站从日志恢复时处理。
- `ContextCompacted.through_seq` 约定必须落在轮次边界；`plan_compaction` 保证这一点，手工构造跨轮次中部的压缩事件可能拆散配对。
