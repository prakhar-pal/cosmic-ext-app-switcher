//! Resident application: asynchronous IPC/worker events and per-opening overlays.
use crate::{
    app::{AppSwitcher, Message as OverlayMessage},
    ipc::{self, Command, Envelope, Invocation},
    session::{Effect, Session},
    wayland::{self, ActivateCommand, ToplevelEntry, WorkerEvent, WorkerSender},
};
use cosmic::iced::futures::SinkExt;
use cosmic::{
    Element,
    app::{Application, Core, Settings, Task},
    iced::{self, Subscription, window::Id},
};
use std::{
    hash::{Hash, Hasher},
    sync::{Arc, Mutex, mpsc},
    time::Instant,
};
use switcher_config::{Theme, WorkspaceScope};

struct Shared<T>(Arc<Mutex<Option<T>>>);
impl<T> Shared<T> {
    fn new(value: Option<T>) -> Self {
        Self(Arc::new(Mutex::new(value)))
    }
}
impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<T> PartialEq for Shared<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl<T> Eq for Shared<T> {}
impl<T> Hash for Shared<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}
type Listener = Shared<std::os::unix::net::UnixListener>;
type Events = Shared<tokio::sync::mpsc::UnboundedReceiver<WorkerEvent>>;

struct Flags {
    listener: Listener,
    events: Events,
    commands: WorkerSender,
    initial: Invocation,
    failure: Arc<Mutex<Option<String>>>,
}
struct Resident {
    core: Core,
    session: Session,
    overlay: Option<AppSwitcher>,
    overlay_rx: Option<mpsc::Receiver<ActivateCommand>>,
    closing: Option<(u64, Id)>,
    progress: Option<(u64, Instant)>,
    listener: Listener,
    events: Events,
    commands: WorkerSender,
    failure: Arc<Mutex<Option<String>>>,
    stopping: bool,
}
#[derive(Debug, Clone)]
enum Message {
    Invoke(Envelope),
    Snapshot(u64, Result<Vec<ToplevelEntry>, String>, Theme, bool),
    Overlay(u64, OverlayMessage),
    SurfaceDone(u64, Id),
    Timer(u64, Instant, bool),
    Worker(WorkerEvent),
    Fatal(String),
}

impl Resident {
    fn fail(&mut self, error: String) -> Task<Message> {
        log::error!("resident switcher: {error}; the next invocation can restart it");
        *self.failure.lock().unwrap() = Some(error);
        self.stopping = true;
        let _ = self.commands.shutdown();
        iced::exit()
    }
    fn opening(&mut self, invocation: Invocation) -> Task<Message> {
        let generation = self.session.generation;
        self.progress = Some((generation, Instant::now() + wayland::OPERATION_TIMEOUT));
        let scope = invocation.scope.map_or_else(
            || crate::load::<WorkspaceScope>("workspace_scope"),
            WorkspaceScope::from,
        );
        let reply = match self.commands.snapshot(scope) {
            Ok(rx) => rx,
            Err(e) => return self.fail(e.to_string()),
        };
        Task::perform(
            async move {
                let result = reply
                    .await
                    .unwrap_or_else(|_| Err("Wayland snapshot worker disconnected".into()));
                (
                    result,
                    crate::load::<Theme>("theme"),
                    crate::load::<bool>("hide_title"),
                )
            },
            move |(result, theme, hide)| {
                cosmic::Action::App(Message::Snapshot(generation, result, theme, hide))
            },
        )
    }
    fn invoke(&mut self, invocation: Invocation) -> Task<Message> {
        if self.stopping {
            return Task::none();
        }
        match self.session.invoke(invocation) {
            Effect::Open(first) => self.opening(first),
            Effect::Cycle(reverse) => self.overlay_message(
                self.session.generation,
                if reverse {
                    OverlayMessage::SelectPrev
                } else {
                    OverlayMessage::SelectNext
                },
            ),
            Effect::Queued => Task::none(),
        }
    }
    fn overlay_message(&mut self, generation: u64, message: OverlayMessage) -> Task<Message> {
        if generation != self.session.generation || self.stopping {
            return Task::none();
        }
        let Some(overlay) = self.overlay.as_mut() else {
            return Task::none();
        };
        let surface = overlay.surface_id();
        let task = overlay
            .update(message)
            .map(move |action| map_action(generation, action));
        if let Some(ActivateCommand::Activate(key)) =
            self.overlay_rx.as_ref().and_then(|rx| rx.try_recv().ok())
            && let Err(e) = self.commands.activate(key)
        {
            return self.fail(e.to_string());
        }
        if self
            .overlay
            .as_ref()
            .is_some_and(|overlay| overlay.toplevels.is_empty())
        {
            self.overlay = None;
            self.overlay_rx = None;
            self.session.begin_close();
            self.closing = Some((generation, surface));
            self.progress = Some((generation, Instant::now() + wayland::OPERATION_TIMEOUT));
        }
        task
    }
    fn surface_done(&mut self, generation: u64, surface: Id) -> Task<Message> {
        if generation == self.session.generation
            && self
                .overlay
                .as_ref()
                .is_some_and(|overlay| overlay.surface_id() == surface)
        {
            // Compositor closure may arrive without an Unfocused event. The
            // surface is already gone: retire it without activation/destruction.
            self.overlay = None;
            self.overlay_rx = None;
            self.progress = None;
            self.closing = None;
            self.session.phase = crate::session::Phase::Idle;
            return Task::none();
        }
        if self.closing != Some((generation, surface)) {
            return Task::none();
        }
        self.closing = None;
        self.progress = None;
        match self.session.closed(generation) {
            Some(first) => self.opening(first),
            None => Task::none(),
        }
    }
}

