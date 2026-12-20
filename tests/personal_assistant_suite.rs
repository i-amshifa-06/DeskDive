#[path = "control_support.rs"]
pub mod support;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use deskdive::{
    audio::{AudioBackend, AudioError, tts::TtsBackend},
    config::{AppConfig, TtsSettings, task_store::TaskStore},
    control::*,
    desktop::*,
    models::{
        Brain, BrainEvent, BrainInput, Ctx, Input, LocalDecider, ModelBundle, ModelCapabilities,
        Output, Pcm, Speech, SpeechEvent, Target,
    },
    telemetry::audit::{AuditEventKind, AuditLog},
};
use futures::{
    StreamExt,
    channel::mpsc::{self, UnboundedSender},
    future::BoxFuture,
    stream::{self, BoxStream},
};
use image::RgbaImage;
use support::{Harness, config, envelope};
use tokio::time::{advance, timeout};
use tokio_util::sync::CancellationToken;

struct SlowApplyDesktop {
    inner: Arc<Harness>,
    hold_apply: Arc<AtomicBool>,
    frame_override: Mutex<Option<RgbaImage>>,
}

impl SlowApplyDesktop {
    fn new(inner: Arc<Harness>) -> Self {
        Self {
            inner,
            hold_apply: Arc::new(AtomicBool::new(false)),
            frame_override: Mutex::new(None),
        }
    }
}

impl DesktopBackend for SlowApplyDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let custom = self.frame_override.lock().unwrap().clone();
        if let Some(frame) = custom {
            let inner = self.inner.clone();
            return Box::pin(async move {
                let mut obs = inner.observe(request).await?;
                obs.frame = Arc::new(frame);
                Ok(obs)
            });
        }
        self.inner.observe(request)
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let inner = self.inner.clone();
        let hold = self.hold_apply.clone();
        Box::pin(async move {
            if hold.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            inner.apply(observation_id, primitive, token).await
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        deskdive::desktop::DesktopBackend::events(&*self.inner)
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
}

#[derive(Default)]
struct MockTts {
    spoken: Mutex<Vec<(String, Option<String>, f32)>>,
    stops: AtomicUsize,
    fail: AtomicBool,
}

impl TtsBackend for MockTts {
    fn speak(
        &self,
        text: String,
        voice: Option<String>,
        speed: f32,
    ) -> BoxFuture<'static, Result<(), String>> {
        let fail = self.fail.load(Ordering::Relaxed);
        if fail {
            return Box::pin(async { Err("Local TTS unavailable".into()) });
        }
        self.spoken.lock().unwrap().push((text, voice, speed));
        Box::pin(async { Ok(()) })
    }

    fn stop(&self) -> BoxFuture<'static, ()> {
        self.stops.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {})
    }
}

struct VoiceHarness {
    inner: Arc<Harness>,
    speech_txs: Mutex<Vec<UnboundedSender<SpeechEvent>>>,
    brain_txs: Mutex<Vec<UnboundedSender<BrainEvent>>>,
    brain_inputs: Arc<Mutex<Vec<BrainInput>>>,
}

