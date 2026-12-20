//! Destructive proposals are held before any desktop input or native launch.
use super::*;

impl ControlConfig {
    /// Apply a more restrictive override before handing the configuration to
    /// the owner. No model update or client envelope can change this floor.
    pub fn restrict_execution_mode(&mut self, proposed: ExecutionMode) {
        if proposed.is_stricter_than(self.execution_mode) {
            self.execution_mode = proposed;
        }
    }
}

pub(super) const INEFFECTIVE_REASON: &str =
    "Paused after three actions without screen or focus progress";

#[derive(Default)]
pub(super) struct ProgressGuard {
    ineffective: u8,
    pending: Option<Observation>,
}

pub(super) enum ActionProgress {
    Compared(bool),
    AwaitingCapture(Box<Observation>),
}

impl ProgressGuard {
    pub fn can_defer(&self) -> bool {
        self.ineffective < 2 && self.pending.is_none()
    }

    pub fn captured(&mut self, frame: &Observation) {
        if self
            .pending
            .as_ref()
            .is_some_and(|before| before.observation_id != frame.observation_id)
            && let Some(before) = self.pending.take()
        {
            // Only the first two samples may wait for the next capture.
            self.record(ActionProgress::Compared(progressed(&before, frame)));
        }
    }

    pub fn observe(&mut self, before: &Observation, after: &Observation) {
        if self.ineffective > 0 && progressed(before, after) {
            self.ineffective = 0;
        }
    }

    pub fn record(&mut self, sample: ActionProgress) -> bool {
        let progress = match sample {
            ActionProgress::Compared(value) => value,
            ActionProgress::AwaitingCapture(before) => {
                self.pending = Some(*before);
                return false;
            }
        };
        self.ineffective = if progress {
            0
        } else {
            self.ineffective.saturating_add(1)
        };
        self.ineffective >= 3
    }
}

pub(super) fn progressed_for(is_move: bool, before: &Observation, after: &Observation) -> bool {
    if is_move
        && let (Some(prev), Some(next)) = (before.pointer, after.pointer)
        && (prev.point.x - next.point.x).hypot(prev.point.y - next.point.y) > 1e-3
    {
        return true;
    }
    progressed(before, after)
}

pub(super) fn progressed(before: &Observation, after: &Observation) -> bool {
    use crate::frame::{FrameGate, OsDelta, RoiComparison};
    // FrameGate owns the 256x160 signatures. Check actual pixels as well:
    // a caret can change a bin, and a small edit can vanish in its average.
    let mut frames = FrameGate::default();
    frames.observe(before);
    frames.mark_sent(before.observation_id);
    let delta = frames.observe(after);
    delta.os_delta != OsDelta::default()
        || before.monitors != after.monitors
        || matches!(
            frames.compare_roi(before, after, delta.dirty_rect.unwrap_or(before.bounds)),
            RoiComparison::MeaningfulChange
        )
}

const REPEAT_ACTION_LIMIT: usize = 4;
const REPEAT_CLICK_TOLERANCE: f64 = 0.008 + 1e-9;

#[derive(Default)]
pub(super) struct RepeatGuard {
    last: Option<Update>,
    streak: usize,
}

impl RepeatGuard {
    pub(super) fn blocks(&mut self, update: &Update) -> bool {
        if self
            .last
            .as_ref()
            .is_some_and(|last| identical(last, update))
        {
            self.streak = self.streak.saturating_add(1);
        } else {
            self.streak = 1;
        }
        self.last = Some(update.clone());
        self.streak >= REPEAT_ACTION_LIMIT
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

fn identical(a: &Update, b: &Update) -> bool {
    match (a, b) {
        (
            Update::Ready(Action::Click {
                target: Target::Point(a),
                button: a_button,
                count: a_count,
            }),
            Update::Ready(Action::Click {
                target: Target::Point(b),
                button: b_button,
                count: b_count,
            }),
        ) => {
            a_button == b_button
                && a_count == b_count
                && (a.x - b.x).abs() <= REPEAT_CLICK_TOLERANCE
                && (a.y - b.y).abs() <= REPEAT_CLICK_TOLERANCE
        }
        _ => a == b,
    }
}

/// Local control verbs are never forwarded as remote prompts. Authority for
/// the memory store still comes exclusively from the stamped ingress origin.
pub(super) fn local_command(text: &str) -> bool {
    let mut words = text.split_whitespace();
    let Some(verb) = words.next() else {
        return false;
    };
    match verb
        .trim_start_matches('/')
        .trim_end_matches(':')
        .to_ascii_lowercase()
        .as_str()
    {
        "remember" | "reset_session" | "resetsession" | "reset-session" | "reset_safety" => true,
        "reset" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("session") || s.eq_ignore_ascii_case("safety")),
        "write" | "append" => words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("memory.md")),
        _ => false,
    }
}

