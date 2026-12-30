use std::fs;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;

use crate::provider::ToolSpec;

/// A capability the agent can invoke, with its schema and execution.
/// agent 可以调用的能力，包含 schema 和执行逻辑。
#[async_trait]
pub trait Tool: Send + Sync {
    /// Description and JSON Schema sent to the model.
    /// 发给模型的描述和 JSON Schema。
    fn spec(&self) -> ToolSpec;
    /// Run the tool with parsed arguments and return its text output.
    /// 用解析后的参数运行工具并返回文本输出。
    async fn execute(&self, args: Value) -> Result<String>;
}

/// Holds the tools available to one agent and dispatches calls by name.
/// 保存一个 agent 可用的工具，并按名称分发调用。
pub struct ToolRegistry {
    /// Registered tools in declaration order.
    /// 按声明顺序注册的工具列表。
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    /// Empty registry.
    /// 空注册表。
    pub fn new() -> Self {
        Self { tools: Vec::new() }
    }

    /// Registry containing the built-in tools.
    /// 包含内置工具的注册表。
    pub fn with_builtins() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(BashTool));
        registry.register(Box::new(ReadFileTool));
        registry
    }

    /// Add one tool to the registry.
    /// 向注册表添加一个工具。
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        self.tools.push(tool);
    }

    /// Specs of all tools, in order, to attach to a model request.
    /// 所有工具的规格，按顺序准备好挂到模型请求上。
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| t.spec()).collect()
    }

    /// Find a tool by name and run it; unknown names are an error.
    /// 按名称找到工具并运行，未知名称返回错误。
    pub async fn execute(&self, name: &str, args: Value) -> Result<String> {
        let tool = self
            .tools
            .iter()
            .find(|t| t.spec().name == name)
            .ok_or_else(|| {
                let available: Vec<String> = self.tools.iter().map(|t| t.spec().name).collect();
                anyhow!("unknown tool: {name} (available: {})", available.join(", "))
            })?;
        tool.execute(args).await
    }
}

impl Default for ToolRegistry {
    /// Default registry with no tools.
    /// 不带任何工具的默认注册表。
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum time one bash command may run.
/// 单条 bash 命令允许运行的最长时间。
const BASH_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs a shell command with `bash -c` and returns stdout plus stderr.
/// 用 `bash -c` 运行 shell 命令，返回 stdout 加 stderr。
pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    /// Expose the `bash` tool with a single `command` string argument.
    /// 暴露 `bash` 工具，只有一个字符串参数 `command`。
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".to_string(),
            description: "Run a shell command with `bash -c`. Returns stdout and stderr combined."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The shell command to run." }
                },
                "required": ["command"]
            }),
        }
    }

    /// Run the command with a timeout and fail on a non-zero exit code.
    /// 带超时运行命令，非零退出码视为失败。
    async fn execute(&self, args: Value) -> Result<String> {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .context("bash tool requires a string argument `command`")?;

        let output = tokio::time::timeout(
            BASH_TIMEOUT,
            Command::new("bash").arg("-c").arg(command).output(),
        )
        .await
        .map_err(|_| anyhow!("command timed out after {}s", BASH_TIMEOUT.as_secs()))?
        .context("failed to spawn bash")?;

        // Combine both streams so the model sees diagnostics in one result.
        // 合并两个输出流，让模型在一个结果里看到诊断信息。
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut combined = stdout.to_string();
        if !stderr.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&stderr);
        }

        if !output.status.success() {
            bail!(
                "command exited with {}: {}",
                output.status,
                combined.trim_end()
            );
        }
        Ok(combined)
    }
}

/// Reads a UTF-8 text file and returns its contents.
/// 读取 UTF-8 文本文件并返回其内容。
pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    /// Expose the `read_file` tool with a single `path` string argument.
    /// 暴露 `read_file` 工具，只有一个字符串参数 `path`。
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".to_string(),
            description: "Read a UTF-8 text file and return its contents.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path of the file to read." }
                },
                "required": ["path"]
            }),
        }
    }

    /// Read the file at `path`; missing or non-UTF-8 files return an error.
    /// 读取 `path` 指向的文件；文件不存在或不是 UTF-8 时返回错误。
    async fn execute(&self, args: Value) -> Result<String> {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .context("read_file tool requires a string argument `path`")?;
        fs::read_to_string(path).with_context(|| format!("failed to read file `{path}`"))
    }
}
