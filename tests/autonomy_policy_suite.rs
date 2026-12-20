#[path = "control_support.rs"]
pub mod support;

use std::sync::{Arc, atomic::Ordering};

use deskdive::{
    config::AppConfig,
    control::*,
    desktop::*,
    models::{LocalDecider, ModelBundle, Target},
};
use support::{Harness, config, envelope};

async fn start_with_local_decider(
    execution_mode: ExecutionMode,
    autonomy_tier: AutonomyTier,
    action_block_enabled: bool,
) -> (Arc<Harness>, ControlHandle) {
    let io = Arc::new(Harness::default());
    io.pixel.store(200, Ordering::Relaxed);
    let handle = start_control(
        ControlConfig {
            execution_mode,
            autonomy_tier,
            action_block_enabled,
            ..config()
        },
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider::default()),
            speech: io.clone(),
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    (io, handle)
}

async fn submit(handle: &ControlHandle, update: Update) -> ResultMsg {
    handle
        .submit(envelope(&handle.status().await.unwrap()), update)
        .await
        .unwrap()
}

#[test]
fn config_defaults_to_standard_and_parses_personal_autonomous_policy() {
    let default_cfg = AppConfig::from_toml_str(
        r#"
version = 1

[routing]
speech = "disabled"
brain = "disabled"
decide = "local"
motor = "direct"
verify = "os"
"#,
    )
    .unwrap();
    assert_eq!(default_cfg.control.autonomy_tier, AutonomyTier::Standard);
    assert_eq!(default_cfg.control.review_timeout_secs, None);
    assert_eq!(
        ControlConfig::from(&default_cfg).review_timeout.as_secs(),
        10
    );

    let auto_cfg = AppConfig::from_toml_str(
        r#"
version = 1

[routing]
speech = "disabled"
brain = "disabled"
decide = "local"
motor = "direct"
verify = "os"

[control]
execution_mode = "standard"
autonomy_tier = "personal_autonomous"
review_timeout_secs = 30
action_block_enabled = true
"#,
    )
    .unwrap();
    assert_eq!(
        auto_cfg.control.autonomy_tier,
        AutonomyTier::PersonalAutonomous
    );
    assert_eq!(auto_cfg.control.review_timeout_secs, Some(30));
    assert_eq!(ControlConfig::from(&auto_cfg).review_timeout.as_secs(), 30);

    let invalid = AppConfig::from_toml_str(
        r#"
version = 1

[routing]
speech = "disabled"
brain = "disabled"
decide = "local"
motor = "direct"
verify = "os"

[control]
review_timeout_secs = 0
"#,
    );
    assert!(invalid.is_err());
}

