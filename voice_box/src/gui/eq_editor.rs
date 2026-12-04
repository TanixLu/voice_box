use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Shape, Stroke, Ui, Vec2, pos2, vec2};
use voice_box_shared::{
    apo_config::{EqBand, EqBandKind, EqSettings},
    dsp::{EqResponse, eq_effective_frequency},
};

use crate::i18n::Text;

const MIN_FREQUENCY: f32 = 20.0;
const POINTS: usize = 256;
const NODE_RADIUS: f32 = 6.0;
const BAND_COLORS: [Color32; 7] = [
    Color32::from_rgb(218, 117, 98),
    Color32::from_rgb(204, 147, 71),
    Color32::from_rgb(149, 162, 65),
    Color32::from_rgb(66, 164, 122),
    Color32::from_rgb(66, 148, 202),
    Color32::from_rgb(135, 126, 226),
    Color32::from_rgb(197, 111, 171),
];

const LOW_CUT: usize = 0;
const LOW_SHELF: usize = 1;
const LOW_MID: usize = 2;
const MID: usize = 3;
const HIGH_MID: usize = 4;
const HIGH_SHELF: usize = 5;
const HIGH_CUT: usize = 6;

const PRESET_GROUPS: &[&[(Text, EqSettings)]] = &[
    &[
        (Text::EqFlat, EqSettings::FLAT),
        (Text::EqLowCutOnly, eq_preset(&[(LOW_CUT, cut(80))])),
    ],
    &[
        (
            Text::EqClarity,
            eq_preset(&[
                (LOW_CUT, cut(80)),
                (LOW_MID, band(320, -20, 100)),
                (HIGH_MID, band(3_200, 25, 80)),
            ]),
        ),
        (
            Text::EqBroadcast,
            eq_preset(&[
                (LOW_CUT, cut(75)),
                (LOW_SHELF, band(140, 25, 71)),
                (LOW_MID, band(320, -25, 100)),
                (HIGH_MID, band(3_200, 20, 85)),
                (HIGH_SHELF, band(10_000, 25, 71)),
            ]),
        ),
        (
            Text::EqWarm,
            eq_preset(&[
                (LOW_CUT, cut(70)),
                (LOW_SHELF, band(180, 30, 71)),
                (HIGH_MID, band(3_500, -15, 90)),
                (HIGH_SHELF, band(8_000, -20, 71)),
            ]),
        ),
        (
            Text::EqBright,
            eq_preset(&[
                (LOW_CUT, cut(80)),
                (LOW_MID, band(260, -20, 90)),
                (HIGH_MID, band(4_000, 20, 85)),
                (HIGH_SHELF, band(8_500, 30, 71)),
            ]),
        ),
    ],
    &[
        (
            Text::EqReduceMuddiness,
            eq_preset(&[(LOW_MID, band(320, -35, 85))]),
        ),
        (
            Text::EqReduceProximity,
            eq_preset(&[(LOW_CUT, cut(100)), (LOW_SHELF, band(180, -30, 71))]),
        ),
        (
            Text::EqReduceSibilance,
            eq_preset(&[(HIGH_MID, band(6_500, -40, 180))]),
        ),
        (
            Text::EqReduceHarshness,
            eq_preset(&[
                (HIGH_MID, band(3_500, -30, 120)),
                (HIGH_SHELF, band(8_000, -25, 71)),
            ]),
        ),
    ],
    &[
        (
            Text::EqRadio,
            eq_preset(&[
                (LOW_CUT, cut(350)),
                (LOW_SHELF, band(450, -100, 71)),
                (MID, band(1_400, 50, 110)),
                (HIGH_SHELF, band(2_800, -100, 71)),
                (HIGH_CUT, cut(3_400)),
            ]),
        ),
        (
            Text::EqHelmet,
            eq_preset(&[
                (LOW_CUT, cut(140)),
                (LOW_MID, band(380, 60, 250)),
                (MID, band(1_100, -80, 180)),
                (HIGH_MID, band(2_200, 45, 350)),
                (HIGH_SHELF, band(2_800, -100, 71)),
                (HIGH_CUT, cut(3_500)),
            ]),
        ),
        (
            Text::EqMuffled,
            eq_preset(&[
                (LOW_MID, band(200, 40, 90)),
                (HIGH_SHELF, band(500, -140, 71)),
                (HIGH_CUT, cut(650)),
            ]),
        ),
        (
            Text::EqCinemaBass,
            eq_preset(&[
                (LOW_CUT, cut(55)),
                (LOW_SHELF, band(135, 75, 85)),
                (LOW_MID, band(380, -50, 100)),
                (MID, band(1_200, -25, 90)),
                (HIGH_SHELF, band(6_500, 45, 71)),
            ]),
        ),
    ],
];

