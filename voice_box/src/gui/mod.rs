//! The egui shell. Rendering never mutates feature state directly; it returns intents.
//!
//! Naming:
//! - `*_panel.rs` holds a `*Panel`: a tab section that lives as long as the app.
//! - `*_dialog.rs` holds a `*Dialog`: a modal opened on demand by its parent.
//! - `app_dialogs.rs` holds the shell's own modals; `widgets.rs` holds stateless helpers.
//! - Methods that draw are `ui` or `*_ui`; widget functions are named for what they draw
//!   (`hint`, `notice`).
//!
//! Intents, by who receives them:
//! - `Command`: from a panel to whoever applies it after the frame is drawn, so state
//!   never changes mid-frame. The app applies voice and microphone commands; the
//!   soundboard panel queues its own and applies them to `Soundboard`.
//! - `Action`: from a dialog or widget to its parent panel, returned as `Option<Action>`
//!   (`Vec<Action>` when one frame can produce several). A dialog always closes with `Action::Close`.
//! - `Event`: from outside egui, such as the tray icon.
//!
//! These three words name GUI intents only; message types elsewhere carry their domain
//! (`PlaybackCommand`, `ShortcutAction`).

mod app_dialogs;
mod batch_rename_dialog;
mod eq_editor;
mod fonts;
mod forwarding_panel;
mod key_capture;
mod microphone_panel;
mod overlay;
mod picker;
mod recording_import_dialog;
mod sound_list;
mod soundboard_panel;
mod soundboard_settings_dialog;
mod style;
mod tray;
mod voice_panel;
mod widgets;

use egui_winit::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use strum::IntoEnumIterator;
use voice_box_shared::apo_config::ApoConfig;
use windows::Win32::Foundation::HWND;

use crate::{
    embedded::ICON_PNG,
    gui::{
        microphone_panel::MicrophonePanel, soundboard_panel::SoundboardPanel,
        voice_panel::VoicePanel,
    },
    i18n::{self, Details, LanguagePreference, Message, Text, UserContext},
    paths::ui_state_path,
    settings::Settings,
    soundboard::library::Library,
    task::{self, Task, Wake},
};

/// What a part of the app is doing that the other parts must wait for. Each part runs
/// its own tasks and reports this; the app folds the reports instead of routing work
/// through a central job queue.
#[derive(Clone, Copy, Default)]
pub struct Busy {
    /// Background work that must finish before other edits, exit or uninstall.
    pub working: bool,
    /// Audio devices are in use for playback, recording or preview.
    pub audio: bool,
}
impl Busy {
    pub fn any(self) -> bool {
        self.working || self.audio
    }
}
impl std::ops::BitOr for Busy {
    type Output = Self;
    fn bitor(self, other: Self) -> Self {
        Self {
            working: self.working || other.working,
            audio: self.audio || other.audio,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Microphones,
    Voice,
    Soundboard,
}

/// The root window, which eframe keeps for the whole run, for Win32 features that deliver messages to it.
fn main_window(cc: &eframe::CreationContext<'_>) -> anyhow::Result<HWND> {
    let RawWindowHandle::Win32(handle) = cc.window_handle()?.as_raw() else {
        anyhow::bail!("Expected a Win32 window");
    };
    Ok(HWND(handle.hwnd.get() as _))
}

fn close_to_tray(ctx: &egui::Context, exiting: bool, tray_available: bool) {
    if !exiting && ctx.input(|input| input.viewport().close_requested()) {
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        if tray_available {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }
}

/// One framed group of the voice tab.
fn section(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .inner_margin(12)
        .corner_radius(8)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui);
        });
}