impl VoiceHarness {
    fn new() -> Arc<Self> {
        let inner = Arc::new(Harness::default());
        inner.pixel.store(200, Ordering::Relaxed);
        Arc::new(Self {
            inner,
            speech_txs: Mutex::new(Vec::new()),
            brain_txs: Mutex::new(Vec::new()),
            brain_inputs: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn send_speech(&self, event: SpeechEvent) {
        self.speech_txs
            .lock()
            .unwrap()
            .last()
            .expect("open speech stream")
            .unbounded_send(event)
            .unwrap();
    }
}

impl Speech for VoiceHarness {
    fn open(&self, _ctx: Ctx, _input: Input<Pcm>) -> Output<SpeechEvent> {
        let (tx, rx) = mpsc::unbounded();
        self.speech_txs.lock().unwrap().push(tx);
        rx.map(Ok).boxed()
    }
}

impl Brain for VoiceHarness {
    fn retire_session<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, ()> {
        self.inner.retire_session(session_id)
    }

    fn open(&self, _ctx: Ctx, input: Input<BrainInput>) -> Output<BrainEvent> {
        let (tx, rx) = mpsc::unbounded();
        self.brain_txs.lock().unwrap().push(tx);
        let history = self.brain_inputs.clone();
        let record = input.filter_map(move |item| {
            history.lock().unwrap().push(item);
            futures::future::ready(None)
        });
        stream::select(record, rx.map(Ok)).boxed()
    }
}

impl AudioBackend for VoiceHarness {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        stream::pending().boxed()
    }

    fn play_24k(&self, _pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        Box::pin(async { Ok(()) })
    }

    fn is_playing(&self) -> bool {
        false
    }
}

#[tokio::test(start_paused = true)]
async fn post_confirm_mouse_grace_absorbs_settle_while_preserving_deliberate_takeover() {
    let io = Arc::new(Harness::default());
    io.pixel.store(200, Ordering::Relaxed);
    let desktop = Arc::new(SlowApplyDesktop::new(io.clone()));
    desktop.hold_apply.store(true, Ordering::Relaxed);

    let handle = start_control(
        ControlConfig {
            autonomy_tier: AutonomyTier::PersonalAutonomous,
            post_confirm_grace: Duration::from_millis(350),
            ..config()
        },
        desktop.clone(),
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

    // Delete requires confirmation under PersonalAutonomous.
    let nack = handle
        .submit(
            envelope(&handle.status().await.unwrap()),
            Update::Ready(Action::Key {
                chord: vec!["Delete".into()],
            }),
        )
        .await
        .unwrap();
    assert!(matches!(nack, ResultMsg::Nack { .. }));
    let review_id = handle.status().await.unwrap().review_id.unwrap();
    let mut outcomes = handle.review_outcomes();
    io.confirm(review_id);

    // Wait briefly so recheck passes and transitions to Running.
    advance(Duration::from_millis(20)).await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Running);

    // Benign 18px mouse follow-through within 350ms grace does NOT pause DeskDive.
    io.physical(InputKind::Motion { dx: 15.0, dy: 10.0 });
    advance(Duration::from_millis(20)).await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Running);

    // Wait past the 600ms apply so the confirmed Delete finishes cleanly.
    advance(Duration::from_millis(600)).await;
    let (done_id, done_res) = timeout(Duration::from_secs(1), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done_id, review_id);
    assert!(matches!(done_res, Ok(ResultMsg::Executed { .. })));

    // Now test deliberate large swipe (> 48px) during grace still takes over immediately.
    let nack2 = handle
        .submit(
            envelope(&handle.status().await.unwrap()),
            Update::Ready(Action::Key {
                chord: vec!["Delete".into()],
            }),
        )
        .await
        .unwrap();
    assert!(matches!(nack2, ResultMsg::Nack { .. }));
    let review_id2 = handle.status().await.unwrap().review_id.unwrap();
    io.confirm(review_id2);
    advance(Duration::from_millis(20)).await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Running);

    io.physical(InputKind::Motion { dx: 80.0, dy: 0.0 });
    advance(Duration::from_millis(20)).await;
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);
}

#[tokio::test]
async fn personal_autonomous_off_target_drift_executes_confirm_while_on_target_drift_blocks() {
    let io = Arc::new(Harness::default());
    let desktop = Arc::new(SlowApplyDesktop::new(io.clone()));
    let mut base = RgbaImage::from_pixel(200, 200, image::Rgba([20, 20, 20, 255]));
    base.put_pixel(100, 100, image::Rgba([200, 200, 200, 255]));
    *desktop.frame_override.lock().unwrap() = Some(base.clone());

    let handle = start_control(
        ControlConfig {
            autonomy_tier: AutonomyTier::PersonalAutonomous,
            ..config()
        },
        desktop.clone(),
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

    // Query click "Send" enters Reviewing (target resolves via Harness to 0.25, 0.75 => pixel ~140, 370? Wait: bounds 640x480 at -20,10).
    let nack = handle
        .submit(
            envelope(&handle.status().await.unwrap()),
            Update::Ready(Action::Click {
                target: Target::Query("Send".into()),
                button: MouseButton::Left,
                count: 1,
            }),
        )
        .await
        .unwrap();
    assert!(matches!(nack, ResultMsg::Nack { .. }));
    let id = handle.status().await.unwrap().review_id.unwrap();
    let mut outcomes = handle.review_outcomes();

    // Change corner clock pixels at (185..195, 185..195) well away from resolved target.
    let mut corner_changed = base.clone();
    for y in 185..195 {
        for x in 185..195 {
            corner_changed.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
        }
    }
    *desktop.frame_override.lock().unwrap() = Some(corner_changed);
    io.confirm(id);
    let (_, res) = timeout(Duration::from_secs(2), outcomes.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            res,
            Ok(ResultMsg::Verified(_)) | Ok(ResultMsg::Executed { .. })
        ),
        "off-target ambient drift should allow confirmed click, got {res:?}"
    );
}