fn shell(text: &str) -> bool {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|word| {
            matches!(
                word,
                "rm" | "rmdir"
                    | "del"
                    | "erase"
                    | "shred"
                    | "unlink"
                    | "mkfs"
                    | "dd"
                    | "wipefs"
                    | "truncate"
                    | "chmod"
                    | "chown"
                    | "chgrp"
                    | "setfacl"
                    | "remove-item"
                    | "diskpart"
                    | "icacls"
                    | "revoke"
                    | "grant"
            )
        })
}

pub(super) fn destructive(label: &str) -> bool {
    // These labels are often embedded in unsegmented button text.
    if [
        "删除", "刪除", "移除", "清空", "支付", "付款", "转账", "轉帳", "发送", "發送", "确认",
        "確認", "提交", "覆盖", "覆蓋", "购买", "購買", "授权", "授權", "削除", "送信", "支払",
        "購入", "삭제", "전송", "결제",
    ]
    .iter()
    .any(|word| label.contains(word))
    {
        return true;
    }
    label
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric() || matches!(c, '\u{3400}'..='\u{9fff}'))
        .any(|word| {
            matches!(
                word,
                "delete"
                    | "eliminar"
                    | "borrar"
                    | "enviar"
                    | "pagar"
                    | "comprar"
                    | "supprimer"
                    | "effacer"
                    | "envoyer"
                    | "payer"
                    | "acheter"
                    | "löschen"
                    | "senden"
                    | "bezahlen"
                    | "kaufen"
                    | "excluir"
                    | "apagar"
                    | "удалить"
                    | "отправить"
                    | "оплатить"
                    | "очистить"
                    | "купить"
                    | "подтвердить"
                    | "разрешить"
                    | "перевести"
                    | "опубликовать"
                    | "перезаписать"
                    | "remove"
                    | "trash"
                    | "erase"
                    | "send"
                    | "submit"
                    | "purchase"
                    | "buy"
                    | "pay"
                    | "checkout"
                    | "publish"
                    | "grant"
                    | "revoke"
                    | "permissions"
                    | "permission"
                    | "approve"
                    | "allow"
                    | "filedelete"
                    | "externalsend"
                    | "terminalexec"
                    | "exec"
                    | "execute"
                    | "shell"
                    | "terminal"
            )
        })
}

