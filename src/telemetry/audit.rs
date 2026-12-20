//! Structured, credential-redacted execution audit log.
use std::{
    collections::VecDeque,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::config::redact_sensitive;

const MAX_IN_MEMORY_ENTRIES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditEventKind {
    TaskCreated,
    PlanCreated,
    ActionAttempted,
    ApprovalDecision,
    ActionResult,
    RetryScheduled,
    TaskPaused,
    TaskCancelled,
    EmergencyStop,
    TaskRecovered,
    TaskFailed,
    TaskCompleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp_ms: u64,
    pub session_id: String,
    pub task_id: Option<String>,
    pub kind: AuditEventKind,
    pub step_index: Option<usize>,
    pub risk: Option<String>,
    pub detail: String,
}

#[derive(Default)]
pub struct AuditLog {
    entries: Mutex<VecDeque<AuditEntry>>,
    path: Option<PathBuf>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl AuditLog {
    pub fn with_file(path: impl AsRef<Path>) -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            path: Some(path.as_ref().to_path_buf()),
        }
    }

    pub fn record(
        &self,
        session_id: &str,
        task_id: Option<&str>,
        kind: AuditEventKind,
        step_index: Option<usize>,
        risk: Option<&str>,
        detail: &str,
    ) {
        let entry = AuditEntry {
            timestamp_ms: now_ms(),
            session_id: session_id.to_owned(),
            task_id: task_id.map(str::to_owned),
            kind,
            step_index,
            risk: risk.map(str::to_owned),
            detail: redact_sensitive(detail),
        };
        if let Some(path) = &self.path
            && let Err(error) = Self::append_jsonl(path, &entry)
        {
            tracing::warn!(%error, "Failed to write audit log entry");
        }
        let mut guard = self.entries.lock().unwrap();
        if guard.len() >= MAX_IN_MEMORY_ENTRIES {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    fn append_jsonl(path: &Path, entry: &AuditEntry) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let line = serde_json::to_string(entry)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        writeln!(file, "{line}")
    }

    pub fn entries(&self) -> Vec<AuditEntry> {
        self.entries.lock().unwrap().iter().cloned().collect()
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_log_redacts_secrets_and_persists_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit").join("audit.jsonl");
        let log = AuditLog::with_file(&path);
        log.record(
            "sess-1",
            Some("task-1"),
            AuditEventKind::ActionAttempted,
            Some(0),
            Some("always_protected"),
            "Attempted GEMINI_API_KEY=AIzaSySecret123456 and Bearer sk-proj-secret999",
        );

        let entries = log.entries();
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].detail.contains("AIzaSySecret123456"));
        assert!(!entries[0].detail.contains("sk-proj-secret999"));
        assert!(entries[0].detail.contains("[REDACTED]"));

        let file_text = fs::read_to_string(&path).unwrap();
        assert!(!file_text.contains("AIzaSySecret123456"));
        assert!(!file_text.contains("sk-proj-secret999"));
        assert!(file_text.contains("always_protected"));
    }
}