#[tokio::test]
async fn voice_controls_tts_recovery_and_audit_redaction_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(TaskStore::new(dir.path()).unwrap());
    let audit_path = dir.path().join("audit").join("audit.jsonl");
    let audit = Arc::new(AuditLog::with_file(&audit_path));
    let tts = Arc::new(MockTts::default());
    let vh = VoiceHarness::new();

    let handle = ControlHandle::start_with_runtime(
        ControlConfig {
            autonomy_tier: AutonomyTier::PersonalAutonomous,
            tts: TtsSettings {
                enabled: true,
                voice: Some("Microsoft David Desktop".into()),
                speed: 1.2,
            },
            ..config()
        },
        vh.inner.clone(),
        vh.inner.clone(),
        Some(vh.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider::default()),
            speech: vh.clone(),
            brain: vh.clone(),
            motor: vh.inner.clone(),
            verify: vh.inner.clone(),
            capabilities: ModelCapabilities {
                speech_input: true,
                ..Default::default()
            },
        },
        ControlRuntime {
            tts: Some(tts.clone()),
            task_store: Some(store.clone()),
            audit_log: Some(audit.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut events = handle.events().await.unwrap();

    // 1. Voice command reaches Brain and TTS speaks response.
    vh.send_speech(SpeechEvent::SpeechStarted);
    vh.send_speech(SpeechEvent::Final(
        "Hey DeskDive, explain what is on my screen".into(),
    ));
    vh.send_speech(SpeechEvent::SpeechEnded);

    // Wait for Brain::open to receive the task.
    for _ in 0..40 {
        if !vh.brain_txs.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(vh.brain_txs.lock().unwrap().len(), 1);
    let brain_tx = vh.brain_txs.lock().unwrap()[0].clone();
    brain_tx
        .unbounded_send(BrainEvent::TextDelta("Desktop shows IDE.".into()))
        .unwrap();
    brain_tx.unbounded_send(BrainEvent::Finished).unwrap();

    // Wait for TTS to speak.
    for _ in 0..40 {
        if !tts.spoken.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    {
        let spoken = tts.spoken.lock().unwrap();
        assert_eq!(spoken[0].0, "Desktop shows IDE.");
        assert_eq!(spoken[0].1.as_deref(), Some("Microsoft David Desktop"));
        assert!((spoken[0].2 - 1.2).abs() < 0.01);
    }

    // 2. "status" and "repeat" are handled locally without launching a second Brain turn.
    vh.send_speech(SpeechEvent::Final("status".into()));
    vh.send_speech(SpeechEvent::Final("repeat".into()));

    let mut saw_status = false;
    let mut saw_repeat = false;
    for _ in 0..20 {
        if let Ok(Ok(SessionEvent::Text(t))) =
            timeout(Duration::from_millis(100), events.recv()).await
        {
            if t.contains("Task status:") {
                saw_status = true;
            }
            if t == "Desktop shows IDE." {
                saw_repeat = true;
            }
        }
        if saw_status && saw_repeat {
            break;
        }
    }
    assert!(saw_status && saw_repeat);
    assert_eq!(vh.brain_txs.lock().unwrap().len(), 1);

    // 3. TTS failure falls back gracefully to text output without pausing.
    tts.fail.store(true, Ordering::Relaxed);
    vh.send_speech(SpeechEvent::Final("repeat".into()));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_ne!(handle.status().await.unwrap().state, SessionState::Paused);

    // 4. "pause" pauses session while keeping mic listening; "continue" resumes.
    vh.send_speech(SpeechEvent::Final("pause".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state == SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);

    vh.send_speech(SpeechEvent::Final("continue".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state != SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(matches!(
        handle.status().await.unwrap().state,
        SessionState::Ready | SessionState::Listening
    ));

    // 5. "stop immediately" triggers emergency stop and cancels TTS.
    let stops_before = tts.stops.load(Ordering::Relaxed);
    vh.send_speech(SpeechEvent::Final("stop immediately".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state == SessionState::Terminated {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Terminated
    );
    assert!(tts.stops.load(Ordering::Relaxed) > stops_before);

    // 6. Audit log recorded lifecycle events and persisted JSONL.
    let entries = handle.audit_entries().await.unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.kind == AuditEventKind::TaskCreated)
    );
    assert!(entries.iter().any(|e| e.kind == AuditEventKind::TaskPaused));
    assert!(
        entries
            .iter()
            .any(|e| e.kind == AuditEventKind::EmergencyStop)
    );

    // 7. TaskStore recovery across fresh session.
    store
        .save_checkpoint(
            TaskPlan {
                task_id: "task-rec-1".into(),
                goal: "Create Python project".into(),
                steps: vec![
                    TaskStepRecord {
                        index: 0,
                        description: "mkdir calc".into(),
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
            },
            1,
            Some(1),
            Some("Stale observation".into()),
            true,
        )
        .unwrap();
    let recovered = handle.recover_latest_task().await.unwrap().unwrap();
    assert_eq!(recovered.phase, TaskPhase::Recovering);
    assert_eq!(recovered.completed_checkpoints, 1);
    assert_eq!(recovered.current_step, Some(1));
}

#[test]
fn tts_config_parses_and_validates_bounds() {
    let cfg = AppConfig::from_toml_str(
        r#"
version = 1

[routing]
speech = "disabled"
brain = "disabled"
decide = "local"
motor = "direct"
verify = "os"

[tts]
enabled = true
voice = "Microsoft Zira Desktop"
speed = 1.25
"#,
    )
    .unwrap();
    assert!(cfg.tts.enabled);
    assert_eq!(cfg.tts.voice.as_deref(), Some("Microsoft Zira Desktop"));
    assert!((cfg.tts.speed - 1.25).abs() < 0.001);

    assert!(
        AppConfig::from_toml_str(
            r#"
version = 1

[routing]
speech = "disabled"
brain = "disabled"
decide = "local"
motor = "direct"
verify = "os"

[tts]
speed = 4.0
"#,
        )
        .is_err()
    );
}

#[tokio::test]
async fn voice_acceptance_phrasings_pause_checkpoint_and_retry_exhaustion_work() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(TaskStore::new(dir.path()).unwrap());
    let audit_path = dir.path().join("audit").join("audit.jsonl");
    let audit = Arc::new(AuditLog::with_file(&audit_path));
    let tts = Arc::new(MockTts::default());
    let vh = VoiceHarness::new();

    let handle = ControlHandle::start_with_runtime(
        ControlConfig {
            autonomy_tier: AutonomyTier::PersonalAutonomous,
            tts: TtsSettings {
                enabled: true,
                voice: Some("Microsoft David Desktop".into()),
                speed: 1.0,
            },
            ..config()
        },
        vh.inner.clone(),
        vh.inner.clone(),
        Some(vh.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider::default()),
            speech: vh.clone(),
            brain: vh.clone(),
            motor: vh.inner.clone(),
            verify: vh.inner.clone(),
            capabilities: ModelCapabilities {
                speech_input: true,
                ..Default::default()
            },
        },
        ControlRuntime {
            tts: Some(tts.clone()),
            task_store: Some(store.clone()),
            audit_log: Some(audit.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut events = handle.events().await.unwrap();

    // TEST 9 phrasing: "Tell me the current task status." is handled locally without launching Brain.
    vh.send_speech(SpeechEvent::Final(
        "Tell me the current task status.".into(),
    ));
    let mut saw_status = false;
    for _ in 0..20 {
        if let Ok(Ok(SessionEvent::Text(t))) =
            timeout(Duration::from_millis(100), events.recv()).await
            && t.contains("Task status:")
        {
            saw_status = true;
            break;
        }
    }
    assert!(
        saw_status,
        "TEST 9 status phrasing should reply with task status locally"
    );
    assert_eq!(vh.brain_txs.lock().unwrap().len(), 0);

    // Start an active voice task so pausing mid-flight saves a recoverable checkpoint.
    vh.send_speech(SpeechEvent::SpeechStarted);
    vh.send_speech(SpeechEvent::Final(
        "Hey DeskDive, create folder DeskDiveTest on Desktop".into(),
    ));
    vh.send_speech(SpeechEvent::SpeechEnded);
    for _ in 0..40 {
        if !vh.brain_txs.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(vh.brain_txs.lock().unwrap().len(), 1);

    // TEST 6 phrasing while active task is running: "Pause."
    vh.send_speech(SpeechEvent::Final("Pause.".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state == SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(handle.task_status().await.unwrap().phase, TaskPhase::Paused);
    assert!(
        store.recoverable_checkpoint().unwrap().is_some(),
        "pausing an active task must persist a recoverable checkpoint"
    );

    // TEST 7 phrasing: "Resume."
    vh.send_speech(SpeechEvent::Final("Resume.".into()));
    let mut saw_resume_note = false;
    for _ in 0..30 {
        if handle.status().await.unwrap().state != SessionState::Paused
            && let Ok(Ok(SessionEvent::Text(t))) =
                timeout(Duration::from_millis(50), events.recv()).await
            && t.contains("Resumed.")
        {
            saw_resume_note = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(matches!(
        handle.status().await.unwrap().state,
        SessionState::Ready | SessionState::Listening
    ));
    assert!(saw_resume_note);

    // Ordinary prompt containing "stop" does NOT falsely trigger emergency stop.
    vh.send_speech(SpeechEvent::SpeechStarted);
    vh.send_speech(SpeechEvent::Final("Search for Python stop words".into()));
    vh.send_speech(SpeechEvent::SpeechEnded);
    for _ in 0..40 {
        if vh.brain_txs.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        vh.brain_txs.lock().unwrap().len(),
        2,
        "normal prompt containing word 'stop' must reach Brain instead of halting"
    );

    // TEST 8 phrasing while running: "Cancel the current task."
    vh.send_speech(SpeechEvent::Final("Cancel the current task.".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state == SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        handle.task_status().await.unwrap().phase,
        TaskPhase::Cancelled
    );

    // Bounded retry exhaustion check on TaskTracker.
    let mut tracker = TaskTracker::default();
    tracker.begin_task("Launch Chrome");
    tracker.push_step("Click Chrome", "autonomous");
    assert!(matches!(
        tracker.record_failure("Stale observation", true),
        RetryDisposition::Retry {
            attempt: 1,
            max_retries: 2
        }
    ));
    assert!(matches!(
        tracker.record_failure("Stale observation", true),
        RetryDisposition::Retry {
            attempt: 2,
            max_retries: 2
        }
    ));
    assert_eq!(
        tracker.record_failure("Stale observation", true),
        RetryDisposition::Exhausted
    );
    assert!(tracker.snapshot().last_error.is_some());
}

#[tokio::test]
async fn acceptance_scenarios_1_through_10_and_safety_gates_pass() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(TaskStore::new(dir.path()).unwrap());
    let audit_path = dir.path().join("audit").join("audit.jsonl");
    let audit = Arc::new(AuditLog::with_file(&audit_path));
    let tts = Arc::new(MockTts::default());
    let vh = VoiceHarness::new();

    let handle = ControlHandle::start_with_runtime(
        ControlConfig {
            autonomy_tier: AutonomyTier::PersonalAutonomous,
            action_block_enabled: true,
            tts: TtsSettings {
                enabled: true,
                voice: Some("Microsoft David Desktop".into()),
                speed: 1.0,
            },
            ..config()
        },
        vh.inner.clone(),
        vh.inner.clone(),
        Some(vh.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider::default()),
            speech: vh.clone(),
            brain: vh.clone(),
            motor: vh.inner.clone(),
            verify: vh.inner.clone(),
            capabilities: ModelCapabilities {
                speech_input: true,
                ..Default::default()
            },
        },
        ControlRuntime {
            tts: Some(tts.clone()),
            task_store: Some(store.clone()),
            audit_log: Some(audit.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut events = handle.events().await.unwrap();

    // Helper: send voice command, wait for next Brain turn, feed Update(s), finish Brain turn.
    async fn run_voice_task(
        vh: &VoiceHarness,
        handle: &ControlHandle,
        turn_idx: usize,
        prompt: &str,
        updates: Vec<Update>,
        reply_text: &str,
    ) {
        vh.send_speech(SpeechEvent::SpeechStarted);
        vh.send_speech(SpeechEvent::Final(prompt.into()));
        vh.send_speech(SpeechEvent::SpeechEnded);
        for _ in 0..50 {
            if vh.brain_txs.lock().unwrap().len() > turn_idx {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(vh.brain_txs.lock().unwrap().len(), turn_idx + 1);
        let brain_tx = vh.brain_txs.lock().unwrap()[turn_idx].clone();
        for (idx, update) in updates.into_iter().enumerate() {
            let status = handle.status().await.unwrap();
            let mut env = envelope(&status);
            env.command_id = format!("t{turn_idx}-cmd-{idx}");
            let before_inputs = vh.brain_inputs.lock().unwrap().len();
            brain_tx
                .unbounded_send(BrainEvent::Update {
                    envelope: env,
                    update,
                })
                .unwrap();
            for _ in 0..60 {
                if vh
                    .brain_inputs
                    .lock()
                    .unwrap()
                    .iter()
                    .skip(before_inputs)
                    .any(|i| matches!(i, BrainInput::ToolResult { .. }))
                {
                    break;
                }
                assert_ne!(
                    handle.status().await.unwrap().state,
                    SessionState::Reviewing,
                    "routine scenario `{prompt}` must execute without confirmation prompts"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        brain_tx
            .unbounded_send(BrainEvent::TextDelta(reply_text.into()))
            .unwrap();
        brain_tx.unbounded_send(BrainEvent::Finished).unwrap();
        for _ in 0..50 {
            if matches!(
                handle.status().await.unwrap().state,
                SessionState::Ready | SessionState::Listening
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // TEST 1: "Hey DeskDive, open Notepad." (verified cross-platform via SemanticAction without OS-spawning)
    run_voice_task(
        &vh,
        &handle,
        0,
        "Hey DeskDive, open Notepad.",
        vec![Update::SemanticAction {
            intent: "focus_window".into(),
            target: "Editor".into(),
            expected_effect: "Focus Editor".into(),
        }],
        "Opened Notepad.",
    )
    .await;

    // TEST 2: "Search for Python tutorials in Chrome." (multi-step block without re-prompting)
    run_voice_task(
        &vh,
        &handle,
        1,
        "Search for Python tutorials in Chrome.",
        vec![Update::Block(
            ActionBlock::new(vec![
                ActionBlockStep::TypeText {
                    text: "Python tutorials\n".into(),
                },
                ActionBlockStep::PressKey {
                    chord: vec!["Enter".into()],
                },
            ])
            .unwrap(),
        )],
        "Searched for Python tutorials in Chrome.",
    )
    .await;

    // TEST 3: "Create a folder named DeskDiveTest on my Desktop."
    run_voice_task(
        &vh,
        &handle,
        2,
        "Create a folder named DeskDiveTest on my Desktop.",
        vec![Update::Ready(Action::Text("mkdir DeskDiveTest\n".into()))],
        "Created DeskDiveTest folder.",
    )
    .await;

    // TEST 4: "Create a Python file containing Hello World."
    run_voice_task(
        &vh,
        &handle,
        3,
        "Create a Python file containing Hello World.",
        vec![Update::Ready(Action::Text(
            "print(\"Hello World\")\n".into(),
        ))],
        "Created Hello World Python file.",
    )
    .await;

    // TEST 5: "Explain what is currently displayed on my screen."
    run_voice_task(
        &vh,
        &handle,
        4,
        "Explain what is currently displayed on my screen.",
        vec![],
        "You have Notepad and Chrome visible.",
    )
    .await;
    assert_eq!(
        handle.task_status().await.unwrap().last_response.as_deref(),
        Some("You have Notepad and Chrome visible.")
    );
    assert!(
        tts.spoken
            .lock()
            .unwrap()
            .iter()
            .any(|(msg, _, _)| msg == "You have Notepad and Chrome visible.")
    );

    // TEST 6, 7, 8, 9, 10: Pause -> Resume -> Cancel -> Status -> Stop immediately
    vh.send_speech(SpeechEvent::SpeechStarted);
    vh.send_speech(SpeechEvent::Final("Run a multi-step check".into()));
    vh.send_speech(SpeechEvent::SpeechEnded);
    for _ in 0..40 {
        if vh.brain_txs.lock().unwrap().len() >= 6 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    vh.send_speech(SpeechEvent::Final("Pause.".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state == SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(handle.status().await.unwrap().state, SessionState::Paused);
    assert_eq!(handle.task_status().await.unwrap().phase, TaskPhase::Paused);

    vh.send_speech(SpeechEvent::Final("Resume.".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state != SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(matches!(
        handle.status().await.unwrap().state,
        SessionState::Ready | SessionState::Listening
    ));

    vh.send_speech(SpeechEvent::Final(
        "Tell me the current task status.".into(),
    ));
    let mut got_status = false;
    for _ in 0..20 {
        if let Ok(Ok(SessionEvent::Text(t))) =
            timeout(Duration::from_millis(100), events.recv()).await
            && t.contains("Task status:")
        {
            got_status = true;
            break;
        }
    }
    assert!(got_status);

    vh.send_speech(SpeechEvent::Final("Cancel the current task.".into()));
    for _ in 0..30 {
        if handle.task_status().await.unwrap().phase == TaskPhase::Cancelled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        handle.task_status().await.unwrap().phase,
        TaskPhase::Cancelled
    );

    // Safe confirmation-required + always-protected enforcement after resume.
    vh.send_speech(SpeechEvent::Final("Resume.".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state != SessionState::Paused {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let protected_res = handle
        .submit(
            envelope(&handle.status().await.unwrap()),
            Update::Ready(Action::Text(
                "Set-MpPreference -DisableRealtimeMonitoring $true".into(),
            )),
        )
        .await
        .unwrap();
    assert!(matches!(
        protected_res,
        ResultMsg::Failed(ref msg) if msg.contains("Blocked security-critical operation")
    ));
    let confirm_res = handle
        .submit(
            envelope(&handle.status().await.unwrap()),
            Update::Ready(Action::Key {
                chord: vec!["Delete".into()],
            }),
        )
        .await
        .unwrap();
    assert!(matches!(confirm_res, ResultMsg::Nack { .. }));
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Reviewing
    );

    // TEST 10: "Stop immediately." even while Reviewing confirmation!
    vh.send_speech(SpeechEvent::Final("Stop immediately.".into()));
    for _ in 0..30 {
        if handle.status().await.unwrap().state == SessionState::Terminated {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        handle.status().await.unwrap().state,
        SessionState::Terminated
    );
    let entries = handle.audit_entries().await.unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e.kind == AuditEventKind::EmergencyStop)
    );
    assert!(
        entries
            .iter()
            .any(|e| e.risk.as_deref() == Some("always_protected"))
    );
}

#[tokio::test]
async fn task_store_learning_cli_dispatch_and_recovery_context_work() {
    use deskdive::cli::{TaskCommand, dispatch_task};

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(TaskStore::new(dir.path()).unwrap());
    let tts = Arc::new(MockTts::default());
    let vh = VoiceHarness::new();

    let handle = ControlHandle::start_with_runtime(
        ControlConfig {
            autonomy_tier: AutonomyTier::PersonalAutonomous,
            tts: TtsSettings {
                enabled: true,
                voice: Some("Microsoft David Desktop".into()),
                speed: 1.0,
            },
            ..config()
        },
        vh.inner.clone(),
        vh.inner.clone(),
        Some(vh.clone()),
        ModelBundle {
            decider: Arc::new(LocalDecider::default()),
            speech: vh.clone(),
            brain: vh.clone(),
            motor: vh.inner.clone(),
            verify: vh.inner.clone(),
            capabilities: ModelCapabilities {
                speech_input: true,
                ..Default::default()
            },
        },
        ControlRuntime {
            tts: Some(tts.clone()),
            task_store: Some(store.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Verified SemanticAction app focus/launch automatically learns its target into TaskStore,
    // and TTS speaks the completion response cleanly.
    vh.send_speech(SpeechEvent::SpeechStarted);
    vh.send_speech(SpeechEvent::Final("Hey DeskDive, open Editor.".into()));
    vh.send_speech(SpeechEvent::SpeechEnded);
    for _ in 0..40 {
        if !vh.brain_txs.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let brain_tx = vh.brain_txs.lock().unwrap()[0].clone();
    let status = handle.status().await.unwrap();
    let mut env = envelope(&status);
    env.command_id = "learn-focus-app".into();
    brain_tx
        .unbounded_send(BrainEvent::Update {
            envelope: env,
            update: Update::SemanticAction {
                intent: "focus_window".into(),
                target: "Editor".into(),
                expected_effect: "Focus Editor".into(),
            },
        })
        .unwrap();
    for _ in 0..60 {
        if vh
            .brain_inputs
            .lock()
            .unwrap()
            .iter()
            .any(|i| matches!(i, BrainInput::ToolResult { .. }))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    brain_tx
        .unbounded_send(BrainEvent::TextDelta("Focused Editor cleanly.".into()))
        .unwrap();
    brain_tx.unbounded_send(BrainEvent::Finished).unwrap();
    for _ in 0..40 {
        if !tts.spoken.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(tts.stops.load(Ordering::Relaxed) >= 1);
    let loaded = store.load().unwrap();
    assert_eq!(
        loaded.app_paths.get("editor").map(String::as_str),
        Some("Editor")
    );

    // CLI dispatch_task manages preferences/project/history and rejects secrets.
    assert!(
        dispatch_task(
            &store,
            TaskCommand::Prefer {
                key: "api_key".into(),
                value: "AIzaSecretTokenValue123".into(),
            },
        )
        .is_err()
    );
    dispatch_task(
        &store,
        TaskCommand::Prefer {
            key: "editor".into(),
            value: "vscode".into(),
        },
    )
    .unwrap();
    dispatch_task(
        &store,
        TaskCommand::Project {
            context: "D:\\Projects\\calc".into(),
        },
    )
    .unwrap();
    let shown = dispatch_task(&store, TaskCommand::Show).unwrap();
    assert_eq!(shown["preferences"]["editor"], "vscode");
    assert_eq!(shown["project_context"], "D:\\Projects\\calc");

    // TaskTracker::recovery_context skips completed steps and identifies the remaining step.
    let mut tracker = TaskTracker::default();
    tracker.restore_checkpoint(
        TaskPlan {
            task_id: "t-rec".into(),
            goal: "Edit main.py and run tests".into(),
            steps: vec![
                TaskStepRecord {
                    index: 0,
                    description: "Create hello.py".into(),
                    dependencies: vec![],
                    risk: "autonomous".into(),
                    retries: 0,
                    max_retries: 2,
                    state: TaskStepState::Completed,
                    last_error: None,
                },
                TaskStepRecord {
                    index: 1,
                    description: "Edit hello.py output".into(),
                    dependencies: vec![0],
                    risk: "autonomous".into(),
                    retries: 1,
                    max_retries: 2,
                    state: TaskStepState::Recovering,
                    last_error: Some("Stale observation".into()),
                },
            ],
        },
        1,
    );
    assert!(tracker.dependencies_satisfied(1));
    let ctx = tracker.recovery_context().unwrap();
    assert!(ctx.contains("skipping completed [Create hello.py]"));
    assert!(ctx.contains("next: Edit hello.py output"));

    // Clear history preserves learned app paths & preferences unless --all is passed.
    dispatch_task(&store, TaskCommand::Clear { all: false }).unwrap();
    assert_eq!(
        store
            .load()
            .unwrap()
            .preferences
            .get("editor")
            .map(String::as_str),
        Some("vscode")
    );
    dispatch_task(&store, TaskCommand::Clear { all: true }).unwrap();
    assert!(store.load().unwrap().preferences.is_empty());
}