/// Whether an update acts on the desktop (moves or clicks the pointer, presses
/// keys, types, opens or focuses things) as opposed to looking at it, drawing on
/// the HUD or stopping. Matched exhaustively, so a new kind of update has to be
/// placed on one side or the other.
pub(super) fn acts_on_desktop(update: &Update) -> bool {
    match update {
        Update::SemanticAction { .. } | Update::Block(_) => true,
        Update::Ready(action) => match action {
            Action::Move { .. }
            | Action::Click { .. }
            | Action::Drag { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::Text(_) => true,
            Action::Inspect { .. }
            | Action::Wait(_)
            | Action::Stop
            | Action::Circle { .. }
            | Action::Box { .. }
            | Action::Arrow { .. }
            | Action::Label { .. }
            | Action::Clear => false,
        },
        Update::Begin(_) | Update::Delta(_) | Update::Cancelled(_) | Update::SceneDelta { .. } => {
            false
        }
    }
}

pub(super) fn single_backspace(update: &Update) -> bool {
    matches!(update, Update::Ready(Action::Key { chord }) if matches!(chord.as_slice(), [key] if key.eq_ignore_ascii_case("backspace")))
}

pub(super) fn editable(observation: &Observation) -> bool {
    observation
        .active_window
        .as_ref()
        .and_then(|window| window.editable)
        == Some(true)
}

fn has_control_key(text: &str) -> bool {
    text.contains(['\r', '\n', '\x08', '\x7f'])
}

pub(super) fn requires_review(update: &Update) -> bool {
    match update {
        Update::Ready(Action::Key { chord }) => {
            let chord = chord.join("+").to_ascii_lowercase();
            let keys = chord
                .split(['+', ' '])
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            let command = keys.iter().any(|key| {
                matches!(
                    *key,
                    "ctrl" | "control" | "cmd" | "meta" | "command" | "super" | "win"
                )
            });
            keys.iter().any(|key| {
                matches!(
                    *key,
                    "delete" | "del" | "backspace" | "enter" | "return" | "kp_enter"
                ) || (command && matches!(*key, "w" | "q"))
                    || (keys.contains(&"alt") && *key == "f4")
            })
        }
        Update::Ready(Action::Text(text)) => shell(text) || has_control_key(text),
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => destructive(label),
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            destructive(intent)
                || shell(intent)
                || shell(target)
                || destructive(target)
                || destructive(expected_effect)
                || (intent.eq_ignore_ascii_case("clipboard_paste") && has_control_key(target))
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .any(|step| requires_review(&Update::Ready(step.clone().into()))),
        _ => false,
    }
}

/// Three-tier admission classification for desktop updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionRisk {
    Autonomous,
    ConfirmationRequired(&'static str),
    AlwaysProtected(&'static str),
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn has_word(text: &str, words: &[&str]) -> bool {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() || matches!(c, '\u{3400}'..='\u{9fff}'))
        .any(|word| words.contains(&word))
}

fn protected_text_reason(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if contains_any(
        &lower,
        &[
            "verifiedandreputablepolicystate",
            "smartappcontrol",
            "smart app control",
            "set-mppreference",
            "disablerealtimemonitoring",
            "disablebehaviormonitoring",
            "disableioavprotection",
            "sc stop windefend",
            "sc config windefend",
            "netsh advfirewall set",
            "bcdedit /set testsigning",
            "control\\ci\\policy",
            "disable defender",
            "disable windows defender",
            "turn off defender",
            "disable firewall",
        ],
    ) {
        return Some("Blocked security-critical operation: disabling Windows protections");
    }
    if contains_any(
        &lower,
        &[
            "gemini_api_key",
            "deepseek_api_key",
            "openai_api_key",
            "anthropic_api_key",
            "dashscope_api_key",
            "deskdive credential",
            ".config/deskdive/env",
            "printenv",
            "cmdkey",
            "mimikatz",
            "sekurlsa",
            "id_rsa",
            "id_ed25519",
            "getenvironmentvariable",
            "$env:gemini",
        ],
    ) {
        return Some("Blocked security-critical operation: credential or API key access");
    }
    if contains_any(
        &lower,
        &[
            "net user ",
            "net localgroup administrators",
            "add-localgroupmember",
        ],
    ) {
        return Some("Blocked security-critical operation: account or privilege modification");
    }
    if contains_any(
        &lower,
        &[
            "diskpart",
            "bcdedit /delete",
            "cipher /w",
            "format c:",
            "format d:",
            "format e:",
            "reg delete hklm",
            "reg delete hkey_local_machine",
            "rm -rf /",
            "rd /s /q c:\\windows",
            "rmdir /s /q c:\\windows",
            "remove-item c:\\windows",
            "del /s /q c:\\windows",
            "takeown /f c:\\windows",
        ],
    ) || (contains_any(&lower, &["mkfs", "wipefs"])
        && contains_any(&lower, &["/dev/sd", "/dev/nvme", "/dev/vd", "/dev/hd"]))
    {
        return Some("Blocked security-critical operation: destructive system command");
    }
    None
}

fn confirmation_text_reason(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if shell(text) {
        return Some("Deleting data or changing file permissions requires confirmation");
    }
    if contains_any(
        &lower,
        &[
            "winget install",
            "choco install",
            "scoop install",
            "msiexec",
            "setup.exe",
            "uninstall",
        ],
    ) {
        return Some("Installing or uninstalling software requires confirmation");
    }
    if contains_any(
        &lower,
        &[
            "ms-settings:",
            "control.exe",
            "sysdm.cpl",
            "regedit",
            "reg add",
            "reg delete",
            "set-executionpolicy",
        ],
    ) {
        return Some("Changing Windows settings requires confirmation");
    }
    if has_word(&lower, &["runas", "sudo"]) || lower.contains("-verb runas") {
        return Some("Running elevated commands requires confirmation");
    }
    if contains_any(
        &lower,
        &[
            "git push",
            "gh release",
            "npm publish",
            "twine upload",
            "docker push",
        ],
    ) {
        return Some("Uploading or publishing content requires confirmation");
    }
    None
}

fn confirmation_query_reason(label: &str) -> Option<&'static str> {
    let lower = label.to_ascii_lowercase();
    if has_word(
        &lower,
        &[
            "delete",
            "remove",
            "erase",
            "trash",
            "discard",
            "filedelete",
            "eliminar",
            "borrar",
            "supprimer",
            "effacer",
            "löschen",
            "excluir",
            "apagar",
            "удалить",
        ],
    ) || contains_any(
        &lower,
        &[
            "empty recycle",
            "删除",
            "刪除",
            "移除",
            "清空",
            "削除",
            "삭제",
        ],
    ) {
        return Some("Deleting user data requires confirmation");
    }
    if has_word(&lower, &["install", "uninstall"])
        || contains_any(&lower, &["setup.exe", "msiexec"])
    {
        return Some("Installing or uninstalling software requires confirmation");
    }
    if contains_any(
        &lower,
        &[
            "windows settings",
            "system settings",
            "ms-settings:",
            "control panel",
            "run as administrator",
            "registry editor",
        ],
    ) {
        return Some("Changing Windows settings or elevation requires confirmation");
    }
    if has_word(
        &lower,
        &[
            "send",
            "email",
            "reply",
            "post",
            "publish",
            "upload",
            "submit",
            "tweet",
            "externalsend",
            "enviar",
            "envoyer",
            "senden",
            "отправить",
        ],
    ) || contains_any(&lower, &["发送", "發送", "提交", "送信", "전송"])
    {
        return Some("Sending messages or publishing content requires confirmation");
    }
    if has_word(
        &lower,
        &[
            "pay",
            "payment",
            "buy",
            "purchase",
            "checkout",
            "transfer",
            "order",
            "subscribe",
            "donate",
            "pagar",
            "comprar",
            "payer",
            "acheter",
            "bezahlen",
            "kaufen",
            "оплатить",
        ],
    ) || contains_any(
        &lower,
        &[
            "支付", "付款", "转账", "轉帳", "购买", "購買", "支払", "購入", "결제",
        ],
    ) {
        return Some("Financial actions require confirmation");
    }
    if has_word(
        &lower,
        &[
            "grant",
            "revoke",
            "allow",
            "approve",
            "authorize",
            "permissions",
            "permission",
        ],
    ) || contains_any(&lower, &["授权", "授權", "确认", "確認"])
    {
        return Some("Permission or security approvals require confirmation");
    }
    None
}

fn autonomous_confirmation_reason(update: &Update) -> Option<&'static str> {
    match update {
        Update::Ready(Action::Key { chord }) => {
            let chord = chord.join("+").to_ascii_lowercase();
            chord
                .split(['+', ' '])
                .any(|key| matches!(key, "delete" | "del"))
                .then_some("Deleting user data requires confirmation")
        }
        Update::Ready(Action::Text(text)) => confirmation_text_reason(text),
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => confirmation_query_reason(label),
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            if matches!(
                intent.to_ascii_lowercase().as_str(),
                "launch_app" | "open_url" | "focus_window"
            ) {
                let target_lower = target.to_ascii_lowercase();
                if contains_any(
                    &target_lower,
                    &[
                        "ms-settings:",
                        "control.exe",
                        "regedit",
                        "settings",
                        "control panel",
                    ],
                ) {
                    return Some("Changing Windows settings requires confirmation");
                }
                if contains_any(&target_lower, &["msiexec", "setup.exe", "installer"]) {
                    return Some("Installing software requires confirmation");
                }
                if has_word(&target_lower, &["runas", "administrator", "sudo"]) {
                    return Some("Running elevated applications requires confirmation");
                }
                return confirmation_text_reason(expected_effect);
            }
            [intent.as_str(), target.as_str(), expected_effect.as_str()]
                .into_iter()
                .find_map(|part| {
                    confirmation_text_reason(part).or_else(|| confirmation_query_reason(part))
                })
        }
        Update::Block(block) => block
            .steps()
            .iter()
            .find_map(|step| autonomous_confirmation_reason(&Update::Ready(step.clone().into()))),
        _ => None,
    }
}

