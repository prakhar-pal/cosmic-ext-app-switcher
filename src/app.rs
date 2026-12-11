use std::sync::mpsc;
use cosmic::{
    app::Task,
    iced::{
        keyboard::{self, key::Named},
        window::Id as WindowId,
    },
    iced::platform_specific::shell::wayland::commands::layer_surface::{
        Anchor, KeyboardInteractivity, Layer, get_layer_surface, destroy_layer_surface,
    },
    iced::platform_specific::runtime::wayland::layer_surface::SctkLayerSurfaceSettings,
};
use crate::wayland::{ActivateCommand, ToplevelEntry};
use switcher_config::{Theme, ThemeValues};

pub const INACTIVITY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

pub struct AppSwitcher {
    pub toplevels:     Vec<ToplevelEntry>,
    pub selected:      usize,
    cmd_tx:            mpsc::SyncSender<ActivateCommand>,
    super_held:        bool,
    alt_held:          bool,
    modifiers:         keyboard::Modifiers,
    initial_shortcut:  bool,
    pending_activation: Option<std::time::Instant>,
    surface_id:        WindowId,
    pub theme:         ThemeValues,
    pub hide_title:    bool,
    pub visuals:       Vec<crate::icons::AppVisual>,
    pub last_activity: std::time::Instant,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectNext,
    SelectPrev,
    SelectIndex(usize),
    Activate,
    Cancel,
    KeyEvent(keyboard::Event),
    Tick(std::time::Instant),
}

impl AppSwitcher {
    pub(crate) fn new(
        toplevels: Vec<ToplevelEntry>,
        reverse: bool,
        shortcut: bool,
        cmd_tx: mpsc::SyncSender<ActivateCommand>,
        theme_preset: Theme,
        hide_title: bool,
    ) -> (Self, Task<Message>) {
        let n = toplevels.len();
        let selected = if reverse {
            n.saturating_sub(1)
        } else {
            1.min(n.saturating_sub(1))
        };

        let theme = theme_preset.values();
        let (surface_w, surface_h) = crate::ui::surface_size(toplevels.len(), hide_title);
        let visuals: Vec<crate::icons::AppVisual> = toplevels
            .iter()
            .map(|t| crate::icons::visual_for(&t.app_id, &t.title, crate::ui::ICON_SIZE))
            .collect();

        let surface_id = WindowId::unique();
        let layer_task = get_layer_surface::<cosmic::Action<Message>>(SctkLayerSurfaceSettings {
            id: surface_id,
            layer: Layer::Overlay,
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            anchor: Anchor::empty(),
            size: Some((Some(surface_w), Some(surface_h))),
            ..Default::default()
        });

        (
            AppSwitcher {
                toplevels,
                selected,
                cmd_tx,
                super_held: false,
                alt_held: false,
                modifiers: keyboard::Modifiers::empty(),
                initial_shortcut: shortcut,
                pending_activation: None,
                surface_id,
                theme,
                hide_title,
                visuals,
                last_activity: std::time::Instant::now(),
            },
            layer_task,
        )
    }

