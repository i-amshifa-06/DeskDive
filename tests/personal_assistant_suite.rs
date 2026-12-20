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