pub fn run(settings: Settings, silent_start: bool) -> anyhow::Result<()> {
    let apo_config = ApoConfig::load().unwrap_or_else(|error| {
        tracing::warn!("Failed to load the APO configuration; using defaults: {error:#}");
        ApoConfig::default()
    });
    let library = Library::load()?;
    let icon = eframe::icon_data::from_png_bytes(ICON_PNG)?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_visible(!silent_start)
            .with_icon(icon)
            .with_inner_size([560.0, 760.0])
            .with_min_inner_size([380.0, 340.0]),
        persist_window: true,
        persistence_path: Some(ui_state_path().to_path_buf()),
        // `fonts::install` provides the DirectWrite fallback.
        system_font_fallback: false,
        ..Default::default()
    };
    eframe::run_native(
        "VoiceBox",
        options,
        Box::new(move |cc| {
            Ok(Box::new(VoiceBoxApp::new(
                cc,
                apo_config,
                settings,
                library,
                silent_start,
            )?))
        }),
    )
    .map_err(|error| {
        anyhow::anyhow!(Message::OpenWindowFailed {
            error: Details::new(anyhow::anyhow!(error.to_string()))
        })
    })?;
    // The cleanup process waits for this entire process to exit, including all
    // eframe persistence writes, before recycling the data directory.
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Voice,
    Soundboard,
}

/// The logon task's state; a notice is shown once a sync finishes.
enum Startup {
    Pending,
    Syncing(Task<bool>, Option<Text>),
    Synced,
    Unsynced,
}

enum Lifecycle {
    Running,
    ConfirmUninstall,
    Uninstalling(Task<()>),
    Exiting,
}

struct VoiceBoxApp {
    wake: Wake,
    tab: Tab,
    settings: Settings,
    settings_save: Option<Task<Settings>>,
    startup: Startup,
    lifecycle: Lifecycle,
    microphones: MicrophonePanel,
    voice: VoicePanel,
    soundboard: SoundboardPanel,
    tray: tray::Tray,
    show_licenses: bool,
    notice: Option<(Text, Message)>,
}