    pub(crate) fn update(&mut self, msg: Message) -> Task<Message> {
        let n = self.toplevels.len();
        if n == 0 && !matches!(&msg, Message::Cancel | Message::KeyEvent(_)) {
            return Task::none();
        }
        match msg {
            Message::SelectNext => {
                self.last_activity = std::time::Instant::now();
                if self.pending_activation.is_some() {
                    self.pending_activation = Some(self.last_activity + std::time::Duration::from_millis(100));
                }
                self.selected = (self.selected + 1) % n;
            }
            Message::SelectPrev => {
                self.last_activity = std::time::Instant::now();
                if self.pending_activation.is_some() {
                    self.pending_activation = Some(self.last_activity + std::time::Duration::from_millis(100));
                }
                self.selected = (self.selected + n - 1) % n;
            }
            Message::SelectIndex(i) => {
                self.last_activity = std::time::Instant::now();
                if i < n {
                    self.selected = i;
                }
            }
            Message::Tick(now) => {
                if self.pending_activation.is_some_and(|deadline| now >= deadline) {
                    self.pending_activation = None;
                    return self.update(Message::Activate);
                }
                if !self.initial_shortcut && self.modifiers.is_empty() && now.duration_since(self.last_activity) >= INACTIVITY_TIMEOUT {
                    log::info!("Inactivity timeout expired; activating selected window");
                    return self.update(Message::Activate);
                }
            }
            Message::Activate => {
                let Some(selected) = self.toplevels.get(self.selected) else { return Task::none(); };
                self.cmd_tx
                    .send(ActivateCommand::Activate(selected.handle_key))
                    .ok();
                self.toplevels.clear();
                return destroy_layer_surface(self.surface_id);
            }
            Message::Cancel => {
                self.cmd_tx.send(ActivateCommand::Cancel).ok();
                self.toplevels.clear();
                return destroy_layer_surface(self.surface_id);
            }
            Message::KeyEvent(ke) => {
                self.last_activity = std::time::Instant::now();
                match ke {
                    keyboard::Event::KeyPressed { key, modifiers, .. } => {
                        self.modifiers = modifiers;
                        if modifiers.logo() {
                            self.super_held = true;
                        }
                        if modifiers.alt() {
                            self.alt_held = true;
                        }
                        match key {
                            cosmic::iced::keyboard::Key::Named(Named::Tab) => {
                                return self.update(if modifiers.shift() {
                                    Message::SelectPrev
                                } else {
                                    Message::SelectNext
                                });
                            }
                            cosmic::iced::keyboard::Key::Named(Named::Escape) => {
                                return self.update(Message::Cancel);
                            }
                            cosmic::iced::keyboard::Key::Named(Named::Enter) => {
                                return self.update(Message::Activate);
                            }
                            _ => {}
                        }
                    }
                    keyboard::Event::ModifiersChanged(mods) => {
                        self.modifiers = mods;
                        if mods.alt() || mods.logo() {
                            self.pending_activation = None;
                        }
                        let first = std::mem::take(&mut self.initial_shortcut);
                        if first && !mods.alt() && !mods.logo() {
                            self.pending_activation = Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
                        }
                        let activate = (self.super_held || self.alt_held) && !mods.logo() && !mods.alt();
                        self.super_held = mods.logo();
                        self.alt_held = mods.alt();
                        if activate {
                            return self.update(Message::Activate);
                        }
                    }
                    _ => {}
                }
            }
        }
        Task::none()
    }