const fn cut(frequency_hz: u16) -> EqBand {
    band(frequency_hz, 0, 71)
}

const fn band(frequency_hz: u16, gain_tenths_db: i16, q_hundredths: u16) -> EqBand {
    assert!(
        frequency_hz >= *EqBand::FREQUENCY_RANGE.start()
            && frequency_hz <= *EqBand::FREQUENCY_RANGE.end()
    );
    assert!(
        gain_tenths_db >= *EqBand::GAIN_RANGE.start()
            && gain_tenths_db <= *EqBand::GAIN_RANGE.end()
    );
    assert!(q_hundredths >= *EqBand::Q_RANGE.start() && q_hundredths <= *EqBand::Q_RANGE.end());
    EqBand {
        enabled: true,
        frequency_hz,
        gain_tenths_db,
        q_hundredths,
    }
}

const fn eq_preset(overrides: &[(usize, EqBand)]) -> EqSettings {
    let mut settings = EqSettings::FLAT;
    let mut index = 0;
    while index < overrides.len() {
        let (slot, band) = overrides[index];
        assert!(
            !matches!(
                EqBandKind::ALL[slot],
                EqBandKind::LowCut | EqBandKind::HighCut
            ) || (band.gain_tenths_db == 0 && band.q_hundredths == 71)
        );
        settings.bands[slot] = band;
        index += 1;
    }
    settings
}

pub(super) fn preset_name(settings: EqSettings) -> Text {
    PRESET_GROUPS
        .iter()
        .flat_map(|group| group.iter().copied())
        .find_map(|(name, preset)| (settings == preset).then_some(name))
        .unwrap_or(Text::EqCustom)
}

fn band_name(kind: EqBandKind) -> Text {
    match kind {
        EqBandKind::LowCut => Text::EqLowCut,
        EqBandKind::LowShelf => Text::EqLowShelf,
        EqBandKind::Bell => Text::EqBell,
        EqBandKind::HighShelf => Text::EqHighShelf,
        EqBandKind::HighCut => Text::EqHighCut,
    }
}

pub(super) struct EqEditor {
    selected: usize,
    range: u8,
    drag: Option<(usize, Vec2)>,
    response: Option<ResponsePlot>,
}

impl Default for EqEditor {
    fn default() -> Self {
        Self {
            selected: 3,
            range: 12,
            drag: None,
            response: None,
        }
    }
}