impl VoiceBoxApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        apo_config: ApoConfig,
        settings: Settings,
        library: Library,
        silent_start: bool,
    ) -> anyhow::Result<Self> {
        let ctx = &cc.egui_ctx;
        let window = main_window(cc).user_context(Text::MainWindowUnavailable)?;
        let tray =
            tray::Tray::new(ctx, window, silent_start).user_context(Text::CreateTrayFailed)?;
        ctx.set_theme(settings.theme_preference);
        style::apply(ctx);
        fonts::install(ctx);
        let wake: Wake = {
            let ctx = ctx.clone();
            std::sync::Arc::new(move || ctx.request_repaint())
        };
        let mut app = Self {
            tab: Tab::Voice,
            soundboard: SoundboardPanel::new(
                wake.clone(),
                window,
                library,
                settings.soundboard.clone(),
            ),
            settings,
            settings_save: None,
            startup: Startup::Pending,
            lifecycle: Lifecycle::Running,
            microphones: MicrophonePanel::new(wake.clone()),
            voice: VoicePanel::new(apo_config, wake.clone()),
            wake,
            tray,
            show_licenses: false,
            notice: None,
        };
        app.microphones.refresh();
        Ok(app)
    }

    /// What the app and every panel except `except` are doing. A panel is given the
    /// others' state so that its own activity never disables its own stop controls.
    fn busy(&self, except: Option<Part>) -> Busy {
        let own = Busy {
            working: self.settings_save.is_some()
                || matches!(self.startup, Startup::Syncing(..))
                || matches!(
                    self.lifecycle,
                    Lifecycle::Uninstalling(_) | Lifecycle::Exiting
                ),
            audio: false,
        };
        [
            (Part::Microphones, self.microphones.busy()),
            (Part::Voice, self.voice.busy()),
            (Part::Soundboard, self.soundboard.busy()),
        ]
        .into_iter()
        .filter(|(part, _)| Some(*part) != except)
        .fold(own, |all, (_, busy)| all | busy)
    }

    /// Background work is running, or the app is going away.
    fn interaction_blocked(&self) -> bool {
        self.busy(None).working
    }

    fn request_exit(&mut self, ctx: &egui::Context) {
        if !self.interaction_blocked() {
            self.exit(ctx);
        }
    }

    fn exit(&mut self, ctx: &egui::Context) {
        self.lifecycle = Lifecycle::Exiting;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn save_settings(&mut self, settings: Settings) {
        if self.settings_save.is_none() {
            let task = Task::spawn("VoiceBoxSettingsSave", &self.wake, move || {
                settings.save()?;
                Ok(settings)
            });
            self.settings_save = Some(task);
        }
    }

    /// Runs only after a successful save, so the running app never differs from disk.
    fn apply_settings(&mut self, ctx: &egui::Context, settings: Settings) {
        let startup_changed = settings.startup_enabled != self.settings.startup_enabled;
        ctx.set_theme(settings.theme_preference);
        i18n::set_language(settings.language_preference.resolve());
        self.soundboard.apply_settings(settings.soundboard.clone());
        self.settings = settings;
        if startup_changed {
            let notice = self
                .settings
                .startup_enabled
                .then_some(Text::StartupRegistered);
            self.synchronize_startup(notice);
        }
    }

    fn synchronize_startup(&mut self, notice: Option<Text>) {
        let enabled = self.settings.startup_enabled;
        let task = Task::spawn("VoiceBoxStartupSync", &self.wake, move || {
            crate::startup::synchronize(enabled)
        });
        self.startup = Startup::Syncing(task, notice);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        match task::take_finished(&mut self.settings_save) {
            Some(Ok(settings)) => self.apply_settings(ctx, settings),
            Some(Err(error)) => self.notice = Some((Text::Settings, Message::error(error))),
            None => {}
        }
        if let Startup::Syncing(task, notice) = &mut self.startup
            && let Some(result) = task.poll()
        {
            let notice = *notice;
            self.startup = if result.is_ok() {
                Startup::Synced
            } else {
                Startup::Unsynced
            };
            let message = match result {
                Ok(changed) if changed || notice.is_some() => {
                    Some(notice.unwrap_or(Text::StartupReRegistered).into())
                }
                Ok(_) => None,
                Err(error) => Some(Message::error(error)),
            };
            if let Some(message) = message {
                self.notice = Some((Text::Startup, message));
                if !self.tray.first_show_pending() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                }
            }
        }
        if let Lifecycle::Uninstalling(task) = &mut self.lifecycle
            && let Some(result) = task.poll()
        {
            match result {
                Ok(()) => self.exit(ctx),
                Err(error) => {
                    self.lifecycle = Lifecycle::Running;
                    let error = Message::UninstallFailed {
                        error: Details::new(error),
                    };
                    self.notice = Some((Text::UninstallVoiceBox, error));
                }
            }
        }
        self.microphones.poll();
        self.voice.poll();
        self.soundboard.poll(ctx);
    }

    fn startup_ui(&mut self, ui: &mut egui::Ui, blocked: bool) {
        let previous = self.settings.startup_enabled;
        let mut enabled = previous;
        ui.label(Text::StartupLabel.text());
        let pending = matches!(self.startup, Startup::Pending);
        let synced = matches!(self.startup, Startup::Synced);
        let retry = ui
            .add_enabled_ui(!pending && !blocked, |ui| {
                ui.selectable_value(&mut enabled, true, Text::StartupOn.text());
                ui.selectable_value(&mut enabled, false, Text::StartupOff.text());
                if !synced {
                    ui.label(Text::StartupNotSynced.text());
                    return ui.button(Text::RetryStartup.text()).clicked();
                }
                false
            })
            .inner;
        if previous != enabled {
            let settings = Settings {
                startup_enabled: enabled,
                ..self.settings.clone()
            };
            self.save_settings(settings);
            ui.close();
        } else if retry {
            self.synchronize_startup(enabled.then_some(Text::StartupRegistered));
            ui.close();
        }
    }

    fn theme_ui(&mut self, ui: &mut egui::Ui) {
        use egui::ThemePreference;
        let mut theme_preference = self.settings.theme_preference;
        ui.label(Text::ThemeLabel.text());
        for (preference, label) in [
            (ThemePreference::System, Text::FollowSystem),
            (ThemePreference::Light, Text::LightTheme),
            (ThemePreference::Dark, Text::DarkTheme),
        ] {
            ui.selectable_value(&mut theme_preference, preference, label.text());
        }
        if theme_preference != self.settings.theme_preference {
            let settings = Settings {
                theme_preference,
                ..self.settings.clone()
            };
            self.save_settings(settings);
            ui.close();
        }
    }

    fn language_ui(&mut self, ui: &mut egui::Ui) {
        let mut language_preference = self.settings.language_preference;
        ui.label(Text::LanguageLabel.text());
        for preference in LanguagePreference::iter() {
            ui.selectable_value(&mut language_preference, preference, preference.text());
        }
        if language_preference != self.settings.language_preference {
            let settings = Settings {
                language_preference,
                ..self.settings.clone()
            };
            self.save_settings(settings);
            ui.close();
        }
    }

    fn more_menu_ui(&mut self, ui: &mut egui::Ui, busy: Busy) {
        let more = ui.button(Text::More.text());
        let frame = egui::Frame::popup(ui.style());
        let max_height =
            (ui.ctx().content_rect().bottom() - more.rect.bottom() - frame.total_margin().sum().y)
                .max(0.0);
        egui::Popup::menu(&more)
            .align(egui::RectAlign::BOTTOM)
            .frame(frame)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_min_width(100.0);
                ui.set_max_height(max_height);
                ui.spacing_mut().button_padding.x = 25.0;
                ui.spacing_mut().scroll.floating = false;
                egui::ScrollArea::vertical()
                    .id_salt("more_menu_scroll")
                    .max_height(max_height)
                    .min_scrolled_height(0.0)
                    .show(ui, |ui| {
                        ui.add_enabled_ui(!busy.working, |ui| self.language_ui(ui));
                        ui.separator();

                        ui.add_enabled_ui(!busy.working, |ui| self.theme_ui(ui));
                        ui.separator();

                        self.startup_ui(ui, busy.working);
                        ui.separator();

                        if ui
                            .add_enabled(!busy.any(), egui::Button::new(Text::FullUninstall.text()))
                            .clicked()
                        {
                            self.microphones.cancel_uninstall();
                            self.lifecycle = Lifecycle::ConfirmUninstall;
                            ui.close();
                        }
                        if ui.button(Text::Licenses.text()).clicked() {
                            self.show_licenses = true;
                            ui.close();
                        }
                        ui.separator();

                        if ui
                            .add_enabled(!busy.working, egui::Button::new(Text::Exit.text()))
                            .clicked()
                        {
                            self.request_exit(ui.ctx());
                            ui.close();
                        }
                    });
            });
    }

    fn voice_tab_ui(
        &mut self,
        ui: &mut egui::Ui,
        microphone_others: Busy,
        voice_others: Busy,
    ) -> (
        Option<microphone_panel::Command>,
        Option<voice_panel::Command>,
    ) {
        let mut commands = (None, None);
        egui::ScrollArea::vertical()
            .id_salt("voice_tab_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                    let width = ui.available_width().min(680.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 0.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            section(ui, |ui| {
                                commands.0 = self.microphones.ui(ui, microphone_others);
                            });
                            section(ui, |ui| commands.1 = self.voice.config_ui(ui));
                            section(ui, |ui| {
                                let microphone = self.microphones.selected();
                                let command = self.voice.recording_ui(ui, voice_others, microphone);
                                commands.1 = commands.1.take().or(command);
                            });
                            self.microphones.status_ui(ui);
                        },
                    );
                });
            });
        commands
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let soundboard_visible = self.tab == Tab::Soundboard;
        if !self.interaction_blocked() {
            self.soundboard.prepare(ui.ctx(), soundboard_visible);
        }
        if matches!(self.lifecycle, Lifecycle::Uninstalling(_)) {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(64.0);
                    ui.heading(egui::RichText::new(Text::UninstallingVoiceBox.text()).size(25.0));
                    ui.add_space(20.0);
                    ui.spinner();
                    ui.add_space(12.0);
                    ui.label(Text::PreparingUninstall.text());
                });
            });
            return;
        }
        // Panels queue the operations clicked while drawing and start them afterwards,
        // so this state holds for the whole frame.
        let busy = self.busy(None);
        let [microphone_others, voice_others, soundboard_others] =
            [Part::Microphones, Part::Voice, Part::Soundboard].map(|part| self.busy(Some(part)));
        let mut commands = (None, None);
        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(20))
            .show(ui, |ui| {
                if busy.working || self.soundboard.capturing() || self.voice.eq_window_open() {
                    ui.disable();
                }
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.tab, Tab::Voice, Text::Voice.text());
                    ui.selectable_value(&mut self.tab, Tab::Soundboard, Text::Soundboard.text());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.more_menu_ui(ui, busy);
                    });
                });

                ui.add_space(12.0);

                match self.tab {
                    Tab::Voice => commands = self.voice_tab_ui(ui, microphone_others, voice_others),
                    Tab::Soundboard => {
                        self.voice.cancel_delete();
                        self.soundboard.ui(ui, soundboard_others);
                    }
                }
            });

        let ctx = ui.ctx();
        if self.voice.eq_window_open() && ctx.input(|input| input.focused) {
            self.voice.focus_eq_window(ctx);
        }
        self.voice.eq_window_ui(ctx);
        self.licenses_ui(ctx);
        if let Some(soundboard) = self
            .soundboard
            .dialogs_ui(ctx, busy.working, soundboard_visible)
        {
            let settings = Settings {
                soundboard,
                ..self.settings.clone()
            };
            self.save_settings(settings);
        }
        self.full_uninstall_ui(ctx, busy);
        self.notice_ui(ctx);
        // App-level work started from a menu or dialog this frame takes precedence.
        let allowed = !self.interaction_blocked();
        if allowed && let Some(command) = commands.0 {
            self.microphones.apply(command);
        }
        if allowed && let Some(command) = commands.1 {
            self.voice.apply(command);
        }
        self.soundboard.apply(ctx, allowed);
    }
}

