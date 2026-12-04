use std::mem;

use voice_box_shared::apo_config::{
    ApoConfig, Effect, EffectCard, EqSettings, GainDb, MAX_EFFECT_CARDS, NoiseReductionDb,
};

use crate::{
    devices::Microphone,
    gui::{
        Busy,
        eq_editor::{EqEditor, preset_name},
        widgets::{ButtonIcon, ICON_BUTTON_SIZE, hint, icon_button, trailing_button, warning},
    },
    i18n::{Details, Message, Text},
    task::{self, Task, Wake},
    voice::{Activity, SPECTRUM_REFRESH, VoicePreview},
};

/// An operation clicked while drawing; the app applies it once the frame is drawn.
pub enum Command {
    Save,
    Record(String),
    /// Plays the recording once, or loops it processed with the live configuration.
    Play {
        processed: bool,
    },
    Stop,
}

#[derive(Clone)]
struct EffectsDraft {
    config: ApoConfig,
    // UI identities in effect order, carried through the saved and undone snapshots.
    ids: Vec<usize>,
}

pub struct VoicePanel {
    wake: Wake,
    draft: EffectsDraft,
    saved: EffectsDraft,
    undone: Option<EffectsDraft>,
    next_effect_id: usize,
    pending_delete: Option<usize>,
    editing_effect: Option<(usize, EqEditor)>,
    save: Option<Task<EffectsDraft>>,
    save_error: Message,
    preview: VoicePreview,
    preview_error: Message,
}

impl VoicePanel {
    pub fn new(config: ApoConfig, wake: Wake) -> Self {
        let next_effect_id = config.effects.len();
        let draft = EffectsDraft {
            config,
            ids: (0..next_effect_id).collect(),
        };
        Self {
            preview: VoicePreview::new(wake.clone()),
            wake,
            saved: draft.clone(),
            undone: None,
            next_effect_id,
            draft,
            pending_delete: None,
            editing_effect: None,
            save: None,
            save_error: Message::default(),
            preview_error: Message::default(),
        }
    }
    pub fn busy(&self) -> Busy {
        Busy {
            working: self.save.is_some(),
            audio: self.preview.busy(),
        }
    }
    pub fn poll(&mut self) {
        match task::take_finished(&mut self.save) {
            Some(Ok(draft)) => self.saved = draft,
            Some(Err(error)) => {
                self.save_error = Message::OperationFailed {
                    error: Details::new(error),
                }
            }
            None => {}
        }
        if let Some(Err(error)) = self.preview.poll() {
            self.preview_error = Message::PreviewFailed {
                error: Details::new(error),
            };
        }
    }
    pub fn apply(&mut self, command: Command) {
        match command {
            Command::Save => {
                let draft = self.draft.clone();
                self.save_error.clear();
                self.save = Some(Task::spawn(
                    "VoiceBoxApoConfigSave",
                    &self.wake,
                    move || {
                        draft.config.save()?;
                        Ok(draft)
                    },
                ));
            }
            Command::Record(device_id) => {
                self.preview_error.clear();
                self.preview.record(device_id);
            }
            Command::Play { processed } => {
                self.preview_error.clear();
                self.preview.play(processed);
            }
            Command::Stop => self.preview.stop(),
        }
    }

