//! Persistent personal task memory, preferences, and recoverable checkpoints.
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::control::{TaskPhase, TaskPlan};

use super::{memory::contains_sensitive_memory, redact_sensitive};

const MAX_RECENT_TASKS: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHistoryItem {
    pub task_id: String,
    pub goal: String,
    pub phase: TaskPhase,
    pub completed_checkpoints: usize,
    pub total_steps: usize,
    pub failed_step: Option<usize>,
    pub summary: Option<String>,
    pub updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheckpoint {
    pub plan: TaskPlan,
    pub completed_checkpoints: usize,
    pub failed_step: Option<usize>,
    pub failure_reason: Option<String>,
    pub recoverable: bool,
    pub updated_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskMemoryState {
    pub preferences: BTreeMap<String, String>,
    pub app_paths: BTreeMap<String, String>,
    pub project_context: Option<String>,
    pub recent_tasks: Vec<TaskHistoryItem>,
    pub recoverable_checkpoint: Option<TaskCheckpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskOutcomeRecord {
    pub task_id: String,
    pub goal: String,
    pub phase: TaskPhase,
    pub completed_checkpoints: usize,
    pub total_steps: usize,
    pub failed_step: Option<usize>,
    pub summary: Option<String>,
}

pub struct TaskStore {
    path: PathBuf,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn reject_if_sensitive(value: &str) -> io::Result<()> {
    if value.contains('\0') || contains_sensitive_memory(value) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Task memory refuses secrets, passwords, API keys, or private keys",
        ));
    }
    Ok(())
}

impl TaskStore {
    pub fn new(config_dir: impl AsRef<Path>) -> io::Result<Self> {
        let root = config_dir.as_ref();
        if !root.is_absolute()
            || root
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected absolute config directory",
            ));
        }
        Ok(Self {
            path: root.join("tasks").join("store.json"),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> io::Result<TaskMemoryState> {
        if !self.path.exists() {
            return Ok(TaskMemoryState::default());
        }
        let raw = fs::read_to_string(&self.path)?;
        serde_json::from_str(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn save(&self, state: &TaskMemoryState) -> io::Result<()> {
        let dir = self.path.parent().expect("store path has parent");
        fs::create_dir_all(dir)?;
        let temp = dir.join(format!("store.json.tmp.{}", std::process::id()));
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(&temp, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&temp, &self.path)
    }

    pub fn set_preference(&self, key: &str, value: &str) -> io::Result<()> {
        reject_if_sensitive(key)?;
        reject_if_sensitive(value)?;
        let mut state = self.load()?;
        state
            .preferences
            .insert(key.trim().into(), value.trim().into());
        self.save(&state)
    }

    pub fn record_app_path(&self, app: &str, path: &str) -> io::Result<()> {
        reject_if_sensitive(app)?;
        reject_if_sensitive(path)?;
        let mut state = self.load()?;
        state
            .app_paths
            .insert(app.trim().to_ascii_lowercase(), path.trim().into());
        self.save(&state)
    }

    pub fn set_project_context(&self, context: &str) -> io::Result<()> {
        reject_if_sensitive(context)?;
        let mut state = self.load()?;
        state.project_context = Some(context.trim().into());
        self.save(&state)
    }

    pub fn save_checkpoint(
        &self,
        mut plan: TaskPlan,
        completed_checkpoints: usize,
        failed_step: Option<usize>,
        failure_reason: Option<String>,
        recoverable: bool,
    ) -> io::Result<()> {
        plan.goal = redact_sensitive(&plan.goal);
        for step in &mut plan.steps {
            step.description = redact_sensitive(&step.description);
            step.last_error = step.last_error.as_deref().map(redact_sensitive);
        }
        let mut state = self.load()?;
        state.recoverable_checkpoint = Some(TaskCheckpoint {
            plan,
            completed_checkpoints,
            failed_step,
            failure_reason: failure_reason.as_deref().map(redact_sensitive),
            recoverable,
            updated_ms: now_ms(),
        });
        self.save(&state)
    }

    pub fn record_task_outcome(&self, outcome: TaskOutcomeRecord) -> io::Result<()> {
        let mut state = self.load()?;
        state.recent_tasks.push(TaskHistoryItem {
            task_id: outcome.task_id,
            goal: redact_sensitive(&outcome.goal),
            phase: outcome.phase,
            completed_checkpoints: outcome.completed_checkpoints,
            total_steps: outcome.total_steps,
            failed_step: outcome.failed_step,
            summary: outcome.summary.as_deref().map(redact_sensitive),
            updated_ms: now_ms(),
        });
        if state.recent_tasks.len() > MAX_RECENT_TASKS {
            let drain = state.recent_tasks.len() - MAX_RECENT_TASKS;
            state.recent_tasks.drain(..drain);
        }
        if matches!(outcome.phase, TaskPhase::Completed | TaskPhase::Cancelled) {
            state.recoverable_checkpoint = None;
        }
        self.save(&state)
    }

    pub fn context_summary(&self) -> io::Result<Option<String>> {
        let state = self.load()?;
        let mut parts = Vec::new();
        if let Some(project) = state.project_context.as_deref()
            && !project.trim().is_empty()
        {
            parts.push(format!("project={}", redact_sensitive(project)));
        }
        if !state.preferences.is_empty() {
            let prefs = state
                .preferences
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("preferences=[{}]", redact_sensitive(&prefs)));
        }
        if !state.app_paths.is_empty() {
            let apps = state
                .app_paths
                .iter()
                .map(|(k, v)| format!("{k}:{v}"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("apps=[{}]", redact_sensitive(&apps)));
        }
        if let Some(cp) = state
            .recoverable_checkpoint
            .as_ref()
            .filter(|c| c.recoverable)
        {
            parts.push(format!(
                "checkpoint=\"{}\" ({}/{})",
                redact_sensitive(&cp.plan.goal),
                cp.completed_checkpoints,
                cp.plan.steps.len()
            ));
        }
        Ok((!parts.is_empty()).then(|| parts.join("; ")))
    }

    pub fn recoverable_checkpoint(&self) -> io::Result<Option<TaskCheckpoint>> {
        Ok(self
            .load()?
            .recoverable_checkpoint
            .filter(|cp| cp.recoverable))
    }

    pub fn list_tasks(&self) -> io::Result<Vec<TaskHistoryItem>> {
        Ok(self.load()?.recent_tasks)
    }

    pub fn clear_history(&self) -> io::Result<()> {
        let mut state = self.load()?;
        state.recent_tasks.clear();
        state.recoverable_checkpoint = None;
        self.save(&state)
    }

    pub fn clear_all(&self) -> io::Result<()> {
        self.save(&TaskMemoryState::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{TaskStepRecord, TaskStepState};

    #[test]
    fn refuses_secrets_and_persists_recoverable_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let store = TaskStore::new(dir.path()).unwrap();

        assert!(
            store
                .set_preference("api_key", "AIzaSySecretValue")
                .is_err()
        );
        assert!(
            store
                .set_project_context("GEMINI_API_KEY=secret123")
                .is_err()
        );

        store.set_preference("browser", "chrome").unwrap();
        store
            .record_app_path("vscode", "C:\\Program Files\\Microsoft VS Code\\Code.exe")
            .unwrap();
        store.set_project_context("D:\\Projects\\calc").unwrap();

        let plan = TaskPlan {
            task_id: "task-1".into(),
            goal: "Create calculator project".into(),
            steps: vec![
                TaskStepRecord {
                    index: 0,
                    description: "Create folder".into(),
                    dependencies: vec![],
                    risk: "autonomous".into(),
                    retries: 0,
                    max_retries: 2,
                    state: TaskStepState::Completed,
                    last_error: None,
                },
                TaskStepRecord {
                    index: 1,
                    description: "Open VS Code".into(),
                    dependencies: vec![0],
                    risk: "autonomous".into(),
                    retries: 1,
                    max_retries: 2,
                    state: TaskStepState::Recovering,
                    last_error: Some("Stale observation".into()),
                },
            ],
        };
        store
            .save_checkpoint(plan, 1, Some(1), Some("Stale observation".into()), true)
            .unwrap();

        let cp = store.recoverable_checkpoint().unwrap().unwrap();
        assert_eq!(cp.completed_checkpoints, 1);
        assert_eq!(cp.failed_step, Some(1));

        store
            .record_task_outcome(TaskOutcomeRecord {
                task_id: "task-1".into(),
                goal: "Create calculator project".into(),
                phase: TaskPhase::Completed,
                completed_checkpoints: 2,
                total_steps: 2,
                failed_step: None,
                summary: Some("Done".into()),
            })
            .unwrap();
        let ctx = store.context_summary().unwrap().unwrap();
        assert!(ctx.contains("browser=chrome"));
        assert!(ctx.contains("vscode:"));
        assert!(ctx.contains("D:\\Projects\\calc"));
        assert!(store.recoverable_checkpoint().unwrap().is_none());
        assert_eq!(store.list_tasks().unwrap().len(), 1);

        store.clear_history().unwrap();
        assert!(store.list_tasks().unwrap().is_empty());
        assert_eq!(
            store
                .load()
                .unwrap()
                .preferences
                .get("browser")
                .map(String::as_str),
            Some("chrome")
        );
    }
}
