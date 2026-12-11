# MRU Switching Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add reliable MRU switching to the current branch while preserving invocation scope and avoiding background polling.

**Architecture:** A resident COSMIC host owns a persistent Wayland focus worker and an asynchronous Unix socket listener. Each overlay uses a fresh, scope-filtered MRU snapshot and generation-tagged lifecycle; the hidden application sleeps until an event arrives.

**Tech Stack:** Existing Rust/libcosmic/Wayland/Tokio stack; safe rustix poll with a UnixStream wakeup pair.

**Spec:** [Approved design](../specs/2026-11-26-mru-switching-design.md). The user selected the resident architecture and authorized implementation. Automated verification is approved; live desktop testing requires separate approval.

## Global Constraints

- Work on the current `feat/mru-switching` branch; do not merge PR #22 wholesale.
- Keep existing COSMIC dependency revisions and protocol version floors.
- Introduce no additional application `unsafe` blocks for the event loop.
- Keep changes focused; do not run a repository-wide formatter or merge the PR.
- Preserve prototype endpoint isolation and its one-shot worker API.
- Preserve the 100 ms quick-release settling period and 1 s direct-launch inactivity timeout.
- History begins at first invocation and resets on process/compositor restart.
- Scope belongs to an opening; cycles do not reopen it with a different scope.
- Pending initialization, snapshot/server-sync, and teardown each have a 2 s one-shot progress deadline; idle waits remain indefinite.
- Ask for explicit user approval before further testing, describing the test batch and any desktop effects. Architecture selection does not authorize tests or installation.

## Review Focus

- Fast reopen after activation: requests are processed before the snapshot barrier; only observed activation events change MRU. Deferred real-compositor focus remains a live validation item (Task 2).
- Commands arriving while a surface closes: preserve every direction and the first reopening scope (Task 3).
- A dead/hung resident: propagate worker death, bound client waits, and preserve live-owner socket/lock ownership (Tasks 1–4).
- Empty snapshots, closed handles, and old callback generations: no panic, wrong-window activation, or accidental close of the next overlay (Tasks 2–3).
- Upgrading/disabling without shortcut config: still stop the resident and never remove unrelated processes (Task 4).

---

### Task 1: Scope-aware, acknowledged production IPC

**Files:** Create `src/ipc.rs`; modify `src/main.rs`, `src/app.rs`, and root `Cargo.toml` if Tokio sync/time features need explicit enabling. Tests live in `src/ipc.rs` and `src/main.rs`.

**Interfaces:** Define `Invocation { reverse: bool, scope: Option<ScopeArg>, shortcut: bool }` and `Command::{Invoke(Invocation), Stop}` in `ipc`. Provide frame encode/decode and a bounded request/reply client. The listener emits commands with a one-shot acknowledgement sender; the application acknowledges once it handles the command. Initially adapt this to the existing one-shot overlay. Keep Args parsing separate from socket encoding.

- [x] Write failing tests: round-trip every direction/scope/shortcut combination; distinct opening scopes survive multiple client connections and startup retries; reject malformed/version-mismatched/oversized frames; legacy `next`/`prev` decode as default-scope shortcut invocations.
- [x] Write socket tests using unique temporary directories: a stalled/partial client does not block another, disconnects are handled, an absent server differs from a live nonresponsive one, and no acknowledgement within 1 s returns an error. Ensure FIFO by complete valid frame acceptance; a partial older connection cannot block a newer completed frame. Assert an uncertain delivery is not retried after acknowledgement timeout.
- [x] Write ownership tests: second owner excluded; stale socket recovered only after lock acquisition; lock inode persists across owners; losing clients cannot unlink an active socket.
- [x] Run `cargo test --offline -p cosmic-ext-app-switcher ipc` and targeted ownership tests; confirm intended new assertions fail before implementation.
- [x] Implement versioned frames (256-byte maximum), a 1 s incomplete-read/acknowledgement deadline, asynchronous acceptance, explicit failure reporting, and startup handoff. Refactor ownership into IPC; remove lock-file unlinking while preserving socket-before-lock cleanup order.
- [x] Run the focused tests and existing CLI/lock tests; all must pass. Run `git diff --check` and review changes without broad formatting.
- [ ] Commit the IPC deliverable separately after verification if commits are part of the approved execution workflow.

### Task 2: Continuous MRU tracking without timeout polling

**Files:** Create `src/mru.rs`; modify `src/wayland.rs`, root `Cargo.toml`, and `Cargo.lock`. Tests live in `src/mru.rs` and `src/wayland.rs`.