#[tokio::test]
async fn personal_autonomous_executes_routine_actions_and_blocks_without_prompting() {
    let (io, handle) = start_with_local_decider(
        ExecutionMode::Standard,
        AutonomyTier::PersonalAutonomous,
        true,
    )
    .await;

    for (step_idx, update) in [
        Update::Ready(Action::Key {
            chord: vec!["Enter".into()],
        }),
        Update::Ready(Action::Text("Python tutorials\n".into())),
        Update::SemanticAction {
            intent: "clipboard_paste".into(),
            target: "Python tutorials\n".into(),
            expected_effect: "Paste search query".into(),
        },
        Update::SemanticAction {
            intent: "click".into(),
            target: "Search box".into(),
            expected_effect: "Focus search box".into(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        io.window.store((step_idx + 1) as u64, Ordering::Relaxed);
        let result = submit(&handle, update).await;
        assert!(
            matches!(result, ResultMsg::Executed { .. } | ResultMsg::Verified(_)),
            "unexpected result: {result:?}"
        );
        assert_eq!(handle.status().await.unwrap().state, SessionState::Ready);
    }
    io.window.store(10, Ordering::Relaxed);

    let block = ActionBlock::new(vec![
        ActionBlockStep::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        },
        ActionBlockStep::TypeText {
            text: "confirm python setup\n".into(),
        },
        ActionBlockStep::PressKey {
            chord: vec!["Enter".into()],
        },
    ])
    .unwrap();
    let block_result = submit(&handle, Update::Block(block)).await;
    assert_eq!(
        block_result,
        ResultMsg::Block(BlockOutcome::Completed { completed_steps: 3 })
    );
    assert!(!io.applied.lock().unwrap().is_empty());

    // Default Standard tier still prompts on Enter.
    let (_std_io, std_handle) =
        start_with_local_decider(ExecutionMode::Standard, AutonomyTier::Standard, true).await;
    let std_enter = submit(
        &std_handle,
        Update::Ready(Action::Key {
            chord: vec!["Enter".into()],
        }),
    )
    .await;
    assert!(matches!(std_enter, ResultMsg::Nack { .. }));
    assert_eq!(
        std_handle.status().await.unwrap().state,
        SessionState::Reviewing
    );

    // StepConfirm overrides PersonalAutonomous.
    let (_step_io, step_handle) = start_with_local_decider(
        ExecutionMode::StepConfirm,
        AutonomyTier::PersonalAutonomous,
        true,
    )
    .await;
    let step_res = submit(&step_handle, Update::Ready(Action::Text("hello".into()))).await;
    assert!(matches!(step_res, ResultMsg::Nack { .. }));
    assert_eq!(
        step_handle.status().await.unwrap().state,
        SessionState::Reviewing
    );
}

#[tokio::test]
async fn personal_autonomous_requires_confirmation_for_protected_user_risk_actions() {
    for update in [
        Update::Ready(Action::Key {
            chord: vec!["Delete".into()],
        }),
        Update::Ready(Action::Text("winget install Git.Git".into())),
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
            target: Target::Query("Purchase".into()),
            button: MouseButton::Left,
            count: 1,
        }),
        Update::Ready(Action::Text("git push origin main".into())),
    ] {
        let (io, handle) = start_with_local_decider(
            ExecutionMode::Standard,
            AutonomyTier::PersonalAutonomous,
            true,
        )
        .await;
        let result = submit(&handle, update.clone()).await;
        assert!(
            matches!(result, ResultMsg::Nack { .. }),
            "expected review Nack for {update:?}, got {result:?}"
        );
        assert_eq!(
            handle.status().await.unwrap().state,
            SessionState::Reviewing
        );
        assert!(io.applied.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn security_critical_actions_are_hard_blocked_across_all_tiers() {
    let block_with_secret = Update::Block(
        ActionBlock::new(vec![
            ActionBlockStep::TypeText {
                text: "echo ok".into(),
            },
            ActionBlockStep::TypeText {
                text: "echo $env:GEMINI_API_KEY".into(),
            },
        ])
        .unwrap(),
    );

    for (mode, tier) in [
        (ExecutionMode::Standard, AutonomyTier::PersonalAutonomous),
        (ExecutionMode::StepConfirm, AutonomyTier::PersonalAutonomous),
        (ExecutionMode::Standard, AutonomyTier::Standard),
    ] {
        for update in [
            Update::Ready(Action::Text(
                "reg add HKLM\\SYSTEM\\CurrentControlSet\\Control\\CI\\Policy /v VerifiedAndReputablePolicyState /d 0".into(),
            )),
            Update::Ready(Action::Text("Set-MpPreference -DisableRealtimeMonitoring $true".into())),
            Update::Ready(Action::Text("diskpart".into())),
            block_with_secret.clone(),
        ] {
            let (io, handle) = start_with_local_decider(mode, tier, true).await;
            let result = submit(&handle, update.clone()).await;
            assert!(
                matches!(result, ResultMsg::Failed(ref msg) if msg.contains("Blocked security-critical operation")),
                "expected hard block for {update:?} under ({mode:?}, {tier:?}), got {result:?}"
            );
            assert_ne!(handle.status().await.unwrap().state, SessionState::Reviewing);
            assert!(io.applied.lock().unwrap().is_empty());
        }
    }
}