    pub fn config_ui(&mut self, ui: &mut egui::Ui) -> Option<Command> {
        let mut command = None;
        let defaults = ApoConfig::default();
        let busy = self.save.is_some();
        ui.add_enabled_ui(!busy, |ui| self.effects_ui(ui));
        let dirty = self.draft.config != self.saved.config;
        if dirty {
            self.undone = None;
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!busy && dirty, egui::Button::new(Text::SaveChanges.text()))
                .clicked()
            {
                command = Some(Command::Save);
            }
            let change_label = if self.undone.is_some() {
                Text::RedoChanges
            } else {
                Text::UndoChanges
            };
            if ui
                .add_enabled(
                    !busy && (dirty || self.undone.is_some()),
                    egui::Button::new(change_label.text()),
                )
                .clicked()
            {
                if let Some(undone) = self.undone.take() {
                    self.draft = undone;
                } else {
                    self.undone = Some(mem::replace(&mut self.draft, self.saved.clone()));
                }
                self.effects_changed(ui.ctx());
            }
            if trailing_button(
                ui,
                !busy && self.draft.config != defaults,
                Text::RestoreDefaults.text(),
            )
            .clicked()
            {
                self.restore_defaults(defaults);
                self.effects_changed(ui.ctx());
            }
        });
        if !self.save_error.is_empty() {
            warning(ui, &self.save_error.text());
        } else if self.draft.config != self.saved.config {
            warning(ui, Text::UnsavedVoiceConfig.text());
        } else {
            hint(ui, Text::VoiceConfigSaved.text());
        }
        command
    }

    fn restore_defaults(&mut self, config: ApoConfig) {
        // Reset the EQ being edited into the default EQ slot, or reuse the first EQ.
        let retained_eq = self.editing_effect.as_ref().map(|(id, _)| *id).or_else(|| {
            self.draft
                .config
                .effects
                .iter()
                .zip(&self.draft.ids)
                .find_map(|(card, &id)| matches!(card.effect, Effect::Eq { .. }).then_some(id))
        });
        let first_id = self.next_effect_id;
        self.next_effect_id += config.effects.len();
        let mut ids: Vec<_> = (first_id..self.next_effect_id).collect();
        if let Some(id) = retained_eq
            && let Some(index) = config
                .effects
                .iter()
                .position(|card| matches!(card.effect, Effect::Eq { .. }))
        {
            ids[index] = id;
        }
        self.draft = EffectsDraft { config, ids };
        self.undone = None;
    }

    pub fn cancel_delete(&mut self) {
        self.pending_delete = None;
    }

    pub fn close_eq_window(&mut self, ctx: &egui::Context) {
        if self.editing_effect.take().is_some() {
            ctx.request_repaint();
        }
        self.preview.set_config(&self.draft.config, None);
    }

    fn effects_changed(&mut self, ctx: &egui::Context) {
        self.cancel_delete();
        if egui::DragAndDrop::has_payload_of_type::<DraggedEffect>(ctx) {
            egui::DragAndDrop::clear_payload(ctx);
        }
        ctx.memory_mut(|memory| {
            if let Some(focused) = memory.focused() {
                memory.surrender_focus(focused);
            }
        });
        ctx.request_repaint();
    }

    fn effects_ui(&mut self, ui: &mut egui::Ui) {
        if !ui.is_enabled()
            || ui.input(|input| {
                !input.focused
                    || input.smooth_scroll_delta != egui::Vec2::ZERO
                    || input.pointer.is_decidedly_dragging()
                    || input.key_pressed(egui::Key::Escape)
            })
        {
            self.cancel_delete();
        }
        let full = self.draft.config.effects.len() >= MAX_EFFECT_CARDS;
        let mut added = None;
        ui.horizontal(|ui| {
            ui.strong(Text::SoundProcessingChain.text());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut add = icon_button(ui, !full, ButtonIcon::AddEffect);
                if full {
                    add = add.on_disabled_hover_text(Text::EffectChainFull.text());
                }
                egui::Popup::menu(&add).show(|ui| {
                    for effect in [
                        Effect::Gain { db: GainDb::new(0) },
                        Effect::Eq {
                            settings: EqSettings::FLAT,
                        },
                        Effect::Denoise {
                            strength: NoiseReductionDb::new(24),
                        },
                        Effect::SoundMix {
                            mute_microphone: false,
                        },
                        Effect::Limiter { ceiling_db: -1 },
                    ] {
                        let unique =
                            matches!(effect, Effect::Denoise { .. } | Effect::SoundMix { .. });
                        let exists = unique
                            && self.draft.config.effects.iter().any(|card| {
                                mem::discriminant(&card.effect) == mem::discriminant(&effect)
                            });
                        if ui
                            .add_enabled(!exists, egui::Button::new(effect_name(effect).text()))
                            .clicked()
                        {
                            added = Some(effect);
                            ui.close();
                        }
                    }
                });
            });
        });

        let count = self.draft.config.effects.len();
        let origin = ui.next_widget_position();
        let width = ui.available_width();
        let spacing = ui.spacing().item_spacing.y;
        let row_step = ICON_BUTTON_SIZE + spacing;
        let can_reorder = ui.is_enabled() && count > 1;
        let mut row_action = None;
        for (index, (card, &id)) in self
            .draft
            .config
            .effects
            .iter_mut()
            .zip(&self.draft.ids)
            .enumerate()
        {
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(width, ICON_BUTTON_SIZE), egui::Sense::hover());
            if self
                .editing_effect
                .as_ref()
                .is_some_and(|(current, _)| *current == id)
            {
                ui.painter().rect_filled(
                    rect,
                    4.0,
                    ui.visuals().selection.bg_fill.gamma_multiply(0.23),
                );
            }
            let mut row = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(id)
                    .max_rect(rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            row.spacing_mut().item_spacing.x = 6.0;
            let confirming = self.pending_delete == Some(index);
            if let Some(action) = effect_row(&mut row, index, card, can_reorder, confirming) {
                row_action = Some((index, action));
            }
        }

        let rows_rect = egui::Rect::from_min_size(
            origin - egui::vec2(0.0, spacing * 0.5),
            egui::vec2(width, row_step * count as f32),
        );
        if let Some((index, action)) = row_action {
            match action {
                EffectRowAction::Delete if self.pending_delete == Some(index) => {
                    self.draft.config.effects.remove(index);
                    self.draft.ids.remove(index);
                    self.effects_changed(ui.ctx());
                }
                EffectRowAction::Delete => self.pending_delete = Some(index),
                EffectRowAction::OpenSettings => {
                    self.cancel_delete();
                    let id = self.draft.ids[index];
                    if self.editing_effect.as_ref().map(|(current, _)| *current) != Some(id) {
                        self.editing_effect = Some((id, EqEditor::default()));
                    }
                    if !ui.ctx().embed_viewports() {
                        ui.ctx()
                            .send_viewport_cmd_to(eq_viewport_id(), egui::ViewportCommand::Focus);
                    }
                }
            }
            ui.ctx().request_repaint();
        } else if can_reorder && let Some((from, to)) = effect_drop(ui, rows_rect, row_step, count)
        {
            let card = self.draft.config.effects.remove(from);
            let id = self.draft.ids.remove(from);
            self.draft.config.effects.insert(to, card);
            self.draft.ids.insert(to, id);
            self.effects_changed(ui.ctx());
        } else if self.pending_delete.is_some() && ui.input(|input| input.pointer.any_click()) {
            self.cancel_delete();
            ui.ctx().request_repaint();
        }

        if let Some(effect) = added {
            self.draft.config.effects.push(EffectCard {
                enabled: true,
                effect,
            });
            self.draft.ids.push(self.next_effect_id);
            self.next_effect_id += 1;
            self.effects_changed(ui.ctx());
        }
    }

    pub fn eq_window_ui(&mut self, ctx: &egui::Context) {
        if let Some((id, editor)) = &mut self.editing_effect
            && let Some(index) = self.draft.ids.iter().position(|current| current == id)
            && let Some(card) = self.draft.config.effects.get_mut(index)
            && let Effect::Eq { settings } = &mut card.effect
        {
            let builder = egui::ViewportBuilder::default()
                .with_title(format!("VoiceBox · {}", Text::EffectEq.text()))
                .with_inner_size([700.0, 420.0])
                .with_min_inner_size([460.0, 310.0])
                .with_minimize_button(false)
                .with_taskbar(false);
            let sample_rate = self.preview.recording_sample_rate().unwrap_or(48_000);
            let previous_settings = *settings;
            let mut contents = |ui: &mut egui::Ui| {
                let ctx = ui.ctx().clone();
                editor.ui(ui, settings, sample_rate, |visible| {
                    if visible && self.preview.activity() == Some(Activity::PlayingProcessed) {
                        ctx.request_repaint_after(SPECTRUM_REFRESH);
                        self.preview.spectrum()
                    } else {
                        None
                    }
                })
            };
            let viewport = eq_viewport_id();
            let mut open = true;
            let visible = if ctx.embed_viewports() {
                egui::Window::from_viewport(viewport, builder)
                    .open(&mut open)
                    .collapsible(false)
                    .show(ctx, contents)
                    .and_then(|response| response.inner)
                    .unwrap_or(false)
            } else {
                ctx.show_viewport_immediate(viewport, builder, |ui, _| {
                    open = !ui.input(|input| input.viewport().close_requested());
                    open && egui::CentralPanel::default()
                        .frame(egui::Frame::central_panel(ui.style()).inner_margin(16))
                        .show(ui, &mut contents)
                        .inner
                })
            };
            if *settings != previous_settings {
                self.undone = None;
                ctx.request_repaint();
            }
            if open {
                let spectrum_card = visible.then_some(index);
                self.preview.set_config(&self.draft.config, spectrum_card);
                return;
            }
        }
        self.close_eq_window(ctx);
    }

    pub fn recording_ui(
        &mut self,
        ui: &mut egui::Ui,
        others: Busy,
        microphone: Option<&Microphone>,
    ) -> Option<Command> {
        let mut command = None;
        ui.strong(Text::RecordingPreview.text());
        let activity = self.preview.activity();
        let idle = !others.any() && !self.preview.busy();
        let stopping = self.preview.stopping();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !stopping
                        && (activity == Some(Activity::Recording)
                            || (idle && microphone.is_some())),
                    egui::Button::new(if activity == Some(Activity::Recording) {
                        Text::FinishRecording.text()
                    } else {
                        Text::StartRecording.text()
                    }),
                )
                .clicked()
            {
                command = if activity == Some(Activity::Recording) {
                    Some(Command::Stop)
                } else {
                    microphone.map(|mic| Command::Record(mic.device_id.clone()))
                };
            }
            if ui
                .add_enabled(
                    !stopping
                        && (activity == Some(Activity::PlayingOriginal)
                            || (idle && self.preview.has_recording())),
                    egui::Button::new(if activity == Some(Activity::PlayingOriginal) {
                        Text::StopPlayback.text()
                    } else {
                        Text::PlayOriginal.text()
                    }),
                )
                .clicked()
            {
                command = Some(if activity == Some(Activity::PlayingOriginal) {
                    Command::Stop
                } else {
                    Command::Play { processed: false }
                });
            }
            // Place processed playback at the right on normal window sizes;
            // wrapped layout keeps every button reachable in a narrow window.
            let processed_label = if activity == Some(Activity::PlayingProcessed) {
                Text::StopPlayback.text()
            } else {
                Text::PlayProcessed.text()
            };
            if trailing_button(
                ui,
                !stopping
                    && (activity == Some(Activity::PlayingProcessed)
                        || (idle && self.preview.has_recording())),
                processed_label,
            )
            .clicked()
            {
                command = Some(if activity == Some(Activity::PlayingProcessed) {
                    Command::Stop
                } else {
                    Command::Play { processed: true }
                });
            }
        });
        if stopping {
            hint(ui, Text::Stopping.text());
        } else if let Some(elapsed_secs) = self.preview.recording_elapsed_secs() {
            ui.label(Message::RecordingProgress { elapsed_secs }.text());
        } else if let Some((elapsed_secs, duration_secs)) = self.preview.playback_progress_secs() {
            ui.label(
                Message::PlaybackProgress {
                    elapsed_secs,
                    duration_secs,
                }
                .text(),
            );
        } else if !self.preview_error.is_empty() {
            warning(ui, &self.preview_error.text());
        } else if let Some(activity) = self.preview.activity().filter(|_| self.preview.starting()) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(match activity {
                    Activity::Recording => Text::OpeningMicrophone.text(),
                    Activity::PlayingOriginal => Text::OpeningPlaybackDevice.text(),
                    Activity::PlayingProcessed => Text::PreparingProcessedAudio.text(),
                });
            });
        } else if let Some(duration_secs) = self.preview.recording_duration_secs() {
            ui.label(Message::Recorded { duration_secs }.text());
        }
        command
    }
}