impl EqEditor {
    /// The callback can provide a spectrum when the canvas is on screen.
    pub(super) fn ui<'a>(
        &mut self,
        ui: &mut Ui,
        settings: &mut EqSettings,
        sample_rate: u32,
        spectrum: impl FnOnce(bool) -> Option<&'a [f32]>,
    ) -> bool {
        let preset_popup_height = if ui.available_height().is_finite() {
            (ui.available_height() - 48.0).clamp(160.0, 360.0)
        } else {
            320.0
        };
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("preset")
                .height(preset_popup_height)
                .selected_text(preset_name(*settings).text())
                .show_ui(ui, |ui| {
                    for (group_index, group) in PRESET_GROUPS.iter().enumerate() {
                        if group_index > 0 {
                            ui.separator();
                        }
                        for &(name, preset) in *group {
                            ui.selectable_value(settings, preset, name.text());
                        }
                    }
                })
                .response
                .on_hover_text(Text::EqPreset.text());
            egui::ComboBox::from_id_salt("response_range")
                .selected_text(format!("±{} dB", self.range))
                .show_ui(ui, |ui| {
                    for range in [12, 24, 48] {
                        ui.selectable_value(&mut self.range, range, format!("±{range} dB"));
                    }
                })
                .response
                .on_hover_text(Text::EqDisplayRange.text());
            ui.spacing_mut().item_spacing.x = 4.0;
            for (index, kind) in EqBandKind::ALL.into_iter().enumerate() {
                let band = &mut settings.bands[index];
                let (rect, response) = ui.allocate_exact_size(vec2(24.0, 22.0), Sense::click());
                if response.clicked() {
                    self.selected = index;
                    band.enabled = !band.enabled;
                }
                let visuals = ui
                    .style()
                    .interact_selectable(&response, self.selected == index);
                ui.painter()
                    .rect_filled(rect, visuals.corner_radius, visuals.bg_fill);
                draw_band_icon(
                    ui.painter(),
                    rect.shrink(4.0),
                    kind,
                    if band.enabled {
                        BAND_COLORS[index]
                    } else {
                        ui.visuals().weak_text_color()
                    },
                );
                response.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::Role::CheckBox,
                        response.enabled(),
                        band.enabled,
                        band_name(kind).text(),
                    )
                });
                response.on_hover_text(format!(
                    "{} · {} Hz",
                    band_name(kind).text(),
                    band.frequency_hz
                ));
            }
        });

        let width = ui.available_width();
        let available_height = ui.available_height();
        let height = if available_height.is_finite() {
            (available_height - 32.0).max(140.0)
        } else {
            (width * 0.43).clamp(160.0, 285.0)
        };
        let (canvas, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        let visible = ui.is_rect_visible(canvas);
        let spectrum = spectrum(visible);
        if visible && width > 80.0 {
            self.canvas(ui, canvas, settings, sample_rate, spectrum);
        }
        self.parameters_ui(ui, settings);
        visible
    }

    fn canvas(
        &mut self,
        ui: &Ui,
        canvas: Rect,
        settings: &mut EqSettings,
        sample_rate: u32,
        spectrum: Option<&[f32]>,
    ) {
        let painter = ui
            .painter()
            .with_clip_rect(canvas.intersect(ui.clip_rect()));
        painter.rect_filled(canvas, 5.0, ui.visuals().extreme_bg_color);
        let graph = Graph {
            rect: Rect::from_min_max(canvas.min + vec2(32.0, 13.0), canvas.max - vec2(30.0, 25.0)),
            max_hz: (sample_rate as f32 * 0.5).min(20_000.0),
            range: f32::from(self.range),
        };
        self.interact_nodes(ui, graph, settings, sample_rate);

        let grid = ui.visuals().widgets.noninteractive.bg_stroke.color;
        let muted = ui.visuals().weak_text_color();
        let font = FontId::proportional(10.0);
        let show_spectrum = spectrum.is_some();
        if let Some(bins) = spectrum {
            draw_spectrum(&painter, graph, bins, sample_rate);
        }
        for step in -2..=2 {
            let db = f32::from(self.range) * step as f32 / 2.0;
            let y = graph.y(db);
            let color = if step == 0 {
                muted.gamma_multiply(0.65)
            } else {
                grid
            };
            painter.hline(graph.rect.x_range(), y, Stroke::new(1.0, color));
            painter.text(
                pos2(graph.rect.left() - 4.0, y),
                Align2::RIGHT_CENTER,
                if step == 0 {
                    "0".into()
                } else {
                    format!("{db:+.0}")
                },
                font.clone(),
                muted,
            );
            if show_spectrum {
                let level = -48.0 + step as f32 * 24.0;
                painter.text(
                    pos2(graph.rect.right() + 4.0, y),
                    Align2::LEFT_CENTER,
                    level as i32,
                    font.clone(),
                    muted,
                );
            }
        }
        let mut last_label = f32::NEG_INFINITY;
        for (frequency, label) in [
            (20.0, "20"),
            (50.0, "50"),
            (100.0, "100"),
            (200.0, "200"),
            (500.0, "500"),
            (1_000.0, "1k"),
            (2_000.0, "2k"),
            (5_000.0, "5k"),
            (10_000.0, "10k"),
            (20_000.0, "20k"),
        ] {
            if frequency > graph.max_hz {
                break;
            }
            let x = graph.x(frequency);
            painter.vline(x, graph.rect.y_range(), Stroke::new(1.0, grid));
            if x - last_label >= 28.0 {
                painter.text(
                    pos2(x, graph.rect.bottom() + 5.0),
                    Align2::CENTER_TOP,
                    label,
                    font.clone(),
                    muted,
                );
                last_label = x;
            }
        }
        if let Some(bins) = spectrum {
            if graph.rect.width() > 260.0
                && let Some(pointer) = ui.input(|input| input.pointer.hover_pos())
                && graph.rect.contains(pointer)
                && ui.rect_contains_pointer(graph.rect)
            {
                let frequency = graph.frequency(pointer.x);
                let bin = frequency * (bins.len() - 1) as f32 / (sample_rate as f32 * 0.5);
                let level = interpolated_level(bins, bin);
                painter.text(
                    graph.rect.left_top() + vec2(5.0, 4.0),
                    Align2::LEFT_TOP,
                    format!("{frequency:.0} Hz · {level:.1} dBFS"),
                    font.clone(),
                    muted,
                );
            }
            painter.text(
                graph.rect.right_top() + vec2(-5.0, 4.0),
                Align2::RIGHT_TOP,
                Text::EqPostSpectrum.text(),
                font,
                muted,
            );
        }

        let curve = self
            .response
            .get_or_insert_with(|| ResponsePlot::new(*settings, sample_rate, self.selected));
        if curve.settings != *settings
            || curve.sample_rate != sample_rate
            || curve.selected != self.selected
        {
            *curve = ResponsePlot::new(*settings, sample_rate, self.selected);
        }
        let plot = painter.with_clip_rect(graph.rect.intersect(painter.clip_rect()));
        let total = ui.visuals().strong_text_color();
        let curves = [
            settings.bands[self.selected].enabled.then_some((
                &curve.band,
                Stroke::new(1.0, BAND_COLORS[self.selected].gamma_multiply(0.7)),
            )),
            Some((&curve.total, Stroke::new(2.0, total))),
        ];
        for (values, stroke) in curves.into_iter().flatten() {
            let points = values.iter().enumerate().map(|(index, &db)| {
                pos2(
                    egui::lerp(graph.rect.x_range(), index as f32 / (POINTS - 1) as f32),
                    graph.y(db.clamp(-120.0, 120.0)),
                )
            });
            plot.add(Shape::line(points.collect(), stroke));
        }

        for index in (0..EqBandKind::ALL.len())
            .filter(|&index| index != self.selected)
            .chain([self.selected])
        {
            let band = settings.bands[index];
            let kind = EqBandKind::ALL[index];
            let center = graph.node(kind, band, sample_rate);
            let color = BAND_COLORS[index];
            if index == self.selected {
                painter.circle_stroke(center, NODE_RADIUS + 3.0, Stroke::new(1.0, color));
            }
            painter.circle(
                center,
                NODE_RADIUS,
                if band.enabled {
                    color
                } else {
                    ui.visuals().extreme_bg_color
                },
                Stroke::new(1.5, color),
            );
        }
    }

    fn interact_nodes(
        &mut self,
        ui: &Ui,
        graph: Graph,
        settings: &mut EqSettings,
        sample_rate: u32,
    ) {
        let selected = self.selected;
        for index in (0..EqBandKind::ALL.len())
            .filter(|&index| index != selected)
            .chain([selected])
        {
            let kind = EqBandKind::ALL[index];
            let band = &mut settings.bands[index];
            let center = graph.node(kind, *band, sample_rate);
            let hit_rect = Rect::from_center_size(center, Vec2::splat(2.0 * (NODE_RADIUS + 3.0)));
            let response = ui.interact(
                hit_rect,
                ui.scope_id().with(("node", index)),
                Sense::click_and_drag(),
            );
            if response.clicked() {
                self.selected = index;
            }
            if response.double_clicked() {
                if kind.is_cut() {
                    *band = EqSettings::FLAT.bands[index];
                } else {
                    band.gain_tenths_db = 0;
                }
            }
            if response.secondary_clicked() {
                self.selected = index;
                band.enabled = false;
            }
            let pointer = response.interact_pointer_pos();
            if response.drag_started_by(egui::PointerButton::Primary)
                && let Some(pointer) = pointer
            {
                self.selected = index;
                band.enabled = true;
                let gain = graph.y(f32::from(band.gain_tenths_db) / 10.0);
                let press = pointer - response.total_drag_delta().unwrap_or_default();
                self.drag = Some((index, pos2(center.x, gain) - press));
            }
            let released = response.drag_stopped_by(egui::PointerButton::Primary);
            if let Some((dragged, offset)) = self.drag
                && dragged == index
                && (response.dragged() || released)
                && let Some(pointer) = pointer
            {
                let position = pointer + offset;
                band.frequency_hz = graph
                    .frequency(position.x)
                    .min(0.475 * sample_rate as f32)
                    .round() as u16;
                if !kind.is_cut() {
                    band.gain_tenths_db =
                        (graph.db(position.y) * 10.0).round().clamp(-240.0, 240.0) as i16;
                }
            }
            if response.drag_stopped() && self.drag.is_some_and(|(dragged, _)| dragged == index) {
                self.drag = None;
            }
            if !kind.is_cut() && response.hovered() {
                let scroll = ui.input_mut(|input| std::mem::take(&mut input.smooth_scroll_delta.y));
                if scroll != 0.0 {
                    self.selected = index;
                    let q = f32::from(band.q_hundredths) * (scroll * 0.006).exp();
                    band.q_hundredths =
                        (q.round() as u16).clamp(*EqBand::Q_RANGE.start(), *EqBand::Q_RANGE.end());
                }
            }
            response.on_hover_cursor(egui::CursorIcon::Grab);
        }
    }

    fn parameters_ui(&self, ui: &mut Ui, settings: &mut EqSettings) {
        let kind = EqBandKind::ALL[self.selected];
        let band = &mut settings.bands[self.selected];
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(BAND_COLORS[self.selected], band_name(kind).text());
            let frequency_speed = f64::from(band.frequency_hz) * 0.005;
            ui.add(
                egui::DragValue::new(&mut band.frequency_hz)
                    .range(EqBand::FREQUENCY_RANGE)
                    .suffix(" Hz")
                    .speed(frequency_speed),
            )
            .on_hover_text(Text::EffectFrequency.text());

            if kind.is_cut() {
                ui.label("12 dB/oct · Q 0.707");
                return;
            }
            let mut gain = f64::from(band.gain_tenths_db) / 10.0;
            if ui
                .add(
                    egui::DragValue::new(&mut gain)
                        .range(-24.0..=24.0)
                        .suffix(" dB")
                        .fixed_decimals(1)
                        .speed(0.1),
                )
                .on_hover_text(Text::EffectGain.text())
                .changed()
            {
                band.gain_tenths_db = (gain * 10.0).round() as i16;
            }
            let mut q = f64::from(band.q_hundredths) / 100.0;
            if ui
                .add(
                    egui::DragValue::new(&mut q)
                        .range(0.25..=10.0)
                        .prefix("Q ")
                        .fixed_decimals(2)
                        .speed(0.01),
                )
                .changed()
            {
                band.q_hundredths = (q * 100.0).round() as u16;
            }
        });
    }
}

