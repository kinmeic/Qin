# qin

> Use natural language to operate Linux, macOS, and OpenWrt from the command line—without memorizing commands or flags.

`qin` is a Rust-powered command-line AI agent that turns plain-language requests into safe, visible actions on your computer. Ask it to inspect files, reorganize directories, edit text, run commands, search the web, or use project knowledge; `qin` plans the work, shows each tool call and command, asks for approval when needed, and returns control to your shell when the task is complete. Use `qin tui` to keep a chat session open in the terminal.

```console
$ qin "Move every file from ./incoming into the current directory"
$ qin "Find the five largest files here and explain what they are"
$ qin fromfile ./task.md
```

## Why qin?

Shells are powerful, but their commands and flags are easy to forget. `qin` lets you describe the outcome you want while keeping the execution local, observable, and subject to explicit safety rules.

- **Natural-language operations** — work with files and commands without recalling exact syntax.
- **Cross-platform CLI** — designed for Linux, macOS, and resource-constrained OpenWrt systems.
- **Visible execution** — tool calls, commands, progress, stdout, stderr, exit codes, and timeouts are shown as they happen.
- **Approval-aware safety** — writes and commands are risk-checked; highly destructive operations always require confirmation.
- **Persistent sessions** — one-shot invocations exit when a task finishes; `qin tui` keeps an interactive session open, and conversation history remains available between runs.
- **Knowledge and memory** — document ingestion, embeddings, and cosine vector search provide project-specific context.
- **Search fallback** — Exa is tried first, then Brave, followed by model-native search when supported.
- **OpenAI-compatible models** — configure your own base URL, model, API key, context window, and compression thresholds.
- **OpenWrt-friendly persistence** — batched writes and a persistent journal reduce frequent SQLite writes on flash storage.

## Quick start

### Build from source

Rust 1.89 or later is required.

```bash
cargo build --release
./target/release/qin init
```

`qin init` creates a configuration file in the platform-appropriate location and prints its absolute path. Edit that file, then provide the API key through the environment variable referenced by `api_key_env`.

```bash
export QIN_API_KEY="your-api-key"
./target/release/qin config check
./target/release/qin "Summarize this project"
```

To install the release binary and supporting files:

```bash
./scripts/install.sh
```

OpenWrt devices vary by CPU architecture, libc, and ABI. Cross-compile for the exact device target first, then use the files under `packaging/openwrt` to build an `opkg` package.

### Prebuilt releases

Tagged releases publish checksummed archives for Linux (`x86_64`, `arm64`), macOS (`x86_64`, Apple Silicon `arm64`), OpenWrt (`x86_64`, `aarch64_cortex-a53`), and Windows x64 (`qin-vVERSION-windows-x86_64.zip`). The Windows ZIP contains `qin.exe`, the README, license, security policy, and an example configuration. OpenWrt releases include native OpenWrt 25.12.6 `apk` v3 packages and legacy `.ipk` packages.

GitHub Actions also builds the Windows x64 ZIP on CI runs. Download `qin-windows-x86_64` from the run's **Artifacts** section; the artifact is retained for 30 days. To add the archive to the current latest release without creating a new release, manually run the `attach Windows x64 to latest release` workflow. It removes the previous Windows executable and refreshes the release checksums and signature as well.

OpenWrt 25.12.6:

```sh
apk add --allow-untrusted ./qin-VERSION-r1_openwrt-25.12.6_aarch64_cortex-a53.apk
# or, on x86_64:
apk add --allow-untrusted ./qin-VERSION-r1_openwrt-25.12.6_x86_64.apk
```

OpenWrt 24.10 or earlier:

```sh
opkg install qin_VERSION-1_aarch64_cortex-a53.ipk
# or
opkg install qin_VERSION-1_x86_64.ipk
```

The `apk` files are produced by the official OpenWrt 25.12.6 SDKs for `mvebu/cortexa53` and `x86/64`; the embedded package architectures are `aarch64_cortex-a53` and `x86_64`. After installing, copy or rename `/etc/qin/config.toml.example` to `/etc/qin/config.toml`, edit it, and run `qin config check`.

## Configuration

Configuration and persistent state use platform-appropriate directories by default:

- Linux user configuration: `${XDG_CONFIG_HOME:-~/.config}/qin/config.toml`
- Linux user data: `${XDG_DATA_HOME:-~/.local/share}/qin/`
- Linux/OpenWrt system configuration: `/etc/qin/config.toml`
- Linux system data: `/var/lib/qin/`
- OpenWrt system data: `/etc/qin/qin.db` by default, so it survives systems where `/var` is tmpfs; set `storage.data_dir` to durable external storage when available
- macOS user configuration and data: platform application-support directories for `qin`