fn eq_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("voice_eq_editor")
}

struct DraggedEffect(usize);

enum EffectRowAction {
    Delete,
    OpenSettings,
}

fn effect_name(effect: Effect) -> Text {
    match effect {
        Effect::Gain { .. } => Text::EffectGain,
        Effect::Denoise { .. } => Text::NoiseReduction,
        Effect::Eq { .. } => Text::EffectEq,
        Effect::SoundMix { .. } => Text::EffectSoundMix,
        Effect::Limiter { .. } => Text::EffectLimiter,
    }
}

fn effect_row(
    ui: &mut egui::Ui,
    index: usize,
    card: &mut EffectCard,
    can_reorder: bool,
    confirming_delete: bool,
) -> Option<EffectRowAction> {
    let name_width = (ui.available_width() * 0.26).clamp(64.0, 108.0);
    let handle = icon_button(
        ui,
        can_reorder,
        ButtonIcon::Reorder {
            label: Text::ReorderEffect,
            hint: Text::ReorderEffect,
        },
    )
    .on_hover_cursor(egui::CursorIcon::Grab);
    if can_reorder && handle.drag_started_by(egui::PointerButton::Primary) {
        egui::DragAndDrop::set_payload(ui.ctx(), DraggedEffect(index));
    }

    let name = effect_name(card.effect).text();
    let checkbox = ui
        .add_sized(
            [22.0, ICON_BUTTON_SIZE],
            egui::Checkbox::without_text(&mut card.enabled),
        )
        .on_hover_text(if card.enabled {
            Text::DisableEffect.text()
        } else {
            Text::EnableEffect.text()
        });
    checkbox.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, checkbox.enabled(), card.enabled, name)
    });

    if !card.enabled {
        ui.multiply_opacity(0.6);
    }
    ui.add_sized(
        [name_width, ICON_BUTTON_SIZE],
        egui::Label::new(name).truncate(),
    );

    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let icon = if confirming_delete {
            ButtonIcon::ConfirmDelete {
                label: Text::ConfirmRemoveEffect,
                hint: Text::ConfirmRemoveEffectHint,
            }
        } else {
            ButtonIcon::Delete {
                label: Text::RemoveEffect,
                hint: Text::RemoveEffect,
            }
        };
        let remove = icon_button(ui, true, icon);
        let open_settings = matches!(card.effect, Effect::Eq { .. })
            && icon_button(ui, true, ButtonIcon::EffectSettings).clicked();
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.shrink_clip_rect(ui.max_rect());
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            let slider_width = (ui.available_width() - 72.0).clamp(20.0, 132.0);
            ui.spacing_mut().slider_width = slider_width;
            ui.spacing_mut().button_padding.x = 4.0;
            effect_controls(ui, &mut card.effect);
        });
        if open_settings {
            Some(EffectRowAction::OpenSettings)
        } else if remove.clicked() {
            Some(EffectRowAction::Delete)
        } else {
            None
        }
    })
    .inner
}

