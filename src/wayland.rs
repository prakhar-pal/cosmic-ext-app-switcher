use std::sync::mpsc;

use anyhow::{Context, Result, anyhow};
use wayland_client::{
    Connection, Dispatch, QueueHandle, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_callback, wl_output, wl_registry, wl_seat},
};
use cosmic_protocols::{
    toplevel_info::v1::client::{
        zcosmic_toplevel_handle_v1::{self, ZcosmicToplevelHandleV1},
        zcosmic_toplevel_info_v1::{self, ZcosmicToplevelInfoV1},
    },
    toplevel_management::v1::client::zcosmic_toplevel_manager_v1::{
        self, ZcosmicToplevelManagerV1,
    },
    workspace::v1::client::{
        zcosmic_workspace_group_handle_v1::{self, ZcosmicWorkspaceGroupHandleV1},
        zcosmic_workspace_handle_v1::{self, ZcosmicWorkspaceHandleV1},
        zcosmic_workspace_manager_v1::{self, ZcosmicWorkspaceManagerV1},
    },
};
use switcher_config::WorkspaceScope;

#[derive(Debug, Clone)]
pub struct ToplevelEntry {
    pub app_id:     String,
    pub title:      String,
    pub handle_key: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ActivateCommand {
    Activate(usize),
    Cancel,
}

// Versions we bind at. The compositor has to keep speaking the version a client bound, so
// newer versions it adds later don't affect us. zcosmic_toplevel_info_v1 must stay at 1:
// v2+ never emits Toplevel events.
const TOPLEVEL_INFO_VERSION:    u32 = 1;
const TOPLEVEL_MANAGER_VERSION: u32 = 1;
const SEAT_VERSION:             u32 = 7;

/// Globals the switcher can't work without, and the lowest version of each it accepts.
/// zwlr_layer_shell_v1 is bound by libcosmic on its own connection (for the overlay), not
/// by us, but cosmic-comp gates it the same way as the toplevel protocols, so it's checked
/// here too. libcosmic's toolkit accepts any version from 1.
const REQUIRED_GLOBALS: &[(&str, u32)] = &[
    ("zcosmic_toplevel_info_v1",    TOPLEVEL_INFO_VERSION),
    ("zcosmic_toplevel_manager_v1", TOPLEVEL_MANAGER_VERSION),
    ("zwlr_layer_shell_v1",         1),
    ("wl_seat",                     SEAT_VERSION),
];

pub struct GlobalStatus {
    interface:  &'static str,
    needed:     u32,
    advertised: Option<u32>,  // highest version offered, None if not offered at all
}

impl GlobalStatus {
    pub fn ok(&self) -> bool {
        self.advertised.is_some_and(|v| v >= self.needed)
    }
}

impl std::fmt::Display for GlobalStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (interface, needed) = (self.interface, self.needed);
        match self.advertised {
            Some(v) if v >= needed => write!(f, "{interface}: ok (v{v}, needs v{needed})"),
            Some(v) => write!(f, "{interface}: TOO OLD (v{v}, needs v{needed})"),
            None    => write!(f, "{interface}: NOT offered (needs v{needed})"),
        }
    }
}

fn required_globals_status(advertised: &[(String, u32)]) -> Vec<GlobalStatus> {
    REQUIRED_GLOBALS.iter()
        .map(|&(interface, needed)| GlobalStatus {
            interface,
            needed,
            advertised: advertised.iter()
                .filter(|(i, _)| i == interface)
                .map(|&(_, v)| v)
                .max(),
        })
        .collect()
}

/// Connects to the compositor and reports on every required global, for `--check-compat`.
pub fn probe_required_globals() -> Result<Vec<GlobalStatus>> {
    let conn = Connection::connect_to_env()
        .context("could not connect to the Wayland compositor (is COSMIC running?)")?;
    let (globals, _queue) = registry_queue_init::<RegistryProbe>(&conn)?;
    let advertised: Vec<(String, u32)> = globals.contents().clone_list()
        .into_iter()
        .map(|g| (g.interface, g.version))
        .collect();
    Ok(required_globals_status(&advertised))
}

pub fn spawn_wayland_thread(
    scope: WorkspaceScope,
) -> Result<(Vec<ToplevelEntry>, mpsc::SyncSender<ActivateCommand>, std::thread::JoinHandle<()>)> {
    let (list_tx, list_rx) = mpsc::sync_channel(1);
    let (cmd_tx, cmd_rx)   = mpsc::sync_channel(1);

    let handle = std::thread::spawn(move || {
        if let Err(e) = wayland_thread_main(scope, &list_tx, cmd_rx) {
            // Before the list is sent, main is still waiting in recv() and reports the
            // error itself. After that the receiver is gone, so all we can do is log.
            if let Err(mpsc::SendError(Err(e))) = list_tx.send(Err(e)) {
                log::error!("wayland thread: {e}");
            }
        }
    });

    let toplevels = list_rx.recv()??;
    Ok((toplevels, cmd_tx, handle))
}