**Interfaces:** `Mru` exposes `activated(key: usize)`, `closed(key: usize)`, and `ordered_keys(protocol_order: &[usize], active: Option<usize>) -> Vec<usize>`. Keep `spawn_wayland_thread(scope)`'s existing return contract for the prototype. Add `spawn_persistent_wayland_thread()` returning a worker handle immediately, with asynchronous readiness, snapshot requests, activation and shutdown methods, a failure receiver, and join ownership. Readiness carries `Result<()>`; snapshot replies carry `Result<Vec<ToplevelEntry>>`; use Tokio oneshot channels. Keep `ToplevelEntry.handle_key: usize` but make it a stable per-connection identity.

- [x] Write MRU tests: focus A, B, C, A gives A/C/B; repeated active-state metadata does not reorder history; closed keys disappear; unseen keys retain enumeration order; active key is first; filtering does not change relative order. Include no windows, one window, and duplicate activation notifications.
- [x] Write event/snapshot tests that feed the actual state-update path: stable keys survive removing a middle window; activating a closed key cannot activate its old neighbor; monitor scope follows the focused/last-focused live window; missing outputs retain the existing fallback.
- [x] Write worker tests using controlled file descriptors/command sources: queued commands wake a blocking wait, bursts/coalesced wakes lose nothing, wake-buffer saturation is harmless, drop/shutdown wakes the worker, and fd hangup/errors produce a failure event. Synchronize tests with channels/barriers rather than guessed sleeps.
- [x] Add an activation/snapshot ordering test: a queued snapshot waits for the simulated compositor sync completion following an activation, then observes the updated MRU. Dropped callers and shutdown must release deferred replies. Missing initialization/sync completion reaches its 2 s deadline, reports failure, and does not trap shutdown in a blocking roundtrip.
- [x] Run the focused tests and confirm they fail for the missing behavior.
- [x] Add rustix 1.1.4 as a direct dependency with the required event feature, without upgrading unrelated lock entries. Share Wayland setup/snapshot code; preserve output-before-toplevel binding and protocol checks.
- [x] Implement stable identities and transition-based focus updates. Add the wakeup pair and safe poll with an indefinite idle timeout, correct Wayland read-guard cancellation, POLLOUT only while flush is blocked, EINTR retry, and explicit error/hangup handling. Persistent initialization and display sync barriers dispatch asynchronously; do not call blocking roundtrip in this worker. Bound pending operations to 2 s using the remaining deadline as poll timeout, then return to indefinite waits when idle. Snapshot/activation/shutdown are FIFO. Report readiness/termination to the owner.
- [x] Run `cargo test --offline -p cosmic-ext-app-switcher mru`, the Wayland tests, and existing prototype tests; all must pass. Review the worker for hidden timeout polling and blocking UI dependencies.
- [ ] Commit the tested worker deliverable separately if requested by the execution workflow.

### Task 3: Production resident host and reusable overlay sessions

**Files:** Create `src/session.rs` and `src/resident.rs`; modify `src/main.rs` and `src/app.rs`. Keep `src/prototype.rs` isolated, adapting shared overlay calls only if required. Tests live alongside the production lifecycle and overlay code.

**Interfaces:** `session` owns Idle/Opening/Visible/Closing state, generation IDs, and `VecDeque<Invocation>` queues. `resident::run(listener, initial_invocation, worker)` owns the COSMIC application, listener, and worker from Tasks 1–2. Resident messages include invocation+ack, snapshot completion, worker failure, generation/surface-tagged keyboard/teardown events, and one-shot deadline expiry. `AppSwitcher` supplies overlay rendering and per-session input handling without owning the production listener.

- [x] Write production lifecycle tests: repeated forward opens choose index 1, reverse chooses n−1; all commands during Opening and Closing apply FIFO; only the first opening request determines scope; Visible scope stays fixed; a later opening accepts a different override; no override reloads saved scope.
- [x] Test fresh theme/hide-title/modifier/deadline/selection state on reopen; empty snapshot returns to Idle and later opens work; one-window/closed-window selection is safe; stale snapshot, timer, focus-loss, and teardown callbacks cannot affect a newer surface. Exercise two full open/activate/cancel/reopen sequences through host update code with a fake worker.
- [x] Test Alt+Super release: releasing only one keeps the overlay open. Preserve existing quick-tap, cycling-during-settling, and direct-launch timeout tests; add tests that only the current generation/deadline activates and idle state has no scheduled recurring timer.
- [x] Test worker failure while Idle, Opening, Visible, and Closing: pending acknowledgements/snapshots terminate, the application exits cleanly, and a replacement may acquire the endpoint. Missing snapshot or matching surface teardown reaches a 2 s one-shot deadline, exits the resident, and does not acknowledge an endless queue while stuck. Old/completed deadlines cannot terminate a later session. No standard-channel recv/join is allowed on the UI thread.
- [x] Run focused lifecycle/overlay tests and confirm new assertions fail.
- [x] Implement the resident host using async subscriptions/tasks. Reuse generation/surface teardown ideas from the prototype but retain all Closing requests. Await snapshot replies asynchronously, build a fresh overlay on completion, and keep the worker alive on ordinary cancel/activate.
- [x] Replace the production 20 ms UI tick with cancellable one-shot deadlines. Keep the existing 100 ms/1 s semantics. Match input events to the current surface; safely ignore input without an overlay. Keep the prototype working with its own worker and endpoints.
- [x] Route ordinary CLI invocations through the resident path, forwarding scope/shortcut/direction on first launch and retries. Keep `--check-compat` and prototype modes separate. Make socket-bind/worker failures actionable and fatal instead of a hidden unusable resident.
- [x] Run `cargo test --workspace --offline` and `cargo build --release --workspace --offline`; all must pass. If cached dependencies are unavailable, record that and request the necessary network execution rather than changing dependency revisions.
- [ ] Commit the verified resident deliverable separately if requested by the execution workflow.