#[derive(Clone, Copy)]
struct Graph {
    rect: Rect,
    max_hz: f32,
    range: f32,
}

impl Graph {
    fn x(self, frequency: f32) -> f32 {
        let fraction = (frequency / MIN_FREQUENCY).ln() / (self.max_hz / MIN_FREQUENCY).ln();
        egui::lerp(self.rect.x_range(), fraction)
    }

    fn frequency(self, x: f32) -> f32 {
        let fraction = ((x - self.rect.left()) / self.rect.width()).clamp(0.0, 1.0);
        MIN_FREQUENCY * (self.max_hz / MIN_FREQUENCY).powf(fraction)
    }

    fn y(self, db: f32) -> f32 {
        self.rect.center().y - db / self.range * self.rect.height() * 0.5
    }

    fn db(self, y: f32) -> f32 {
        (self.rect.center().y - y) * 2.0 * self.range / self.rect.height()
    }

    fn node(self, kind: EqBandKind, band: EqBand, sample_rate: u32) -> Pos2 {
        let frequency = eq_effective_frequency(band.frequency_hz, f64::from(sample_rate)) as f32;
        let db = if kind.is_cut() {
            -3.0
        } else {
            f32::from(band.gain_tenths_db) / 10.0
        };
        pos2(self.x(frequency), self.y(db.clamp(-self.range, self.range)))
    }
}