impl eframe::App for VoiceBoxApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        if matches!(self.startup, Startup::Pending) && !self.interaction_blocked() {
            self.synchronize_startup(None);
        }
        while let Ok(event) = self.tray.receiver.try_recv() {
            match event {
                tray::Event::Show => {
                    // eframe may already consider its suppressed first show visible.
                    if self.tray.take_first_show() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                tray::Event::Exit => self.request_exit(ctx),
            }
        }
        let exiting = matches!(self.lifecycle, Lifecycle::Exiting);
        if !exiting
            && self.voice.eq_window_open()
            && ctx.input(|input| input.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.voice.focus_eq_window(ctx);
        } else {
            close_to_tray(ctx, exiting, self.tray.available());
        }
        self.tray.set_exit_enabled(!self.interaction_blocked());
        // Only cross-panel conditions; the soundboard panel adds its own.
        let shortcuts_enabled = !self.busy(Some(Part::Soundboard)).any()
            && !matches!(self.lifecycle, Lifecycle::ConfirmUninstall);
        self.soundboard.poll_shortcuts(ctx, shortcuts_enabled);
        // Keep completions moving even when eframe skips painting a hidden window.
        if self.busy(None).any() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
        // Include operations started during this UI pass before the native menu can open.
        self.tray.set_exit_enabled(!self.interaction_blocked());
        let allowed = matches!(
            self.lifecycle,
            Lifecycle::Running | Lifecycle::ConfirmUninstall
        );
        self.soundboard.overlay_ui(ui.ctx(), allowed);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.soundboard.shutdown();
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }
}
