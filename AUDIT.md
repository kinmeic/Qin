# Code audit

## 0.7.0 review

This review focused on TUI input and rendering, session transitions, terminal handoff and approval handling. It also covered dependency advisories and spot checks of model response limits, tool approval paths and update verification.

- Approval dialogs accepted Ctrl+A as an ordinary A and Ctrl+Y as Y. Control and Alt combinations no longer count as answers. Ctrl+C still cancels a pending turn. Bracketed paste cannot alter the draft behind a confirmation.
- A long request could push the choices off screen, and the prompt could refer to a shell command hidden behind the dialog. The TUI now includes the redacted command in a paged panel with separate actions. The preview is excluded from durable shell approval metadata.
- Starting a new session retained previous prompts in the input history. Session changes now discard that history and its saved draft.
- Idle redraws repeatedly wrapped the full transcript. Redraws now follow events and system samples, and wrapping stops once the requested rows are available.
- RustSec database [a2b2d22](https://github.com/RustSec/advisory-db/commit/a2b2d223778c83426a56eee2f20ae3eb3127c50e) flagged serde_json 1.0.151 under RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659. Updated to 1.0.157, replaced four yanked package versions and reran `cargo audit` with no findings. The advisories describe dependencies and do not establish that every affected code path was used by Qin.

## December 2026 release review

- Audited the v0.6.12 lockfile using RustSec advisory database commit [de4a3c7](https://github.com/RustSec/advisory-db/commit/de4a3c7e9234de943aab02d2def9a317873c6dc4). The refreshed lockfile cleared six vulnerability advisories, an unsoundness warning in rustix, and an unmaintained-dependency warning for chrono. SQLite is bundled and was upgraded with rusqlite. The QUIC crates appeared in the lockfile, while Qin's current build leaves HTTP/3 disabled. The affected curve implementation was used by test signing only. Replacing it with a fixed signed fixture preserves the updater's signature verification tests.
- Reviewed tmux start and reconnect, package installation and elevation, SQLite database and journal paths, external HTTP and tool boundaries, and the release and signature workflows. Installation requires a separate terminal answer and uses fixed package-manager arguments. Privileged executable resolution checks ownership and directory permissions. Before SQLite opens a database, Qin rejects linked and non-regular journal paths. Regression tests cover linked files and preservation of their targets.
- tmux is an OS-managed dependency. The host distribution determines patch status, including security backports. [Ubuntu tmux security notice](https://ubuntu.com/security/notices/USN-8428-1).
- Updated the pinned OpenWrt SDKs to 25.12.6 and verified their published SHA-256 entries. The router firmware has its own update lifecycle. [OpenWrt 25.12.6 announcement](https://lists.openwrt.org/pipermail/openwrt-announce/2026-October/000090.html).

Previous follow-up: [2026-10-07 audit and fixes](docs/code-audit-2026-10-07.md), covering changes from v0.5.0 through v0.6.2 and the v0.6.3 corrections. Earlier audit records are retained below.

This repository was audited for correctness, security, and performance in August 2026. The audit covered configuration loading and the interactive wizard, model and search HTTP clients, the agent loop, context compression, local tools and approval classification, privilege elevation, SQLite/Redis/tmpfs persistence, session locking, runtime host context, self-update, knowledge ingestion, embedding search, terminal output, installation, packaging, dependencies, and CI.

## Fixed findings

### Correctness

- Persisted context compaction now records the exact message sequence covered by a summary. Full history remains available for `qin show`, while subsequent model requests load only active history after the compaction boundary.
- Agent turns, tool audits, and compaction metadata are committed together. Partial turns are retained when a model request, tool call, timeout, or cancellation fails.
- Streaming responses stop at `[DONE]`, validate tool calls, and enforce output limits across text and tool-call arguments.
- Total wall time now covers model calls and tool execution, and cancellation no longer allows the agent to continue after an interrupted command.
- Models can explicitly disable tool schemas with `supports_tools = false`.
- Invalid known configuration values are rejected; unknown fields are reported as warnings and ignored for forward compatibility.
- Redis recovery now reconciles the remote session with a newer outage-time JSON session, including same-second message sequence changes, and removes the obsolete JSON file after migration.
- The configuration wizard honors `--dry-run`, preserves existing inline/legacy API keys unless explicitly replaced, and reports failed backup restoration instead of hiding it.
- Runtime distribution, platform, and kernel fields are optional and platform-specific; unavailable values are omitted rather than fabricated.

### Security and privacy

- Configuration and database paths reject symbolic links; private file permissions are enforced and checked.
- File paths are normalized through existing parents. Access outside the current working directory requires an explicit confirmation that `--yes` cannot bypass.
- File writes use no-follow file descriptors on Unix, and unsafe directory replacement during moves is rejected.
- Shell child processes no longer inherit configured model, embedding, or search API-key environment variables.
- HTTP redirects are disabled for authenticated model, embedding, and search requests to prevent credentials from crossing redirect trust boundaries.
- Model, embedding, search, command, and audit outputs have bounded memory and persistence sizes.
- Command stdout and stderr use a bounded channel, terminal control characters are filtered, and live command output honors its configured byte limit.
- Session lock names are hashed and private, and an advisory operating-system lock avoids stale-file ownership races without persistent flash writes.
- Destructive command detection was expanded, and path operations outside the workspace are always treated as high risk.
- `on_risk` shell auto-approval rejects multiline/comment ambiguity, untrusted executable paths, and side-effecting options such as `date --set`, `find -fprint`, `rg --pre`, `sort -o`, and `ss --kill`.
- Common service, journal, kernel, network, firewall, and package queries use command-specific read-only rules; batch files, generated caches, helper executables, custom package-manager configuration, and mutating subcommands remain approval-gated.
- Read-only shell auto-approval resolves bare executables through `PATH` and trusts only system executable directories; shell startup, exported-function, and dynamic-loader injection variables are removed before execution.
- Non-overwriting file/directory creation inside the workspace is treated as reversible, while overwrite, move, and external-path operations remain approval-gated.
- Catastrophic recursive deletion, raw-device destruction, fork bombs, and kill-all commands are classified as forbidden and refused rather than offered for approval.
- Task-scoped `All` approval is explicit, limited to subsequent shell commands in the current run, and cannot bypass Forbidden rules or structured-tool external-path checks.
- Interactive privilege prompts no longer share a transient heartbeat line; the child process group temporarily receives foreground terminal control, heartbeats pause while sudo owns the terminal, stdin is inherited explicitly, and guards restore qin's foreground group and terminal echo after normal exit, cancellation, or timeout.
- tmpfs session state rejects symlinks, non-private ownership/modes, malformed data, unsupported versions, and values larger than 128 MiB; writes use private same-directory temporary files and atomic replacement.
- Redis supports certificate-verified TLS, uses bounded connect/read/write operations, rejects malformed or wrongly typed state instead of silently overwriting it, and removes secret Redis URL environment variables from shell children.
- Runtime-context values and remote updater error summaries are escaped/sanitized before display or model delivery.
- Self-update accepts only bounded GitHub release assets for the current platform, verifies SHA-256, rejects unsafe archive paths, and atomically replaces the executable.
- The RustSec advisory database reports no known vulnerability in the locked dependency graph at the time of this audit.

### Performance and OpenWrt

- Embedding requests honor `embeddings.batch_size`.
- Duplicate knowledge content is checked before embedding, and document batches are persisted in one SQLite transaction.
- Vector search no longer loads the full source document once per chunk.
- Command output is streamed through bounded chunks instead of an unbounded line queue.
- SQLite journal mode is changed only when necessary. OpenWrt continues to default to PERSIST, f16 vectors, delayed automatic memory extraction, and batched writes.
- OpenWrt system state defaults to `/etc/qin/qin.db` instead of frequently volatile `/var`; external durable storage remains configurable.

## Residual risks

- Shell command classification is heuristic. An approved shell can perform anything available to the current operating-system account.
- File-system path checks reduce common symlink attacks but cannot provide the guarantees of a kernel sandbox against a hostile process that races path changes.
- Flat cosine search streams rows with bounded result memory, but remains CPU- and I/O-heavy for very large knowledge bases.
- Session data and knowledge are protected by file permissions, not encrypted at rest.
- Redis session locking is local to one host. Deployments that share one Redis database across machines must use a unique `storage.redis.key_prefix` per qin installation and must not concurrently write the same key.
- The configured model provider receives prompts, selected history, runtime context, tool output, and recalled knowledge needed for a task.

For higher-assurance environments, combine `qin` with a restricted OS account, a container or VM, read-only mounts, network egress controls, and encrypted storage.

## September 2026 follow-up

- Compared the local ZCode CLI Agent with qin. Both identify their first-party code as Apache-2.0. ZCode is a Node.js/TypeScript workspace with separately tracked third-party notices and assets, while qin is a Rust CLI with different execution, packaging, and platform boundaries. Keep qin's implementation independent; no ZCode source, binary, asset, or dependency was copied. Adopted the useful design ideas: model-request limits are advisory for live runs, repeated tool batches and approaching tool ceilings produce diagnostics, and parallel-read eligibility is declared in tool metadata while runtime checks remain authoritative.
- Corrected qin's root license file from BSD-3-Clause to the Apache-2.0 license already declared in Cargo metadata, README, and OpenWrt packaging. The Apache license and copyright notice are now present at the repository root.
- Removed the hard live model-request iteration stop while retaining replay-fixture request limits. Existing `agent.max_iterations` config entries still deserialize as the new soft `agent.warn_after_iterations` threshold. Increased the default tool-call ceiling from 80 to 512 and wall-time deadline from 15 minutes to one hour; both remain configurable hard ceilings, and the run warns the model before the tool-call ceiling.
- Fixed OpenWrt apk package metadata to use the Cargo release version. Updated locked `rustls` from 0.23.43 to 0.23.45 for RUSTSEC-2026-0285 and refreshed the yanked `chacha20` lock entry to 0.10.2.
- Follow-up verification: `cargo fmt --all -- --check`, `git diff --check`, `cargo test --locked` (133 passed), `cargo clippy --locked --all-targets -- -D warnings`, `cargo audit` (no advisories or yanked-package warnings), and `cargo build --release --locked`.