### Task 4: Shutdown, upgrades, documentation, and acceptance

**Files:** Modify `src/main.rs`, `src/ipc.rs`, `src/resident.rs`, `Makefile`, `install.sh`, `uninstall.sh`, `scripts/disable.sh`, `README.md`, and `.claude/CLAUDE.md`. Add `scripts/tests/resident-lifecycle.sh` for temporary-directory lifecycle checks.

**Interfaces:** `--stop` sends Task 1's acknowledged Stop command without creating a resident; absence is success, an unresponsive live owner is an error. Stop drains/cancels sessions, wakes the worker, cleans the socket, and releases the lock while retaining its inode. The client waits for ownership release, allowing up to 2 s after the 1 s acknowledgement phase; acceptance alone is not stop success. A legacy one-shot owner can complete by releasing ownership within this bound without a protocol reply. Existing prototype controls remain separate.

- [x] Write CLI/host tests for stop while hidden/open/opening/closing, no-resident success, nonresponsive-owner error, endpoint reacquisition, and late worker/surface callbacks during shutdown.
- [x] Add shell integration checks with fake HOME/runtime/install paths and stub executables: stop before replacement/removal; custom install directory; disable with absent config or already-disabled shortcuts; stop failure prevents a false successful upgrade/removal; never signal an unrelated process. Assert no executable replacement after acceptance but before lock release. Cover an installed binary without a `--stop` flag, using the new build/download as controller; a legacy live instance must release ownership or produce a close-overlay-and-retry error. Avoid executing network downloads or modifying the real desktop.
- [x] Run these checks and confirm failures for missing shutdown integration.
- [x] Implement `--stop` and ordered shutdown with bounded ownership-release waiting. Update Makefile and standalone scripts to stop an existing resident before executable replacement/removal, using the new built/downloaded controller during install and avoiding broad process matching. Move disable cleanup ahead of successful early exits. Preserve standalone script self-containment and existing shortcut-config preservation.
- [x] Document resident ownership, event-driven waits, setting reload, per-opening scope, MRU warmup/reset, bounded hang errors and explicit recovery, and compatibility limits. Update both architecture descriptions; do not substitute experimental benchmark numbers for production measurements.
- [x] Run `cargo test --workspace --offline`, `cargo build --release --workspace --offline`, `bash -n install.sh uninstall.sh scripts/*.sh scripts/tests/resident-lifecycle.sh`, the temporary-directory shell checks, and `git diff --check`. Inspect the complete diff for formatting churn and unrelated lockfile changes.
- [ ] Validate on live COSMIC when available: mouse/shortcut focus history; forward/reverse/rapid taps; both switching modifiers; multiple monitor scopes across repeated sessions; settings reload; window closure during selection; running-instance upgrade; disable/uninstall; worker/process failure and relaunch. Record observed results, not assumptions.
- [ ] Check settled idle wakeups and absence of recurring application timers/time-limited worker polls. Record toolkit memory separately; no idle-memory reduction is promised. If a desktop session is unavailable, report live verification as outstanding.
- [x] Review the branch against every acceptance item and report changed behavior, automated evidence, hardware limitations, and remaining risks. Do not install or publish as part of automated verification.

## Execution status

Implementation, the complete automated test suite, shell checks, and the release workspace build are complete; results are recorded in the execution ledger. Optional commits were not requested. Live COSMIC interactions and idle-wakeup measurements remain unrun pending explicit user approval. The code reviewer identified six issues, each reproduced with headless regression coverage and fixed; see the adjacent progress ledger.
