---
name: deskdive
description: Install DeskDive v0.4+, verify desktop readiness, connect DeskDive MCP tools into Claude Code, Codex, OpenCode, or Cursor, and configure model providers without touching existing host settings.
---

# DeskDive Setup and Integration

Install the single-binary `deskdive` runtime (`~14–18 MB`, Linux/macOS/Windows), verify host readiness with `deskdive doctor --json`, and attach DeskDive's desktop tools non-destructively to your coding agent host.

## 1. Install the binary

Choose the command for the user's operating system:

- **Linux or macOS** (Linux release archives include `--features wayland`):
  ```sh
  curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh
  ```
- **Windows (PowerShell)**:
  ```powershell
  irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
  ```
- **From source with Cargo** (Rust 1.89+; add `--features wayland` on Linux if needed):
  ```sh
  cargo install --locked --git https://github.com/lymvista/DeskDive
  ```

After installation, ensure the install directory (`~/.local/bin` on Linux/macOS, `%LOCALAPPDATA%\DeskDive\bin` on Windows) is on `PATH`. On KDE Plasma Wayland, run `deskdive register` once so KWin authorizes `ScreenShot2`.

## 2. Check readiness

Run the machine-readable diagnostic report first:

```sh
deskdive doctor --json
```

If any check fails, apply the single-line `fix` command returned in that entry (for example, granting macOS Screen Recording/Accessibility permissions, installing Linux audio tools, or saving API keys via `deskdive credential set <name>` over stdin instead of putting secrets in git or CLI flags).

## 3. Connect DeskDive to a coding agent (non-destructive)

Prefer the built-in `connect` command so DeskDive writes only its own entry:

```sh
deskdive connect claude-code   # or: codex | opencode | cursor
```

To inspect or wire manually instead, print the resolved stdio configuration snippet:

```sh
deskdive mcp --print-config
```

- **OpenCode**: add the printed `deskdive` block under `"mcp": { "servers": ... }`
- **Claude Code (`.mcp.json`) / Cursor (`.cursor/mcp.json`)**: `"mcpServers": { "deskdive": { "command": "<printed_binary_path>", "args": ["mcp"] } }`
- **Codex (`~/.codex/config.toml`)**: `[mcp_servers.deskdive]` with `command = "<printed_binary_path>"` and `args = ["mcp"]`

To remove the registration later: `deskdive disconnect <host>`.

Rules when editing host configs:
- Keep existing providers, models, and credentials untouched.
- Never overwrite global environment variables such as `ANTHROPIC_BASE_URL` or `OPENAI_BASE_URL`.
- Quote or array-encode the resolved executable path so paths with spaces work cleanly.

## 4. Configure models and run DeskDive

DeskDive uses `deskdive.toml` (`version = 1`) with 5 swappable roles (`speech`, `brain`, `decide`, `motor`, `verify`). Only `brain` is required for standalone sessions; MCP callers supply their own reasoning loop. Legacy `v0.3` configs load automatically and can be previewed with `deskdive config migrate`.

- Terminal console & 3-step setup wizard: `deskdive ui`
- Add a provider and assign a role from CLI (explicit `--model` required for generic endpoints like `openai-compat`, `anthropic`, `gemini-http`, `ollama`, `openai-transcribe`):
  ```sh
  deskdive provider add my_api --kind openai-compat --endpoint https://api.example.com/v1 --model <model-id> --api-key-env OPENAI_API_KEY
  deskdive provider route brain my_api
  ```
- Store a secret privately via stdin (never as a CLI argument): `printf '%s\n' "$KEY" | deskdive credential set work`
- Standalone session: `deskdive run` (voice + screen) or `deskdive run --text-only`
- Resident daemon & session control: `deskdive daemon start|status|stop`, `deskdive session status|pause|resume|stop|reset`
- Local ACP uplinks (auto-detected CLIs like `qwen`, `gemini`, `claude-agent-acp`, `codex-acp`, `qodercli`): `deskdive uplink list`
- Benchmarks: `deskdive bench --output runs/local --json`

## 5. Safety behavior

Physical mouse or keyboard input pauses automation immediately. Double `Escape` or clicking `Stop` halts the session. Risky clicks wait in `Reviewing` until a user clicks `Confirm` on the local desktop overlay; MCP callers cannot approve or bypass it. On native Wayland backends that cannot verify physical input origin, confirmation cards return `Unavailable` (fail-closed).