#[derive(Default)]
struct AppData {
    next_key: usize,
    mru: crate::mru::Mru,
    completed_syncs: Vec<SyncPoint>,
    toplevels:          Vec<Toplevel>,
    _info:              Option<ZcosmicToplevelInfoV1>,  // must stay alive to receive events
    manager:            Option<ZcosmicToplevelManagerV1>,
    seat:               Option<wl_seat::WlSeat>,
    _workspace_manager: Option<ZcosmicWorkspaceManagerV1>,
    outputs:            Vec<wl_output::WlOutput>,
    // cosmic-comp does a one-time sync of each toplevel's output membership at handle
    // creation time, using whatever wl_output binds the client already has — so we must
    // not bind zcosmic_toplevel_info_v1 (which creates toplevel handles) until our own
    // wl_output binds have been sent first. Deferred here and bound explicitly after the
    // registry listing is fully drained, rather than reactively as its Global arrives.
    toplevel_info_name: Option<u32>,
    globals:            Vec<(String, u32)>,  // every (interface, version) advertised
}

struct Toplevel {
    key:        usize,
    handle:     ZcosmicToplevelHandleV1,
    app_id:     String,
    title:      String,
    is_active:  bool,
    outputs:    Vec<wl_output::WlOutput>,
    workspaces: Vec<ZcosmicWorkspaceHandleV1>,
}

fn wayland_thread_main(
    scope:   WorkspaceScope,
    list_tx: &mpsc::SyncSender<Result<Vec<ToplevelEntry>>>,
    cmd_rx:  mpsc::Receiver<ActivateCommand>,
) -> Result<()> {
    let conn    = Connection::connect_to_env()?;
    let display = conn.display();
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();

    let registry = display.get_registry(&qh, ());

    let mut data = AppData {
        toplevels: vec![],
        _info: None,
        manager: None,
        seat: None,
        _workspace_manager: None,
        outputs: vec![],
        toplevel_info_name: None,
        globals: vec![],
        ..Default::default()
    };

    // First roundtrip: drain the full registry listing. wl_output/wl_seat/workspace-manager
    // are bound immediately as their Globals arrive; zcosmic_toplevel_info_v1's bind is
    // deferred (see AppData::toplevel_info_name) regardless of where in the listing it
    // appears.
    queue.roundtrip(&mut data)?;

    // Without this, a missing global means an empty window list and a silent exit (or an
    // overlay whose selection can't be activated), which looks like a bug in the switcher.
    let missing: Vec<String> = required_globals_status(&data.globals).iter()
        .filter(|s| !s.ok())
        .map(ToString::to_string)
        .collect();
    if !missing.is_empty() {
        return Err(anyhow!(
            "cosmic-ext-app-switcher can't run: the compositor doesn't offer the Wayland \
             interfaces it needs ({}). A COSMIC update may have removed or changed them, or \
             the switcher is running inside a sandbox such as Flatpak. Run \
             `cosmic-ext-app-switcher --check-compat` for details.",
            missing.join("; "),
        ));
    }

    // Second roundtrip: force the server to fully process our wl_output bind requests
    // before we bind toplevel_info below — otherwise toplevel handles it creates may miss
    // their initial output_enter sync (see comment on toplevel_info_name).
    queue.roundtrip(&mut data)?;

    if let Some(name) = data.toplevel_info_name.take() {
        data._info = Some(
            registry.bind::<ZcosmicToplevelInfoV1, _, _>(name, TOPLEVEL_INFO_VERSION, &qh, ())
        );
    }

    // Extra roundtrips over the original three: workspace-group/workspace handles and
    // toplevel handles both need time to fully cascade before we read state back out.
    for _ in 0..5 {
        queue.roundtrip(&mut data)?;
    }

    let entries = data.snapshot(scope);

    list_tx.send(Ok(entries)).ok();

    if let Ok(ActivateCommand::Activate(key)) = cmd_rx.recv()
        && let (Some(toplevel), Some(mgr), Some(seat)) = (
            data.window(key),
            &data.manager,
            &data.seat,
        )
    {
        mgr.activate(&toplevel.handle, seat);
        let _ = queue.roundtrip(&mut data);
        conn.flush()?;
    }

    Ok(())
}