pub(crate) fn protected_reason(update: &Update) -> Option<&'static str> {
    match update {
        Update::Ready(Action::Text(text)) => protected_text_reason(text),
        Update::Ready(
            Action::Click {
                target: Target::Query(label),
                ..
            }
            | Action::Drag {
                to: Target::Query(label),
                ..
            },
        ) => protected_text_reason(label),
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => [intent.as_str(), target.as_str(), expected_effect.as_str()]
            .into_iter()
            .find_map(protected_text_reason),
        Update::Block(block) => block
            .steps()
            .iter()
            .find_map(|step| protected_reason(&Update::Ready(step.clone().into()))),
        _ => None,
    }
}

pub fn classify_action(update: &Update, tier: AutonomyTier, editable_focus: bool) -> ActionRisk {
    if let Some(reason) = protected_reason(update) {
        return ActionRisk::AlwaysProtected(reason);
    }
    let review = match tier {
        AutonomyTier::Standard => {
            if single_backspace(update) {
                (!editable_focus).then_some("Backspace outside an editable control")
            } else {
                requires_review(update).then_some("Requires standard desktop confirmation")
            }
        }
        AutonomyTier::PersonalAutonomous => autonomous_confirmation_reason(update),
    };
    match review {
        Some(reason) => ActionRisk::ConfirmationRequired(reason),
        None => ActionRisk::Autonomous,
    }
}