Run `qin config path` and `qin doctor` to see the exact active paths. Use `qin init --system` when you intentionally want a system-wide configuration. When `sudo qin` is invoked from a normal Linux/macOS user session, qin follows `SUDO_UID` and reuses that user's configuration and data directories; it does not require a second configuration. To intentionally use the system profile, pass `--config /etc/qin/config.toml`. An explicitly selected configuration stores its database beside that configuration unless `storage.data_dir` overrides the location.

### Optional Redis session storage

When SQLite is disabled, qin normally keeps the current session in a tmpfs JSON file. If a Redis server is available, qin can store that lightweight session directly in Redis instead:

```toml
[storage]
enabled = false

[storage.redis]
enabled = true
url = "redis://127.0.0.1:6379/0"
key_prefix = "qin"
connect_timeout_ms = 1000
```

For a password or a remote Redis server, keep the URL out of the config file:

```toml
[storage.redis]
enabled = true
url_env = "QIN_REDIS_URL"
key_prefix = "qin"
```

```bash
export QIN_REDIS_URL='redis://:password@127.0.0.1:6379/0'
```

qin verifies the URL and sends `PING` during startup. Both `redis://` and certificate-verified `rediss://` connections are supported. When Redis is reachable, no `qin-session.json` is written. If Redis is unavailable at startup or rejects a session write (for example, because it reached `maxmemory`), qin saves the latest session to the private JSON fallback and continues with it, printing a warning. Redis session storage is intentionally only used when `storage.enabled = false`; enabling SQLite and Redis together is rejected to avoid ambiguous storage semantics. Long-term memory and embeddings still require SQLite storage to be enabled.

The session contains conversation content, so use a private Redis instance with authentication/ACLs and TLS or a protected local network as appropriate. When Redis becomes available, qin compares any outage-time JSON session with the Redis session, migrates the newer state, and removes the obsolete JSON file after Redis accepts it. Invalid or unsupported session data in Redis is reported as an error instead of silently replacing it with a fallback.

Redis locking is local to the machine running qin. If several machines use the same Redis database, configure a unique `key_prefix` for each qin installation; do not use one session key as a concurrent multi-host store.

A generated configuration includes documented defaults. The essential model settings look like this:

```toml
version = 1
default_model = "primary"

[models.primary]
base_url = "https://api.openai.com/v1"
model = "gpt-4.1-mini"
api_key_env = "QIN_API_KEY"
context_window = 128000
max_output_tokens = 8192
supports_native_search = false
# Set true only when the provider/model can emit independent tool calls.
supports_parallel_tools = false

[context]
compact_trigger_ratio = 0.9
```

When a model response ends with `finish_reason=length`, qin automatically continues a non-empty, text-only response up to three times and stores the combined answer as one assistant message. These continuation requests use the same request auditing, cancellation, context-budget, and runtime limits as the initial request. A response truncated during a tool call is rejected before persistence or execution; qin never tries to run partial tool arguments. If this happens, or if three continuations are not enough, increase the active model's `max_output_tokens` and set `context.reserve_output_tokens` to at least that value, within the provider's supported limits.

Qin accepts `max_output_tokens` values up to 393216 (384K), although the provider's own limit may be lower. The default remains 8192 for broad provider compatibility. To match DeepSeek's documented 64K thinking-mode default, explicitly set both `max_output_tokens` and `context.reserve_output_tokens` to 65536. A larger output reservation reduces the available input budget, so `context_window` must still leave room for input, safety reserves, and tool-result headroom.

Keep API keys in environment variables whenever possible instead of storing secrets directly in the configuration file.

Search backends are attempted in the configured order. Disabled providers are skipped, so the following example tries Exa first and Brave second:

```toml
[search]
order = ["exa", "brave", "native"]
max_results = 8
timeout_seconds = 15

[search.exa]
enabled = true
api_key_env = "EXA_API_KEY"

[search.brave]
enabled = true
api_key_env = "BRAVE_API_KEY"

[search.native]
enabled = false
model = "primary"
```

Model-native search is the final fallback. Enable it only when the selected OpenAI-compatible provider supports the Responses API web-search tool, and also set `supports_native_search = true` on that model. Exa and Brave keys should be exported as `EXA_API_KEY` and `BRAVE_API_KEY` respectively.

### Agent execution budget