struct ResponsePlot {
    selected: usize,
    settings: EqSettings,
    sample_rate: u32,
    total: [f32; POINTS],
    band: [f32; POINTS],
}

impl ResponsePlot {
    fn new(settings: EqSettings, sample_rate: u32, selected: usize) -> Self {
        let response = EqResponse::new(settings, f64::from(sample_rate));
        let max_hz = (f64::from(sample_rate) * 0.5).min(20_000.0);
        let frequency = |index| 20.0 * (max_hz / 20.0).powf(index as f64 / (POINTS - 1) as f64);
        Self {
            settings,
            selected,
            sample_rate,
            total: std::array::from_fn(|index| response.magnitude_db(frequency(index)) as f32),
            band: std::array::from_fn(|index| {
                response.band_magnitude_db(selected, frequency(index)) as f32
            }),
        }
    }
}

fn draw_band_icon(painter: &egui::Painter, rect: Rect, kind: EqBandKind, color: Color32) {
    let heights = match kind {
        EqBandKind::LowCut => [0.9, 0.85, 0.55, 0.25, 0.2],
        EqBandKind::LowShelf => [0.25, 0.25, 0.45, 0.72, 0.72],
        EqBandKind::Bell => [0.72, 0.67, 0.2, 0.67, 0.72],
        EqBandKind::HighShelf => [0.72, 0.72, 0.45, 0.25, 0.25],
        EqBandKind::HighCut => [0.2, 0.25, 0.55, 0.85, 0.9],
    };
    let points = heights
        .into_iter()
        .enumerate()
        .map(|(index, height)| {
            pos2(
                egui::lerp(rect.x_range(), index as f32 / 4.0),
                egui::lerp(rect.y_range(), height),
            )
        })
        .collect();
    painter.add(Shape::line(points, Stroke::new(1.5, color)));
}

