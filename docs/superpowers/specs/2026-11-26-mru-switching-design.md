# MRU switching design

Status: user selected the resident switcher architecture after reviewing the
isolated prototype benchmark and authorized implementation on 2026-11-26.
Automated verification is approved; live desktop testing requires separate approval.

## Intent

Make repeated Super+Tab and Alt+Tab select windows in most-recently-used order,
including focus changes made with the mouse or other desktop shortcuts. Use
[upstream PR #22](https://github.com/j0rdiun/cosmic-ext-app-switcher/pull/22)
as a reference without importing its scope regression, permanent polling, or
formatting churn. Work on the current `feat/mru-switching` branch.

## Current implementation and constraints

- `src/main.rs` pre-binds the production socket under an instance lock. The normal
  process and its Wayland worker exit when the overlay closes.
- `src/app.rs` contains rendering and shortcut behavior, including a 100 ms
  quick-release settling period, a 1 s direct-launch inactivity timeout, cached
  visuals, and the hide-title setting. Preserve these behaviors on every opening.
- `src/prototype.rs` has useful generation-tagged Idle/Opening/Visible/Closing
  lifecycle work, but polls every 10 ms, recreates the worker on each opening, and
  retains only one request during Closing. Do not promote it unchanged.
- Keep the existing COSMIC dependency revisions and protocol version floors.
  In particular, bind `zcosmic_toplevel_info_v1` at version 1 and bind outputs
  before enumerating toplevels.
- `libc` already exists in this branch. Introduce no additional application
  `unsafe` blocks for the event loop. Use the safe `rustix` poll API; version
  1.1.4 is already present transitively in `Cargo.lock`.
- Keep changes focused; do not run a repository-wide formatter or merge the PR.
- Ask the user for explicit approval before further testing. Describe the intended
  test batch and any desktop effects first; do not interpret architecture selection
  as approval to run tests or change the installed application.

## Approaches

1. **Resident switcher and continuous Wayland worker (selected by the user).** Retain the
   application and focus tracker while recreating only the overlay. Reuse the
   prototype's lifecycle ideas, replacing its polling and worker ownership. This
   retains toolkit memory while idle but avoids repeatedly initializing it.
2. **Independent tracker and fresh overlay processes.** Retain only a lightweight
   tracker between uses. This saves idle toolkit memory but requires a second
   protocol for snapshots and activation and retains overlay startup cost.

The user chose the first approach for its measured repeat-opening advantage.
No autostart, systemd service, on-disk focus history, or separate tracker process
is proposed. The isolated prototype flags and benchmark remain available.

### Evidence informing the choice

An isolated checkout-only release benchmark on 2026-11-26 used COSMIC
`cosmic-comp-1.11.0-2.fc44`, an Intel i7-9750H, revision `55227f5`, and five
windows. Ten repeat invocations per mode measured parent process launch to the
first overlay `wl_keyboard.enter` observed in Wayland client logs. Median times
were 105.951 ms for a fresh UI process and 20.767 ms for the resident prototype;
first openings were reported separately. Final settled resident idle memory was
19.31 MiB RSS / 15.24 MiB PSS. Fresh processes exited after closing.

This measured protocol focus, not first paint. Both modes had client protocol
logging enabled. The existing resident prototype recreates its Wayland worker
and polls every 10 ms; these measurements do not predict the final implementation
or measure an independent lightweight tracker. All observed openings received
focus, all prototype surface teardowns were confirmed, and no benchmark sockets
remained. No application was installed and no shortcuts were changed.

## Focus tracking and snapshots

Assign a monotonically increasing key to each window on the persistent Wayland
connection. Never use the current vector index as its identity. Move the key to
the front on an observed activation transition; metadata updates do not change
recency. Remove closed keys from both live windows and history. Activation by a
closed key is a safe no-op and cannot select a different window.

A snapshot contains the active/current window first, previously focused live
windows next, and unseen windows in compositor enumeration order. Apply monitor
filtering without changing relative MRU order. Use the focused window's outputs
as the reference; retain the last focused live window as a fallback while the
overlay owns keyboard focus. Preserve the existing all-windows fallback when
output information is unavailable. An open overlay keeps its initial ordering;
background changes appear on the next opening.

History begins at the first invocation and resets on process/compositor restart.
The compositor does not supply historical focus order. Document that unobserved
windows initially retain protocol order; do not claim complete MRU at login.

## Event-driven worker

Keep the existing one-shot `spawn_wayland_thread` contract for the experimental
prototype. Add a persistent worker entry point returning its handle immediately,
with asynchronous readiness and failure reporting. Share protocol setup helpers
and snapshot logic, not the one-shot worker's blocking initialization roundtrips.
Initialize the persistent connection in event-driven phases using display-sync
callbacks. Its commands are snapshot, activate, and shutdown.

Use an owned UnixStream pair as a wakeup fd alongside a command queue. Publish a
command before signaling; coalesce wake bytes, handle a full nonblocking wake
buffer, and ensure shutdown/drop wakes the worker. Block in safe `rustix::event::poll`
on the Wayland fd and wakeup fd with no periodic timeout. While an operation is
pending, its remaining deadline may bound the wait; idle waits are indefinite.
Respect Wayland's
prepare-read/read-or-cancel/dispatch/flush protocol, pending output backpressure,
interrupted polls, hangup, and errors. Drain commands in FIFO order. Do not block
the UI thread waiting on a standard channel or joining the worker.

Snapshots use asynchronous one-shot replies. Activation is confirmed by
compositor events; a snapshot following a queued activation must observe that
activation's server processing, using an asynchronously dispatched display-sync
barrier rather than a blocking roundtrip inside the event loop. Worker failure
is an explicit resident event, including when the overlay is hidden.

## Invocation protocol and ownership

Create a focused `src/ipc.rs` module. An invocation carries direction, optional
scope override, and `--shortcut`. Use a bounded newline-delimited versioned text
frame, for example `v1 invoke next shortcut current-monitor\n`, with tokens
`next|prev`, `shortcut|direct`, and `default|all|current-monitor`.

The opening invocation fixes scope for that overlay. With no override, reload
the saved scope when opening. Later commands while Visible only cycle; once the
overlay closes, the next invocation's scope takes effect. Reload theme and
hide-title on each opening. Forward every field on both the normal connection
path and startup retry path. Accept legacy EOF-delimited `next`/`prev` as
default-scope shortcut invocations for in-flight old clients during upgrades.

The server limits frames to 256 bytes and incomplete reads to 1 s; a stalled
client cannot stop other clients. FIFO refers to accepted complete valid frames,
not the order clients establish connections. Replies acknowledge handling by the resident
application, not merely a successful socket write. Clients have a 1 s response
deadline and return an actionable error on an unresponsive instance instead of
silently succeeding or deleting an active owner's socket.
Startup connection retries occur only before delivering a frame; never retry an
invocation automatically after a possibly successful delivery with no reply.

Keep the production lock file's inode across ownership changes: unlocking is
sufficient; do not unlink the lock. Only the lock owner removes a stale socket.
Remove the socket before releasing ownership on orderly shutdown. A new process
cannot replace a live lock owner. Keep prototype socket/lock paths isolated.

## Resident lifecycle and overlay integration

Use `src/session.rs` for the pure lifecycle and `src/resident.rs` for the COSMIC
application host. Borrow ideas from the prototype rather than its benchmark
instrumentation. The resident owns one listener and one continuous worker.

- Idle: an invocation opens asynchronously, even if previous snapshots were empty.
- Opening: preserve the first invocation's scope and queue all cycles in FIFO order.
- Visible: cycle the fixed snapshot; Enter/click/modifier release activates and
  Escape/focus loss cancels.
- Closing: wait for teardown of the matching surface, retaining every queued
  invocation in FIFO order. The first queued invocation opens the next session;
  remaining queued invocations cycle it.

Tag snapshot completions, surface events, and timer events with a generation and
surface identity so an old event cannot close or activate a newer session. Reset
all modifiers, deadlines, selection, visuals, and settings on every opening.
Handle empty/one-window lists without indexing or modulo panics. Releasing one
of Alt/Super while the other is held does not activate.

The hidden resident has no periodic application timer. Use one-shot deadlines
for quick-release settling and direct-launch inactivity, refreshed/cancelled on
the same activity as today. Stale deadline events are ignored. IPC acceptance
and worker completion arrive through asynchronous subscriptions/tasks.

Bound worker initialization, snapshot/server-sync completion, and surface
teardown individually to 2 s using one-shot deadlines. A missing completion
aborts pending work with an error and exits the resident; the next shortcut can
restart it. Cancel deadlines on completion and ignore stale generations. These
operation deadlines prevent a responsive application from silently acknowledging
commands while stuck Opening/Closing and do not create standing idle wakeups.

## Failures, upgrades, and documentation

If the worker loses its Wayland connection, log the cause, close any overlay, and
exit the resident with socket cleanup. The next shortcut starts a new instance
and rebuilds MRU; do not endlessly reconnect in the background. A hung process
causes a bounded client error; document explicit stop/recovery rather than
automatically killing an uncertain PID.

Add `--stop`: send an acknowledged stop request without starting an instance;
no resident is success, but a live unresponsive instance is an error. Shutdown
closes the overlay, wakes/stops the worker, and releases ownership. Installation,
disable, and removal stop the resident before replacing/removing its executable,
including disable's already-disabled/no-config paths. Use the control protocol,
not broad `pkill -f`. Preserve standalone installer self-containment. A failed
stop must not be disguised as a successful upgrade or removal. Stop succeeds
only after ownership is released, not merely after accepting the request; allow
up to 2 s for completed shutdown after the 1 s reply deadline. Use the newly
built/downloaded executable as the install control client before replacement,
so an old installed executable need not understand the new CLI flag. For a live
legacy one-shot instance that cannot acknowledge the new frame, wait for its
ownership to end within the same bound; otherwise report that the user must
close the old overlay and retry. Do not misreport this as a successful stop.

Update README architecture, cold-start limitation, settings/scope semantics, and
recovery instructions, plus `.claude/CLAUDE.md`. Keep prototype benchmark claims
separate from production behavior and record only observed measurements.

## Acceptance and validation

Automated checks cover actual MRU event handling, stable identities, scope across
multiple openings, FIFO during opening/closing, stale callbacks, modifier and
timer reset, worker disconnection, wakeup/shutdown, IPC bounds and acknowledgements,
ownership races, and install/disable/remove behavior using temporary directories.
Run workspace tests, a release workspace build, shell syntax checks, and diff
whitespace checks. Check baseline formatting separately from introduced changes.

Live COSMIC validation covers Super+Tab, Alt+Tab, Shift reverse, rapid taps,
mouse-driven focus history, multiple monitors/scopes, close-during-switching,
repeated openings with fresh settings, upgrade over a running instance,
disable/uninstall, and restart after failure. Observe idle wakeups after both
Wayland traffic and UI activity settle; no recurring switcher timer/poll timeout
should remain. Report unavailable hardware validation explicitly.