qin does not stop a live task after a fixed number of model requests. By default it emits a reminder after 24 requests, keeps a hard ceiling of 512 tool calls as a safety and cost bound, and stops after one hour. Request-count and repeated-tool warnings are advisory; the tool-call ceiling and wall-time deadline remain hard limits. Override the defaults in `config.toml`:

```toml
[agent]
warn_after_iterations = 24  # advisory only; legacy max_iterations is accepted as an alias
max_tool_calls = 512         # hard ceiling; valid range is 1..=4096
wall_time_seconds = 3600     # hard deadline; valid range is 1..=86400
```

## Usage

### Help and version

```bash
qin --help
qin <COMMAND> --help
qin --version
```

`qin --help` lists every supported top-level command and global option. Subcommand help shows command-specific arguments.

### Run a task

```bash
qin "Create an archive directory and move all .log files older than 30 days into it"
```

Each ordinary invocation continues the active session, performs the requested work, persists the conversation, and exits.

### Interactive terminal session

Start the chat-style terminal interface with:

```bash
qin tui
```

On Unix, `qin tui` starts or reattaches to a private tmux session on the machine running Qin. If `tmux` is missing, Qin offers to install it through Homebrew on macOS or a supported Linux system package manager. Enter `y` to install and open the TUI automatically. Linux may prompt for administrator authentication. Use the security-updated package supplied by the host distribution. `--yes` still requires a separate answer for installation. `--dry-run` skips installation. If SSH disconnects or you detach with Ctrl+B followed by D, the agent keeps running. Run `qin tui` again on the same host, under the same account, with the same configuration selection and `--dry-run` setting. The terminal displays the retained output and any approval or interactive command still waiting for input. A new connection detaches the previous client.

The hosted TUI keeps the working directory, environment, and startup options from its first launch. Turn and command timeouts continue to run while detached. The live display and pending input are available for the lifetime of the tmux session. After the tmux service stops or the host reboots, Qin can load conversation history from its configured session store. Use `qin tui --local` to run directly in the current terminal. Windows uses the foreground TUI.

Type a request and press Enter. The conversation, tool activity, and approval prompts stay in the TUI. Ordinary shell commands stream their output in the conversation; recognized interactive commands such as `sudo`, `ssh`, and terminal editors temporarily take control of the terminal. Set `interactive=true` for another shell command that must read from the terminal or run a full-screen interface. During terminal handoff, the child inherits terminal stdin, stdout, and stderr; its output appears directly, retains terminal control sequences, and is not captured or redacted by qin. The tool result records its exit status. TUI approval waits respect cancellation and the turn deadline. Streamed command output keeps its original row spacing, and Markdown tables in completed answers are aligned by terminal display width.

Type `/` to browse local commands. Use ↑/↓ to choose, Tab to complete, and Enter to run the completed command. `/status` shows the session, storage backend, working directory, model, context window and approval mode. Escape closes the menu without deleting the draft.

| Keys | Action |
| --- | --- |
| ← / →, Backspace / Delete | Move or delete one displayed character, including combined emoji |
| Home / End or Ctrl+A / Ctrl+E | Jump to the start or end of the current line |
| Ctrl+W / Ctrl+K | Delete the previous word or the text to the end of the line |
| Ctrl+J or Shift+Enter | Insert a line break |
| ↑ / ↓ | Move between lines, then browse recent prompts and return to the draft |
| Ctrl+R | Search the last 100 prompts in this TUI session. Enter restores a match for editing and Esc keeps the draft |
| PgUp / PgDn, Ctrl+L | Scroll the conversation or return to the latest output |

The footer shows approval mode, model, context usage (`CTX`), turn tokens (`USAGE`), status and contextual shortcuts. Smaller terminals prioritize approval mode and status. The header shows machine statistics when space permits. The input grows to seven rows and scrolls with the cursor.

When a command needs approval, review the command in the bottom panel. Use ↑/↓ or PgUp/PgDn to inspect long requests. Enter, Esc or N denies the request. Y allows it once. A is available only for ordinary shell commands and applies to the current task.

Press Shift+Tab to cycle `always → on risk → auto → YOLO → always`. The initial mode follows `permissions.approval`; `--yes` starts in `auto`. `Always` asks even for read-only tools, `on risk` uses the configured risk rules, and `auto` approves ordinary operations while still asking for high-risk actions. `YOLO` skips all tool approval prompts, including high-risk actions, while tool restrictions, forbidden operations, and `--dry-run` still apply; sudo may still ask for a password at the terminal. Mode changes apply immediately to the active turn, last for this TUI session, and do not change the configuration file. Switching to YOLO automatically approves a pending tool request and subsequent tool requests in that turn. Token counts use provider-reported usage when available and show `~` when estimated.