impl Application for Resident {
    type Executor = cosmic::executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = "io.github.cosmic-ext-app-switcher";
    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }
    fn init(core: Core, flags: Flags) -> (Self, Task<Message>) {
        let mut app = Self {
            core,
            session: Session::default(),
            overlay: None,
            overlay_rx: None,
            closing: None,
            progress: None,
            listener: flags.listener,
            events: flags.events,
            commands: flags.commands,
            failure: flags.failure,
            stopping: false,
        };
        let task = app.invoke(flags.initial);
        (app, task)
    }
    fn update(&mut self, message: Message) -> Task<Message> {
        if self.stopping {
            return Task::none();
        }
        match message {
            Message::Invoke(envelope) => match envelope.command {
                Command::Invoke(invocation) => {
                    let task = self.invoke(invocation);
                    envelope.respond(!self.stopping);
                    task
                }
                Command::Stop => {
                    self.stopping = true;
                    envelope.respond(self.commands.shutdown().is_ok());
                    // Application exit drops all surfaces. main joins the woken worker
                    // before releasing endpoint ownership; --stop waits for that release.
                    iced::exit()
                }
            },
            Message::Snapshot(generation, result, theme, hide) => {
                if generation != self.session.generation {
                    return Task::none();
                }
                let Some(first) = self.session.opening() else {
                    return Task::none();
                };
                let windows = match result {
                    Ok(windows) => windows,
                    Err(e) => return self.fail(e),
                };
                self.progress = None;
                let Some(selected) = self.session.snapshot(generation, windows.len()) else {
                    return Task::none();
                };
                let (tx, rx) = mpsc::sync_channel(4);
                let (mut overlay, task) = AppSwitcher::new(
                    windows,
                    first.reverse,
                    first.shortcut,
                    tx,
                    theme,
                    hide,
                );
                overlay.selected = selected;
                self.overlay = Some(overlay);
                self.overlay_rx = Some(rx);
                task.map(move |action| map_action(generation, action))
            }
            Message::Overlay(generation, event) => self.overlay_message(generation, event),
            Message::SurfaceDone(generation, surface) => self.surface_done(generation, surface),
            Message::Timer(generation, deadline, progress) => {
                if generation != self.session.generation || Instant::now() < deadline {
                    return Task::none();
                }
                if progress {
                    if self.progress == Some((generation, deadline)) {
                        return self.fail("overlay opening/teardown timed out".into());
                    }
                } else if self.overlay.as_ref().and_then(AppSwitcher::next_deadline)
                    == Some(deadline)
                {
                    return self.overlay_message(generation, OverlayMessage::Tick(Instant::now()));
                }
                Task::none()
            }
            Message::Worker(WorkerEvent::Ready) => Task::none(),
            Message::Worker(WorkerEvent::Stopped(result)) => self.fail(
                result
                    .err()
                    .unwrap_or_else(|| "Wayland worker stopped unexpectedly".into()),
            ),
            Message::Fatal(error) => self.fail(error),
        }
    }
    fn subscription(&self) -> Subscription<Message> {
        let generation = self.session.generation;
        let surface = self
            .overlay
            .as_ref()
            .map(AppSwitcher::surface_id)
            .or_else(|| self.closing.map(|(_, id)| id));
        let input = iced::event::listen_with(|event, _, window| Some((event, window)))
            .with((generation, surface))
            .filter_map(|((generation, surface), (event, window))| {
                if Some(window) != surface {
                    return None;
                }
                match event {
                    iced::Event::PlatformSpecific(iced::event::PlatformSpecific::Wayland(
                        iced::event::wayland::Event::Layer(
                            iced::event::wayland::LayerEvent::Done,
                            _,
                            _,
                        ),
                    )) => surface.map(|id| Message::SurfaceDone(generation, id)),
                    iced::Event::Keyboard(key) => {
                        Some(Message::Overlay(generation, OverlayMessage::KeyEvent(key)))
                    }
                    iced::Event::Window(iced::window::Event::Unfocused) => {
                        Some(Message::Overlay(generation, OverlayMessage::Cancel))
                    }
                    _ => None,
                }
            });
        let socket = Subscription::run_with(self.listener.clone(), |shared| {
            let listener = shared.0.clone();
            iced::stream::channel(
                16,
                move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
                    let listener = listener.lock().unwrap().take();
                    if let Some(listener) = listener {
                        match tokio::net::UnixListener::from_std(listener) {
                            Ok(listener) => {
                                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                                let mut errors = out.clone();
                                let server = AbortServer(tokio::spawn(async move {
                                    if let Err(e) = ipc::serve(listener, tx).await {
                                        let _ = errors
                                            .send(Message::Fatal(format!(
                                                "IPC listener failed: {e}"
                                            )))
                                            .await;
                                    }
                                }));
                                while let Some(request) = rx.recv().await {
                                    if out.send(Message::Invoke(request)).await.is_err() {
                                        break;
                                    }
                                }
                                drop(server);
                            }
                            Err(e) => {
                                let _ = out
                                    .send(Message::Fatal(format!("IPC listener failed: {e}")))
                                    .await;
                            }
                        }
                    } else {
                        let _ = out
                            .send(Message::Fatal("IPC listener was lost".into()))
                            .await;
                    }
                    std::future::pending::<()>().await;
                },
            )
        });
        let worker = Subscription::run_with(self.events.clone(), |shared| {
            let events = shared.0.clone();
            iced::stream::channel(
                4,
                move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
                    let events = events.lock().unwrap().take();
                    if let Some(mut events) = events {
                        while let Some(event) = events.recv().await {
                            if out.send(Message::Worker(event)).await.is_err() {
                                break;
                            }
                        }
                    }
                    let _ = out
                        .send(Message::Fatal("Wayland worker event stream ended".into()))
                        .await;
                    std::future::pending::<()>().await;
                },
            )
        });
        let mut subscriptions = vec![input, socket, worker];
        if let Some((generation, deadline)) = self.progress {
            subscriptions.push(timer(generation, deadline, true));
        }
        if let Some(deadline) = self.overlay.as_ref().and_then(AppSwitcher::next_deadline) {
            subscriptions.push(timer(generation, deadline, false));
        }
        Subscription::batch(subscriptions)
    }
    fn view(&self) -> Element<'_, Message> {
        match &self.overlay {
            Some(overlay) => {
                let generation = self.session.generation;
                overlay
                    .view()
                    .map(move |event| Message::Overlay(generation, event))
            }
            None => cosmic::widget::text("").into(),
        }
    }
    fn view_window(&self, id: Id) -> Element<'_, Message> {
        if self
            .overlay
            .as_ref()
            .is_some_and(|overlay| overlay.surface_id() == id)
        {
            self.view()
        } else {
            cosmic::widget::text("").into()
        }
    }
}
struct AbortServer(tokio::task::JoinHandle<()>);
impl Drop for AbortServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}
fn timer(generation: u64, deadline: Instant, progress: bool) -> Subscription<Message> {
    Subscription::run_with((generation, deadline, progress), |value| {
        let (generation, deadline, progress) = *value;
        iced::stream::channel(
            1,
            move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
                tokio::time::sleep_until(deadline.into()).await;
                let _ = out
                    .send(Message::Timer(generation, deadline, progress))
                    .await;
                std::future::pending::<()>().await;
            },
        )
    })
}
fn map_action(generation: u64, action: cosmic::Action<OverlayMessage>) -> cosmic::Action<Message> {
    match action {
        cosmic::Action::App(event) => cosmic::Action::App(Message::Overlay(generation, event)),
        cosmic::Action::Cosmic(action) => cosmic::Action::Cosmic(action),
        cosmic::Action::None => cosmic::Action::None,
    }
}
pub fn run(
    owner: &mut ipc::Owner,
    initial: Invocation,
    worker: &mut wayland::PersistentWorker,
) -> anyhow::Result<()> {
    let failure = Arc::new(Mutex::new(None));
    let flags = Flags {
        listener: Shared::new(Some(owner.take_listener())),
        events: Shared::new(worker.events.take()),
        commands: worker.commands.clone(),
        initial,
        failure: failure.clone(),
    };
    cosmic::app::run::<Resident>(Settings::default().no_main_window(true), flags)
        .map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let error = failure.lock().unwrap().take();
    if let Some(error) = error {
        anyhow::bail!(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compositor_closed_visible_surface_retires_it_and_allows_reopening() {
        let (mut app, _rx) = fixture();
        let generation = app.session.generation;
        let _ = app.update(Message::Snapshot(
            generation,
            Ok(windows(10)),
            Theme::Dark,
            false,
        ));
        let surface = app.overlay.as_ref().unwrap().surface_id();
        let _ = app.surface_done(generation, surface);
        assert!(
            app.overlay.is_none(),
            "compositor closed surface must not remain a visible session"
        );
        assert!(matches!(app.session.phase, crate::session::Phase::Idle));
        let _ = app.invoke(Invocation {
            reverse: false,
            shortcut: true,
            scope: None,
        });
        assert!(app.session.opening().is_some());
        assert!(app.session.generation > generation);
    }
    fn fixture() -> (
        Resident,
        crate::wake::Receiver<crate::wayland::WorkerCommand>,
    ) {
        let (tx, rx) = crate::wake::channel().unwrap();
        let (mut app, _) = Resident::init(
            Core::default(),
            Flags {
                listener: Shared::new(None),
                events: Shared::new(None),
                commands: WorkerSender(tx),
                failure: Arc::new(Mutex::new(None)),
                initial: Invocation {
                    reverse: false,
                    shortcut: true,
                    scope: Some(crate::ScopeArg::All),
                },
            },
        );
        assert!(app.overlay.is_none());
        app.progress = None;
        (app, rx)
    }
    fn windows(base: usize) -> Vec<ToplevelEntry> {
        (0..3)
            .map(|n| ToplevelEntry {
                handle_key: base + n,
                app_id: String::new(),
                title: String::new(),
            })
            .collect()
    }
    #[test]
    fn reopen_forwards_scope_resets_settings_and_ignores_old_surface_events() {
        let (mut app, rx) = fixture();
        assert!(matches!(
            rx.queue.try_recv(),
            Ok(crate::wayland::WorkerCommand::Snapshot(
                WorkspaceScope::AllWorkspaces,
                _
            ))
        ));
        let old = app.session.generation;
        let _ = app.update(Message::Snapshot(old, Ok(windows(10)), Theme::Dark, false));
        assert_eq!(app.overlay.as_ref().unwrap().selected, 1);
        let surface = app.overlay.as_ref().unwrap().surface_id();
        let _ = app.overlay_message(old, OverlayMessage::Activate);
        assert!(matches!(
            rx.queue.try_recv(),
            Ok(crate::wayland::WorkerCommand::Activate(11))
        ));
        assert!(app.overlay.is_none());
        let next = Invocation {
            reverse: true,
            shortcut: false,
            scope: Some(crate::ScopeArg::CurrentMonitor),
        };
        let _ = app.invoke(next);
        let _ = app.invoke(Invocation {
            reverse: false,
            ..next
        });
        let _ = app.invoke(Invocation {
            reverse: true,
            ..next
        });
        let _ = app.surface_done(old, surface);
        assert!(matches!(
            rx.queue.try_recv(),
            Ok(crate::wayland::WorkerCommand::Snapshot(
                WorkspaceScope::CurrentOutput,
                _
            ))
        ));
        let new = app.session.generation;
        let _ = app.update(Message::Snapshot(new, Ok(windows(20)), Theme::Light, true));
        assert_eq!(app.overlay.as_ref().unwrap().selected, 2);
        assert!(app.overlay.as_ref().unwrap().hide_title);
        assert_ne!(app.overlay.as_ref().unwrap().surface_id(), surface);
        let _ = app.overlay_message(old, OverlayMessage::Cancel);
        let _ = app.surface_done(old, surface);
        assert!(app.overlay.is_some());
        assert_eq!(app.overlay.as_ref().unwrap().toplevels[2].handle_key, 22);
    }
    #[test]
    fn old_deadlines_are_ignored_and_missing_completion_stops_the_resident() {
        let (mut app, _rx) = fixture();
        let generation = app.session.generation;
        let deadline = Instant::now();
        app.progress = Some((generation, deadline));
        let _ = app.update(Message::Timer(generation - 1, deadline, true));
        assert!(!app.stopping);
        let _ = app.update(Message::Timer(generation, deadline, true));
        assert!(app.stopping);
        assert!(app.failure.lock().unwrap().is_some());
    }
    #[test]
    fn hidden_worker_failure_is_terminal_and_empty_snapshots_can_reopen() {
        let (mut app, _rx) = fixture();
        let generation = app.session.generation;
        let _ = app.update(Message::Snapshot(
            generation,
            Ok(vec![]),
            Theme::Dark,
            false,
        ));
        assert!(matches!(app.session.phase, crate::session::Phase::Idle));
        assert!(app.progress.is_none());
        let _ = app.invoke(Invocation {
            reverse: false,
            scope: None,
            shortcut: true,
        });
        assert!(app.session.opening().is_some());
        let _ = app.update(Message::Worker(WorkerEvent::Stopped(Err(
            "fixture disconnect".into(),
        ))));
        assert!(app.stopping);
        assert!(
            app.failure
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .contains("fixture disconnect")
        );
    }
}