/// One list-level target accepts drops between rows, including across controls.
fn effect_drop(
    ui: &mut egui::Ui,
    rows: egui::Rect,
    row_step: f32,
    count: usize,
) -> Option<(usize, usize)> {
    let payload = egui::DragAndDrop::payload::<DraggedEffect>(ui.ctx())?;
    let from = payload.0;
    if from >= count {
        return None;
    }
    let pointer = ui.input(|input| input.pointer.interact_pos())?;
    let viewport = ui.clip_rect();
    let visible_rows = rows.intersect(viewport);
    if !visible_rows.contains(pointer) {
        return None;
    }

    let slot = ((pointer.y - rows.top()) / row_step)
        .round()
        .clamp(0.0, count as f32) as usize;
    let to = slot - usize::from(from < slot);
    if to != from {
        let y =
            (rows.top() + row_step * slot as f32).clamp(visible_rows.top(), visible_rows.bottom());
        ui.painter()
            .hline(rows.x_range(), y, ui.visuals().selection.stroke);
    }
    if ui.input(|input| input.pointer.primary_released()) {
        egui::DragAndDrop::clear_payload(ui.ctx());
        return (from != to).then_some((from, to));
    }

    let edge = 30.0_f32.min(viewport.height() * 0.5);
    let direction = if rows.top() < viewport.top() && pointer.y < viewport.top() + edge {
        1.0
    } else if rows.bottom() > viewport.bottom() && pointer.y > viewport.bottom() - edge {
        -1.0
    } else {
        0.0
    };
    if direction != 0.0 {
        let delta = ui.input(|input| input.stable_dt.min(0.1)) * 600.0;
        ui.scroll_with_delta_animation(
            egui::vec2(0.0, direction * delta),
            egui::style::ScrollAnimation::none(),
        );
        ui.ctx().request_repaint();
    }
    None
}

