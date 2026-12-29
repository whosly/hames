use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::event::Event;

/// One line of the session log: a sequence number plus the event itself.
/// 会话日志的一行：序号加上事件本身。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRecord {
    /// Zero-based position of this record in the session log.
    /// 本条记录在会话日志中的位置，从 0 开始。
    pub seq: u64,
    /// The event payload, flattened into the same JSON object as `seq`.
    /// 事件内容，与 `seq` 平铺在同一个 JSON 对象里。
    #[serde(flatten)]
    pub event: Event,
}

/// Append-only JSONL writer for one session.
/// 单个会话的追加写 JSONL 写入器。
pub struct EventLog {
    /// Open file handle; every append is flushed immediately.
    /// 打开的文件句柄，每次追加后立即刷盘。
    writer: File,
    /// Sequence number assigned to the next appended event.
    /// 下一条追加事件使用的序号。
    next_seq: u64,
    /// Path of the log file on disk.
    /// 磁盘上日志文件的路径。
    path: PathBuf,
}

impl EventLog {
    /// Create a fresh, empty session log, creating parent directories as needed.
    /// 新建一个空的会话日志，需要时创建父目录。
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let writer =
            File::create(&path).with_context(|| format!("create log {}", path.display()))?;
        Ok(Self {
            writer,
            next_seq: 0,
            path,
        })
    }

    /// Append one event as a JSON line and flush so the file stays readable live.
    /// 把一条事件作为 JSON 行追加并刷新，使文件在运行中也可读。
    pub fn append(&mut self, event: &Event) -> Result<()> {
        let record = EventRecord {
            seq: self.next_seq,
            event: event.clone(),
        };
        let line = serde_json::to_string(&record)?;
        writeln!(self.writer, "{line}")?;
        self.writer.flush()?;
        self.next_seq += 1;
        Ok(())
    }

    /// Path of the log file backing this writer.
    /// 该写入器对应的日志文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Read a session log back into numbered records.
/// 把会话日志读回为带序号的记录列表。
pub fn read_records(path: &Path) -> Result<Vec<EventRecord>> {
    let file = File::open(path).with_context(|| format!("open log {}", path.display()))?;
    let mut records = Vec::new();
    for (i, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let record: EventRecord =
            serde_json::from_str(&line).with_context(|| format!("bad record at line {}", i + 1))?;
        records.push(record);
    }
    Ok(records)
}

/// Default log location: `.hames/sessions/session-<epoch_ms>.jsonl`.
/// 默认日志位置：`.hames/sessions/session-<epoch_ms>.jsonl`。
pub fn default_log_path() -> PathBuf {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    PathBuf::from(".hames/sessions").join(format!("session-{ms}.jsonl"))
}