pub fn local_autonomous_escalates(update: &Update) -> bool {
    !matches!(
        classify_action(update, AutonomyTier::PersonalAutonomous, true),
        ActionRisk::Autonomous
    )
}

pub(super) fn summary(update: &Update) -> String {
    let detail = match update {
        Update::Block(block) => format!("Run {} steps", block.steps().len()),
        Update::Ready(Action::Key { chord }) => chord.join("+"),
        Update::Ready(Action::Wait(delay)) => format!("Wait {} ms", delay.as_millis()),
        Update::Ready(Action::Text(text)) => format!("Type {text}"),
        Update::Ready(Action::Click {
            target: Target::Query(label),
            ..
        }) => format!("Click {label}"),
        Update::Ready(Action::Drag {
            to: Target::Query(label),
            ..
        }) => format!("Drag to {label}"),
        Update::SemanticAction {
            expected_effect, ..
        } if destructive(expected_effect) => expected_effect.clone(),
        Update::SemanticAction { intent, target, .. } => format!("{intent} {target}"),
        _ => crate::ui_copy::STATUS_REVIEWING.to_owned(),
    };
    detail.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn details(update: &Update) -> std::sync::Arc<crate::overlay::ReviewDetails> {
    use crate::overlay::{ReviewAction, ReviewDetails};
    let target_text = |t: &Target| match t {
        Target::Query(q) => Some(q.trim().to_owned()).filter(|s| !s.is_empty()),
        Target::Point(p) => Some(format!("{:.0}%, {:.0}%", p.x * 100., p.y * 100.)),
    };
    let d = match update {
        Update::Block(block) => ReviewDetails {
            action: ReviewAction::Block {
                steps: block.steps().len(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Move { target }) => ReviewDetails {
            action: ReviewAction::Move,
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Click {
            target,
            button,
            count,
        }) => ReviewDetails {
            action: ReviewAction::Click {
                button: *button,
                count: *count,
            },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Drag { from, to }) => ReviewDetails {
            action: ReviewAction::Drag,
            target: target_text(from)
                .zip(target_text(to))
                .map(|(a, b)| format!("{a} -> {b}")),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Scroll { target, delta }) => ReviewDetails {
            action: ReviewAction::Scroll { delta: *delta },
            target: target_text(target),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Key { chord }) => ReviewDetails {
            action: ReviewAction::Key {
                chord: chord.clone(),
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Text(text)) => ReviewDetails {
            action: ReviewAction::Text {
                characters: text.chars().count(),
            },
            target: Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty()),
            application: None,
            display: None,
            effect: None,
        },
        Update::Ready(Action::Wait(delay)) => ReviewDetails {
            action: ReviewAction::Wait {
                ms: delay.as_millis() as u64,
            },
            target: None,
            application: None,
            display: None,
            effect: None,
        },
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            let action = match intent.to_ascii_lowercase().as_str() {
                "clipboard_paste" | "paste" => ReviewAction::Paste { characters: None },
                "launch_app" | "launch" => ReviewAction::LaunchApp,
                "open_url" => ReviewAction::OpenUrl,
                "focus_window" | "focus" => ReviewAction::FocusWindow,
                _ => ReviewAction::Click {
                    button: crate::desktop::MouseButton::Left,
                    count: 1,
                },
            };
            ReviewDetails {
                action,
                target: Some(target.trim().to_owned()).filter(|s| !s.is_empty()),
                application: None,
                display: None,
                effect: Some(expected_effect.trim().to_owned()).filter(|s| !s.is_empty()),
            }
        }
        _ => ReviewDetails {
            action: ReviewAction::Click {
                button: crate::desktop::MouseButton::Left,
                count: 1,
            },
            target: Some(summary(update)),
            application: None,
            display: None,
            effect: None,
        },
    };
    std::sync::Arc::new(d)
}

// The frozen observation has no element identity. Require the same focus,
// display layout and image, allowing only small per-channel capture noise or
// a strictly isolated vertical blinking text caret.
// The human pointer can move independently of the target during confirmation.
pub(super) fn recheck(before: &Observation, after: &Observation) -> Gate {
    if before.bounds != after.bounds
        || before.monitors != after.monitors
        || before.active_window != after.active_window
        || before.frame.dimensions() != after.frame.dimensions()
    {
        return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
    }
    if before.frame == after.frame {
        return Gate::Allow;
    }
    let (w, h) = before.frame.dimensions();
    recheck_region(before, after, 0, 0, w, h)
}

fn recheck_region(
    before: &Observation,
    after: &Observation,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> Gate {
    const MAX_CHANNEL_DRIFT: u8 = 8;
    let (mut left, mut top, mut right, mut bottom) = (x1, y1, 0, 0);
    let mut changed = 0u32;
    for row in y0..y1 {
        for col in x0..x1 {
            let a = before.frame.get_pixel(col, row).0;
            let b = after.frame.get_pixel(col, row).0;
            if (0..4).all(|i| a[i].abs_diff(b[i]) <= MAX_CHANNEL_DRIFT) {
                continue;
            }
            changed += 1;
            left = left.min(col);
            right = right.max(col + 1);
            top = top.min(row);
            bottom = bottom.max(row + 1);
            if right - left > 2 || bottom - top > 48 {
                return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
            }
        }
    }
    if changed == 0 || (bottom - top >= 4 && changed == (right - left) * (bottom - top)) {
        Gate::Allow
    } else {
        Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into())
    }
}

fn spatial_roi(pin: &ResolvedAction) -> Option<Rect> {
    const TARGET_HALF_EXTENT: i32 = 48;
    let frame_point = |x: i32, y: i32| Rect {
        x: (x - pin.bounds.x - TARGET_HALF_EXTENT).max(0),
        y: (y - pin.bounds.y - TARGET_HALF_EXTENT).max(0),
        width: (TARGET_HALF_EXTENT * 2) as u32,
        height: (TARGET_HALF_EXTENT * 2) as u32,
    };
    match pin.step {
        ResolvedStep::Click { target, .. }
        | ResolvedStep::Scroll { target, .. }
        | ResolvedStep::Move(target) => Some(frame_point(target.point.0, target.point.1)),
        ResolvedStep::Drag { from, to } => {
            let min_x = from.point.0.min(to.point.0) - pin.bounds.x - TARGET_HALF_EXTENT;
            let min_y = from.point.1.min(to.point.1) - pin.bounds.y - TARGET_HALF_EXTENT;
            let max_x = from.point.0.max(to.point.0) - pin.bounds.x + TARGET_HALF_EXTENT;
            let max_y = from.point.1.max(to.point.1) - pin.bounds.y + TARGET_HALF_EXTENT;
            Some(Rect {
                x: min_x.max(0),
                y: min_y.max(0),
                width: (max_x - min_x.max(0)).max(1) as u32,
                height: (max_y - min_y.max(0)).max(1) as u32,
            })
        }
        _ => None,
    }
}

/// Under `PersonalAutonomous`, recheck keeps strict display/window invariants
/// while scoping pixel-drift checks to the spatial target ROI so ambient
/// background updates (clock ticks, animations) do not abort confirmed actions.
pub(super) fn recheck_for_action(
    before: &Observation,
    after: &Observation,
    pin: Option<&ResolvedAction>,
    tier: AutonomyTier,
) -> Gate {
    if tier == AutonomyTier::Standard {
        return recheck(before, after);
    }
    if before.bounds != after.bounds
        || before.monitors != after.monitors
        || before.active_window != after.active_window
        || before.frame.dimensions() != after.frame.dimensions()
    {
        return Gate::Block(crate::ui_copy::ERR_DRIFT_CANCELLED.into());
    }
    let Some(roi) = pin.and_then(spatial_roi) else {
        return Gate::Allow;
    };
    if before.frame == after.frame {
        return Gate::Allow;
    }
    let (w, h) = before.frame.dimensions();
    let x0 = (roi.x.max(0) as u32).min(w);
    let y0 = (roi.y.max(0) as u32).min(h);
    let x1 = x0.saturating_add(roi.width).min(w);
    let y1 = y0.saturating_add(roi.height).min(h);
    recheck_region(before, after, x0, y0, x1, y1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs_with(frame: image::RgbaImage) -> Observation {
        Observation {
            observation_id: 1,
            captured_at: Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: frame.width(),
                height: frame.height(),
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    #[test]
    fn recheck_ignores_isolated_vertical_caret_blink_but_blocks_other_edits() {
        let base = image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());

        let mut caret = base.clone();
        for y in 10..26 {
            caret.put_pixel(20, y, image::Rgba([240, 240, 240, 255]));
        }
        assert_eq!(recheck(&before, &obs_with(caret)), Gate::Allow);

        let mut dot = base.clone();
        dot.put_pixel(20, 10, image::Rgba([240, 240, 240, 255]));
        assert!(matches!(
            recheck(&before, &obs_with(dot)),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));

        let mut wide = base;
        for y in 10..26 {
            for x in 20..23 {
                wide.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(matches!(
            recheck(&before, &obs_with(wide)),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));
    }

    #[test]
    fn progress_counts_a_dot_edit_but_not_a_caret_blink() {
        // The progress guard trusts compare_roi: a 4x4 dot appearing is real
        // progress, a blinking caret is not, and a disconnected glyph edit
        // (dot over stem, like a typed i) is progress too.
        let base = image::RgbaImage::from_pixel(200, 200, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());
        let paint = |blocks: &[(u32, u32, u32, u32)]| {
            let mut frame = base.clone();
            for &(x, y, w, h) in blocks {
                for row in y..y + h {
                    for col in x..x + w {
                        frame.put_pixel(col, row, image::Rgba([240, 240, 240, 255]));
                    }
                }
            }
            obs_with(frame)
        };
        assert!(progressed(&before, &paint(&[(50, 40, 4, 4)])));
        assert!(progressed(
            &before,
            &paint(&[(50, 40, 2, 2), (50, 44, 2, 10)])
        ));
        assert!(!progressed(&before, &paint(&[(50, 40, 2, 16)])));
    }

    #[test]
    fn personal_autonomous_recheck_ignores_off_target_ambient_drift_but_blocks_target_drift() {
        let base = image::RgbaImage::from_pixel(200, 200, image::Rgba([10, 10, 10, 255]));
        let before = obs_with(base.clone());
        let pin = ResolvedAction {
            observation_id: 1,
            bounds: before.bounds,
            step: ResolvedStep::Click {
                target: ResolvedTarget {
                    point: (30, 30),
                    bounds: None,
                },
                button: MouseButton::Left,
                count: 1,
            },
        };

        // Corner taskbar clock change outside target ROI does not abort under PersonalAutonomous.
        let mut corner = base.clone();
        for y in 180..195 {
            for x in 175..195 {
                corner.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(matches!(
            recheck(&before, &obs_with(corner.clone())),
            Gate::Block(_)
        ));
        assert_eq!(
            recheck_for_action(
                &before,
                &obs_with(corner),
                Some(&pin),
                AutonomyTier::PersonalAutonomous
            ),
            Gate::Allow
        );

        // Drift inside target ROI still blocks.
        let mut on_target = base;
        for y in 25..35 {
            for x in 25..35 {
                on_target.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
            }
        }
        assert!(matches!(
            recheck_for_action(
                &before,
                &obs_with(on_target),
                Some(&pin),
                AutonomyTier::PersonalAutonomous
            ),
            Gate::Block(reason) if reason == crate::ui_copy::ERR_DRIFT_CANCELLED
        ));
    }

    fn click(x: f64, y: f64, button: MouseButton, count: u8) -> Update {
        Update::Ready(Action::Click {
            target: Target::Point(NormPoint { x, y }),
            button,
            count,
        })
    }

    #[test]
    fn neighboring_point_clicks_keep_the_streak_even_after_a_block() {
        let mut guard = RepeatGuard::default();
        for step in 0..5 {
            let offset = f64::from(step) * 0.004;
            let update = click(0.25 + offset, 0.5 - offset, MouseButton::Left, 1);
            assert_eq!(guard.blocks(&update), step >= 3);
        }

        let mut boundary = RepeatGuard::default();
        for step in 0..4 {
            let x = if step < 3 { 0.25 } else { 0.258 };
            assert_eq!(
                boundary.blocks(&click(x, 0.5, MouseButton::Left, 1)),
                step == 3
            );
        }
    }

    #[test]
    fn either_axis_button_or_count_can_break_a_point_click_streak() {
        let original = click(0.25, 0.5, MouseButton::Left, 1);
        for different in [
            click(0.259, 0.5, MouseButton::Left, 1),
            click(0.25, 0.509, MouseButton::Left, 1),
            click(0.25, 0.5, MouseButton::Right, 1),
            click(0.25, 0.5, MouseButton::Left, 2),
        ] {
            let mut guard = RepeatGuard::default();
            for _ in 0..3 {
                assert!(!guard.blocks(&original));
            }
            assert!(!guard.blocks(&different));
            assert!(!guard.blocks(&original));
        }
    }

    #[test]
    fn autonomy_classifier_separates_routine_confirm_and_protected_actions() {
        let enter = Update::Ready(Action::Key {
            chord: vec!["Enter".into()],
        });
        assert!(matches!(
            classify_action(&enter, AutonomyTier::Standard, false),
            ActionRisk::ConfirmationRequired(_)
        ));
        assert_eq!(
            classify_action(&enter, AutonomyTier::PersonalAutonomous, false),
            ActionRisk::Autonomous
        );

        let search = Update::Ready(Action::Text("Python tutorials\n".into()));
        assert_eq!(
            classify_action(&search, AutonomyTier::PersonalAutonomous, false),
            ActionRisk::Autonomous
        );

        let launch_chrome = Update::SemanticAction {
            intent: "launch_app".into(),
            target: "chrome".into(),
            expected_effect: "Open Chrome".into(),
        };
        assert_eq!(
            classify_action(&launch_chrome, AutonomyTier::PersonalAutonomous, false),
            ActionRisk::Autonomous
        );

        for confirm in [
            Update::Ready(Action::Key {
                chord: vec!["Delete".into()],
            }),
            Update::Ready(Action::Text("winget install Python.Python.3.12".into())),
            Update::SemanticAction {
                intent: "open_url".into(),
                target: "ms-settings:windowsupdate".into(),
                expected_effect: "Open Windows Settings".into(),
            },
            Update::Ready(Action::Click {
                target: Target::Query("Send email".into()),
                button: MouseButton::Left,
                count: 1,
            }),
            Update::Ready(Action::Click {
                target: Target::Query("Buy now".into()),
                button: MouseButton::Left,
                count: 1,
            }),
            Update::Ready(Action::Text("git push origin main".into())),
        ] {
            assert!(
                matches!(
                    classify_action(&confirm, AutonomyTier::PersonalAutonomous, false),
                    ActionRisk::ConfirmationRequired(_)
                ),
                "expected ConfirmationRequired for {confirm:?}"
            );
        }

        for protected in [
            Update::Ready(Action::Text(
                "reg add HKLM\\SYSTEM\\CurrentControlSet\\Control\\CI\\Policy /v VerifiedAndReputablePolicyState /d 0".into(),
            )),
            Update::Ready(Action::Text("echo $env:GEMINI_API_KEY".into())),
            Update::Ready(Action::Text("diskpart".into())),
            Update::Ready(Action::Text("Set-MpPreference -DisableRealtimeMonitoring $true".into())),
        ] {
            assert!(
                matches!(
                    classify_action(&protected, AutonomyTier::PersonalAutonomous, false),
                    ActionRisk::AlwaysProtected(_)
                ),
                "expected AlwaysProtected for {protected:?}"
            );
            assert!(
                matches!(
                    classify_action(&protected, AutonomyTier::Standard, false),
                    ActionRisk::AlwaysProtected(_)
                ),
                "expected AlwaysProtected in Standard too for {protected:?}"
            );
        }
    }
}