fn effect_controls(ui: &mut egui::Ui, effect: &mut Effect) {
    match effect {
        Effect::Gain { db } => {
            let mut value = db.as_i8();
            if ui
                .add(
                    egui::Slider::new(&mut value, GainDb::MIN_VALUE..=GainDb::MAX_VALUE)
                        .custom_formatter(|value, _| {
                            if value <= f64::from(GainDb::MIN_VALUE) {
                                Text::Mute.text().into()
                            } else if value == 0.0 {
                                "0 dB".into()
                            } else {
                                format!("{value:+.0} dB")
                            }
                        })
                        .custom_parser(|text| {
                            if Text::Mute.matches_input(text) {
                                Some(f64::from(GainDb::MIN_VALUE))
                            } else {
                                text.trim().trim_end_matches("dB").trim().parse().ok()
                            }
                        }),
                )
                .changed()
            {
                *db = GainDb::new(value);
            }
        }
        Effect::Denoise { strength } => {
            let mut value = strength.as_u8();
            if ui
                .add(
                    egui::Slider::new(
                        &mut value,
                        NoiseReductionDb::MIN_VALUE..=NoiseReductionDb::MAX_VALUE,
                    )
                    .suffix(" dB"),
                )
                .on_hover_text(Text::EffectStrength.text())
                .changed()
            {
                *strength = NoiseReductionDb::new(value);
            }
        }
        Effect::Eq { settings } => {
            ui.add(egui::Label::new(preset_name(*settings).text()).truncate());
        }
        Effect::SoundMix { mute_microphone } => {
            ui.checkbox(mute_microphone, Text::MuteMicrophone.text())
                .on_hover_text(Text::MuteMicrophoneHint.text());
        }
        Effect::Limiter { ceiling_db } => {
            ui.add(egui::Slider::new(ceiling_db, -30..=0).suffix(" dB"))
                .on_hover_text(Text::LimiterCeiling.text());
        }
    }
}