Use Ctrl+J (or Shift+Enter where supported) to add a line, Ctrl+C to cancel the active turn, `/new` to start a session, `/help` for shortcuts, or `/exit` to end the TUI and return to the shell when idle. The command requires an interactive terminal. Temporary JSON/Redis session stores are locked for the lifetime of the CLI or TUI process, including while the TUI is detached. Redis session storage is intended for one qin host; it does not provide distributed locking.

### Start a new session

```bash
qin new
qin new "Review this repository for unfinished work"
```

Manage saved sessions with:

```bash
qin sessions
qin show
qin use <SESSION_ID>
qin delete <SESSION_ID>
```

Session IDs may be given in full or by the unique short prefix displayed by `qin sessions`. Deletion permanently removes the session history and tool audit records, asks for confirmation, and accepts `--yes` for non-interactive use. If the active session is deleted, `qin` creates and switches to a brand-new empty session.

### Read a prompt from a file

```bash
qin fromfile ./task.md
```

The file must be a non-empty UTF-8 text file and must fit within the configured input-size limit. Its contents become the user prompt for the current task.

### Replay a deterministic JSONL fixture

Use `replay` to exercise the real tool, persistence, approval, and rendering paths without contacting a model API:

```bash
qin --config ./replay-config.toml --yes replay ./fixtures/replay/basic.jsonl
./scripts/replay-smoke.sh
```

The first JSONL record is `{"type":"meta","prompt":"...","model":"..."}`; following `assistant` records contain the pre-recorded model messages. An optional fixture `max_iterations` limits replay requests only; it does not cap live tasks. Request snapshots are persisted with the session event log, and `supports_parallel_tools = true` enables concurrency only for independent local read-only calls; writes, approvals, external paths, and shell commands remain serialized.

### Use administrator privileges

Run `sudo qin ...` when the entire agent genuinely needs administrator access. For individual elevated commands, `qin` can use the configured `sudo` or `doas` flow and will display the command before requesting approval.

### Knowledge and long-term memory

```bash
qin knowledge add ./docs
qin knowledge search "How is configuration resolved?"
qin memory list
```

Documents are chunked, embedded, and stored with canonical vectors. Search combines semantic similarity with text signals. Long-term memory is intended for stable preferences, project facts, important decisions, and reusable procedures—not transient command output.

### Project instructions (AGENTS.md)

Create an `AGENTS.md` file by hand in the same directory as the active `config.toml` (run `qin config path` to see it) to give qin persistent instructions—coding conventions, preferred tools, house rules. When present and non-empty, its contents are appended to the system prompt as `<project_instructions>` on every run. qin never creates or modifies the file; a missing or empty file is simply ignored. The size is capped by `input.agents_md_max_bytes` (default 256 KiB), symbolic links are refused, and `qin doctor` reports whether the file was loaded.

### Checkpoints and undo

```bash
qin checkpoints
qin undo            # restore the latest checkpoint
qin undo <ID>       # restore a specific checkpoint (short IDs work)
```

Before typed file tools (`write_file`, `apply_patch`, `move_path`, `copy_path`, `remove_path`) mutate anything, qin snapshots the affected files under the data directory and records a checkpoint. `qin undo` prints the planned restore steps, asks for confirmation, then reverses them: overwritten content is restored, newly created files are removed, moves are renamed back, and deleted files are recovered from their snapshot or the trash directory. Files larger than `checkpoints.max_file_bytes` (default 10 MiB) are recorded without content and cannot be content-restored. Checkpoints require the SQLite storage backend (`storage.enabled = true`) and are pruned to the newest `checkpoints.keep` (default 20); set `checkpoints.enabled = false` to disable them entirely, for example on OpenWrt flash storage. Shell commands are not checkpointed—an arbitrary command's blast radius cannot be known in advance—so they keep relying on approvals and the trash directory.

### Diagnostics and maintenance

```bash
qin config path
qin config check
qin config wizard
qin doctor
qin sync
qin update
```

