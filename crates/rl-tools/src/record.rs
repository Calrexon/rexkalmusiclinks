//! JSONL record writer: lines are written in order from a single task, flushed after every line
//! (so the record stays complete even if the program is stopped with Ctrl+C).

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

#[derive(Clone)]
pub struct Recorder(mpsc::UnboundedSender<Value>);

impl Recorder {
    /// Starts the writer task; the file is created if missing, appended to otherwise.
    pub fn start(path: PathBuf) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            if let Err(error) = writer(receiver, path).await {
                tracing::warn!("cannot write the record file: {error:#}");
            }
        });
        Recorder(sender)
    }

    /// Adds `t_ms` to the line and writes it. If the writer is closed the line is silently dropped.
    pub fn write(&self, mut line: Value) {
        if let Some(object) = line.as_object_mut() {
            object.insert("t_ms".into(), json!(now_ms()));
        }
        let _ = self.0.send(line);
    }
}

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|s| s.as_millis())
        .unwrap_or(0)
}

async fn writer(mut receiver: mpsc::UnboundedReceiver<Value>, path: PathBuf) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
        .with_context(|| format!("cannot open {}", path.display()))?;
    while let Some(line) = receiver.recv().await {
        let mut text = serde_json::to_string(&line)?;
        text.push('\n');
        file.write_all(text.as_bytes()).await?;
        file.flush().await?;
    }
    Ok(())
}
