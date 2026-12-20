//! Deterministic task-level execution state, step tracking, and bounded retries.
use serde::{Deserialize, Serialize};

use crate::config::redact_sensitive;

pub const DEFAULT_MAX_STEP_RETRIES: u8 = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPhase {
    #[default]
    Idle,
    Listening,
    Understanding,
    Planning,
    Running,
    Verifying,
    WaitingForApproval,
    Paused,
    Recovering,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStepState {
    Pending,
    Running,
    Verifying,
    WaitingForApproval,
    Recovering,
    Completed,
    Failed,
    Blocked,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStepRecord {
    pub index: usize,
    pub description: String,
    pub dependencies: Vec<usize>,
    pub risk: String,
    pub retries: u8,
    pub max_retries: u8,
    pub state: TaskStepState,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPlan {
    pub task_id: String,
    pub goal: String,
    pub steps: Vec<TaskStepRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task_id: Option<String>,
    pub goal: Option<String>,
    pub phase: TaskPhase,
    pub current_step: Option<usize>,
    pub completed_checkpoints: usize,
    pub total_steps: usize,
    pub steps: Vec<TaskStepRecord>,
    pub last_error: Option<String>,
    pub last_response: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryDisposition {
    Retry { attempt: u8, max_retries: u8 },
    Exhausted,
    NonRecoverable,
}

#[derive(Debug, Default)]
pub struct TaskTracker {
    task_id: Option<String>,
    goal: Option<String>,
    phase: TaskPhase,
    steps: Vec<TaskStepRecord>,
    current_step: Option<usize>,
    completed_checkpoints: usize,
    last_error: Option<String>,
    last_response: Option<String>,
    next_id: u64,
}

impl TaskTracker {
    pub fn phase(&self) -> TaskPhase {
        self.phase
    }

    pub fn plan(&self) -> Option<TaskPlan> {
        Some(TaskPlan {
            task_id: self.task_id.clone()?,
            goal: self.goal.clone()?,
            steps: self.steps.clone(),
        })
    }

    pub fn snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            task_id: self.task_id.clone(),
            goal: self.goal.clone(),
            phase: self.phase,
            current_step: self.current_step,
            completed_checkpoints: self.completed_checkpoints,
            total_steps: self.steps.len(),
            steps: self.steps.clone(),
            last_error: self.last_error.clone(),
            last_response: self.last_response.clone(),
        }
    }

    pub fn set_listening(&mut self) {
        if matches!(
            self.phase,
            TaskPhase::Idle | TaskPhase::Completed | TaskPhase::Failed | TaskPhase::Cancelled
        ) {
            self.phase = TaskPhase::Listening;
        }
    }

    pub fn begin_task(&mut self, goal: &str) -> String {
        self.next_id += 1;
        let id = format!("task-{}", self.next_id);
        self.task_id = Some(id.clone());
        self.goal = Some(redact_sensitive(goal.trim()));
        self.phase = TaskPhase::Understanding;
        self.steps.clear();
        self.current_step = None;
        self.completed_checkpoints = 0;
        self.last_error = None;
        self.last_response = None;
        id
    }

    pub fn set_plan(&mut self, descriptions: Vec<(String, &'static str, Vec<usize>)>) {
        self.phase = TaskPhase::Planning;
        self.steps = descriptions
            .into_iter()
            .enumerate()
            .map(
                |(index, (description, risk, dependencies))| TaskStepRecord {
                    index,
                    description: redact_sensitive(&description),
                    dependencies,
                    risk: risk.into(),
                    retries: 0,
                    max_retries: DEFAULT_MAX_STEP_RETRIES,
                    state: TaskStepState::Pending,
                    last_error: None,
                },
            )
            .collect();
        self.current_step = (!self.steps.is_empty()).then_some(0);
    }

    pub fn push_step(&mut self, description: &str, risk: &'static str) -> usize {
        if self.task_id.is_none() {
            self.begin_task(description);
        }
        let index = self.steps.len();
        let dependencies = if index > 0 {
            vec![index - 1]
        } else {
            Vec::new()
        };
        self.steps.push(TaskStepRecord {
            index,
            description: redact_sensitive(description),
            dependencies,
            risk: risk.into(),
            retries: 0,
            max_retries: DEFAULT_MAX_STEP_RETRIES,
            state: TaskStepState::Running,
            last_error: None,
        });
        self.current_step = Some(index);
        self.phase = TaskPhase::Running;
        index
    }

    pub fn dependencies_satisfied(&self, index: usize) -> bool {
        self.steps.get(index).is_some_and(|step| {
            step.dependencies.iter().all(|&dep| {
                self.steps
                    .get(dep)
                    .is_some_and(|prev| prev.state == TaskStepState::Completed)
            })
        })
    }

    pub fn mark_running(&mut self) {
        self.phase = TaskPhase::Running;
        if let Some(step) = self.current_step.and_then(|i| self.steps.get_mut(i)) {
            step.state = TaskStepState::Running;
        }
    }

    pub fn mark_verifying(&mut self) {
        self.phase = TaskPhase::Verifying;
        if let Some(step) = self.current_step.and_then(|i| self.steps.get_mut(i)) {
            step.state = TaskStepState::Verifying;
        }
    }

    pub fn mark_waiting_for_approval(&mut self) {
        self.phase = TaskPhase::WaitingForApproval;
        if let Some(step) = self.current_step.and_then(|i| self.steps.get_mut(i)) {
            step.state = TaskStepState::WaitingForApproval;
        }
    }

    pub fn complete_current_step(&mut self) {
        if let Some(idx) = self.current_step
            && let Some(step) = self.steps.get_mut(idx)
        {
            step.state = TaskStepState::Completed;
            step.last_error = None;
            self.completed_checkpoints = self
                .steps
                .iter()
                .filter(|s| s.state == TaskStepState::Completed)
                .count();
            let next = idx + 1;
            if next < self.steps.len() {
                self.current_step = Some(next);
                self.phase = TaskPhase::Running;
            } else {
                self.phase = TaskPhase::Running;
            }
        }
    }

    pub fn record_failure(&mut self, reason: &str, recoverable: bool) -> RetryDisposition {
        let safe_reason = redact_sensitive(reason);
        self.last_error = Some(safe_reason.clone());
        if !recoverable {
            if let Some(step) = self.current_step.and_then(|i| self.steps.get_mut(i)) {
                step.state = if safe_reason.contains("Blocked security-critical") {
                    TaskStepState::Blocked
                } else {
                    TaskStepState::Failed
                };
                step.last_error = Some(safe_reason);
            }
            return RetryDisposition::NonRecoverable;
        }
        let Some(step) = self.current_step.and_then(|i| self.steps.get_mut(i)) else {
            return RetryDisposition::NonRecoverable;
        };
        if step.retries < step.max_retries {
            step.retries += 1;
            step.state = TaskStepState::Recovering;
            step.last_error = Some(safe_reason);
            self.phase = TaskPhase::Recovering;
            RetryDisposition::Retry {
                attempt: step.retries,
                max_retries: step.max_retries,
            }
        } else {
            step.state = TaskStepState::Failed;
            step.last_error = Some(safe_reason);
            RetryDisposition::Exhausted
        }
    }

    pub fn restore_checkpoint(&mut self, plan: TaskPlan, completed_checkpoints: usize) {
        self.task_id = Some(plan.task_id);
        self.goal = Some(redact_sensitive(&plan.goal));
        self.steps = plan.steps;
        self.completed_checkpoints = completed_checkpoints.min(self.steps.len());
        for step in self.steps.iter_mut().take(self.completed_checkpoints) {
            step.state = TaskStepState::Completed;
        }
        self.current_step =
            (self.completed_checkpoints < self.steps.len()).then_some(self.completed_checkpoints);
        self.phase = if self.current_step.is_some() {
            TaskPhase::Recovering
        } else {
            TaskPhase::Completed
        };
    }

    pub fn pause(&mut self) {
        if !matches!(
            self.phase,
            TaskPhase::Completed | TaskPhase::Failed | TaskPhase::Cancelled
        ) {
            self.phase = TaskPhase::Paused;
        }
    }

    pub fn resume(&mut self) {
        if self.phase == TaskPhase::Paused {
            self.phase = if self.current_step.is_some() {
                TaskPhase::Running
            } else {
                TaskPhase::Listening
            };
        }
    }

    pub fn cancel(&mut self) {
        self.phase = TaskPhase::Cancelled;
        if let Some(step) = self.current_step.and_then(|i| self.steps.get_mut(i))
            && step.state != TaskStepState::Completed
        {
            step.state = TaskStepState::Cancelled;
        }
    }

    pub fn finish_completed(&mut self, summary: Option<String>) {
        if let Some(text) = summary {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                self.last_response = Some(redact_sensitive(trimmed));
            }
        }
        for step in &mut self.steps {
            if matches!(
                step.state,
                TaskStepState::Running | TaskStepState::Verifying
            ) {
                step.state = TaskStepState::Completed;
            }
        }
        self.completed_checkpoints = self
            .steps
            .iter()
            .filter(|s| s.state == TaskStepState::Completed)
            .count();
        self.phase = TaskPhase::Completed;
    }

    pub fn finish_failed(&mut self, reason: &str) {
        self.last_error = Some(redact_sensitive(reason));
        self.phase = TaskPhase::Failed;
    }

    pub fn record_response_text(&mut self, delta: &str) {
        let entry = self.last_response.get_or_insert_with(String::new);
        entry.push_str(&redact_sensitive(delta));
    }

    pub fn clear_response_buffer(&mut self) {
        self.last_response = None;
    }

    pub fn recovery_context(&self) -> Option<String> {
        let goal = self.goal.as_deref()?;
        if !matches!(self.phase, TaskPhase::Recovering | TaskPhase::Paused) {
            return None;
        }
        let completed: Vec<&str> = self
            .steps
            .iter()
            .filter(|s| s.state == TaskStepState::Completed)
            .map(|s| s.description.as_str())
            .collect();
        let next = self
            .current_step
            .and_then(|i| self.steps.get(i))
            .map(|s| s.description.as_str())
            .unwrap_or("continue remaining steps");
        Some(if completed.is_empty() {
            format!("Resume goal \"{goal}\" at: {next}")
        } else {
            format!(
                "Resume goal \"{goal}\" skipping completed [{}]; next: {next}",
                completed.join(" -> ")
            )
        })
    }

    pub fn last_response(&self) -> Option<&str> {
        self.last_response.as_deref()
    }

    pub fn status_summary(&self) -> String {
        let goal = self.goal.as_deref().unwrap_or("none");
        let total = self.steps.len();
        let active = self
            .current_step
            .and_then(|idx| self.steps.get(idx))
            .map(|s| {
                format!(
                    "step {} of {}: {}",
                    s.index + 1,
                    total.max(1),
                    s.description
                )
            })
            .unwrap_or_else(|| "no active step".into());
        match &self.last_error {
            Some(err) if self.phase == TaskPhase::Failed || self.phase == TaskPhase::Paused => {
                format!(
                    "Task status: {:?} | goal: {} | completed: {}/{} | {} | note: {}",
                    self.phase, goal, self.completed_checkpoints, total, active, err
                )
            }
            _ => format!(
                "Task status: {:?} | goal: {} | completed: {}/{} | {}",
                self.phase, goal, self.completed_checkpoints, total, active
            ),
        }
    }
}

pub fn is_recoverable_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    !lower.contains("blocked security-critical")
        && !lower.contains("requires confirmation")
        && (lower.contains("stale observation")
            || lower.contains("screen changed before confirmation")
            || lower.contains("uncertain")
            || lower.contains("not found")
            || lower.contains("capture failed")
            || lower.contains("did not match")
            || lower.contains("deadline exceeded"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_task_lifecycle_and_bounded_retries() {
        let mut tracker = TaskTracker::default();
        assert_eq!(tracker.phase(), TaskPhase::Idle);

        tracker.set_listening();
        assert_eq!(tracker.phase(), TaskPhase::Listening);

        tracker.begin_task("Open Chrome and search Python tutorials");
        assert_eq!(tracker.phase(), TaskPhase::Understanding);

        tracker.set_plan(vec![
            ("Launch Chrome".into(), "autonomous", vec![]),
            ("Type search query".into(), "autonomous", vec![0]),
        ]);
        assert_eq!(tracker.phase(), TaskPhase::Planning);
        assert!(tracker.dependencies_satisfied(0));
        assert!(!tracker.dependencies_satisfied(1));

        tracker.mark_running();
        assert_eq!(tracker.phase(), TaskPhase::Running);
        tracker.mark_verifying();
        assert_eq!(tracker.phase(), TaskPhase::Verifying);
        tracker.complete_current_step();
        assert!(tracker.dependencies_satisfied(1));

        assert_eq!(
            tracker.record_failure("Stale observation", true),
            RetryDisposition::Retry {
                attempt: 1,
                max_retries: 2
            }
        );
        assert_eq!(tracker.phase(), TaskPhase::Recovering);
        assert_eq!(
            tracker.record_failure("Stale observation", true),
            RetryDisposition::Retry {
                attempt: 2,
                max_retries: 2
            }
        );
        assert_eq!(
            tracker.record_failure("Stale observation", true),
            RetryDisposition::Exhausted
        );

        assert_eq!(
            tracker.record_failure("Blocked security-critical operation", false),
            RetryDisposition::NonRecoverable
        );
        tracker.pause();
        assert_eq!(tracker.phase(), TaskPhase::Paused);
        tracker.resume();
        assert_eq!(tracker.phase(), TaskPhase::Running);
        tracker.mark_waiting_for_approval();
        assert_eq!(tracker.phase(), TaskPhase::WaitingForApproval);
        tracker.cancel();
        assert_eq!(tracker.phase(), TaskPhase::Cancelled);

        tracker.begin_task("Quick check");
        tracker.push_step("Inspect desktop", "autonomous");
        tracker.finish_completed(Some("Desktop inspected".into()));
        assert_eq!(tracker.phase(), TaskPhase::Completed);
        assert!(tracker.status_summary().contains("Completed"));
    }
}