`qin sync` commits pending audit records, checkpoints WAL databases, and asks SQLite to flush cached pages.
`qin update` checks the latest GitHub release for the current platform, verifies the minisign signature of the release's `SHA256SUMS` against the public key embedded in qin, then verifies the archive's SHA-256 checksum, and atomically replaces the running executable when a newer version is available. A release without a valid signature is refused outright. Before replacing the binary, the previous executable is saved beside it as `qin.previous`; `qin update --rollback` restores that backup atomically (with the same `sudo`/`doas` delegation for protected installations). Release assets also carry GitHub build-provenance attestations, and a CycloneDX SBOM (`qin-v<version>-sbom.cdx.json`) is attached to each release. For a protected, root-owned system installation such as `/usr/local/bin/qin`, qin safely asks `sudo` or `doas` to rerun only the update after a new version is found; entering `sudo qin update` yourself remains supported. User-owned or otherwise untrusted executables are never elevated automatically. `qin update --dry-run` only checks and reports what would change, and never requests administrator access.
`qin config wizard` walks through the model connection, optional Redis/SQLite storage, and safety settings. Existing files are backed up before replacement; use `qin config wizard --force` or the global `--yes` flag to skip the final replacement confirmation. `--dry-run` performs the full review and validation without writing the file. API keys and Redis URLs can be supplied through environment variables, and the wizard never asks you to paste an API key into the config file; an existing inline API key is preserved unless you explicitly replace it with an environment-variable reference.

For forward compatibility, unknown fields and configuration sections produce a warning and are ignored instead of preventing qin from starting. Known fields with invalid types or values remain errors. An ignored setting does not take effect; use `qin config check` and review its warnings after moving a configuration file between qin versions.

## How a task runs

For every model request, `qin` supplies a bounded snapshot of the execution environment, including the current time, time zone, operating system, architecture, current directory, privilege state, and active policy. Relevant session history, memories, and knowledge results are added within the configured context budget.

The model can request local tools for directory listing, file inspection, reading, writing, moving, copying, deletion, exact text replacement, shell execution, memory, and web search. Tool output is treated as untrusted data, size-limited, and never promoted to system instructions.

## Safety model

`qin` reduces accidental damage through path validation, risk classification, approvals, command redaction, timeouts, and conservative defaults. With `permissions.approval = "on_risk"`, read-only tools and recognized read-only shell commands such as `date`, `pwd`, `find ... -print`, `systemctl status`, `journalctl`, and `ip ... show` run without an approval prompt. Creating a new file or directory and copying to an empty destination inside the current workspace also run without a prompt. Overwrites, moves, unknown or ambiguous shell commands, external-path access, destructive commands, and privilege elevation remain subject to approval. At a command prompt, entering `All` approves subsequent ordinary shell commands for that task only; high-risk commands still require separate confirmation. Explicitly selecting `YOLO` in the TUI skips those tool approvals for subsequent turns, including high-risk confirmations; Forbidden rules and tool restrictions still apply. It resets on the next invocation and does not bypass Forbidden rules. Commands resolved from untrusted `PATH` directories are not auto-approved. Broad recursive deletion, raw-device destruction, fork bombs, and kill-all operations are refused even after confirmation, `All`, or `--yes`. Use `--dry-run` to allow planning and read-only inspection without performing writes or commands.

These controls are guardrails, not a complete operating-system sandbox. Review displayed commands, use normal user privileges by default, protect your configuration and database, and keep backups of important data.

See [SECURITY.md](SECURITY.md) for vulnerability reporting and deployment guidance. The audit history is summarized in [AUDIT.md](AUDIT.md); the latest follow-up is [the October 7 audit](docs/code-audit-2026-10-07.md).

## Development

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets --all-features
cargo build --release --locked
python3 scripts/tui-smoke.py target/release/qin
python3 scripts/tui-smoke.py target/release/qin --reconnect
```

The detailed architecture, permission model, session database, vector search design, and low-write OpenWrt strategy are documented in [QIN_DESIGN.md](QIN_DESIGN.md).

### Release signing setup (maintainers)

Releases sign `SHA256SUMS` with minisign. The current release public key is embedded as `RELEASE_PUBLIC_KEY` in `src/update.rs`, and CI signs with the `MINISIGN_SECRET_KEY` / `MINISIGN_PASSWORD` Actions secrets. To rotate the key:

1. Generate a new key pair locally: `minisign -G -p qin-release.pub -s qin-release.key`
2. Update the GitHub Actions secrets `MINISIGN_SECRET_KEY` and `MINISIGN_PASSWORD` with the new secret key file content and password.
3. Replace `RELEASE_PUBLIC_KEY` in `src/update.rs` with the new public key string from `qin-release.pub`, then cut a release so users update to a binary that trusts the new key.

Verification fails closed: a release whose `SHA256SUMS.minisig` is missing or invalid is refused by `qin update`.

## License

Licensed under the Apache License 2.0.