fn draw_spectrum(painter: &egui::Painter, graph: Graph, bins: &[f32], sample_rate: u32) {
    if bins.len() < 2 {
        return;
    }
    let hz_per_bin = sample_rate as f32 * 0.5 / (bins.len() - 1) as f32;
    let columns = graph.rect.width().ceil() as usize;
    let mut mesh = egui::Mesh::default();
    let top = Color32::from_rgba_unmultiplied(104, 147, 186, 110);
    let bottom = Color32::from_rgba_unmultiplied(104, 147, 186, 16);
    for column in 0..=columns {
        let x = egui::lerp(graph.rect.x_range(), column as f32 / columns as f32);
        let center = graph.frequency(x) / hz_per_bin;
        let start = (graph.frequency(x - 0.5) / hz_per_bin).ceil() as usize;
        let end = (graph.frequency(x + 0.5) / hz_per_bin).floor() as usize;
        let mut level = if start <= end {
            bins[start.min(bins.len() - 1)..=end.min(bins.len() - 1)]
                .iter()
                .copied()
                .fold(-120.0, f32::max)
        } else {
            interpolated_level(bins, center)
        };
        level += 3.0 * (graph.frequency(x) / 1_000.0).log2();
        let y = egui::lerp(
            graph.rect.bottom()..=graph.rect.top(),
            ((level + 96.0) / 96.0).clamp(0.0, 1.0),
        );
        let vertex = mesh.vertices.len() as u32;
        mesh.colored_vertex(pos2(x, y), top);
        mesh.colored_vertex(pos2(x, graph.rect.bottom()), bottom);
        if column > 0 {
            mesh.add_triangle(vertex - 2, vertex - 1, vertex);
            mesh.add_triangle(vertex - 1, vertex + 1, vertex);
        }
    }
    painter.add(Shape::mesh(mesh));
}

fn interpolated_level(bins: &[f32], bin: f32) -> f32 {
    let left = (bin.floor() as usize).min(bins.len() - 1);
    let right = (left + 1).min(bins.len() - 1);
    egui::lerp(bins[left]..=bins[right], bin.fract())
}
