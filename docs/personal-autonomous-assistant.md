# Personal Autonomous Mode, Task Recovery & Local TTS

DeskDive keeps `autonomy_tier = "standard"` and `[tts] enabled = false` as defaults for strict backwards compatibility.

## Opt-In Configuration (`deskdive.toml`)

```toml
[control]
execution_mode = "standard"
autonomy_tier = "personal_autonomous"
review_timeout_secs = 30
action_block_enabled = true

[tts]
enabled = true
voice = "Microsoft David Desktop" # optional platform voice name
speed = 1.0                       # clamped to [0.5, 2.0]
```

### Tiered Action Risk Policy
- **Routine (`Autonomous`):** Window focus, non-destructive mouse/pointer movement and clicks, ordinary text entry, navigation, and low-risk `ActionBlock` sequences execute without repeated confirmation prompts once `personal_autonomous` is opted in. `execution_mode = "step_confirm"` still enforces per-step review.
- **Confirmation Required (`ConfirmationRequired`):** Installing software, changing OS settings, elevated commands, sending messages/emails, git pushes/uploads, deletions (`Delete`), and financial operations always freeze for local user approval (`Confirm`) with optional `review_timeout_secs`.
- **Always Protected (`AlwaysProtected`):** Disabling OS security protections (e.g., Smart App Control / Windows Defender), exposing credentials/API keys, or destructive disk operations (`format`/`diskpart`/`mkfs` on block devices) are hard-blocked across all tiers and recorded in the redacted `audit/audit.jsonl` log.

## Voice Controls & Local TTS
During active sessions, spoken commands support deterministic `Pause`, `Resume` / `Continue`, `Cancel`, `Status`, `Repeat`, and `Stop` / `Stop immediately` (emergency stop). When `[tts] enabled = true`, Windows uses `System.Speech` and Linux uses `espeak-ng`, interrupting playback immediately on pause or emergency stop and falling back cleanly to text if TTS fails.

## Persistent Task Memory (`deskdive task`)
`TaskStore` persists recent task outcomes, non-secret preferences, learned application names/paths, project context, and recoverable checkpoints in `<config_dir>/tasks/store.json` (secret-filtered):
- `deskdive task show`
- `deskdive task prefer <key> <value>`
- `deskdive task app-path <app> <path>`
- `deskdive task project <context>`
- `deskdive task clear [--all]`

## Configuration Migration & Rollback From `v0.4.0`
Because `v0.4.0` rejects unknown fields (`#[serde(deny_unknown_fields)]`), add `autonomy_tier`, `review_timeout_secs`, and `[tts]` **only after** upgrading to a version supporting these fields:
1. Back up `deskdive.toml` first.
2. Add the new `[control]` and `[tts]` fields and run `deskdive config show --config <path>`.
3. To roll back to `v0.4.0`, restore the backed-up `deskdive.toml` before launching `v0.4.0`.