impl AppData {
    fn window(&self, key: usize) -> Option<&Toplevel> {
        self.toplevels.iter().find(|t| t.key == key)
    }
    fn set_active(&mut self, key: usize, active: bool) {
        let Some(window) = self.window(key) else {
            return;
        };
        let changed = active && !window.is_active;
        if changed {
            for window in &mut self.toplevels {
                window.is_active = false;
            }
            self.mru.activated(key);
        }
        if let Some(window) = self.toplevels.iter_mut().find(|t| t.key == key) {
            window.is_active = active;
        }
    }
    fn closed(&mut self, key: usize) {
        self.toplevels.retain(|t| t.key != key);
        self.mru.closed(key);
    }
    fn snapshot(&self, scope: WorkspaceScope) -> Vec<ToplevelEntry> {
        let active = self
            .toplevels
            .iter()
            .find(|t| t.is_active)
            .or_else(|| self.mru.last_focused().and_then(|key| self.window(key)));
        let outputs = active.map(|t| t.outputs.as_slice()).unwrap_or_default();
        let protocol_order: Vec<_> = self.toplevels.iter().map(|t| t.key).collect();
        self.mru
            .ordered_keys(&protocol_order, active.map(|t| t.key))
            .into_iter()
            .filter_map(|key| self.window(key))
            .filter(|t| !t.app_id.is_empty() || !t.title.is_empty())
            .filter(|t| {
                scope == WorkspaceScope::AllWorkspaces
                    || t.is_active
                    || outputs.is_empty()
                    || t.outputs.iter().any(|o| outputs.contains(o))
            })
            .map(|t| ToplevelEntry {
                app_id: t.app_id.clone(),
                title: t.title.clone(),
                handle_key: t.key,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncPoint {
    Initialize(u8),
    Snapshot,
}

pub const OPERATION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
type SnapshotReply = std::result::Result<Vec<ToplevelEntry>, String>;
pub(crate) enum WorkerCommand {
    Snapshot(WorkspaceScope, tokio::sync::oneshot::Sender<SnapshotReply>),
    Activate(usize),
    Shutdown,
}
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    Ready,
    Stopped(std::result::Result<(), String>),
}
#[derive(Clone)]
pub struct WorkerSender(pub(crate) crate::wake::Sender<WorkerCommand>);
impl WorkerSender {
    pub fn snapshot(
        &self,
        scope: WorkspaceScope,
    ) -> Result<tokio::sync::oneshot::Receiver<SnapshotReply>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.0.send(WorkerCommand::Snapshot(scope, tx))?;
        Ok(rx)
    }
    pub fn activate(&self, key: usize) -> Result<()> {
        self.0.send(WorkerCommand::Activate(key))?;
        Ok(())
    }
    pub fn shutdown(&self) -> Result<()> {
        self.0.send(WorkerCommand::Shutdown)?;
        Ok(())
    }
}
pub struct PersistentWorker {
    pub commands: WorkerSender,
    pub events: Option<tokio::sync::mpsc::UnboundedReceiver<WorkerEvent>>,
    join: Option<std::thread::JoinHandle<()>>,
}
impl PersistentWorker {
    fn spawn_with(connect: impl FnOnce() -> Result<Connection> + Send + 'static) -> Result<Self> {
        let (tx, rx) = crate::wake::channel()?;
        let (events, event_rx) = tokio::sync::mpsc::unbounded_channel();
        let join = std::thread::spawn(move || {
            let result = connect().and_then(|conn| persistent_loop(conn, rx, &events));
            let _ = events.send(WorkerEvent::Stopped(result.map_err(|e| format!("{e:#}"))));
        });
        Ok(Self {
            commands: WorkerSender(tx),
            events: Some(event_rx),
            join: Some(join),
        })
    }
    pub fn join(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
impl Drop for PersistentWorker {
    fn drop(&mut self) {
        let _ = self.commands.shutdown();
    }
}
pub fn spawn_persistent_wayland_thread() -> Result<PersistentWorker> {
    PersistentWorker::spawn_with(|| {
        Connection::connect_to_env().context("cannot connect to the COSMIC Wayland compositor")
    })
}

fn persistent_loop(
    conn: Connection,
    commands: crate::wake::Receiver<WorkerCommand>,
    events: &tokio::sync::mpsc::UnboundedSender<WorkerEvent>,
) -> Result<()> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use std::{collections::VecDeque, time::Instant};
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    let display = conn.display();
    let registry = display.get_registry(&qh, ());
    let mut data = AppData::default();
    display.sync(&qh, SyncPoint::Initialize(0));
    let mut initialized = false;
    let mut deadline = Some(Instant::now() + OPERATION_TIMEOUT);
    let mut pending: Option<(WorkspaceScope, tokio::sync::oneshot::Sender<SnapshotReply>)> = None;
    let mut requests = VecDeque::new();
    loop {
        queue.dispatch_pending(&mut data)?;
        for completed in std::mem::take(&mut data.completed_syncs) {
            match completed {
                SyncPoint::Initialize(0) => {
                    let missing: Vec<_> = required_globals_status(&data.globals)
                        .into_iter()
                        .filter(|s| !s.ok())
                        .map(|s| s.to_string())
                        .collect();
                    anyhow::ensure!(
                        missing.is_empty(),
                        "missing required Wayland interfaces: {}. Run --check-compat",
                        missing.join(", ")
                    );
                    display.sync(&qh, SyncPoint::Initialize(1));
                }
                SyncPoint::Initialize(1) => {
                    if let Some(name) = data.toplevel_info_name.take() {
                        data._info = Some(registry.bind::<ZcosmicToplevelInfoV1, _, _>(
                            name,
                            TOPLEVEL_INFO_VERSION,
                            &qh,
                            (),
                        ));
                    }
                    display.sync(&qh, SyncPoint::Initialize(2));
                }
                SyncPoint::Initialize(stage) if stage < 6 => {
                    display.sync(&qh, SyncPoint::Initialize(stage + 1));
                }
                SyncPoint::Initialize(_) => {
                    initialized = true;
                    deadline = None;
                    let _ = events.send(WorkerEvent::Ready);
                }
                SyncPoint::Snapshot => {
                    if let Some((scope, reply)) = pending.take() {
                        let _ = reply.send(Ok(data.snapshot(scope)));
                    }
                    deadline = None;
                }
            }
        }
        commands.drain()?;
        loop {
            match commands.queue.try_recv() {
                Ok(WorkerCommand::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                    return Ok(());
                }
                Ok(command) => requests.push_back(command),
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        while initialized && pending.is_none() {
            match requests.pop_front() {
                Some(WorkerCommand::Activate(key)) => {
                    if let (Some(window), Some(manager), Some(seat)) =
                        (data.window(key), &data.manager, &data.seat)
                    {
                        manager.activate(&window.handle, seat);
                    }
                }
                Some(WorkerCommand::Snapshot(scope, reply)) => {
                    // A sync after preceding activation requests keeps reopen snapshots ordered.
                    display.sync(&qh, SyncPoint::Snapshot);
                    pending = Some((scope, reply));
                    deadline = Some(Instant::now() + OPERATION_TIMEOUT);
                }
                Some(WorkerCommand::Shutdown) => return Ok(()),
                None => break,
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            anyhow::bail!("Wayland initialization/snapshot timed out");
        }
        let writable = match conn.flush() {
            Ok(()) => false,
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                true
            }
            Err(e) => return Err(e.into()),
        };
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let backend = conn.backend();
        let wayland_fd = backend.poll_fd();
        let mut fds = [
            PollFd::new(
                &wayland_fd,
                PollFlags::IN
                    | if writable {
                        PollFlags::OUT
                    } else {
                        PollFlags::empty()
                    },
            ),
            PollFd::new(&commands.socket, PollFlags::IN),
        ];
        let timeout = deadline.map(|d| {
            let remaining = d.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: remaining.as_secs() as _,
                tv_nsec: remaining.subsec_nanos() as _,
            }
        });
        match poll(&mut fds, timeout.as_ref()) {
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
            Ok(0) => anyhow::bail!("Wayland initialization/snapshot timed out"),
            Ok(_) => {}
        }
        let errors = PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL;
        anyhow::ensure!(
            !fds[0].revents().intersects(errors),
            "Wayland compositor disconnected"
        );
        if fds[1]
            .revents()
            .intersects(PollFlags::NVAL | PollFlags::ERR)
        {
            anyhow::bail!("Wayland command wakeup failed");
        }
        if fds[0].revents().contains(PollFlags::IN) {
            guard.read()?;
        } else {
            drop(guard);
        }
        // The next iteration drains the wakeup fd and the complete command queue.
    }
}

impl Dispatch<wl_callback::WlCallback, SyncPoint> for AppData {
    fn event(
        data: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        point: &SyncPoint,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            data.completed_syncs.push(*point);
        }
    }
}

// --- Registry: bind our three globals ---

impl Dispatch<wl_registry::WlRegistry, ()> for AppData {
    fn event(
        data: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            data.globals.push((interface.clone(), version));
            // A global offered below the version we bind is left unbound: binding it would
            // be a protocol error that kills the connection before the required-globals
            // check in wayland_thread_main can report it.
            match interface.as_str() {
                "zcosmic_toplevel_info_v1" if version >= TOPLEVEL_INFO_VERSION => {
                    // Binding deferred until after wl_output is bound — see
                    // AppData::toplevel_info_name and wayland_thread_main.
                    data.toplevel_info_name = Some(name);
                }
                "zcosmic_toplevel_manager_v1" if version >= TOPLEVEL_MANAGER_VERSION => {
                    data.manager = Some(registry.bind::<ZcosmicToplevelManagerV1, _, _>(
                        name, TOPLEVEL_MANAGER_VERSION, qh, (),
                    ));
                }
                "wl_seat" if version >= SEAT_VERSION => {
                    if data.seat.is_none() {
                        data.seat = Some(
                            registry.bind::<wl_seat::WlSeat, _, _>(name, SEAT_VERSION, qh, ())
                        );
                    }
                }
                "wl_output" => {
                    data.outputs.push(
                        registry.bind::<wl_output::WlOutput, _, _>(name, 1, qh, ())
                    );
                }
                "zcosmic_workspace_manager_v1" => {
                    data._workspace_manager = Some(
                        registry.bind::<ZcosmicWorkspaceManagerV1, _, _>(name, 1, qh, ())
                    );
                }
                _ => {}
            }
        }
    }
}

// --- ZcosmicToplevelInfoV1: new toplevel events ---

impl Dispatch<ZcosmicToplevelInfoV1, ()> for AppData {
    fn event(
        data: &mut Self,
        _: &ZcosmicToplevelInfoV1,
        event: zcosmic_toplevel_info_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zcosmic_toplevel_info_v1::Event::Toplevel { toplevel } = event {
            let key = data.next_key;
            data.next_key += 1;
            data.toplevels.push(Toplevel {
                key,
                handle:     toplevel,
                app_id:     String::new(),
                title:      String::new(),
                is_active:  false,
                outputs:    vec![],
                workspaces: vec![],
            });
        }
    }

    event_created_child!(AppData, ZcosmicToplevelInfoV1, [
        zcosmic_toplevel_info_v1::EVT_TOPLEVEL_OPCODE =>
            (ZcosmicToplevelHandleV1, ()),
    ]);
}

// --- ZcosmicToplevelHandleV1: per-window metadata ---

fn is_state_activated(state: &[u8]) -> bool {
    let activated = zcosmic_toplevel_handle_v1::State::Activated as u32;
    state
        .as_chunks::<4>()
        .0
        .iter()
        .any(|b| u32::from_ne_bytes(*b) == activated)
}

impl Dispatch<ZcosmicToplevelHandleV1, ()> for AppData {
    fn event(
        data: &mut Self,
        handle: &ZcosmicToplevelHandleV1,
        event: zcosmic_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(t) = data.toplevels.iter_mut().find(|t| &t.handle == handle) else {
            return;
        };
        match event {
            zcosmic_toplevel_handle_v1::Event::AppId { app_id } => {
                t.app_id = app_id;
            }
            zcosmic_toplevel_handle_v1::Event::Title { title } => {
                t.title = title;
            }
            zcosmic_toplevel_handle_v1::Event::State { state } => {
                let key = t.key;
                data.set_active(key, is_state_activated(&state));
            }
            zcosmic_toplevel_handle_v1::Event::Closed => {
                let key = t.key;
                t.handle.destroy();
                data.closed(key);
            }
            zcosmic_toplevel_handle_v1::Event::OutputEnter { output } => {
                if !t.outputs.contains(&output) {
                    t.outputs.push(output);
                }
            }
            zcosmic_toplevel_handle_v1::Event::OutputLeave { output } => {
                t.outputs.retain(|o| o != &output);
            }
            zcosmic_toplevel_handle_v1::Event::WorkspaceEnter { workspace } => {
                if !t.workspaces.contains(&workspace) {
                    t.workspaces.push(workspace);
                }
            }
            zcosmic_toplevel_handle_v1::Event::WorkspaceLeave { workspace } => {
                t.workspaces.retain(|w| w != &workspace);
            }
            _ => {}
        }
    }
}

// --- Registry for probe_required_globals: registry_queue_init collects the global list
// itself, so there's nothing to handle here ---

struct RegistryProbe;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for RegistryProbe {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event,
             _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

// --- No-op dispatches for manager and seat ---

impl Dispatch<ZcosmicToplevelManagerV1, ()> for AppData {
    fn event(_: &mut Self, _: &ZcosmicToplevelManagerV1,
             _: zcosmic_toplevel_manager_v1::Event, _: &(),
             _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_seat::WlSeat, ()> for AppData {
    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event,
             _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_output::WlOutput, ()> for AppData {
    fn event(_: &mut Self, _: &wl_output::WlOutput, _: wl_output::Event,
             _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

// --- Workspace hierarchy: bound only so zcosmic_toplevel_handle_v1's workspace_enter/
// leave events have valid zcosmic_workspace_handle_v1 objects to reference. We don't
// need names/coordinates/active-state off these — membership identity is enough to
// compare against the currently-active toplevel's own workspace list.

impl Dispatch<ZcosmicWorkspaceManagerV1, ()> for AppData {
    fn event(_: &mut Self, _: &ZcosmicWorkspaceManagerV1,
             _: zcosmic_workspace_manager_v1::Event, _: &(),
             _: &Connection, _: &QueueHandle<Self>) {}

    event_created_child!(AppData, ZcosmicWorkspaceManagerV1, [
        zcosmic_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE =>
            (ZcosmicWorkspaceGroupHandleV1, ()),
    ]);
}

impl Dispatch<ZcosmicWorkspaceGroupHandleV1, ()> for AppData {
    fn event(_: &mut Self, _: &ZcosmicWorkspaceGroupHandleV1,
             _: zcosmic_workspace_group_handle_v1::Event, _: &(),
             _: &Connection, _: &QueueHandle<Self>) {}

    event_created_child!(AppData, ZcosmicWorkspaceGroupHandleV1, [
        zcosmic_workspace_group_handle_v1::EVT_WORKSPACE_OPCODE =>
            (ZcosmicWorkspaceHandleV1, ()),
    ]);
}

impl Dispatch<ZcosmicWorkspaceHandleV1, ()> for AppData {
    fn event(_: &mut Self, _: &ZcosmicWorkspaceHandleV1,
             _: zcosmic_workspace_handle_v1::Event, _: &(),
             _: &Connection, _: &QueueHandle<Self>) {}
}

#[cfg(test)]
mod tests {
    use super::required_globals_status;

    // Minimal protocol fixture: exercises the actual worker/decoder, never the desktop.
    #[test]
    fn simulated_compositor_tracks_focus_and_orders_activation_before_snapshot() {
        use std::io::{Read, Write};
        fn string(value: &str) -> Vec<u8> {
            let mut bytes = ((value.len() + 1) as u32).to_ne_bytes().to_vec();
            bytes.extend_from_slice(value.as_bytes()); bytes.push(0);
            while !bytes.len().is_multiple_of(4) { bytes.push(0); } bytes
        }
        fn event(stream: &mut std::os::unix::net::UnixStream, object: u32, opcode: u16, payload: &[u8]) {
            let mut bytes = object.to_ne_bytes().to_vec();
            bytes.extend_from_slice(&((((payload.len() + 8) as u32) << 16) | opcode as u32).to_ne_bytes());
            bytes.extend_from_slice(payload); stream.write_all(&bytes).unwrap();
        }
        let (socket, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        server.set_read_timeout(Some(std::time::Duration::from_secs(4))).unwrap();
        let mut control = server.try_clone().unwrap();
        let (activated_tx, activated_rx) = std::sync::mpsc::channel();
        let (destroyed_tx, destroyed_rx) = std::sync::mpsc::channel();
        let fake = std::thread::spawn(move || {
            let mut registry = 0; let mut manager = 0;
            loop {
                let mut header = [0; 8]; if server.read_exact(&mut header).is_err() { break; }
                let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
                let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
                let opcode = word & 0xffff; let mut payload = vec![0; (word >> 16) as usize - 8];
                server.read_exact(&mut payload).unwrap();
                if object == 1 && opcode == 1 {
                    registry = u32::from_ne_bytes(payload[..4].try_into().unwrap());
                    for (n, (name, version)) in [("zcosmic_toplevel_info_v1", 1u32), ("zcosmic_toplevel_manager_v1", 1), ("zwlr_layer_shell_v1", 1), ("wl_seat", 7)].iter().enumerate() {
                        let mut global = (n as u32 + 1).to_ne_bytes().to_vec(); global.extend(string(name)); global.extend(version.to_ne_bytes()); event(&mut server, registry, 0, &global);
                    }
                } else if object == 1 && opcode == 0 {
                    let callback = u32::from_ne_bytes(payload[..4].try_into().unwrap());
                    event(&mut server, callback, 0, &0u32.to_ne_bytes());
                    event(&mut server, 1, 1, &callback.to_ne_bytes());
                } else if object == registry && opcode == 0 {
                    let len = u32::from_ne_bytes(payload[4..8].try_into().unwrap()) as usize;
                    let name = std::str::from_utf8(&payload[8..8 + len - 1]).unwrap();
                    let id = u32::from_ne_bytes(payload[payload.len() - 4..].try_into().unwrap());
                    if name == "zcosmic_toplevel_manager_v1" { manager = id; }
                    if name == "zcosmic_toplevel_info_v1" {
                        for (window, app) in [(0xff000000u32, "fixture-a"), (0xff000001, "fixture-b")] {
                            event(&mut server, id, 0, &window.to_ne_bytes());
                            event(&mut server, window, 3, &string(app));
                        }
                        event(&mut server, 0xff000000, 8, &[4u32.to_ne_bytes(), 2u32.to_ne_bytes()].concat());
                    }
                } else if object == 0xff000000 && opcode == 0 {
                    destroyed_tx.send(object).unwrap();
                } else if object == manager && opcode == 2 {
                    let target = u32::from_ne_bytes(payload[..4].try_into().unwrap());
                    activated_tx.send(target).unwrap();
                    event(&mut server, 0xff000000, 8, &0u32.to_ne_bytes());
                    event(&mut server, target, 8, &[4u32.to_ne_bytes(), 2u32.to_ne_bytes()].concat());
                }
            }
        });
        let conn = super::Connection::from_socket(socket).unwrap();
        let mut worker = super::PersistentWorker::spawn_with(move || Ok(conn)).unwrap();
        let snapshot = |worker: &super::PersistentWorker| worker.commands.snapshot(switcher_config::WorkspaceScope::AllWorkspaces).unwrap().blocking_recv().unwrap().unwrap().iter().map(|t| t.handle_key).collect::<Vec<_>>();
        assert_eq!(snapshot(&worker), [0, 1]);
        worker.commands.activate(1).unwrap();
        assert_eq!(snapshot(&worker), [1, 0]);
        assert_eq!(activated_rx.recv().unwrap(), 0xff000001);
        event(&mut control, 0xff000000, 0, &[]);
        assert_eq!(snapshot(&worker), [1]);
        assert_eq!(destroyed_rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap(), 0xff000000);
        worker.commands.activate(0).unwrap();
        assert_eq!(snapshot(&worker), [1]);
        assert!(activated_rx.try_recv().is_err());
        worker.commands.shutdown().unwrap(); worker.join(); drop(worker); drop(control);
        fake.join().unwrap();
    }

    #[test]
    fn persistent_worker_startup_timeout_is_reported_without_compositor_access() {
        let (socket, _unresponsive_server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = super::Connection::from_socket(socket).unwrap();
        let started = std::time::Instant::now();
        let mut worker = super::PersistentWorker::spawn_with(move || Ok(conn)).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        let event = worker.events.take().unwrap().blocking_recv().unwrap();
        assert!(matches!(event, super::WorkerEvent::Stopped(Err(_))));
        worker.join();
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
    }

    #[test]
    fn persistent_worker_disconnect_wakes_the_failure_subscriber() {
        let (socket, server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = super::Connection::from_socket(socket).unwrap();
        let mut worker = super::PersistentWorker::spawn_with(move || Ok(conn)).unwrap();
        drop(server);
        let event = worker.events.take().unwrap().blocking_recv().unwrap();
        assert!(matches!(event, super::WorkerEvent::Stopped(Err(_))));
        worker.join();
    }

    #[test]
    fn shutdown_interrupts_pending_initialization_and_releases_snapshot_waiters() {
        let (socket, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = super::Connection::from_socket(socket).unwrap();
        let mut worker = super::PersistentWorker::spawn_with(move || Ok(conn)).unwrap();
        let snapshot = worker.commands.snapshot(switcher_config::WorkspaceScope::AllWorkspaces).unwrap();
        worker.commands.shutdown().unwrap();
        worker.join();
        assert!(snapshot.blocking_recv().is_err());
    }

    #[test]
    fn persistent_snapshot_uses_stable_keys_and_real_activation_transitions() {
        use super::*;
        use wayland_client::Proxy;
        let (socket, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let mut data = AppData::default();
        for key in [10, 20, 30, 40] {
            data.toplevels.push(Toplevel {
                key, handle: ZcosmicToplevelHandleV1::inert(conn.backend().downgrade()),
                app_id: key.to_string(), title: String::new(), is_active: false,
                outputs: vec![], workspaces: vec![],
            });
        }
        data.set_active(10, true); data.set_active(10, false);
        data.set_active(20, true); data.set_active(20, false);
        data.set_active(30, true); data.set_active(30, false);
        data.set_active(10, true);
        let keys = |data: &AppData| data.snapshot(WorkspaceScope::AllWorkspaces).iter().map(|t| t.handle_key).collect::<Vec<_>>();
        assert_eq!(keys(&data), [10, 30, 20, 40]);
        data.set_active(10, true);
        assert_eq!(keys(&data), [10, 30, 20, 40]);
        data.closed(20);
        assert_eq!(keys(&data), [10, 30, 40]);
        assert!(data.window(20).is_none());
        assert_eq!(data.window(30).unwrap().key, 30);
    }

    #[test]
    fn monitor_snapshot_preserves_mru_and_last_focused_output_reference() {
        use super::*;
        use wayland_client::Proxy;
        let (socket, _server) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let queue = conn.new_event_queue::<AppData>(); let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let first = registry.bind::<wl_output::WlOutput, _, _>(100, 1, &qh, ());
        let other = registry.bind::<wl_output::WlOutput, _, _>(101, 1, &qh, ());
        let mut data = AppData::default();
        for (key, output) in [(10, &first), (20, &other), (30, &first)] {
            data.toplevels.push(Toplevel { key, handle: ZcosmicToplevelHandleV1::inert(conn.backend().downgrade()),
                app_id: key.to_string(), title: String::new(), is_active: false,
                outputs: vec![output.clone()], workspaces: vec![] });
            data.set_active(key, true); data.set_active(key, false);
        }
        let keys = data.snapshot(WorkspaceScope::CurrentOutput).iter().map(|t| t.handle_key).collect::<Vec<_>>();
        assert_eq!(keys, [30, 10]);
        data.closed(30); data.closed(10);
        assert_eq!(data.snapshot(WorkspaceScope::CurrentOutput).len(), 1);
    }

    fn advertised(globals: &[(&str, u32)]) -> Vec<(String, u32)> {
        globals.iter().map(|&(i, v)| (i.to_string(), v)).collect()
    }

    fn line_for(globals: &[(&str, u32)], interface: &str) -> String {
        required_globals_status(&advertised(globals)).iter()
            .map(ToString::to_string)
            .find(|l| l.starts_with(&format!("{interface}:")))
            .unwrap()
    }

    #[test]
    fn everything_offered_is_ok() {
        let globals = [
            ("zcosmic_toplevel_info_v1", 3),
            ("zcosmic_toplevel_manager_v1", 4),
            ("zwlr_layer_shell_v1", 5),
            ("wl_seat", 9),
        ];
        assert!(required_globals_status(&advertised(&globals)).iter().all(|s| s.ok()));
    }

    #[test]
    fn missing_global_is_reported() {
        let globals = [("zcosmic_toplevel_info_v1", 3), ("zwlr_layer_shell_v1", 5), ("wl_seat", 9)];
        let statuses = required_globals_status(&advertised(&globals));
        assert_eq!(statuses.iter().filter(|s| !s.ok()).count(), 1);
        assert_eq!(
            line_for(&globals, "zcosmic_toplevel_manager_v1"),
            "zcosmic_toplevel_manager_v1: NOT offered (needs v1)",
        );
    }

    #[test]
    fn version_below_the_one_we_bind_is_too_old() {
        let globals = [("wl_seat", 5)];
        assert_eq!(line_for(&globals, "wl_seat"), "wl_seat: TOO OLD (v5, needs v7)");
    }

    /// A seat advertised twice counts as its highest version.
    #[test]
    fn repeated_global_uses_highest_version() {
        let globals = [("wl_seat", 5), ("wl_seat", 8)];
        assert_eq!(line_for(&globals, "wl_seat"), "wl_seat: ok (v8, needs v7)");
    }

    #[test]
    fn state_activation_parses_native_endian_chunks() {
        use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1;

        let activated = zcosmic_toplevel_handle_v1::State::Activated as u32;
        let maximized = zcosmic_toplevel_handle_v1::State::Maximized as u32;

        let mut bytes = Vec::new();
        bytes.extend_from_slice(&maximized.to_ne_bytes());
        assert!(!super::is_state_activated(&bytes));

        bytes.extend_from_slice(&activated.to_ne_bytes());
        assert!(super::is_state_activated(&bytes));

        // trailing unaligned bytes are ignored safely without panics
        bytes.push(0xFF);
        bytes.push(0xFE);
        assert!(super::is_state_activated(&bytes));

        let empty = vec![];
        assert!(!super::is_state_activated(&empty));
    }
}