    pub(crate) fn view(&self) -> cosmic::Element<'_, Message> {
        crate::ui::view(self)
    }

    pub(crate) fn surface_id(&self) -> WindowId { self.surface_id }

    pub(crate) fn next_deadline(&self) -> Option<std::time::Instant> {
        let idle = (!self.initial_shortcut && self.modifiers.is_empty()).then_some(self.last_activity + INACTIVITY_TIMEOUT);
        self.pending_activation.into_iter().chain(idle).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::keyboard::{self, key::Named, Modifiers};

    #[test]
    fn releasing_one_switching_modifier_does_not_activate_while_the_other_is_held() {
        let (mut app, rx) = switcher_for_test(true, 1);
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::ALT | Modifiers::LOGO)));
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::ALT)));
        assert!(rx.try_recv().is_err());
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
        assert_eq!(rx.try_recv().unwrap(), ActivateCommand::Activate(1));
    }

    #[test]
    fn empty_persistent_overlay_ignores_late_cycles_and_activation() {
        let (mut app, rx) = switcher_for_test(true, 1);
        app.toplevels.clear();
        for message in [Message::SelectNext, Message::SelectPrev, Message::Activate, Message::SelectIndex(99)] {
            let _ = app.update(message);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn one_shot_deadlines_follow_quick_release_and_direct_launch_activity() {
        let (mut shortcut, _rx) = switcher_for_test(true, 1);
        assert_eq!(shortcut.next_deadline(), None);
        let _ = shortcut.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
        assert_eq!(shortcut.next_deadline(), shortcut.pending_activation);
        let _ = shortcut.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::ALT)));
        assert_eq!(shortcut.next_deadline(), None);
        let (mut direct, _rx) = switcher_for_test(false, 1);
        assert_eq!(direct.next_deadline(), Some(direct.last_activity + INACTIVITY_TIMEOUT));
        let _ = direct.update(Message::SelectNext);
        assert_eq!(direct.next_deadline(), Some(direct.last_activity + INACTIVITY_TIMEOUT));
    }

    fn switcher_for_test(shortcut: bool, selected: usize) -> (AppSwitcher, mpsc::Receiver<ActivateCommand>) {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(4);
        let toplevels = (0..3).map(|i| ToplevelEntry {
            app_id: i.to_string(), title: i.to_string(), handle_key: i,
        }).collect();
        (AppSwitcher {
            toplevels, selected, cmd_tx,
            super_held: false, alt_held: false, modifiers: Modifiers::empty(),
            initial_shortcut: shortcut, pending_activation: None, surface_id: WindowId::unique(),
            theme: Theme::Dark.values(), hide_title: false, visuals: vec![],
            last_activity: std::time::Instant::now(),
        }, cmd_rx)
    }

    #[test]
    fn persistent_sessions_reset_modifiers_and_settling_on_every_open() {
        for _ in 0..2 {
            let (mut app, rx) = switcher_for_test(true, 1);
            assert!(!app.alt_held && !app.super_held);
            assert!(app.modifiers.is_empty() && app.pending_activation.is_none());
            let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
            let deadline = app.pending_activation.unwrap();
            let _ = app.update(Message::Tick(deadline - std::time::Duration::from_millis(1)));
            assert!(rx.try_recv().is_err());
            let _ = app.update(Message::Tick(deadline));
            assert!(matches!(rx.try_recv(), Ok(ActivateCommand::Activate(1))));
            assert!(rx.try_recv().is_err());
            assert!(app.toplevels.is_empty());
        }
    }

    #[test]
    fn persistent_cancel_closes_session() {
        let (mut app, rx) = switcher_for_test(true, 1);
        let _ = app.update(Message::Cancel);
        assert!(matches!(rx.try_recv(), Ok(ActivateCommand::Cancel)));
        assert!(app.toplevels.is_empty());
    }

    #[test]
    fn quick_shortcut_activates_initial_next_or_previous_selection() {
        for selected in [1, 2] {
            let (mut app, rx) = switcher_for_test(true, selected);
            let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
            assert!(rx.try_recv().is_err());
            let _ = app.update(Message::Tick(std::time::Instant::now() + std::time::Duration::from_millis(100)));
            assert!(matches!(rx.try_recv(), Ok(ActivateCommand::Activate(i)) if i == selected));
        }
    }

    #[test]
    fn cycling_restarts_pending_activation_and_uses_latest_selection() {
        let (mut app, rx) = switcher_for_test(true, 1);
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
        let old_deadline = app.pending_activation.unwrap();
        let _ = app.update(Message::SelectNext);
        let new_deadline = app.pending_activation.unwrap();
        assert!(new_deadline >= old_deadline);
        let _ = app.update(Message::Tick(new_deadline));
        assert!(matches!(rx.try_recv(), Ok(ActivateCommand::Activate(2))));
    }

    #[test]
    fn modifier_press_cancels_pending_activation_until_release() {
        let (mut app, rx) = switcher_for_test(true, 1);
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
        let deadline = app.pending_activation.unwrap();
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::ALT)));
        let _ = app.update(Message::Tick(deadline));
        assert!(rx.try_recv().is_err());
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
        assert!(matches!(rx.try_recv(), Ok(ActivateCommand::Activate(1))));
    }

    #[test]
    fn initial_held_modifier_waits_for_release_and_prevents_timeout() {
        for modifier in [Modifiers::ALT, Modifiers::LOGO] {
            let (mut app, rx) = switcher_for_test(true, 1);
            let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(modifier)));
            let _ = app.update(Message::Tick(app.last_activity + INACTIVITY_TIMEOUT + std::time::Duration::from_secs(1)));
            assert!(rx.try_recv().is_err());
            let _ = app.update(Message::SelectNext);
            let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
            assert!(matches!(rx.try_recv(), Ok(ActivateCommand::Activate(2))));
        }
    }

    #[test]
    fn direct_launch_waits_and_all_modifiers_block_timeout() {
        let (mut app, rx) = switcher_for_test(false, 1);
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
        assert!(rx.try_recv().is_err());
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::SHIFT)));
        let _ = app.update(Message::Tick(app.last_activity + INACTIVITY_TIMEOUT + std::time::Duration::from_secs(1)));
        assert!(rx.try_recv().is_err());
        let _ = app.update(Message::KeyEvent(keyboard::Event::ModifiersChanged(Modifiers::empty())));
        let _ = app.update(Message::Tick(app.last_activity + INACTIVITY_TIMEOUT));
        assert!(matches!(rx.try_recv(), Ok(ActivateCommand::Activate(1))));
    }

    #[test]
    fn shortcut_does_not_timeout_before_initial_modifier_state() {
        let (mut app, rx) = switcher_for_test(true, 1);
        let _ = app.update(Message::Tick(app.last_activity + INACTIVITY_TIMEOUT + std::time::Duration::from_secs(1)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn inactivity_timeout_triggers_activation() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(1);
        let toplevels = vec![ToplevelEntry {
            app_id: "test".into(),
            title: "Test App".into(),
            handle_key: 7,
        }];
        let mut app = AppSwitcher {
            toplevels,
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now() - INACTIVITY_TIMEOUT - std::time::Duration::from_secs(1),
        };

        let _ = app.update(Message::Tick(std::time::Instant::now()));

        match cmd_rx.try_recv() {
            Ok(ActivateCommand::Activate(key)) => assert_eq!(key, 7),
            other => panic!("expected Activate(7) on timeout, got {other:?}"),
        }
    }

    #[test]
    fn user_activity_resets_inactivity_timeout() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(1);
        let toplevels = vec![
            ToplevelEntry { app_id: "a".into(), title: "A".into(), handle_key: 1 },
            ToplevelEntry { app_id: "b".into(), title: "B".into(), handle_key: 2 },
        ];
        let mut app = AppSwitcher {
            toplevels,
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now() - INACTIVITY_TIMEOUT,
        };

        // User interacts (cycles to next window) -> last_activity is reset
        let _ = app.update(Message::SelectNext);
        assert_eq!(app.selected, 1);
        assert!(std::time::Instant::now().duration_since(app.last_activity) < std::time::Duration::from_millis(100));

        // Tick right after: should NOT activate because timeout was reset
        let _ = app.update(Message::Tick(std::time::Instant::now()));
        assert!(cmd_rx.try_recv().is_err(), "should not activate immediately after user activity");
    }

    #[test]
    fn alt_held_recorded_on_key_press_and_activates_on_release() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(1);
        let toplevels = vec![ToplevelEntry {
            app_id: "test".into(),
            title: "Test App".into(),
            handle_key: 42,
        }];
        let mut app = AppSwitcher {
            toplevels,
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now(),
        };

        // User presses Alt+Tab: KeyPressed with ALT modifier arrives
        let key_event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Tab),
            modified_key: keyboard::Key::Named(Named::Tab),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::ALT,
            repeat: false,
            text: None,
        };
        let _ = app.update(Message::KeyEvent(key_event));
        assert!(app.alt_held, "app.alt_held should be set by KeyPressed with Alt modifier");

        // User releases Alt: ModifiersChanged with empty modifiers arrives
        let mod_event = keyboard::Event::ModifiersChanged(Modifiers::empty());
        let _ = app.update(Message::KeyEvent(mod_event));

        // cmd_rx should have received Activate(42)
        match cmd_rx.try_recv() {
            Ok(ActivateCommand::Activate(key)) => assert_eq!(key, 42),
            other => panic!("expected Activate(42), got {other:?}"),
        }
    }

    #[test]
    fn super_held_recorded_on_key_press_and_activates_on_release() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(1);
        let toplevels = vec![ToplevelEntry {
            app_id: "test".into(),
            title: "Test App".into(),
            handle_key: 10,
        }];
        let mut app = AppSwitcher {
            toplevels,
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now(),
        };

        // User presses Super+Tab: KeyPressed with LOGO modifier arrives
        let key_event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Tab),
            modified_key: keyboard::Key::Named(Named::Tab),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::LOGO,
            repeat: false,
            text: None,
        };
        let _ = app.update(Message::KeyEvent(key_event));
        assert!(app.super_held, "app.super_held should be set by KeyPressed with Logo modifier");

        // User releases Super: ModifiersChanged with empty modifiers arrives
        let mod_event = keyboard::Event::ModifiersChanged(Modifiers::empty());
        let _ = app.update(Message::KeyEvent(mod_event));

        match cmd_rx.try_recv() {
            Ok(ActivateCommand::Activate(key)) => assert_eq!(key, 10),
            other => panic!("expected Activate(10), got {other:?}"),
        }
    }

    #[test]
    fn cancel_message_sends_cancel_command() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(1);
        let mut app = AppSwitcher {
            toplevels: vec![],
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now(),
        };

        let _ = app.update(Message::Cancel);
        match cmd_rx.try_recv() {
            Ok(ActivateCommand::Cancel) => {}
            other => panic!("expected Cancel, got {other:?}"),
        }
    }

    #[test]
    fn escape_key_sends_cancel_command() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(1);
        let mut app = AppSwitcher {
            toplevels: vec![],
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now(),
        };

        let key_event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Escape),
            modified_key: keyboard::Key::Named(Named::Escape),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            text: None,
        };
        let _ = app.update(Message::KeyEvent(key_event));
        match cmd_rx.try_recv() {
            Ok(ActivateCommand::Cancel) => {}
            other => panic!("expected Cancel on Escape, got {other:?}"),
        }
    }

    #[test]
    fn enter_key_sends_activate_command() {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(1);
        let toplevels = vec![ToplevelEntry {
            app_id: "test".into(),
            title: "Test App".into(),
            handle_key: 7,
        }];
        let mut app = AppSwitcher {
            toplevels,
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now(),
        };

        let key_event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Enter),
            modified_key: keyboard::Key::Named(Named::Enter),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            text: None,
        };
        let _ = app.update(Message::KeyEvent(key_event));
        match cmd_rx.try_recv() {
            Ok(ActivateCommand::Activate(key)) => assert_eq!(key, 7),
            other => panic!("expected Activate(7) on Enter, got {other:?}"),
        }
    }

    #[test]
    fn shift_tab_cycles_backwards() {
        let (cmd_tx, _cmd_rx) = mpsc::sync_channel(1);
        let toplevels = vec![
            ToplevelEntry { app_id: "a".into(), title: "A".into(), handle_key: 1 },
            ToplevelEntry { app_id: "b".into(), title: "B".into(), handle_key: 2 },
            ToplevelEntry { app_id: "c".into(), title: "C".into(), handle_key: 3 },
        ];
        let mut app = AppSwitcher {
            toplevels,
            selected: 0,
            cmd_tx,
            super_held: false,
            alt_held: false,
            modifiers: keyboard::Modifiers::empty(),
            initial_shortcut: false,
            pending_activation: None,
            surface_id: WindowId::unique(),
            theme: Theme::Dark.values(),
            hide_title: false,
            visuals: vec![],
            last_activity: std::time::Instant::now(),
        };

        // Shift+Tab from index 0 wraps to index 2
        let key_event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Tab),
            modified_key: keyboard::Key::Named(Named::Tab),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::SHIFT,
            repeat: false,
            text: None,
        };
        let _ = app.update(Message::KeyEvent(key_event));
        assert_eq!(app.selected, 2, "Shift+Tab from 0 should wrap to last element (2)");

        // Plain Tab from index 2 wraps to index 0
        let key_event = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Tab),
            modified_key: keyboard::Key::Named(Named::Tab),
            physical_key: keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            location: keyboard::Location::Standard,
            modifiers: Modifiers::empty(),
            repeat: false,
            text: None,
        };
        let _ = app.update(Message::KeyEvent(key_event));
        assert_eq!(app.selected, 0, "Tab from 2 should wrap to first element (0)");
    }
}
