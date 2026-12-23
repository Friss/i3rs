//! Graph panel: time-series plotting with overlay and tiled modes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;
use egui_plot::{Line, Plot, PlotPoints, VLine};
use i3rs_core::distance::{
    SpeedSource, corrected_speed_source, distance_unit_to_meters, integrate_speed_series,
};
use i3rs_core::{Lap, LdFile, detect_laps};

use crate::state::{
    CHANNEL_COLORS, ChannelId, ChannelPreference, DistanceAxisCache, GraphMode, GraphXAxis,
    PlottedChannel, ScaleMode, SharedState, YAxis, channel_preference_key, compute_channel_stats,
};

use super::graph_line::display_trace_points;

use super::gauge::{
    GaugeChannel, GaugeReading, GaugeStyle, best_gauge_grid, default_style_for_name, draw_gauge,
};
use super::utils::{
    ChannelDisplayMeta, DisplayTransformFingerprint, apply_channel_preference,
    build_plotted_channel_info, create_plotted_channel, display_transform_fingerprint,
    format_enum_value, refresh_plotted_channel, resolve_channel_meta,
    resolve_plotted_channel_display_meta, set_plotted_channel_display_transform,
    uses_discrete_values,
};

/// Build a freq map for a set of plotted channels (used to pass into closures).
fn build_freq_map(channels: &[&PlottedChannel], shared: &SharedState) -> HashMap<ChannelId, f64> {
    channels
        .iter()
        .map(|pc| {
            let freq = match pc.channel_id {
                ChannelId::Analysis(_) => resolve_channel_meta(pc.channel_id, shared).2,
                ChannelId::Unresolved(_) => 0.0,
                ChannelId::Physical(idx) => shared
                    .ld_file
                    .as_ref()
                    .and_then(|ld| ld.channels.get(idx))
                    .map_or(0.0, |ch| ch.freq),
                ChannelId::Math(idx) => shared.math_channels.get(idx).map_or(0.0, |mc| mc.freq),
            };
            (pc.channel_id, freq)
        })
        .collect()
}

/// Actions from context menus.
enum ContextAction {
    Remove(ChannelId),
    ChangeColor(ChannelId, egui::Color32),
    SetYAxis(ChannelId, YAxis),
    AddGauge(ChannelId),
    SetDisplayTransform(ChannelId, f64, f64, Option<String>),
    SaveGlobalPreference(ChannelId, ChannelPreference),
    ApplyGlobalPreference(ChannelId),
    ClearGlobalPreference(ChannelId),
}

struct DisplayUnitPreset {
    label: &'static str,
    scale: f64,
    offset: f64,
    unit: &'static str,
}

fn normalized_unit(unit: &str) -> String {
    unit.to_ascii_lowercase().replace(' ', "")
}

fn display_presets_for_unit(unit: &str) -> Vec<DisplayUnitPreset> {
    match normalized_unit(unit).as_str() {
        "km/h" | "kph" => vec![DisplayUnitPreset {
            label: "Show as mph",
            scale: 0.621_371_192,
            offset: 0.0,
            unit: "mph",
        }],
        "mph" => vec![DisplayUnitPreset {
            label: "Show as km/h",
            scale: 1.609_344,
            offset: 0.0,
            unit: "km/h",
        }],
        "kpa" => vec![DisplayUnitPreset {
            label: "Show as psi",
            scale: 0.145_037_738,
            offset: 0.0,
            unit: "psi",
        }],
        "psi" => vec![DisplayUnitPreset {
            label: "Show as kPa",
            scale: 6.894_757_293,
            offset: 0.0,
            unit: "kPa",
        }],
        "°c" | "degc" | "c" => vec![DisplayUnitPreset {
            label: "Show as °F",
            scale: 1.8,
            offset: 32.0,
            unit: "°F",
        }],
        "°f" | "degf" | "f" => vec![DisplayUnitPreset {
            label: "Show as °C",
            scale: 5.0 / 9.0,
            offset: -32.0 * 5.0 / 9.0,
            unit: "°C",
        }],
        _ => Vec::new(),
    }
}

fn transformed_value_for_display(
    channel: &PlottedChannel,
    name: &str,
    enum_labels: &HashMap<i64, String>,
    value: f64,
) -> f64 {
    if uses_discrete_values(name, enum_labels) {
        value
    } else {
        value * channel.display_scale + channel.display_offset
    }
}

#[derive(Clone, Copy)]
struct SampleRange {
    start: usize,
    end: usize,
}

impl SampleRange {
    fn is_empty(self) -> bool {
        self.start >= self.end
    }
}

#[derive(Clone, Copy)]
struct PlotXRange {
    min: f64,
    max: f64,
}

#[derive(Clone, Copy)]
struct PlotTransform {
    origin_axis: f64,
    x_scale: f64,
    x_offset: f64,
    y_scale: f64,
    y_offset: f64,
}

struct LapSeriesRenderParams<'a> {
    full_resolution: bool,
    data: &'a Arc<[f64]>,
    freq: f64,
    lap: &'a Lap,
    axis: &'a ActiveGraphXAxis,
    transform: PlotTransform,
}

impl PlotTransform {
    /// Display scale/offset on Y; X is the raw axis value.
    fn y_only(y_scale: f64, y_offset: f64) -> Self {
        Self {
            origin_axis: 0.0,
            x_scale: 1.0,
            x_offset: 0.0,
            y_scale,
            y_offset,
        }
    }
}

/// Native samples in `x_range`, produced lazily so dense views can be reduced
/// without materializing every visible point first.
fn visible_plot_points<'a>(
    data: &'a [f64],
    freq: f64,
    samples: SampleRange,
    axis: &'a ActiveGraphXAxis,
    x_range: PlotXRange,
    transform: PlotTransform,
) -> impl ExactSizeIterator<Item = egui_plot::PlotPoint> + 'a {
    let end = samples.end.min(data.len());
    let x_at = move |idx: usize| {
        (axis.axis_value_at_time(idx as f64 / freq) - transform.origin_axis) * transform.x_scale
            + transform.x_offset
    };
    // Time and validated distance axes are monotonic. Cull offscreen samples by
    // index, never by pixel bucket. Keep the adjacent samples so clipping can draw
    // the segment through each viewport edge (including sub-sample zoom ranges).
    let partition = |bound: f64, inclusive: bool| {
        let (mut lo, mut hi) = (samples.start, end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let x = x_at(mid);
            if x < bound || (inclusive && x == bound) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    };
    let visible = if freq == 0.0 || samples.is_empty() || samples.start >= data.len() {
        0..0
    } else {
        let visible_start = partition(x_range.min, false)
            .saturating_sub(1)
            .max(samples.start);
        let visible_end = partition(x_range.max, true).saturating_add(1).min(end);
        visible_start..visible_end.max(visible_start)
    };
    visible.map(move |idx| {
        egui_plot::PlotPoint::new(
            x_at(idx),
            data[idx] * transform.y_scale + transform.y_offset,
        )
    })
}

/// Physical pixel columns available for display reduction (0 draws every sample).
fn reduction_columns(plot_ui: &egui_plot::PlotUi, full_resolution: bool) -> usize {
    if full_resolution {
        0
    } else {
        (plot_ui.transform().frame().width() * plot_ui.response().ctx.pixels_per_point()).ceil()
            as usize
    }
}

/// Draw a trace as separate lines, breaking at invalid (non-finite) points.
fn draw_gapped_line<'a>(
    plot_ui: &mut egui_plot::PlotUi<'a>,
    points: &'a [egui_plot::PlotPoint],
    color: egui::Color32,
    width: f32,
) {
    for segment in points.split(|point| !point.x.is_finite() || !point.y.is_finite()) {
        if !segment.is_empty() {
            plot_ui.line(
                Line::new("", PlotPoints::Borrowed(segment))
                    .color(color)
                    .width(width),
            );
        }
    }
}

#[derive(Clone, Copy)]
pub enum OverlaySource {
    MainSession,
    External(usize),
}

#[derive(Clone, Copy)]
pub struct LapOverlay {
    pub alignment_valid: bool,
    pub gps_align: bool,
    pub visible: bool,
    pub color: Option<egui::Color32>,
    pub source: OverlaySource,
    pub lap_idx: usize,
    pub manual_offset: f64,
    pub stretch_to_reference: bool,
}

pub struct OverlayChannelCacheEntry {
    pub data: Arc<[f64]>,
    pub freq: f64,
}

pub struct OverlaySession {
    pub settings_key: String,
    pub requests: HashMap<String, std::sync::mpsc::Receiver<crate::comparison::ResolvedSeries>>,
    pub failures: HashMap<String, String>,
    pub path: PathBuf,
    pub file_name: String,
    pub ld_file: Arc<LdFile>,
    pub laps: Vec<Lap>,
    pub distance_axis_cache: Option<DistanceAxisCache>,
    pub channel_cache: HashMap<String, OverlayChannelCacheEntry>,
}

#[derive(Clone, PartialEq)]
enum GraphAxisFingerprint {
    Time,
    Distance {
        data_ptr: usize,
        data_len: usize,
        freq: f64,
    },
}

#[derive(Clone, PartialEq)]
struct GraphRenderFingerprint {
    pixel_columns: usize,
    freq: f64,
    data_ptr: usize,
    data_len: usize,
    x_bounds: (u64, u64),
    axis: GraphAxisFingerprint,
    transform: DisplayTransformFingerprint,
}

struct GraphRenderCacheEntry {
    fingerprint: GraphRenderFingerprint,
    plot_points: Vec<egui_plot::PlotPoint>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum LapRenderCacheKey {
    Reference(ChannelId),
    Overlay {
        channel_id: ChannelId,
        overlay_idx: usize,
    },
}

#[derive(Clone, PartialEq)]
struct LapRenderFingerprint {
    pixel_columns: usize,
    freq: f64,
    data_ptr: usize,
    data_len: usize,
    lap_bounds: (u64, u64),
    x_bounds: (u64, u64),
    axis: GraphAxisFingerprint,
    origin_axis_bits: u64,
    x_scale_bits: u64,
    x_offset_bits: u64,
    transform: DisplayTransformFingerprint,
}

struct LapRenderCacheEntry {
    fingerprint: LapRenderFingerprint,
    plot_points: Vec<egui_plot::PlotPoint>,
}

struct DisplayStats {
    min: f64,
    max: f64,
    avg: f64,
}

/// Column widths for the Manage Channels list table.
const MANAGE_NAME_COL_W: f32 = 240.0;
const MANAGE_MODE_COL_W: f32 = 80.0;
const MANAGE_NUM_COL_W: f32 = 70.0;

/// Floor for a single tiled graph's height. Once `tile_count * MIN_TILE_HEIGHT`
/// exceeds the panel height the tiles stop shrinking and the stack scrolls.
const MIN_TILE_HEIGHT: f32 = 80.0;

#[derive(Clone, Copy)]
struct ManageChannelDragPayload {
    channel_id: ChannelId,
}

/// Scroll area for the main graph stack, with a permanent scrollbar gutter.
///
/// `ScrollStyle::solid` makes the bar allocate its own space instead of floating
/// over the contents, and `AlwaysVisible` keeps that space reserved even when the
/// tiles fit. Together they stop the plots changing width — and the y-axis on the
/// right shifting — as tiles are added, removed or resized past the point where
/// the stack starts to overflow.
fn graph_stack_scroll_area(ui: &mut egui::Ui) -> egui::ScrollArea {
    ui.style_mut().spacing.scroll = egui::style::ScrollStyle::solid();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
}

/// Copy of [`egui::Ui::dnd_drag_source`] with `Sense::click_and_drag()`.
///
/// Upstream senses bare `Sense::drag()`, and because that interaction is
/// registered *after* the contents it wraps, it sits on top of them and swallows
/// the press — a row built with it can neither be selected by a click nor opened
/// with a secondary click, leaving its context menu unreachable. Sensing
/// click-and-drag on the row itself keeps dragging while letting both kinds of
/// click through.
///
/// Otherwise identical to upstream (egui 0.35, `src/ui.rs:2641`); re-diff against
/// it when upgrading egui.
fn clickable_drag_source<Payload>(
    ui: &mut egui::Ui,
    id: egui::Id,
    payload: Payload,
    add_contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response
where
    Payload: std::any::Any + Send + Sync,
{
    if ui.ctx().is_being_dragged(id) {
        egui::DragAndDrop::set_payload(ui.ctx(), payload);

        // Paint the row into a floating layer that follows the pointer.
        let layer_id = egui::LayerId::new(egui::Order::Tooltip, id);
        let response = ui
            .scope_builder(egui::UiBuilder::new().layer_id(layer_id), add_contents)
            .response;
        if let Some(pointer_pos) = ui.ctx().pointer_interact_pos() {
            let delta = pointer_pos - response.rect.center();
            ui.ctx().transform_layer_shapes(
                layer_id,
                egui::emath::TSTransform::from_translation(delta),
            );
        }
        response
    } else {
        let response = ui.scope(add_contents).response;
        ui.interact(response.rect, id, egui::Sense::click_and_drag())
            .on_hover_cursor(egui::CursorIcon::Grab)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManageChannelsSelection {
    Group(usize),
    Channel(ChannelId),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddChannelPickerTarget {
    ExistingGroup(usize),
    NewGraph,
}

enum ManageChannelsAction {
    Context(ContextAction),
    MoveBefore {
        dragged: ChannelId,
        target: ChannelId,
    },
    MoveToGroupEnd {
        dragged: ChannelId,
        group: usize,
    },
    MoveToNewGraph(ChannelId),
    AddToGroup {
        channel_id: ChannelId,
        group: usize,
    },
    AddToNewGraph(ChannelId),
    Remove(ChannelId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LegendStatsFingerprint {
    data_ptr: usize,
    data_len: usize,
    freq_bits: u64,
    sample_start: usize,
    sample_end: usize,
}

struct LegendStatsCacheEntry {
    fingerprint: LegendStatsFingerprint,
    stats: crate::state::ChannelStats,
}

/// A single graph panel with its own set of plotted channels.
pub struct GraphPanel {
    visible_markers: Vec<(f64, String, egui::Color32)>,
    pub unresolved_gauges: Vec<crate::workspace::SavedGauge>,
    pub view: crate::comparison::GraphView,
    pub unresolved_channels: Vec<crate::workspace::GraphChannelSlot>,
    pub full_resolution: bool,
    pub id: u64,
    pub title: String,
    pub plotted_channels: Vec<PlottedChannel>,
    pub embedded_gauges: Vec<GaugeChannel>,
    pub colors: Vec<egui::Color32>,
    pub graph_mode: GraphMode,
    pub x_axis_mode: GraphXAxis,
    pub reference_lap: Option<usize>,
    pub lap_overlays: Vec<LapOverlay>,
    pub overlay_sessions: Vec<OverlaySession>,
    pub embedded_gauge_height: f32,
    pub tile_heights: Vec<f32>,
    show_manage_channels_window: bool,
    manage_channels_selection: Option<ManageChannelsSelection>,
    /// Channel whose properties (edit) window is currently open, if any.
    editing_channel: Option<ChannelId>,
    show_add_channel_picker: bool,
    add_channel_target: Option<AddChannelPickerTarget>,
    add_channel_filter: String,
    add_channel_selection: Option<ChannelId>,
    /// Set when the first channel is added; consumed on next render to reset zoom.
    needs_zoom_reset: bool,
    render_cache: HashMap<ChannelId, GraphRenderCacheEntry>,
    lap_render_cache: HashMap<LapRenderCacheKey, LapRenderCacheEntry>,
    legend_stats_cache: HashMap<ChannelId, LegendStatsCacheEntry>,
}

impl GraphPanel {
    fn preferred_color_for_channel(
        channel_id: ChannelId,
        shared: &SharedState,
    ) -> Option<egui::Color32> {
        let (name, _, _, _) = resolve_channel_meta(channel_id, shared);
        let pref = shared
            .channel_preferences
            .get(&channel_preference_key(&name))?;
        let [r, g, b] = pref.color?;
        Some(egui::Color32::from_rgb(r, g, b))
    }

    fn next_tile_group(&self) -> usize {
        self.plotted_channels
            .iter()
            .map(|pc| pc.tile_group)
            .max()
            .map_or(0, |group| group + 1)
    }

    pub fn new(id: u64, title: impl Into<String>) -> Self {
        Self {
            visible_markers: Vec::new(),
            id,
            title: title.into(),
            plotted_channels: Vec::new(),
            embedded_gauges: Vec::new(),
            colors: CHANNEL_COLORS.to_vec(),
            view: Default::default(),
            unresolved_channels: Vec::new(),
            unresolved_gauges: Vec::new(),
            full_resolution: false,
            graph_mode: GraphMode::Tiled,
            x_axis_mode: GraphXAxis::Time,
            reference_lap: None,
            lap_overlays: Vec::new(),
            overlay_sessions: Vec::new(),
            embedded_gauge_height: 176.0,
            tile_heights: Vec::new(),
            show_manage_channels_window: false,
            manage_channels_selection: None,
            editing_channel: None,
            show_add_channel_picker: false,
            add_channel_target: None,
            add_channel_filter: String::new(),
            add_channel_selection: None,
            needs_zoom_reset: false,
            render_cache: HashMap::new(),
            lap_render_cache: HashMap::new(),
            legend_stats_cache: HashMap::new(),
        }
    }

    pub fn reset_for_new_main_session(&mut self) {
        self.plotted_channels.clear();
        self.embedded_gauges.clear();
        self.reference_lap = None;
        self.lap_overlays.clear();
        self.overlay_sessions.clear();
        self.tile_heights.clear();
        self.show_manage_channels_window = false;
        self.manage_channels_selection = None;
        self.editing_channel = None;
        self.show_add_channel_picker = false;
        self.add_channel_target = None;
        self.add_channel_filter.clear();
        self.add_channel_selection = None;
        self.needs_zoom_reset = false;
        self.render_cache.clear();
        self.lap_render_cache.clear();
        self.legend_stats_cache.clear();
    }

    pub fn add_channel(&mut self, channel_id: ChannelId, shared: &SharedState) {
        self.add_channel_to_group(channel_id, self.next_tile_group(), shared);
    }

    pub fn add_channel_to_group(
        &mut self,
        channel_id: ChannelId,
        tile_group: usize,
        shared: &SharedState,
    ) {
        if self.is_channel_plotted(channel_id) {
            return;
        }
        let color_idx = self.plotted_channels.len() % self.colors.len();
        if let Some(mut pc) = create_plotted_channel(channel_id, shared, color_idx) {
            if Self::preferred_color_for_channel(channel_id, shared).is_none() {
                pc.color = self.colors[color_idx];
            }
            pc.tile_group = tile_group;
            self.plotted_channels.push(pc);
        }
    }

    pub fn remove_channel(&mut self, channel_id: ChannelId) {
        self.plotted_channels
            .retain(|pc| pc.channel_id != channel_id);
        self.render_cache.remove(&channel_id);
        self.legend_stats_cache.remove(&channel_id);
        self.lap_render_cache.retain(|key, _| {
            !matches!(
                key,
                LapRenderCacheKey::Reference(id)
                    | LapRenderCacheKey::Overlay { channel_id: id, .. }
                    if *id == channel_id
            )
        });
    }

    pub fn add_embedded_gauge(&mut self, channel_id: ChannelId, shared: &SharedState) {
        if self
            .embedded_gauges
            .iter()
            .any(|g| g.channel.channel_id == channel_id)
        {
            return;
        }
        let color_idx = self.embedded_gauges.len() % self.colors.len();
        if let Some(pc) = create_plotted_channel(channel_id, shared, color_idx) {
            let (name, _, _, _) = resolve_channel_meta(channel_id, shared);
            self.embedded_gauges.push(GaugeChannel {
                last_unit: None,
                settings: Default::default(),
                channel: pc,
                style: default_style_for_name(&name),
            });
        }
    }

    #[allow(dead_code)] // Retained for callers that build custom worksheet templates.
    pub fn add_embedded_gauge_with_style(
        &mut self,
        channel_id: ChannelId,
        shared: &SharedState,
        style: GaugeStyle,
    ) {
        self.add_embedded_gauge(channel_id, shared);
        if let Some(gauge) = self
            .embedded_gauges
            .iter_mut()
            .find(|g| g.channel.channel_id == channel_id)
        {
            gauge.style = style;
        }
    }

    pub fn load_external_overlay_path(&mut self, path: PathBuf) -> Option<usize> {
        if let Some((idx, _)) = self
            .overlay_sessions
            .iter()
            .enumerate()
            .find(|(_, session)| session.path == path)
        {
            return Some(idx);
        }

        let ld_file = Arc::new(LdFile::open(&path).ok()?);
        let laps = i3rs_core::find_ldx_for_ld(&path)
            .and_then(|ldx| {
                ldx.specialty_analysis(ld_file.recording_id().into(), ld_file.duration_secs())
                    .ok()
                    .flatten()
            })
            .map_or_else(|| detect_laps(&ld_file), |a| a.laps());
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        let session_idx = self.overlay_sessions.len();
        self.overlay_sessions.push(OverlaySession {
            settings_key: String::new(),
            requests: HashMap::new(),
            failures: HashMap::new(),
            path,
            file_name,
            ld_file: ld_file.clone(),
            laps,
            distance_axis_cache: derive_distance_axis_cache_for_ld(&ld_file).map(|cache| {
                let monotonic = is_monotonic_non_decreasing(&cache.data);
                DistanceAxisCache {
                    data: Arc::from(cache.data),
                    freq: cache.freq,
                    monotonic,
                }
            }),
            channel_cache: HashMap::new(),
        });
        Some(session_idx)
    }

    pub fn toggle_channel(&mut self, channel_id: ChannelId, shared: &SharedState) {
        if self.is_channel_plotted(channel_id) {
            self.remove_channel(channel_id);
        } else {
            self.add_channel(channel_id, shared);
        }
    }

    pub fn is_channel_plotted(&self, channel_id: ChannelId) -> bool {
        self.plotted_channels
            .iter()
            .any(|pc| pc.channel_id == channel_id)
    }

    /// Render the graph panel UI.
    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        // Session data and comparison selections have one owner across worksheets.
        std::mem::swap(&mut self.reference_lap, &mut shared.comparisons.main_lap);
        std::mem::swap(&mut self.lap_overlays, &mut shared.comparisons.overlays);
        std::mem::swap(&mut self.overlay_sessions, &mut shared.comparisons.sessions);
        self.unresolved_gauges.retain(|slot| {
            if let Some(channel) = crate::workspace::load_analysis_channel(&slot.channel, shared) {
                self.embedded_gauges.push(GaugeChannel {
                    last_unit: None,
                    channel,
                    settings: slot.settings,
                    style: crate::workspace::gauge_style_from_string(&slot.style),
                });
                false
            } else {
                true
            }
        });
        for slot in &self.unresolved_gauges {
            ui.weak(format!("Gauge unavailable: {}", slot.channel.name));
        }
        if !shared.comparisons.unresolved_overlays.is_empty()
            && ui.button("Retry unavailable overlay files").clicked()
        {
            let pending = std::mem::take(&mut shared.comparisons.unresolved_overlays);
            for slot in pending {
                if let Some(path) = &slot.file_path
                    && let Some(i) = self.load_external_overlay_path(path.into())
                {
                    self.lap_overlays.push(LapOverlay {
                        alignment_valid: false,
                        gps_align: slot.gps_align,
                        visible: slot.visible,
                        color: slot
                            .color
                            .map(|c| egui::Color32::from_rgb(c[0], c[1], c[2])),
                        source: OverlaySource::External(i),
                        lap_idx: slot.lap_index,
                        manual_offset: slot.manual_offset,
                        stretch_to_reference: slot.stretch_to_reference,
                    });
                } else {
                    shared.comparisons.unresolved_overlays.push(slot);
                }
            }
        }
        shared.comparisons.unresolved_overlays.retain(|o| {
            ui.horizontal(|ui| {
                ui.weak(format!(
                    "Overlay unavailable: {}",
                    o.file_path.as_deref().unwrap_or("unknown")
                ));
                !ui.small_button("Remove overlay slot").clicked()
            })
            .inner
        });
        self.unresolved_channels.retain(|slot| {
            if let Some(mut pc) = crate::workspace::load_analysis_channel(&slot.channel, shared) {
                pc.tile_group = slot.tile_group;
                self.plotted_channels.push(pc);
                false
            } else {
                true
            }
        });
        if !self.unresolved_channels.is_empty() {
            ui.collapsing(
                format!(
                    "{} unavailable channel slots",
                    self.unresolved_channels.len()
                ),
                |ui| {
                    self.unresolved_channels.retain(|slot| {
                        ui.horizontal(|ui| {
                            ui.label(&slot.channel.name);
                            !ui.small_button("Remove slot").clicked()
                        })
                        .inner
                    });
                },
            );
        }
        let previous_main = self.reference_lap;
        let local_cursor = self.view.local_cursor;
        let local_view = self.view.mode != crate::comparison::ViewMode::Linked;
        let global_zoom = shared.zoom_range;
        let global_cursor = shared.cursor_time;
        let global_zoom_request = shared.zoom_from_timeline;
        let global_playback = shared.playback_active;
        let global_selection = shared.selected_lap;
        self.view.linked_window = global_zoom;
        let rendered_mode = self.view.mode;
        if local_view {
            let cursor = if local_cursor {
                self.view.cursor
            } else {
                global_cursor
            };
            shared.zoom_range =
                self.view
                    .range(global_zoom, cursor, shared.data_duration.unwrap_or(0.));
            shared.zoom_from_timeline = self.view.mode != crate::comparison::ViewMode::Independent
                || self.view.last_mode != Some(self.view.mode);
            if self.view.local_range.is_some() {
                self.needs_zoom_reset = false;
            }
        } else if self.view.last_mode != Some(crate::comparison::ViewMode::Linked) {
            shared.zoom_from_timeline = true;
        }
        if local_cursor {
            shared.cursor_time = self.view.cursor;
            shared.playback_active = false;
        }
        self.ui_inner(ui, shared);
        if self.overlay_sessions.iter().any(|s| !s.requests.is_empty()) {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(30));
        }
        if local_view {
            self.view.local_range = shared.zoom_range;
            shared.zoom_range = global_zoom;
            shared.zoom_from_timeline = global_zoom_request;
        }
        if local_cursor {
            self.view.cursor = shared.cursor_time;
            shared.cursor_time = global_cursor;
            shared.playback_active = global_playback;
        }
        self.view.last_mode = Some(rendered_mode);
        if self.reference_lap != previous_main {
            shared.reference_lap = self.reference_lap;
            shared.select_lap(self.reference_lap);
        } else {
            shared.selected_lap = global_selection;
        }
        std::mem::swap(&mut self.reference_lap, &mut shared.comparisons.main_lap);
        std::mem::swap(&mut self.lap_overlays, &mut shared.comparisons.overlays);
        std::mem::swap(&mut self.overlay_sessions, &mut shared.comparisons.sessions);
    }

    fn ui_inner(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        let _perf = crate::perf_metrics::scope("graph draw");

        // Handle pending channel toggle from browser
        if let Some(ch_id) = shared.pending_toggle_channel.take() {
            let was_empty = self.plotted_channels.is_empty();
            self.toggle_channel(ch_id, shared);
            if was_empty && !self.plotted_channels.is_empty() {
                self.needs_zoom_reset = true;
            }
        }

        for channel in &mut self.plotted_channels {
            refresh_plotted_channel(channel, shared);
        }
        for gauge in &mut self.embedded_gauges {
            gauge.refresh(shared);
        }

        if self.plotted_channels.is_empty() {
            if shared.dragging_channel.is_some()
                && ui.input(|i| i.pointer.any_released())
                && ui.ui_contains_pointer()
                && let Some(ch_id) = shared.dragging_channel.take()
            {
                self.add_channel(ch_id, shared);
                self.needs_zoom_reset = true;
            }
            ui.centered_and_justified(|ui| {
                ui.label("Click channels in the browser to plot them, or drag and drop");
            });
            self.show_manage_channels_window(ui.ctx(), shared);
            return;
        }

        self.retain_valid_overlay_state(shared);
        self.show_toolbar(ui, shared);
        for session in &mut self.overlay_sessions {
            if let Some(analysis) = shared.analysis_for_ld(&session.ld_file) {
                session.laps = analysis.laps();
            }
            if self.x_axis_mode == GraphXAxis::Distance || self.view.show_time_variance {
                session.distance_axis_cache = resolve_recording_channel(
                    session,
                    shared,
                    "MoTeC::Corr Dist",
                    "m",
                )
                .map(|(data, freq)| {
                    let monotonic = session
                        .distance_axis_cache
                        .as_ref()
                        .filter(|prev| {
                            Arc::ptr_eq(&prev.data, &data) && prev.freq.to_bits() == freq.to_bits()
                        })
                        .map_or_else(|| is_monotonic_non_decreasing(&data), |prev| prev.monotonic);
                    DistanceAxisCache {
                        data,
                        freq,
                        monotonic,
                    }
                });
            }
        }
        if self.view.show_time_variance {
            self.show_time_variance(ui, shared);
        }
        for session in &self.overlay_sessions {
            for error in session.failures.values() {
                ui.colored_label(
                    egui::Color32::YELLOW,
                    format!("{}: {error}", session.file_name),
                );
            }
        }
        if !self.embedded_gauges.is_empty() {
            ui.add_space(4.0);
            let available_height = ui.available_height();
            let max_gauge_height = (available_height - 96.0).max(120.0);
            self.embedded_gauge_height = self.embedded_gauge_height.clamp(120.0, max_gauge_height);
            let gauge_height = self.embedded_gauge_height;
            let (gauge_rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), gauge_height),
                egui::Sense::hover(),
            );
            let mut gauge_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(gauge_rect)
                    .layout(*ui.layout()),
            );
            gauge_ui.set_clip_rect(gauge_rect);
            self.show_embedded_gauges(&mut gauge_ui, shared);
            let gauge_resize_delta = self.show_resize_handle(ui).y;
            if gauge_resize_delta.abs() > 0.0 {
                self.embedded_gauge_height = (self.embedded_gauge_height + gauge_resize_delta)
                    .clamp(120.0, max_gauge_height);
            }
            ui.separator();
        }

        for pc in &self.plotted_channels {
            shared
                .plotted_channel_registry
                .push(build_plotted_channel_info(pc, shared));
        }
        for gc in &self.embedded_gauges {
            shared
                .plotted_channel_registry
                .push(build_plotted_channel_info(&gc.channel, shared));
        }

        let needs_zoom_reset = self.needs_zoom_reset;
        self.needs_zoom_reset = false;
        let (x_axis, x_axis_warning) = Self::resolve_x_axis(shared, self.x_axis_mode);

        if let Some(warning) = x_axis_warning {
            ui.label(egui::RichText::new(warning).small().weak());
            ui.add_space(4.0);
        }

        if self.reference_lap.is_some() && self.view.mode != crate::comparison::ViewMode::Overview {
            match self.graph_mode {
                GraphMode::Overlay => {
                    self.show_lap_overlay_graph(ui, shared, needs_zoom_reset, &x_axis)
                }
                GraphMode::Tiled => {
                    self.show_lap_overlay_tiled_graphs(ui, shared, needs_zoom_reset, &x_axis)
                }
            }
        } else {
            match self.graph_mode {
                GraphMode::Overlay => {
                    self.show_overlay_graph(ui, shared, needs_zoom_reset, &x_axis)
                }
                GraphMode::Tiled => self.show_tiled_graphs(ui, shared, needs_zoom_reset, &x_axis),
            }
        }

        self.show_manage_channels_window(ui.ctx(), shared);
    }

    fn show_time_variance(&self, ui: &mut egui::Ui, shared: &mut SharedState) {
        let Some(main) = self.reference_lap.and_then(|i| shared.laps.get(i)).cloned() else {
            ui.weak("Select a Main range and overlays for time variance");
            return;
        };
        let (main_axis, warning) = Self::resolve_x_axis(shared, GraphXAxis::Distance);
        if warning.is_some() || !matches!(main_axis, ActiveGraphXAxis::Distance { .. }) {
            ui.weak("Time variance is waiting for a distance source");
            return;
        }
        let duration = shared.data_duration.unwrap_or(main.end_time);
        let mut curves = Vec::new();
        for (i, overlay) in self
            .lap_overlays
            .iter()
            .enumerate()
            .filter(|(_, o)| o.visible && (!o.gps_align || o.alignment_valid))
        {
            let source = match overlay.source {
                OverlaySource::MainSession => shared
                    .laps
                    .get(overlay.lap_idx)
                    .map(|lap| (lap, main_axis.clone(), duration)),
                OverlaySource::External(idx) => self.overlay_sessions.get(idx).and_then(|s| {
                    Some((
                        s.laps.get(overlay.lap_idx)?,
                        ActiveGraphXAxis::Distance {
                            data: s.distance_axis_cache.as_ref()?.data.clone(),
                            freq: s.distance_axis_cache.as_ref()?.freq,
                            monotonic: s.distance_axis_cache.as_ref()?.monotonic,
                        },
                        s.ld_file.duration_secs(),
                    ))
                }),
            };
            if let Some((lap, axis, source_duration)) = source {
                let points = time_variance_curve(
                    &main_axis,
                    &main,
                    duration,
                    &axis,
                    lap,
                    source_duration,
                    overlay,
                );
                curves.push((
                    format!("Overlay {} − Main (s)", i + 1),
                    points,
                    overlay
                        .color
                        .unwrap_or(CHANNEL_COLORS[i % CHANNEL_COLORS.len()]),
                ));
            }
        }
        Plot::new(("time_variance", self.id))
            .height(110.)
            .x_axis_label("Lap distance (m)")
            .y_axis_label("Overlay − Main (s)")
            .show(ui, |plot| {
                plot.hline(egui_plot::HLine::new("Equal time", 0.).color(egui::Color32::GRAY));
                for (name, points, color) in curves {
                    plot.line(Line::new(name, points).color(color));
                }
            });
    }

    fn retain_valid_overlay_state(&mut self, shared: &SharedState) {
        if self
            .reference_lap
            .is_some_and(|idx| idx >= shared.laps.len())
        {
            self.reference_lap = None;
        }

        if self.reference_lap.is_none() {
            self.lap_overlays.clear();
            return;
        }

        self.lap_overlays.retain(|overlay| match overlay.source {
            OverlaySource::MainSession => overlay.lap_idx < shared.laps.len(),
            OverlaySource::External(session_idx) => self
                .overlay_sessions
                .get(session_idx)
                .is_some_and(|session| overlay.lap_idx < session.laps.len()),
        });
    }

    fn show_toolbar(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        let mut new_reference = self.reference_lap;
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt(("view_policy", self.id))
                .selected_text(format!("{:?}", self.view.mode))
                .show_ui(ui, |ui| {
                    for mode in [
                        crate::comparison::ViewMode::Linked,
                        crate::comparison::ViewMode::Overview,
                        crate::comparison::ViewMode::Independent,
                        crate::comparison::ViewMode::FollowCursor,
                    ] {
                        ui.selectable_value(&mut self.view.mode, mode, format!("{mode:?}"));
                    }
                });
            ui.checkbox(&mut self.view.local_cursor, "Local cursor");
            ui.checkbox(&mut self.view.show_time_variance, "Time variance");
            if self.view.mode == crate::comparison::ViewMode::FollowCursor {
                ui.add(
                    egui::DragValue::new(&mut self.view.detail_seconds)
                        .range(0.1..=600.)
                        .suffix(" s detail"),
                );
            }
            ui.label("Main range:");
            egui::ComboBox::from_id_salt(format!("graph_ref_lap_{}", self.id))
                .selected_text(match new_reference {
                    Some(idx) if idx < shared.laps.len() => shared.laps[idx].name.clone(),
                    _ => "Full session".into(),
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut new_reference, None, "Full session");
                    for (idx, lap) in shared.laps.iter().enumerate() {
                        let label = format!(
                            "{} ({})",
                            lap.name,
                            i3rs_core::format_duration(lap.duration())
                        );
                        ui.selectable_value(&mut new_reference, Some(idx), label);
                    }
                });

            if ui
                .add_enabled(
                    self.reference_lap.is_some() && shared.selected_lap.is_some(),
                    egui::Button::new("Add Selected Lap"),
                )
                .clicked()
                && let Some(selected_lap) = shared.selected_lap
                && self.reference_lap != Some(selected_lap)
                && !self.lap_overlays.iter().any(|overlay| {
                    matches!(overlay.source, OverlaySource::MainSession)
                        && overlay.lap_idx == selected_lap
                })
            {
                self.lap_overlays.push(LapOverlay {
                    alignment_valid: false,
                    gps_align: false,
                    visible: true,
                    color: None,
                    source: OverlaySource::MainSession,
                    lap_idx: selected_lap,
                    manual_offset: 0.0,
                    stretch_to_reference: false,
                });
                self.lap_render_cache.clear();
                self.needs_zoom_reset = true;
            }

            if ui
                .add_enabled(
                    self.reference_lap.is_some(),
                    egui::Button::new("Add Overlay File..."),
                )
                .clicked()
            {
                self.load_external_overlay(shared);
                self.lap_render_cache.clear();
                self.needs_zoom_reset = true;
            }

            if ui
                .add_enabled(
                    !self.lap_overlays.is_empty() || !self.overlay_sessions.is_empty(),
                    egui::Button::new("Clear Overlays"),
                )
                .clicked()
            {
                self.lap_overlays.clear();
                self.overlay_sessions.clear();
                self.lap_render_cache.clear();
                self.needs_zoom_reset = true;
            }

            ui.separator();

            ui.menu_button("Add Gauge", |ui| {
                let mut to_add = None;
                for pc in &self.plotted_channels {
                    if self
                        .embedded_gauges
                        .iter()
                        .any(|g| g.channel.channel_id == pc.channel_id)
                    {
                        continue;
                    }
                    let (name, _, _, _) = resolve_channel_meta(pc.channel_id, shared);
                    if ui.button(name).clicked() {
                        to_add = Some(pc.channel_id);
                        ui.close();
                    }
                }
                if let Some(channel_id) = to_add {
                    self.add_embedded_gauge(channel_id, shared);
                }
            });

            if ui
                .add_enabled(
                    !self.embedded_gauges.is_empty(),
                    egui::Button::new("Clear Gauges"),
                )
                .clicked()
            {
                self.embedded_gauges.clear();
            }
        });

        if new_reference != self.reference_lap {
            self.reference_lap = new_reference;
            if let Some(reference_lap) = self.reference_lap {
                self.lap_overlays.retain(|overlay| {
                    !matches!(overlay.source, OverlaySource::MainSession)
                        || overlay.lap_idx != reference_lap
                });
            } else {
                self.lap_overlays.clear();
            }
            self.lap_render_cache.clear();
            self.needs_zoom_reset = true;
        }

        ui.menu_button("Range / events", |ui| {
            let duration = shared.data_duration.unwrap_or(0.);
            let current = shared.zoom_range.unwrap_or((0., duration));
            let mut set = None;
            ui.horizontal(|ui| {
                if ui.button("Zoom in").clicked() {
                    let mid = (current.0 + current.1) / 2.;
                    let half = (current.1 - current.0) / 4.;
                    set = Some((mid - half, mid + half));
                }
                if ui.button("Zoom out").clicked() {
                    let mid = (current.0 + current.1) / 2.;
                    let half = current.1 - current.0;
                    set = Some(((mid - half).max(0.), (mid + half).min(duration)));
                }
                if ui.button("Pan left").clicked() {
                    let width = current.1 - current.0;
                    let a = (current.0 - width / 4.).max(0.);
                    set = Some((a, (a + width).min(duration)));
                }
                if ui.button("Pan right").clicked() {
                    let width = current.1 - current.0;
                    let b = (current.1 + width / 4.).min(duration);
                    set = Some(((b - width).max(0.), b));
                }
            });
            ui.horizontal(|ui| {
                if ui.button("Full outing").clicked() {
                    set = Some((0., duration));
                }
                if ui.button("Selected range").clicked()
                    && let Some(lap) = shared.selected_lap.and_then(|i| shared.laps.get(i))
                {
                    set = Some((lap.start_time, lap.end_time));
                }
                if ui.button("A/B interval").clicked()
                    && let Some((a, b)) = shared.cursor_time.zip(shared.measurement_cursor)
                {
                    set = Some((a.min(b), a.max(b)));
                }
                if ui.button("Save view").clicked() {
                    self.view.saved_range = Some(current);
                }
                if ui
                    .add_enabled(
                        self.view.saved_range.is_some(),
                        egui::Button::new("Restore view"),
                    )
                    .clicked()
                {
                    set = self.view.saved_range;
                }
            });
            let (mut start, mut end) = current;
            ui.horizontal(|ui| {
                ui.label("Seconds");
                ui.add(egui::DragValue::new(&mut start).speed(0.1));
                ui.add(egui::DragValue::new(&mut end).speed(0.1));
                if ui.button("Apply range").clicked() {
                    set = Some((start, end));
                }
            });
            if let Some((a, b)) = set.filter(|(a, b)| a.is_finite() && b.is_finite() && b > a) {
                shared.zoom_range = Some((a.max(0.), b.min(duration)));
                self.needs_zoom_reset = false;
            }
            ui.separator();
            ui.checkbox(
                &mut self.view.show_annotations,
                "Recording annotations / beacons",
            );
            ui.checkbox(
                &mut self.view.show_events,
                "Logged event / error transitions",
            );
            ui.horizontal(|ui| {
                ui.label("Event channel");
                ui.text_edit_singleline(&mut self.view.event_channel);
            });
            ui.horizontal(|ui| {
                ui.label("Error channel");
                ui.text_edit_singleline(&mut self.view.error_channel);
            });
            if ui.button("Edit recording annotations…").clicked() {
                shared.show_recording_editor = true;
                ui.close();
            }
        });
        self.visible_markers.clear();
        if self.view.show_annotations
            && let Some(analysis) = shared.current_analysis()
        {
            for marker in &analysis.markers {
                self.visible_markers.push((
                    marker.time,
                    marker.name.clone(),
                    egui::Color32::LIGHT_BLUE,
                ));
            }
        }
        if self.view.show_events {
            for (reference, color, errors) in [
                (&self.view.event_channel, egui::Color32::LIGHT_GREEN, false),
                (&self.view.error_channel, egui::Color32::LIGHT_RED, true),
            ] {
                if reference.trim().is_empty() {
                    continue;
                }
                if let Some(id) = shared.resolve_slot(reference, false)
                    && let Some(pc) = create_plotted_channel(id, shared, 0)
                {
                    let info = crate::panels::utils::build_plotted_channel_info(&pc, shared);
                    if info.data.is_empty() {
                        ui.weak(format!("{reference}: loading"));
                    }
                    let range = shared.analysis_range();
                    let w = i3rs_core::sample_window_for_time(
                        info.freq,
                        info.data.len(),
                        range.0,
                        range.1,
                    );
                    for i in w.start_sample..w.end_sample {
                        let value = info.data[i];
                        if !value.is_finite()
                            || (i > 0 && value == info.data[i - 1])
                            || (errors && value == 0.)
                        {
                            continue;
                        }
                        self.visible_markers.push((
                            i as f64 / info.freq.max(1.0),
                            format!(
                                "{}: {}",
                                info.name,
                                info.format_value(value)
                                    .unwrap_or_else(|| value.to_string())
                            ),
                            color,
                        ));
                    }
                } else {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        format!("Event channel unavailable: {reference}"),
                    );
                }
            }
        }
        for index in 0..self.lap_overlays.len() {
            if !self.lap_overlays[index].gps_align {
                continue;
            }
            match gps_alignment_offset(
                shared,
                &mut self.overlay_sessions,
                &self.lap_overlays[index],
                self.reference_lap,
            ) {
                Ok(Some(offset)) => {
                    self.lap_overlays[index].manual_offset = offset;
                    self.lap_overlays[index].alignment_valid = true;
                }
                Ok(None) => {
                    self.lap_overlays[index].alignment_valid = false;
                    ui.weak("GPS clock alignment loading");
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(30));
                }
                Err(error) => {
                    self.lap_overlays[index].alignment_valid = false;
                    ui.colored_label(egui::Color32::YELLOW, error);
                }
            }
        }
        if !self.lap_overlays.is_empty() {
            ui.add_space(4.0);
            ui.vertical(|ui| {
                let mut remove_idx = None;
                let mut swap_idx = None;
                for idx in 0..self.lap_overlays.len() {
                    let source_label = {
                        let overlay = &self.lap_overlays[idx];
                        self.overlay_source_label(overlay)
                    };
                    let lap_options: Vec<String> = {
                        let overlay = &self.lap_overlays[idx];
                        self.overlay_laps_for_source(shared, overlay)
                            .iter()
                            .map(|lap| {
                                format!(
                                    "{} ({})",
                                    lap.name,
                                    i3rs_core::format_duration(lap.duration())
                                )
                            })
                            .collect()
                    };
                    let overlay = &mut self.lap_overlays[idx];

                    ui.push_id(("overlay-row", self.id, idx), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(&mut overlay.visible, source_label);
                            let mut color = overlay
                                .color
                                .unwrap_or(CHANNEL_COLORS[idx % CHANNEL_COLORS.len()]);
                            if ui.color_edit_button_srgba(&mut color).changed() {
                                overlay.color = Some(color);
                            }

                            let lap_label = lap_options
                                .get(overlay.lap_idx)
                                .cloned()
                                .unwrap_or_else(|| "Unknown".into());
                            egui::ComboBox::from_id_salt(format!(
                                "graph_overlay_lap_{}_{}",
                                self.id, idx
                            ))
                            .selected_text(lap_label)
                            .show_ui(ui, |ui| {
                                for (lap_idx, label) in lap_options.iter().enumerate() {
                                    ui.selectable_value(&mut overlay.lap_idx, lap_idx, label);
                                }
                            });

                            ui.label("Offset:");
                            ui.add(
                                egui::DragValue::new(&mut overlay.manual_offset)
                                    .speed(0.01)
                                    .range(-86400.0..=86400.0)
                                    .suffix(" s"),
                            );
                            ui.checkbox(&mut overlay.stretch_to_reference, "Stretch");
                            if ui.checkbox(&mut overlay.gps_align, "GPS clock").changed() {
                                overlay.alignment_valid = false;
                            }
                            if ui.small_button("−10ms").clicked() {
                                overlay.manual_offset -= 0.01;
                                overlay.gps_align = false;
                            }
                            if ui.small_button("+10ms").clicked() {
                                overlay.manual_offset += 0.01;
                                overlay.gps_align = false;
                            }
                            if ui.small_button("Zero offset").clicked() {
                                overlay.manual_offset = 0.;
                                overlay.gps_align = false;
                            }
                            if ui.small_button("Offset A−B").clicked()
                                && let Some((a, b)) =
                                    shared.cursor_time.zip(shared.measurement_cursor)
                            {
                                overlay.manual_offset = a - b;
                                overlay.gps_align = false;
                            }
                            if ui.small_button("Swap with Main").clicked() {
                                swap_idx = Some(idx);
                            }
                            if ui.small_button("x").clicked() {
                                remove_idx = Some(idx);
                            }
                        });
                    });
                }

                if let Some(idx) = swap_idx
                    && let Some(main) = self.reference_lap
                {
                    if matches!(self.lap_overlays[idx].source, OverlaySource::External(_)) {
                        shared.comparisons.pending_swap = Some(idx);
                    } else {
                        let new_main = self.lap_overlays[idx].lap_idx;
                        self.lap_overlays[idx].lap_idx = main;
                        self.lap_overlays[idx].manual_offset =
                            -self.lap_overlays[idx].manual_offset;
                        self.reference_lap = Some(new_main);
                        self.needs_zoom_reset = true;
                        self.lap_render_cache.clear();
                    }
                }
                if let Some(idx) = remove_idx {
                    self.lap_overlays.remove(idx);
                    self.lap_render_cache.clear();
                }
            });
        }

        if !self.embedded_gauges.is_empty() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.weak("Panel gauges:");
                let mut remove_idx = None;
                for (idx, gc) in self.embedded_gauges.iter_mut().enumerate() {
                    let (name, _, _, _) = resolve_channel_meta(gc.channel.channel_id, shared);
                    ui.menu_button(name, |ui| {
                        ui.selectable_value(&mut gc.style, GaugeStyle::Analog, "Analog");
                        ui.selectable_value(&mut gc.style, GaugeStyle::Bar, "Bar");
                        ui.selectable_value(&mut gc.style, GaugeStyle::Digital, "Digital");
                        ui.selectable_value(
                            &mut gc.style,
                            GaugeStyle::SteeringWheel,
                            "Steering Wheel",
                        );
                        ui.separator();
                        if ui.button("Remove").clicked() {
                            remove_idx = Some(idx);
                            ui.close();
                        }
                    });
                }
                if let Some(idx) = remove_idx {
                    self.embedded_gauges.remove(idx);
                }
            });
        }

        ui.separator();
    }

    fn show_embedded_gauges(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        let spacing = 8.0_f32;
        let clip_rect = ui.clip_rect();
        let available_width = ui.available_width().min(clip_rect.width()).max(1.0);
        let available_height = (clip_rect.bottom() - ui.cursor().top()).max(1.0);
        let (cols, gauge_size) = best_gauge_grid(
            self.embedded_gauges.len(),
            available_width,
            available_height,
            spacing,
        );

        egui::Grid::new(format!("graph_embedded_gauges_{}", self.id))
            .num_columns(cols)
            .spacing([spacing, spacing])
            .show(ui, |ui| {
                for (idx, gauge) in self.embedded_gauges.iter_mut().enumerate() {
                    let (rect, response) = ui.allocate_exact_size(
                        egui::vec2(gauge_size, gauge_size),
                        egui::Sense::click(),
                    );
                    response.context_menu(|ui| {
                        crate::panels::utils::show_plotted_channel_display_menu(
                            ui,
                            &mut gauge.channel,
                            shared,
                        );
                        ui.selectable_value(&mut gauge.style, GaugeStyle::Analog, "Analog");
                        ui.selectable_value(&mut gauge.style, GaugeStyle::Bar, "Bar");
                        ui.selectable_value(&mut gauge.style, GaugeStyle::Digital, "Digital");
                        gauge.settings.controls(ui);
                        ui.selectable_value(
                            &mut gauge.style,
                            GaugeStyle::SteeringWheel,
                            "Steering Wheel",
                        );
                    });

                    let painter = ui.painter_at(rect);
                    gauge.sync_units(shared);
                    let reading = GaugeReading::new(&gauge.channel, shared);
                    let ctx = reading.configured_context(gauge.channel.color, gauge.settings);
                    draw_gauge(&painter, rect, gauge.style, &ctx);

                    if (idx + 1) % cols == 0 {
                        ui.end_row();
                    }
                }
            });
    }

    fn load_external_overlay(&mut self, shared: &mut SharedState) {
        if let Some(path) = crate::platform::pick_overlay_file()
            && let Some(session_idx) = self.load_external_overlay_path(path)
        {
            if let Some(session) = self.overlay_sessions.get_mut(session_idx)
                && let Some(analysis) = shared.analysis_for_ld(&session.ld_file)
            {
                session.laps = analysis.laps();
            }
            let default_lap_idx = self
                .overlay_sessions
                .get(session_idx)
                .and_then(|session| default_overlay_lap_index(&session.laps))
                .unwrap_or(0);
            self.lap_overlays.push(LapOverlay {
                alignment_valid: false,
                gps_align: false,
                visible: true,
                color: None,
                source: OverlaySource::External(session_idx),
                lap_idx: default_lap_idx,
                manual_offset: 0.0,
                stretch_to_reference: false,
            });
        }
    }

    fn overlay_laps_for_source<'a>(
        &'a self,
        shared: &'a SharedState,
        overlay: &LapOverlay,
    ) -> &'a [Lap] {
        match overlay.source {
            OverlaySource::MainSession => &shared.laps,
            OverlaySource::External(session_idx) => self
                .overlay_sessions
                .get(session_idx)
                .map(|session| session.laps.as_slice())
                .unwrap_or(&[]),
        }
    }

    fn overlay_source_label(&self, overlay: &LapOverlay) -> String {
        match overlay.source {
            OverlaySource::MainSession => "Current Session".into(),
            OverlaySource::External(session_idx) => self
                .overlay_sessions
                .get(session_idx)
                .map(|session| session.file_name.clone())
                .unwrap_or_else(|| "External".into()),
        }
    }

    fn show_overlay_graph(
        &mut self,
        ui: &mut egui::Ui,
        shared: &mut SharedState,
        needs_zoom_reset: bool,
        x_axis: &ActiveGraphXAxis,
    ) {
        let markers = self.visible_markers.clone();
        let cursor_group = if self.view.local_cursor {
            egui::Id::new(("local_cursor", self.id))
        } else {
            egui::Id::new("global_cursor_link")
        };
        let data_duration = shared.data_duration.unwrap_or(f64::MAX);
        let full_x_range = x_axis.full_range(data_duration);

        let mut plot = Plot::new(format!("overlay_{}", self.id))
            .x_axis_label(x_axis.label())
            .allow_drag(egui::Vec2b::new(true, false))
            .allow_zoom(egui::Vec2b::new(true, false))
            .allow_scroll(false)
            .show_axes(true)
            .show_grid(true)
            .y_axis_min_width(36.0)
            .link_cursor(cursor_group, egui::Vec2b::new(true, false));

        if needs_zoom_reset {
            plot = plot
                .include_x(full_x_range.0)
                .include_x(full_x_range.1)
                .auto_bounds(egui::Vec2b::new(true, true));
        }

        let laps = shared.laps.as_slice();
        let show_markers = shared.show_lap_markers;
        let overview_window = (self.view.mode == crate::comparison::ViewMode::Overview)
            .then_some(self.view.linked_window)
            .flatten();
        let cursor_time = shared.cursor_time;
        let plotted: Vec<&PlottedChannel> = self.plotted_channels.iter().collect();
        let channel_meta: Vec<ChannelDisplayMeta> = self
            .plotted_channels
            .iter()
            .map(|pc| resolve_plotted_channel_display_meta(pc, shared))
            .collect();

        let mut new_cursor_time = None;
        let zoom_from_timeline = shared.zoom_from_timeline;
        let zoom_range = shared.zoom_range;

        let y_range = Self::compute_y_range(&plotted);
        let freq_map = build_freq_map(&plotted, shared);
        let render_cache = &mut self.render_cache;

        let response = plot.show(ui, |plot_ui| {
            if needs_zoom_reset {
                plot_ui.set_plot_bounds_x(full_x_range.0..=full_x_range.1);
            } else if let Some((x_min, x_max)) = zoom_range {
                let (axis_min, axis_max) = x_axis.axis_range_for_time_range(x_min, x_max);
                plot_ui.set_plot_bounds_x(axis_min..=axis_max);
            }

            if let Some((y_min, y_max)) = y_range {
                plot_ui.set_plot_bounds_y(y_min..=y_max);
            }

            Self::draw_channels(
                plot_ui,
                &plotted,
                &freq_map,
                x_axis,
                self.full_resolution,
                render_cache,
            );

            if show_markers {
                Self::draw_lap_markers(plot_ui, laps, x_axis);
            }

            if let Some((a, b)) = overview_window {
                for (name, t) in [("Selected start", a), ("Selected end", b)] {
                    plot_ui.vline(
                        egui_plot::VLine::new(name, x_axis.axis_value_at_time(t))
                            .color(egui::Color32::LIGHT_BLUE),
                    );
                }
            }
            for (t, label, color) in &markers {
                let t = *t;
                plot_ui.vline(
                    egui_plot::VLine::new(label, x_axis.axis_value_at_time(t))
                        .color(*color)
                        .style(egui_plot::LineStyle::dashed_dense()),
                );
            }
            if let Some(t) = shared.measurement_cursor {
                plot_ui.vline(
                    egui_plot::VLine::new("B", x_axis.axis_value_at_time(t))
                        .color(egui::Color32::YELLOW),
                );
            }
            if let Some(t) = cursor_time {
                Self::draw_cursor_line(plot_ui, x_axis.axis_value_at_time(t));
            }

            if let Some(coord) = plot_ui.pointer_coordinate() {
                new_cursor_time = x_axis.time_from_axis_value(coord.x, data_duration);
            }
        });

        if response.response.hovered()
            && let Some(t) = new_cursor_time
        {
            shared.set_hover_cursor(t);
        }

        let bounds = response.transform.bounds();
        let visible_time_range = Self::time_range_from_plot_bounds(
            x_axis,
            bounds.min()[0],
            bounds.max()[0],
            data_duration,
        );

        Self::draw_legend(
            ui,
            response.response.rect,
            &plotted,
            &channel_meta,
            shared.cursor_time,
            Some(visible_time_range),
            &mut self.legend_stats_cache,
        );

        if needs_zoom_reset {
            shared.zoom_range = Some((0.0, data_duration));
        } else if !zoom_from_timeline {
            shared.zoom_range = Some(visible_time_range);
        }

        if shared.dragging_channel.is_some()
            && ui.input(|i| i.pointer.any_released())
            && response.response.contains_pointer()
            && let Some(ch_id) = shared.dragging_channel.take()
        {
            self.add_channel_to_group(ch_id, 0, shared);
            self.needs_zoom_reset = true;
        }

        self.handle_context_menu(&response.response, shared);
    }

    fn show_tiled_graphs(
        &mut self,
        ui: &mut egui::Ui,
        shared: &mut SharedState,
        needs_zoom_reset: bool,
        x_axis: &ActiveGraphXAxis,
    ) {
        let markers = self.visible_markers.clone();
        let cursor_group = if self.view.local_cursor {
            egui::Id::new(("local_cursor", self.id))
        } else {
            egui::Id::new("global_cursor_link")
        };
        let laps = shared.laps.as_slice();
        let show_markers = shared.show_lap_markers;
        let overview_window = (self.view.mode == crate::comparison::ViewMode::Overview)
            .then_some(self.view.linked_window)
            .flatten();
        let cursor_time = shared.cursor_time;
        let zoom_from_timeline = shared.zoom_from_timeline;
        let zoom_range = shared.zoom_range;
        let data_duration = shared.data_duration.unwrap_or(f64::MAX);
        let full_x_range = x_axis.full_range(data_duration);
        let tile_groups = self.tiled_channel_groups();
        let n = tile_groups.len().max(1);

        // Pre-compute metadata for each channel to avoid borrowing shared inside closures
        let channel_meta: Vec<ChannelDisplayMeta> = self
            .plotted_channels
            .iter()
            .map(|pc| resolve_plotted_channel_display_meta(pc, shared))
            .collect();

        let all_plotted: Vec<&PlottedChannel> = self.plotted_channels.iter().collect();
        let freq_map = build_freq_map(&all_plotted, shared);

        let available_height = ui.available_height();
        self.ensure_tile_heights(n, available_height);

        let mut any_hovered_cursor: Option<f64> = None;
        let mut hovered_x_bounds: Option<(f64, f64)> = None;
        let mut first_x_bounds: Option<(f64, f64)> = None;
        let mut responses = Vec::new();

        graph_stack_scroll_area(ui)
            .scroll_source(egui::scroll_area::ScrollSource::SCROLL_BAR)
            .show(ui, |ui| {
                for (tile_idx, group) in tile_groups.iter().enumerate() {
                    let plot_id = format!("tile_{}_{}", self.id, tile_idx);
                    let tile_height = self.tile_heights[tile_idx];

                    let mut plot = Plot::new(plot_id)
                        .height(tile_height)
                        .allow_drag(egui::Vec2b::new(true, false))
                        .allow_zoom(egui::Vec2b::new(true, false))
                        .allow_scroll(false)
                        .show_axes(true)
                        .show_grid(true)
                        .y_axis_min_width(36.0)
                        .link_cursor(cursor_group, egui::Vec2b::new(true, false));

                    if tile_idx == n - 1 {
                        plot = plot.x_axis_label(x_axis.label());
                    }

                    if needs_zoom_reset {
                        plot = plot
                            .include_x(full_x_range.0)
                            .include_x(full_x_range.1)
                            .auto_bounds(egui::Vec2b::new(true, true));
                    }

                    let grouped: Vec<&PlottedChannel> = group
                        .iter()
                        .map(|&channel_idx| &self.plotted_channels[channel_idx])
                        .collect();
                    let y_range = Self::compute_y_range(&grouped);
                    let mut tile_cursor = None;

                    let resp = plot.show(ui, |plot_ui| {
                        if needs_zoom_reset {
                            plot_ui.set_plot_bounds_x(full_x_range.0..=full_x_range.1);
                        } else if let Some((x_min, x_max)) = zoom_range {
                            let (axis_min, axis_max) =
                                x_axis.axis_range_for_time_range(x_min, x_max);
                            plot_ui.set_plot_bounds_x(axis_min..=axis_max);
                        }

                        if let Some((y_min, y_max)) = y_range {
                            plot_ui.set_plot_bounds_y(y_min..=y_max);
                        }

                        Self::draw_channels(
                            plot_ui,
                            &grouped,
                            &freq_map,
                            x_axis,
                            self.full_resolution,
                            &mut self.render_cache,
                        );

                        if show_markers {
                            Self::draw_lap_markers(plot_ui, laps, x_axis);
                        }

                        if let Some((a, b)) = overview_window {
                            for (name, t) in [("Selected start", a), ("Selected end", b)] {
                                plot_ui.vline(
                                    egui_plot::VLine::new(name, x_axis.axis_value_at_time(t))
                                        .color(egui::Color32::LIGHT_BLUE),
                                );
                            }
                        }
                        for (t, label, color) in &markers {
                            let t = *t;
                            plot_ui.vline(
                                egui_plot::VLine::new(label, x_axis.axis_value_at_time(t))
                                    .color(*color)
                                    .style(egui_plot::LineStyle::dashed_dense()),
                            );
                        }
                        if let Some(t) = shared.measurement_cursor {
                            plot_ui.vline(
                                egui_plot::VLine::new("B", x_axis.axis_value_at_time(t))
                                    .color(egui::Color32::YELLOW),
                            );
                        }
                        if let Some(t) = cursor_time {
                            Self::draw_cursor_line(plot_ui, x_axis.axis_value_at_time(t));
                        }

                        if let Some(coord) = plot_ui.pointer_coordinate() {
                            tile_cursor = x_axis.time_from_axis_value(coord.x, data_duration);
                        }
                    });

                    let bounds = resp.transform.bounds();
                    let x_pair = (bounds.min()[0], bounds.max()[0]);
                    if first_x_bounds.is_none() {
                        first_x_bounds = Some(x_pair);
                    }

                    if resp.response.hovered() {
                        hovered_x_bounds = Some(x_pair);
                        if let Some(t) = tile_cursor {
                            any_hovered_cursor = Some(t);
                        }
                    }

                    // Draw legend with pre-computed metadata
                    Self::draw_group_legend(
                        ui,
                        resp.response.rect,
                        &grouped,
                        &channel_meta,
                        group,
                        cursor_time,
                        Some(Self::time_range_from_plot_bounds(
                            x_axis,
                            x_pair.0,
                            x_pair.1,
                            data_duration,
                        )),
                        &mut self.legend_stats_cache,
                    );

                    responses.push((group.clone(), resp.response));

                    if tile_idx + 1 < n {
                        let delta = self.show_resize_handle(ui).y;
                        if delta.abs() > 0.0 {
                            Self::apply_adjacent_tile_resize(
                                &mut self.tile_heights,
                                tile_idx,
                                delta,
                            );
                        }
                    }
                }
            });

        for (group, resp) in &responses {
            self.handle_tile_group_context_menu(resp, group, &channel_meta, shared);
        }

        if shared.dragging_channel.is_some()
            && ui.input(|i| i.pointer.any_released())
            && ui.ui_contains_pointer()
        {
            let target_group = responses
                .iter()
                .find(|(_, resp)| resp.contains_pointer())
                .and_then(|(group, _)| group.first())
                .and_then(|&idx| self.plotted_channels.get(idx))
                .map(|channel| channel.tile_group);
            if let Some(ch_id) = shared.dragging_channel.take() {
                self.add_channel_to_group(
                    ch_id,
                    target_group.unwrap_or_else(|| self.next_tile_group()),
                    shared,
                );
                self.needs_zoom_reset = true;
            }
        }

        if let Some(t) = any_hovered_cursor {
            shared.set_hover_cursor(t);
        }

        if needs_zoom_reset {
            shared.zoom_range = Some((0.0, data_duration));
        } else if !zoom_from_timeline
            && let Some((x_min, x_max)) = hovered_x_bounds.or(first_x_bounds)
        {
            shared.zoom_range = Some(Self::time_range_from_plot_bounds(
                x_axis,
                x_min,
                x_max,
                data_duration,
            ));
        }
    }

    fn show_lap_overlay_graph(
        &mut self,
        ui: &mut egui::Ui,
        shared: &mut SharedState,
        needs_zoom_reset: bool,
        x_axis: &ActiveGraphXAxis,
    ) {
        let markers = self.visible_markers.clone();
        let Some(reference_lap_idx) = self.reference_lap else {
            return;
        };
        let Some(reference_lap) = shared.laps.get(reference_lap_idx).cloned() else {
            return;
        };
        let Some(viewport) = OverlayViewport::new(
            reference_lap,
            x_axis.clone(),
            shared.data_duration.unwrap_or_default(),
        ) else {
            return;
        };

        let cursor_group = egui::Id::new(format!("lap_overlay_cursor_{}", self.id));
        let mut plot = Plot::new(format!("lap_overlay_{}", self.id))
            .x_axis_label(viewport.axis_label())
            .allow_drag(egui::Vec2b::new(true, false))
            .allow_zoom(egui::Vec2b::new(true, false))
            .allow_scroll(false)
            .show_axes(true)
            .show_grid(true)
            .y_axis_min_width(36.0)
            .link_cursor(cursor_group, egui::Vec2b::new(true, false));

        if needs_zoom_reset {
            let (x_min, x_max) = viewport.full_range();
            plot = plot
                .include_x(x_min)
                .include_x(x_max)
                .auto_bounds(egui::Vec2b::new(true, true));
        }

        let prepared_overlays = self.prepare_overlay_series(
            shared,
            x_axis,
            &viewport,
            shared.data_duration.unwrap_or_default(),
        );
        let plotted: Vec<&PlottedChannel> = self.plotted_channels.iter().collect();
        let channel_meta: Vec<ChannelDisplayMeta> = self
            .plotted_channels
            .iter()
            .map(|pc| resolve_plotted_channel_display_meta(pc, shared))
            .collect();
        let freq_map = build_freq_map(&plotted, shared);
        let y_range = Self::compute_y_range(&plotted);
        let cursor_time = shared.cursor_time;
        let zoom_from_timeline = shared.zoom_from_timeline;
        let zoom_range = shared.zoom_range;

        let mut new_cursor_time = None;
        let response = plot.show(ui, |plot_ui| {
            let mut draw_specs = Vec::new();
            let (x_min, x_max) = if needs_zoom_reset {
                viewport.full_range()
            } else if let Some((z_min, z_max)) = zoom_range {
                viewport.axis_range_for_time_range(z_min, z_max)
            } else {
                viewport.full_range()
            };
            plot_ui.set_plot_bounds_x(x_min..=x_max);

            if let Some((y_min, y_max)) = y_range {
                plot_ui.set_plot_bounds_y(y_min..=y_max);
            }

            let lap_render_cache = &mut self.lap_render_cache;
            for pc in &plotted {
                let freq = freq_map.get(&pc.channel_id).copied().unwrap_or(0.0);

                let reference_key = LapRenderCacheKey::Reference(pc.channel_id);
                ensure_lap_series_cache(
                    plot_ui,
                    lap_render_cache,
                    reference_key,
                    LapSeriesRenderParams {
                        full_resolution: self.full_resolution,
                        data: &pc.data,
                        freq,
                        lap: &viewport.reference_lap,
                        axis: &viewport.reference_axis,
                        transform: PlotTransform {
                            origin_axis: viewport.reference_origin_axis,
                            x_scale: 1.0,
                            x_offset: 0.0,
                            y_scale: pc.display_scale,
                            y_offset: pc.display_offset,
                        },
                    },
                );
                draw_specs.push((reference_key, pc.color, 2.0));

                for prepared in prepared_overlays.get(&pc.channel_id).into_iter().flatten() {
                    let overlay_key = LapRenderCacheKey::Overlay {
                        channel_id: pc.channel_id,
                        overlay_idx: prepared.overlay_idx,
                    };
                    ensure_lap_series_cache(
                        plot_ui,
                        lap_render_cache,
                        overlay_key,
                        LapSeriesRenderParams {
                            full_resolution: self.full_resolution,
                            data: &prepared.data,
                            freq: prepared.freq,
                            lap: &prepared.lap,
                            axis: &prepared.axis,
                            transform: PlotTransform {
                                origin_axis: prepared.origin_axis,
                                x_scale: prepared.scale,
                                x_offset: prepared.offset,
                                y_scale: pc.display_scale,
                                y_offset: pc.display_offset,
                            },
                        },
                    );
                    draw_specs.push((overlay_key, prepared.color, prepared.width));
                }
            }

            let lap_render_cache = &self.lap_render_cache;
            for (cache_key, color, width) in draw_specs {
                draw_cached_lap_series(plot_ui, lap_render_cache, &cache_key, color, width);
            }

            for (t, label, color) in &markers {
                let t = *t;
                plot_ui.vline(
                    egui_plot::VLine::new(label, viewport.axis_value_for_time(t))
                        .color(*color)
                        .style(egui_plot::LineStyle::dashed_dense()),
                );
            }
            if let Some(t) = shared.measurement_cursor {
                plot_ui.vline(
                    egui_plot::VLine::new("B", viewport.axis_value_for_time(t))
                        .color(egui::Color32::YELLOW),
                );
            }
            if let Some(cursor_time) = cursor_time {
                Self::draw_cursor_line(plot_ui, viewport.axis_value_for_time(cursor_time));
            }

            if let Some(coord) = plot_ui.pointer_coordinate() {
                new_cursor_time = viewport.time_from_axis_value(coord.x);
            }
        });

        if response.response.hovered()
            && let Some(cursor_time) = new_cursor_time
        {
            shared.set_hover_cursor(cursor_time);
        }

        let bounds = response.transform.bounds();
        let visible_time_range =
            viewport.time_range_from_plot_bounds(bounds.min()[0], bounds.max()[0]);

        Self::draw_overlay_summary(
            ui,
            response.response.rect,
            &viewport.reference_lap,
            &self.lap_overlays,
            &self.overlay_sessions,
        );
        Self::draw_legend(
            ui,
            response.response.rect,
            &plotted,
            &channel_meta,
            shared.cursor_time,
            Some(visible_time_range),
            &mut self.legend_stats_cache,
        );

        if needs_zoom_reset {
            shared.zoom_range = Some((
                viewport.reference_lap.start_time,
                viewport.reference_lap.end_time,
            ));
        } else if !zoom_from_timeline {
            let bounds = response.transform.bounds();
            shared.zoom_range =
                Some(viewport.time_range_from_plot_bounds(bounds.min()[0], bounds.max()[0]));
        }

        if shared.dragging_channel.is_some()
            && ui.input(|i| i.pointer.any_released())
            && response.response.contains_pointer()
            && let Some(ch_id) = shared.dragging_channel.take()
        {
            self.add_channel_to_group(ch_id, 0, shared);
            self.needs_zoom_reset = true;
        }

        self.handle_context_menu(&response.response, shared);
    }

    fn show_lap_overlay_tiled_graphs(
        &mut self,
        ui: &mut egui::Ui,
        shared: &mut SharedState,
        needs_zoom_reset: bool,
        x_axis: &ActiveGraphXAxis,
    ) {
        let markers = self.visible_markers.clone();
        let Some(reference_lap_idx) = self.reference_lap else {
            return;
        };
        let Some(reference_lap) = shared.laps.get(reference_lap_idx).cloned() else {
            return;
        };
        let Some(viewport) = OverlayViewport::new(
            reference_lap,
            x_axis.clone(),
            shared.data_duration.unwrap_or_default(),
        ) else {
            return;
        };

        let cursor_group = egui::Id::new(format!("lap_overlay_tiled_cursor_{}", self.id));
        let channel_meta: Vec<ChannelDisplayMeta> = self
            .plotted_channels
            .iter()
            .map(|pc| resolve_plotted_channel_display_meta(pc, shared))
            .collect();
        let tile_groups = self.tiled_channel_groups();
        let all_plotted: Vec<&PlottedChannel> = self.plotted_channels.iter().collect();
        let freq_map = build_freq_map(&all_plotted, shared);
        let available_height = ui.available_height();
        self.ensure_tile_heights(tile_groups.len().max(1), available_height);
        let cursor_time = shared.cursor_time;
        let zoom_from_timeline = shared.zoom_from_timeline;
        let zoom_range = shared.zoom_range;
        let mut hovered_cursor = None;
        let mut hovered_bounds = None;
        let mut first_bounds = None;
        let prepared_overlays = self.prepare_overlay_series(
            shared,
            x_axis,
            &viewport,
            shared.data_duration.unwrap_or_default(),
        );

        graph_stack_scroll_area(ui).show(ui, |ui| {
            let mut responses = Vec::new();
            for (tile_idx, group) in tile_groups.iter().enumerate() {
                let tile_height = self.tile_heights[tile_idx];
                let grouped: Vec<&PlottedChannel> = group
                    .iter()
                    .map(|&channel_idx| &self.plotted_channels[channel_idx])
                    .collect();

                let mut plot = Plot::new(format!("lap_overlay_tile_{}_{}", self.id, tile_idx))
                    .height(tile_height)
                    .allow_drag(egui::Vec2b::new(true, false))
                    .allow_zoom(egui::Vec2b::new(true, false))
                    .allow_scroll(false)
                    .show_axes(true)
                    .show_grid(true)
                    .y_axis_min_width(36.0)
                    .link_cursor(cursor_group, egui::Vec2b::new(true, false));
                if tile_idx == tile_groups.len() - 1 {
                    plot = plot.x_axis_label(viewport.axis_label());
                }

                let y_range = Self::compute_y_range(&grouped);
                let mut tile_cursor = None;
                let resp = plot.show(ui, |plot_ui| {
                    let mut draw_specs = Vec::new();
                    let (x_min, x_max) = if needs_zoom_reset {
                        viewport.full_range()
                    } else if let Some((z_min, z_max)) = zoom_range {
                        viewport.axis_range_for_time_range(z_min, z_max)
                    } else {
                        viewport.full_range()
                    };
                    plot_ui.set_plot_bounds_x(x_min..=x_max);

                    if let Some((y_min, y_max)) = y_range {
                        plot_ui.set_plot_bounds_y(y_min..=y_max);
                    }

                    let lap_render_cache = &mut self.lap_render_cache;
                    for pc in &grouped {
                        let freq = freq_map.get(&pc.channel_id).copied().unwrap_or(0.0);

                        let reference_key = LapRenderCacheKey::Reference(pc.channel_id);
                        ensure_lap_series_cache(
                            plot_ui,
                            lap_render_cache,
                            reference_key,
                            LapSeriesRenderParams {
                                full_resolution: self.full_resolution,
                                data: &pc.data,
                                freq,
                                lap: &viewport.reference_lap,
                                axis: &viewport.reference_axis,
                                transform: PlotTransform {
                                    origin_axis: viewport.reference_origin_axis,
                                    x_scale: 1.0,
                                    x_offset: 0.0,
                                    y_scale: pc.display_scale,
                                    y_offset: pc.display_offset,
                                },
                            },
                        );
                        draw_specs.push((reference_key, pc.color, 2.0));

                        for prepared in prepared_overlays.get(&pc.channel_id).into_iter().flatten()
                        {
                            let overlay_key = LapRenderCacheKey::Overlay {
                                channel_id: pc.channel_id,
                                overlay_idx: prepared.overlay_idx,
                            };
                            ensure_lap_series_cache(
                                plot_ui,
                                lap_render_cache,
                                overlay_key,
                                LapSeriesRenderParams {
                                    full_resolution: self.full_resolution,
                                    data: &prepared.data,
                                    freq: prepared.freq,
                                    lap: &prepared.lap,
                                    axis: &prepared.axis,
                                    transform: PlotTransform {
                                        origin_axis: prepared.origin_axis,
                                        x_scale: prepared.scale,
                                        x_offset: prepared.offset,
                                        y_scale: pc.display_scale,
                                        y_offset: pc.display_offset,
                                    },
                                },
                            );
                            draw_specs.push((overlay_key, prepared.color, prepared.width));
                        }
                    }

                    let lap_render_cache = &self.lap_render_cache;
                    for (cache_key, color, width) in draw_specs {
                        draw_cached_lap_series(plot_ui, lap_render_cache, &cache_key, color, width);
                    }

                    for (t, label, color) in &markers {
                        let t = *t;
                        plot_ui.vline(
                            egui_plot::VLine::new(label, viewport.axis_value_for_time(t))
                                .color(*color)
                                .style(egui_plot::LineStyle::dashed_dense()),
                        );
                    }
                    if let Some(t) = shared.measurement_cursor {
                        plot_ui.vline(
                            egui_plot::VLine::new("B", viewport.axis_value_for_time(t))
                                .color(egui::Color32::YELLOW),
                        );
                    }
                    if let Some(cursor_time) = cursor_time {
                        Self::draw_cursor_line(plot_ui, viewport.axis_value_for_time(cursor_time));
                    }
                    if let Some(coord) = plot_ui.pointer_coordinate() {
                        tile_cursor = viewport.time_from_axis_value(coord.x);
                    }
                });

                let bounds = resp.transform.bounds();
                let pair = (bounds.min()[0], bounds.max()[0]);
                if first_bounds.is_none() {
                    first_bounds = Some(pair);
                }
                if resp.response.hovered() {
                    hovered_bounds = Some(pair);
                    hovered_cursor = tile_cursor;
                }
                Self::draw_group_legend(
                    ui,
                    resp.response.rect,
                    &grouped,
                    &channel_meta,
                    group,
                    cursor_time,
                    Some(viewport.time_range_from_plot_bounds(pair.0, pair.1)),
                    &mut self.legend_stats_cache,
                );
                responses.push((group.clone(), resp.response));

                if tile_idx + 1 < tile_groups.len() {
                    let delta = self.show_resize_handle(ui).y;
                    if delta.abs() > 0.0 {
                        Self::apply_adjacent_tile_resize(&mut self.tile_heights, tile_idx, delta);
                    }
                }
            }

            for (group, response) in &responses {
                self.handle_tile_group_context_menu(response, group, &channel_meta, shared);
            }

            if shared.dragging_channel.is_some()
                && ui.input(|i| i.pointer.any_released())
                && ui.ui_contains_pointer()
            {
                let target_group = responses
                    .iter()
                    .find(|(_, resp)| resp.contains_pointer())
                    .and_then(|(group, _)| group.first())
                    .and_then(|&idx| self.plotted_channels.get(idx))
                    .map(|channel| channel.tile_group);
                if let Some(ch_id) = shared.dragging_channel.take() {
                    self.add_channel_to_group(
                        ch_id,
                        target_group.unwrap_or_else(|| self.next_tile_group()),
                        shared,
                    );
                    self.needs_zoom_reset = true;
                }
            }
        });

        if let Some(cursor_time) = hovered_cursor {
            shared.set_hover_cursor(cursor_time);
        }
        if needs_zoom_reset {
            shared.zoom_range = Some((
                viewport.reference_lap.start_time,
                viewport.reference_lap.end_time,
            ));
        } else if !zoom_from_timeline && let Some((x_min, x_max)) = hovered_bounds.or(first_bounds)
        {
            shared.zoom_range = Some(viewport.time_range_from_plot_bounds(x_min, x_max));
        }
    }

    /// Clamp an X range to [0, duration], preserving width.
    fn clamp_x_range(x_min: f64, x_max: f64, duration: f64) -> (f64, f64) {
        let width = x_max - x_min;
        if width >= duration {
            return (0.0, duration);
        }
        let mut min = x_min;
        let mut max = x_max;
        if min < 0.0 {
            min = 0.0;
            max = width;
        }
        if max > duration {
            max = duration;
            min = duration - width;
        }
        (min, max)
    }

    /// Compute final Y plot bounds from cached min/max values (O(n_channels), not O(n_samples)).
    ///
    /// Automatic extrema receive 5% headroom. Manual extrema remain exact.
    fn compute_y_range(channels: &[&PlottedChannel]) -> Option<(f64, f64)> {
        let mut global_min = f64::MAX;
        let mut global_max = f64::MIN;
        let mut min_is_manual = false;
        let mut max_is_manual = false;
        let mut has_data = false;

        for pc in channels {
            if !pc.data.is_empty() {
                let is_manual = pc.scale_mode == ScaleMode::Manual;
                let (mut display_min, mut display_max) = match pc.scale_mode {
                    ScaleMode::Manual => (pc.manual_min, pc.manual_max),
                    ScaleMode::Auto => (
                        pc.cached_min * pc.display_scale + pc.display_offset,
                        pc.cached_max * pc.display_scale + pc.display_offset,
                    ),
                };
                if display_min > display_max {
                    std::mem::swap(&mut display_min, &mut display_max);
                }
                if display_min < global_min {
                    global_min = display_min;
                    min_is_manual = is_manual;
                } else if display_min == global_min && is_manual {
                    min_is_manual = true;
                }
                if display_max > global_max {
                    global_max = display_max;
                    max_is_manual = is_manual;
                } else if display_max == global_max && is_manual {
                    max_is_manual = true;
                }
                has_data = true;
            }
        }

        if has_data {
            if (global_max - global_min).abs() < 1e-10 {
                return Some((global_min - 1.0, global_max + 1.0));
            }
            let padding = (global_max - global_min) * 0.05;
            Some((
                if min_is_manual {
                    global_min
                } else {
                    global_min - padding
                },
                if max_is_manual {
                    global_max
                } else {
                    global_max + padding
                },
            ))
        } else {
            None
        }
    }

    fn draw_channels<'a>(
        plot_ui: &mut egui_plot::PlotUi<'a>,
        channels: &[&PlottedChannel],
        freq_map: &HashMap<ChannelId, f64>,
        x_axis: &ActiveGraphXAxis,
        full_resolution: bool,
        render_cache: &'a mut HashMap<ChannelId, GraphRenderCacheEntry>,
    ) {
        let bounds = plot_ui.plot_bounds();
        let x_min = bounds.min()[0];
        let x_max = bounds.max()[0];

        let axis_fingerprint = match x_axis {
            ActiveGraphXAxis::Time => GraphAxisFingerprint::Time,
            ActiveGraphXAxis::Distance { data, freq, .. } => GraphAxisFingerprint::Distance {
                data_ptr: data.as_ptr() as usize,
                data_len: data.len(),
                freq: *freq,
            },
        };

        for pc in channels {
            let freq = freq_map.get(&pc.channel_id).copied().unwrap_or(0.0);
            if freq == 0.0 {
                continue;
            }

            if pc.data.is_empty() {
                continue;
            }

            let fingerprint = GraphRenderFingerprint {
                pixel_columns: reduction_columns(plot_ui, full_resolution),
                freq,
                data_ptr: pc.data.as_ptr() as usize,
                data_len: pc.data.len(),
                x_bounds: (x_min.to_bits(), x_max.to_bits()),
                axis: axis_fingerprint.clone(),
                transform: display_transform_fingerprint(pc),
            };

            let cache_entry =
                render_cache
                    .entry(pc.channel_id)
                    .or_insert_with(|| GraphRenderCacheEntry {
                        fingerprint: fingerprint.clone(),
                        plot_points: Vec::new(),
                    });

            if cache_entry.fingerprint != fingerprint {
                cache_entry.fingerprint = fingerprint.clone();
                cache_entry.plot_points.clear();
            }

            if cache_entry.plot_points.is_empty() {
                let samples = SampleRange {
                    start: 0,
                    end: pc.data.len(),
                };
                // Start with original samples; dense overview reduction retains actual extrema and gaps.
                cache_entry.plot_points = display_trace_points(
                    visible_plot_points(
                        &pc.data,
                        freq,
                        samples,
                        x_axis,
                        PlotXRange {
                            min: x_min,
                            max: x_max,
                        },
                        PlotTransform::y_only(pc.display_scale, pc.display_offset),
                    ),
                    x_min,
                    x_max,
                    fingerprint.pixel_columns,
                );
            }
        }

        let render_cache = &*render_cache;
        for pc in channels {
            if let Some(cache_entry) = render_cache.get(&pc.channel_id) {
                draw_gapped_line(plot_ui, &cache_entry.plot_points, pc.color, 1.5);
            }
        }
    }

    fn draw_legend(
        ui: &egui::Ui,
        plot_rect: egui::Rect,
        channels: &[&PlottedChannel],
        channel_meta: &[ChannelDisplayMeta],
        cursor_time: Option<f64>,
        visible_time_range: Option<(f64, f64)>,
        stats_cache: &mut HashMap<ChannelId, LegendStatsCacheEntry>,
    ) {
        let line_height = 15.0;
        let pad = 4.0;
        for (i, pc) in channels.iter().enumerate() {
            if let Some(meta) = channel_meta.get(i) {
                let y = plot_rect.top() + pad + i as f32 * line_height;
                Self::draw_legend_entry(
                    ui,
                    plot_rect,
                    pc,
                    meta,
                    cursor_time,
                    visible_time_range,
                    y,
                    stats_cache,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_group_legend(
        ui: &egui::Ui,
        plot_rect: egui::Rect,
        channels: &[&PlottedChannel],
        all_meta: &[ChannelDisplayMeta],
        group: &[usize],
        cursor_time: Option<f64>,
        visible_time_range: Option<(f64, f64)>,
        stats_cache: &mut HashMap<ChannelId, LegendStatsCacheEntry>,
    ) {
        let line_height = 15.0;
        let pad = 4.0;
        for (row, &channel_idx) in group.iter().enumerate() {
            if let (Some(pc), Some(meta)) = (channels.get(row), all_meta.get(channel_idx)) {
                let y = plot_rect.top() + pad + row as f32 * line_height;
                Self::draw_legend_entry(
                    ui,
                    plot_rect,
                    pc,
                    meta,
                    cursor_time,
                    visible_time_range,
                    y,
                    stats_cache,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_legend_entry(
        ui: &egui::Ui,
        plot_rect: egui::Rect,
        pc: &PlottedChannel,
        meta: &ChannelDisplayMeta,
        cursor_time: Option<f64>,
        visible_time_range: Option<(f64, f64)>,
        y: f32,
        stats_cache: &mut HashMap<ChannelId, LegendStatsCacheEntry>,
    ) {
        let (ref name, ref unit, freq, dec_places, ref enum_labels) = *meta;
        let painter = ui.painter();
        let font = egui::FontId::proportional(12.0);
        let pad = 4.0;

        let min_color = egui::Color32::from_rgb(80, 140, 255);
        let max_color = egui::Color32::from_rgb(255, 80, 80);
        let avg_color = egui::Color32::from_rgb(255, 180, 50);

        let swatch = egui::Rect::from_min_size(
            egui::pos2(plot_rect.left() + pad, y + 2.0),
            egui::vec2(8.0, 8.0),
        );
        painter.rect_filled(swatch, 1.0, pc.color);

        let name_x = swatch.right() + 4.0;
        let label = if unit.is_empty() {
            name.clone()
        } else {
            format!("{} [{}]", name, unit)
        };
        let label_galley = painter.layout_no_wrap(label, font.clone(), pc.color);
        let label_width = label_galley.size().x;
        let mut left_cluster_right = name_x + label_width;

        let dec = dec_places.max(0) as usize;
        let fmt = |v: f64| -> String {
            format_enum_value(name, enum_labels, v)
                .unwrap_or_else(|| format!("{:.prec$}", v, prec = dec))
        };

        let cursor_galley = cursor_time.map(|t| {
            let raw_val = crate::panels::cursor_readout::value_at_time(
                &pc.data,
                freq,
                t,
                uses_discrete_values(name, enum_labels),
            );
            let val = transformed_value_for_display(pc, name, enum_labels, raw_val);
            let galley = painter.layout_no_wrap(fmt(val), font.clone(), pc.color);
            left_cluster_right += 16.0 + galley.size().x;
            galley
        });

        let visible_stats = Self::display_stats_for_time_range(
            pc,
            name,
            enum_labels,
            freq,
            visible_time_range,
            stats_cache,
        );
        let right_galleys = visible_stats.as_ref().map(|stats| {
            let avg_galley = painter.layout_no_wrap(fmt(stats.avg), font.clone(), avg_color);
            let max_galley = painter.layout_no_wrap(fmt(stats.max), font.clone(), max_color);
            let min_galley = painter.layout_no_wrap(fmt(stats.min), font.clone(), min_color);
            let icon_size = 7.0;
            let spacing = 6.0;
            let total_width = avg_galley.size().x
                + max_galley.size().x
                + min_galley.size().x
                + 3.0 * icon_size
                + 9.0 * spacing;
            let rect = egui::Rect::from_min_max(
                egui::pos2(plot_rect.right() - pad - total_width - pad, y - 2.0),
                egui::pos2(plot_rect.right() - 2.0, y + 15.0),
            );
            (avg_galley, max_galley, min_galley, rect)
        });

        let left_cluster_rect = egui::Rect::from_min_max(
            egui::pos2(plot_rect.left() + 2.0, y - 2.0),
            egui::pos2(left_cluster_right + pad, y + 15.0),
        );
        painter.rect_filled(
            left_cluster_rect,
            4.0,
            egui::Color32::from_rgba_premultiplied(10, 10, 14, 150),
        );
        if let Some((_, _, _, rect)) = &right_galleys {
            painter.rect_filled(
                *rect,
                4.0,
                egui::Color32::from_rgba_premultiplied(10, 10, 14, 150),
            );
        }

        painter.galley(egui::pos2(name_x, y), label_galley, pc.color);

        if let Some(cursor_galley) = cursor_galley {
            painter.galley(
                egui::pos2(name_x + label_width + 16.0, y),
                cursor_galley,
                pc.color,
            );
        }

        // Right side: colored min/max/avg stats (i2 style)
        if let Some((avg_galley, max_galley, min_galley, _)) = right_galleys {
            let icon_size = 7.0;
            let spacing = 6.0;
            let mut x = plot_rect.right() - pad;
            let icon_y = y + 3.0;

            let draw_stat =
                |x: &mut f32, galley: std::sync::Arc<egui::Galley>, color: egui::Color32| {
                    let width = galley.size().x;
                    let left = *x - width;
                    painter.galley(egui::pos2(left, y), galley, color);
                    *x = left - spacing;
                    let icon = egui::Rect::from_min_size(
                        egui::pos2(*x - icon_size, icon_y),
                        egui::vec2(icon_size, icon_size),
                    );
                    painter.rect_filled(icon, 1.0, color);
                    *x = icon.left() - spacing * 2.0;
                };

            draw_stat(&mut x, avg_galley, avg_color);

            // Max uses a triangle icon instead of a square
            let max_width = max_galley.size().x;
            let max_left = x - max_width;
            painter.galley(egui::pos2(max_left, y), max_galley, max_color);
            x = max_left - spacing;
            let tri_cx = x - icon_size / 2.0;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(tri_cx, icon_y),
                    egui::pos2(tri_cx - icon_size / 2.0, icon_y + icon_size),
                    egui::pos2(tri_cx + icon_size / 2.0, icon_y + icon_size),
                ],
                max_color,
                egui::Stroke::NONE,
            ));
            x = tri_cx - icon_size / 2.0 - spacing * 2.0;

            draw_stat(&mut x, min_galley, min_color);
        }
    }

    fn display_stats_for_time_range(
        pc: &PlottedChannel,
        name: &str,
        enum_labels: &HashMap<i64, String>,
        freq: f64,
        visible_time_range: Option<(f64, f64)>,
        stats_cache: &mut HashMap<ChannelId, LegendStatsCacheEntry>,
    ) -> Option<DisplayStats> {
        let (sample_start, sample_end) = visible_time_range
            .and_then(|range| Self::sample_bounds_for_time_range(pc.data.len(), freq, range))
            .unwrap_or((0, pc.data.len()));
        let fingerprint = LegendStatsFingerprint {
            data_ptr: pc.data.as_ptr() as usize,
            data_len: pc.data.len(),
            freq_bits: freq.to_bits(),
            sample_start,
            sample_end,
        };
        let stats = if let Some(entry) = stats_cache.get(&pc.channel_id)
            && entry.fingerprint == fingerprint
        {
            entry.stats
        } else {
            let computed = compute_channel_stats(&pc.data[sample_start..sample_end]);
            stats_cache.insert(
                pc.channel_id,
                LegendStatsCacheEntry {
                    fingerprint,
                    stats: computed,
                },
            );
            computed
        };
        if !stats.min.is_finite() && !stats.max.is_finite() && !stats.avg.is_finite() {
            return None;
        }

        let avg = transformed_value_for_display(pc, name, enum_labels, stats.avg);
        let mut min = transformed_value_for_display(pc, name, enum_labels, stats.min);
        let mut max = transformed_value_for_display(pc, name, enum_labels, stats.max);
        if !uses_discrete_values(name, enum_labels) && pc.display_scale < 0.0 {
            std::mem::swap(&mut min, &mut max);
        }
        Some(DisplayStats { min, max, avg })
    }

    fn sample_bounds_for_time_range(
        len: usize,
        freq: f64,
        visible_time_range: (f64, f64),
    ) -> Option<(usize, usize)> {
        if len == 0 || freq == 0.0 {
            return None;
        }
        let (time_min, time_max) = if visible_time_range.0 <= visible_time_range.1 {
            visible_time_range
        } else {
            (visible_time_range.1, visible_time_range.0)
        };
        let start = ((time_min.max(0.0) * freq).floor() as usize).min(len);
        let end = ((time_max.max(0.0) * freq).ceil() as usize + 1).min(len);
        (start < end).then_some((start, end))
    }

    fn ensure_tile_heights(&mut self, tile_count: usize, available_height: f32) {
        if tile_count == 0 {
            self.tile_heights.clear();
            return;
        }
        // Adding or removing a tile changes how much height there is to go
        // around, so refit the whole stack. Without this the existing tiles keep
        // their old heights, the new one is simply appended, and the stack
        // overflows into the scroll area instead of the graphs shrinking to make
        // room.
        if self.tile_heights.len() != tile_count {
            let equal_share = (available_height / tile_count as f32).max(MIN_TILE_HEIGHT);
            self.tile_heights.resize(tile_count, equal_share);
            Self::fit_tile_heights(&mut self.tile_heights, available_height);
        }
    }

    /// Scale `heights` to sum to `available`, keeping their relative proportions
    /// so heights the user dragged survive a tile being added or removed.
    ///
    /// Tiles that would scale below [`MIN_TILE_HEIGHT`] are pinned to it and the
    /// rest rescaled into the height that frees up — plain proportional scaling
    /// plus a clamp overflows the panel whenever one tile already sits near the
    /// floor, since clamping it back up adds height the others never gave away.
    fn fit_tile_heights(heights: &mut [f32], available: f32) {
        let n = heights.len();
        if n == 0 {
            return;
        }
        let total: f32 = heights.iter().sum();
        // Degenerate weights, or too many tiles to give each one its floor — the
        // stack scrolls instead, so equal shares at the floor is the best fit.
        if total <= 0.0 || available < n as f32 * MIN_TILE_HEIGHT {
            heights.fill((available / n as f32).max(MIN_TILE_HEIGHT));
            return;
        }

        let weights = heights.to_vec();
        let mut pinned = vec![false; n];
        loop {
            let free_height =
                available - pinned.iter().filter(|p| **p).count() as f32 * MIN_TILE_HEIGHT;
            let free_weight: f32 = weights
                .iter()
                .zip(&pinned)
                .filter(|(_, p)| !**p)
                .map(|(w, _)| *w)
                .sum();
            if free_weight <= 0.0 {
                heights.fill(MIN_TILE_HEIGHT);
                return;
            }
            let factor = free_height / free_weight;

            // Pinning a tile frees height for the others, so re-solve. Each pass
            // pins at least one tile, which bounds this at `n` passes.
            let mut newly_pinned = false;
            for (i, weight) in weights.iter().enumerate() {
                if !pinned[i] && weight * factor < MIN_TILE_HEIGHT {
                    pinned[i] = true;
                    newly_pinned = true;
                }
            }
            if !newly_pinned {
                for (i, height) in heights.iter_mut().enumerate() {
                    *height = if pinned[i] {
                        MIN_TILE_HEIGHT
                    } else {
                        weights[i] * factor
                    };
                }
                return;
            }
        }
    }

    fn apply_adjacent_tile_resize(tile_heights: &mut [f32], upper_idx: usize, delta: f32) {
        if upper_idx + 1 >= tile_heights.len() {
            return;
        }
        let max_down = tile_heights[upper_idx + 1] - MIN_TILE_HEIGHT;
        let max_up = tile_heights[upper_idx] - MIN_TILE_HEIGHT;
        let applied = delta.clamp(-max_up, max_down);
        tile_heights[upper_idx] += applied;
        tile_heights[upper_idx + 1] -= applied;
    }

    fn show_resize_handle(&self, ui: &mut egui::Ui) -> egui::Vec2 {
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), 8.0),
            egui::Sense::click_and_drag(),
        );
        ui.painter().hline(
            rect.x_range(),
            rect.center().y,
            egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color),
        );
        if response.hovered() || response.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeVertical);
        }
        response.drag_motion()
    }

    fn draw_cursor_line(plot_ui: &mut egui_plot::PlotUi, axis_value: f64) {
        let cursor_line = VLine::new("cursor", axis_value)
            .color(egui::Color32::from_rgb(255, 255, 0))
            .width(1.0_f32);
        plot_ui.vline(cursor_line);
    }

    fn draw_lap_markers(plot_ui: &mut egui_plot::PlotUi, laps: &[Lap], x_axis: &ActiveGraphXAxis) {
        let marker_color = egui::Color32::from_rgba_premultiplied(200, 200, 200, 80);
        for lap in laps {
            let vline = VLine::new(&lap.name, x_axis.axis_value_at_time(lap.start_time))
                .color(marker_color)
                .width(1.0_f32)
                .style(egui_plot::LineStyle::dashed_dense());
            plot_ui.vline(vline);
        }
    }

    /// Display options shared by the whole-graph and tile-group context menus.
    fn show_context_menu_header(&mut self, ui: &mut egui::Ui) {
        ui.checkbox(&mut self.full_resolution, "Draw every sample")
            .on_hover_text("Disable display reduction for dense overviews. Values and statistics always use full data.");
        ui.separator();
        if ui.button("Manage Channels...").clicked() {
            self.show_manage_channels_window = true;
            ui.close();
        }
        ui.separator();
    }

    fn handle_context_menu(&mut self, response: &egui::Response, shared: &mut SharedState) {
        response.context_menu(|ui| {
            self.show_context_menu_header(ui);
            ui.label("Channels:");
            ui.separator();

            let mut action: Option<ContextAction> = None;

            for pc in &self.plotted_channels {
                let (name, raw_unit, _, _) = resolve_channel_meta(pc.channel_id, shared);
                ui.menu_button(&name, |ui| {
                    Self::show_channel_menu(ui, pc, &raw_unit, shared, &mut action);
                });
            }

            if let Some(act) = action {
                self.apply_context_action(act, shared);
            }
        });
    }

    fn handle_tile_group_context_menu(
        &mut self,
        response: &egui::Response,
        group: &[usize],
        all_meta: &[ChannelDisplayMeta],
        shared: &mut SharedState,
    ) {
        let names: Vec<String> = group
            .iter()
            .filter_map(|&idx| all_meta.get(idx).map(|(name, _, _, _, _)| name.clone()))
            .collect();

        response.context_menu(|ui| {
            self.show_context_menu_header(ui);
            ui.label("Channels");
            ui.separator();

            let mut action: Option<ContextAction> = None;
            for &idx in group {
                let Some(pc) = self.plotted_channels.get(idx) else {
                    continue;
                };
                let name = names
                    .get(group.iter().position(|&g| g == idx).unwrap_or(0))
                    .cloned()
                    .unwrap_or_default();
                let raw_unit = resolve_channel_meta(pc.channel_id, shared).1;
                ui.menu_button(name, |ui| {
                    Self::show_channel_menu(ui, pc, &raw_unit, shared, &mut action);
                });
            }

            if let Some(action) = action {
                self.apply_context_action(action, shared);
            }
        });
    }

    fn show_channel_menu(
        ui: &mut egui::Ui,
        pc: &PlottedChannel,
        raw_unit: &str,
        shared: &SharedState,
        action: &mut Option<ContextAction>,
    ) {
        if ui.button("Remove").clicked() {
            *action = Some(ContextAction::Remove(pc.channel_id));
            ui.close();
        }
        if ui.button("Show as Gauge").clicked() {
            *action = Some(ContextAction::AddGauge(pc.channel_id));
            ui.close();
        }
        ui.separator();
        ui.label("Color:");
        for (i, &c) in CHANNEL_COLORS.iter().enumerate() {
            let label = format!("Color {}", i + 1);
            let resp = ui.selectable_label(pc.color == c, &label);
            let rect = resp.rect;
            let swatch = egui::Rect::from_min_size(
                egui::pos2(rect.right() - 14.0, rect.center().y - 5.0),
                egui::vec2(10.0, 10.0),
            );
            ui.painter().rect_filled(swatch, 2.0, c);
            if resp.clicked() {
                *action = Some(ContextAction::ChangeColor(pc.channel_id, c));
                ui.close();
            }
        }
        ui.separator();
        if ui.button("Move to Left Y-axis").clicked() {
            *action = Some(ContextAction::SetYAxis(pc.channel_id, YAxis::Left));
            ui.close();
        }
        if ui.button("Move to Right Y-axis").clicked() {
            *action = Some(ContextAction::SetYAxis(pc.channel_id, YAxis::Right));
            ui.close();
        }

        let presets = display_presets_for_unit(raw_unit);
        if !presets.is_empty() || pc.display_unit.is_some() {
            ui.separator();
            ui.label("Display units:");
            let raw_selected =
                pc.display_scale == 1.0 && pc.display_offset == 0.0 && pc.display_unit.is_none();
            if ui
                .selectable_label(raw_selected, format!("Raw ({})", raw_unit))
                .clicked()
            {
                *action = Some(ContextAction::SetDisplayTransform(
                    pc.channel_id,
                    1.0,
                    0.0,
                    None,
                ));
                ui.close();
            }
            for preset in presets {
                let is_selected = (pc.display_scale - preset.scale).abs() < 1e-9
                    && (pc.display_offset - preset.offset).abs() < 1e-9
                    && pc.display_unit.as_deref() == Some(preset.unit);
                if ui.selectable_label(is_selected, preset.label).clicked() {
                    *action = Some(ContextAction::SetDisplayTransform(
                        pc.channel_id,
                        preset.scale,
                        preset.offset,
                        Some(preset.unit.to_string()),
                    ));
                    ui.close();
                }
            }
        }

        let pref_key = channel_preference_key(&resolve_channel_meta(pc.channel_id, shared).0);
        let has_global_pref = shared.channel_preferences.contains_key(&pref_key);
        ui.separator();
        if ui.button("Save current style as global default").clicked() {
            *action = Some(ContextAction::SaveGlobalPreference(
                pc.channel_id,
                ChannelPreference {
                    color: Some([pc.color.r(), pc.color.g(), pc.color.b()]),
                    display_scale: pc.display_scale,
                    display_offset: pc.display_offset,
                    display_unit: pc.display_unit.clone(),
                    scale_manual: match pc.scale_mode {
                        ScaleMode::Manual => Some((pc.manual_min, pc.manual_max)),
                        ScaleMode::Auto => None,
                    },
                },
            ));
            ui.close();
        }
        if ui
            .add_enabled(has_global_pref, egui::Button::new("Apply global default"))
            .clicked()
        {
            *action = Some(ContextAction::ApplyGlobalPreference(pc.channel_id));
            ui.close();
        }
        if ui
            .add_enabled(has_global_pref, egui::Button::new("Clear global default"))
            .clicked()
        {
            *action = Some(ContextAction::ClearGlobalPreference(pc.channel_id));
            ui.close();
        }
    }

    fn tiled_channel_groups(&self) -> Vec<Vec<usize>> {
        let mut ordered_groups = Vec::new();
        let mut group_lookup: HashMap<usize, usize> = HashMap::new();

        for (channel_idx, plotted) in self.plotted_channels.iter().enumerate() {
            let bucket = if let Some(existing) = group_lookup.get(&plotted.tile_group) {
                *existing
            } else {
                let next = ordered_groups.len();
                ordered_groups.push(Vec::new());
                group_lookup.insert(plotted.tile_group, next);
                next
            };
            ordered_groups[bucket].push(channel_idx);
        }

        ordered_groups
    }

    fn tiled_channel_groups_with_keys(&self) -> Vec<(usize, Vec<usize>)> {
        let mut ordered_groups = Vec::new();
        let mut group_lookup: HashMap<usize, usize> = HashMap::new();

        for (channel_idx, plotted) in self.plotted_channels.iter().enumerate() {
            let bucket = if let Some(existing) = group_lookup.get(&plotted.tile_group) {
                *existing
            } else {
                let next = ordered_groups.len();
                ordered_groups.push((plotted.tile_group, Vec::new()));
                group_lookup.insert(plotted.tile_group, next);
                next
            };
            ordered_groups[bucket].1.push(channel_idx);
        }

        ordered_groups
    }

    fn normalize_tile_groups(&mut self) {
        let mut next_group = 0usize;
        let mut remap = HashMap::new();
        for channel in &mut self.plotted_channels {
            let mapped = *remap.entry(channel.tile_group).or_insert_with(|| {
                let current = next_group;
                next_group += 1;
                current
            });
            channel.tile_group = mapped;
        }
    }

    fn move_channel_before(&mut self, dragged: ChannelId, target: ChannelId) {
        let Some(from_idx) = self
            .plotted_channels
            .iter()
            .position(|pc| pc.channel_id == dragged)
        else {
            return;
        };
        let target_group = self
            .plotted_channels
            .iter()
            .find(|pc| pc.channel_id == target)
            .map(|pc| pc.tile_group);
        let Some(target_group) = target_group else {
            return;
        };

        let mut channel = self.plotted_channels.remove(from_idx);
        channel.tile_group = target_group;

        let Some(target_idx) = self
            .plotted_channels
            .iter()
            .position(|pc| pc.channel_id == target)
        else {
            self.plotted_channels.push(channel);
            self.normalize_tile_groups();
            return;
        };
        self.plotted_channels.insert(target_idx, channel);
        self.normalize_tile_groups();
    }

    fn move_channel_to_group_end(&mut self, dragged: ChannelId, group: usize) {
        let Some(from_idx) = self
            .plotted_channels
            .iter()
            .position(|pc| pc.channel_id == dragged)
        else {
            return;
        };
        let mut channel = self.plotted_channels.remove(from_idx);
        channel.tile_group = group;

        let insert_idx = self
            .plotted_channels
            .iter()
            .rposition(|pc| pc.tile_group == group)
            .map(|idx| idx + 1)
            .unwrap_or(self.plotted_channels.len());
        self.plotted_channels.insert(insert_idx, channel);
        self.normalize_tile_groups();
    }

    fn move_channel_to_new_graph(&mut self, channel_id: ChannelId) {
        let Some(from_idx) = self
            .plotted_channels
            .iter()
            .position(|pc| pc.channel_id == channel_id)
        else {
            return;
        };
        let mut channel = self.plotted_channels.remove(from_idx);
        channel.tile_group = self.next_tile_group();
        self.plotted_channels.push(channel);
        self.normalize_tile_groups();
    }

    fn sync_manage_channels_state(&mut self) {
        match self.manage_channels_selection {
            Some(ManageChannelsSelection::Channel(channel_id))
                if !self.is_channel_plotted(channel_id) =>
            {
                self.manage_channels_selection = None;
            }
            Some(ManageChannelsSelection::Group(group))
                if !self
                    .plotted_channels
                    .iter()
                    .any(|pc| pc.tile_group == group) =>
            {
                self.manage_channels_selection = None;
            }
            _ => {}
        }
    }

    fn apply_context_action(&mut self, action: ContextAction, shared: &mut SharedState) {
        match action {
            ContextAction::Remove(id) => self.remove_channel(id),
            ContextAction::ChangeColor(id, color) => {
                if let Some(pc) = self
                    .plotted_channels
                    .iter_mut()
                    .find(|pc| pc.channel_id == id)
                {
                    pc.color = color;
                }
            }
            ContextAction::SetYAxis(id, axis) => {
                if let Some(pc) = self
                    .plotted_channels
                    .iter_mut()
                    .find(|pc| pc.channel_id == id)
                {
                    pc.y_axis = axis;
                }
            }
            ContextAction::SetDisplayTransform(id, scale, offset, unit) => {
                if let Some(pc) = self
                    .plotted_channels
                    .iter_mut()
                    .find(|pc| pc.channel_id == id)
                {
                    set_plotted_channel_display_transform(pc, scale, offset, unit);
                }
            }
            ContextAction::SaveGlobalPreference(id, preference) => {
                let channel_name = resolve_channel_meta(id, shared).0;
                shared
                    .channel_preferences
                    .insert(channel_preference_key(&channel_name), preference.clone());
                shared.channel_preferences_dirty = true;

                if let Some(pc) = self
                    .plotted_channels
                    .iter_mut()
                    .find(|pc| pc.channel_id == id)
                {
                    apply_channel_preference(pc, &preference);
                }
            }
            ContextAction::ApplyGlobalPreference(id) => {
                let channel_name = resolve_channel_meta(id, shared).0;
                if let Some(preference) = shared
                    .channel_preferences
                    .get(&channel_preference_key(&channel_name))
                    .cloned()
                    && let Some(pc) = self
                        .plotted_channels
                        .iter_mut()
                        .find(|pc| pc.channel_id == id)
                {
                    apply_channel_preference(pc, &preference);
                }
            }
            ContextAction::ClearGlobalPreference(id) => {
                let channel_name = resolve_channel_meta(id, shared).0;
                shared
                    .channel_preferences
                    .remove(&channel_preference_key(&channel_name));
                shared.channel_preferences_dirty = true;
            }
            ContextAction::AddGauge(id) => {
                if self
                    .embedded_gauges
                    .iter()
                    .all(|g| g.channel.channel_id != id)
                    && let Some(pc) = self.plotted_channels.iter().find(|pc| pc.channel_id == id)
                {
                    let style = default_style_for_name("");
                    self.embedded_gauges.push(GaugeChannel {
                        last_unit: None,
                        settings: Default::default(),
                        channel: PlottedChannel {
                            channel_id: pc.channel_id,
                            color: pc.color,
                            data: pc.data.clone(),
                            tile_group: pc.tile_group,
                            y_axis: pc.y_axis,
                            display_scale: pc.display_scale,
                            display_offset: pc.display_offset,
                            display_unit: pc.display_unit.clone(),
                            math_id: None,
                            requested_reference: None,
                            portable_source_unit: None,
                            recording_display_base: None,
                            math_display_signature: None,
                            scale_mode: pc.scale_mode,
                            manual_min: pc.manual_min,
                            manual_max: pc.manual_max,
                            cached_min: pc.cached_min,
                            cached_max: pc.cached_max,
                            cached_avg: pc.cached_avg,
                        },
                        style,
                    });
                }
            }
        }
    }

    fn show_manage_channels_window(&mut self, ctx: &egui::Context, shared: &mut SharedState) {
        if !self.show_manage_channels_window {
            self.show_add_channel_picker = false;
            self.add_channel_target = None;
            return;
        }

        self.sync_manage_channels_state();

        let mut open = self.show_manage_channels_window;
        let mut pending_actions = Vec::new();
        let mut pending_selection = self.manage_channels_selection;
        let mut open_picker = None;
        let mut edit_request: Option<ChannelId> = None;
        let viewport_id = egui::ViewportId::from_hash_of(format!("manage_channels_{}", self.id));
        ctx.show_viewport_immediate(
            viewport_id,
            egui::ViewportBuilder::default()
                .with_title(format!("Manage Channels - {}", self.title))
                .with_inner_size([720.0, 560.0]),
            |viewport_ui, _class| {
                if viewport_ui.input(|i| i.viewport().close_requested()) {
                    open = false;
                    self.show_add_channel_picker = false;
                    self.add_channel_target = None;
                    self.add_channel_selection = None;
                    self.add_channel_filter.clear();
                    return;
                }

                let picker_ctx = viewport_ui.ctx().clone();
                let ui = &mut *viewport_ui;
                ui.horizontal(|ui| {
                    ui.label("Channels");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            open = false;
                        }
                    });
                });
                ui.small(
                    "Drag rows onto the drop lines to reorder them or move them into another graph.",
                );
                ui.separator();

                let row_h = ui.spacing().interact_size.y;
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [MANAGE_NAME_COL_W, row_h],
                        egui::Label::new(egui::RichText::new("Channel").strong()),
                    );
                    ui.add_sized(
                        [MANAGE_MODE_COL_W, row_h],
                        egui::Label::new(egui::RichText::new("Scale").strong()),
                    );
                    ui.add_sized(
                        [MANAGE_NUM_COL_W, row_h],
                        egui::Label::new(egui::RichText::new("Min").strong()),
                    );
                    ui.add_sized(
                        [MANAGE_NUM_COL_W, row_h],
                        egui::Label::new(egui::RichText::new("Max").strong()),
                    );
                });
                ui.add_space(2.0);

                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        let grouped = self.tiled_channel_groups_with_keys();
                        for (visual_group_idx, (tile_group, indices)) in grouped.iter().enumerate()
                        {
                            let group_selected =
                                pending_selection == Some(ManageChannelsSelection::Group(*tile_group));
                            ui.group(|ui| {
                                let header = ui.selectable_label(
                                    group_selected,
                                    format!("Graph {}", visual_group_idx + 1),
                                );
                                if header.clicked() {
                                    pending_selection =
                                        Some(ManageChannelsSelection::Group(*tile_group));
                                }
                                header.on_hover_text(format!("{} channel(s)", indices.len()));
                                ui.add_space(2.0);

                                for (row_pos, &channel_idx) in indices.iter().enumerate() {
                                    let pc = &self.plotted_channels[channel_idx];
                                    if row_pos == 0 {
                                        let start_drop = Self::manage_channel_drop_zone(
                                            ui,
                                            &format!(
                                                "Drop at start of Graph {}",
                                                visual_group_idx + 1
                                            ),
                                        );
                                        if let Some(payload) = start_drop
                                            .dnd_release_payload::<ManageChannelDragPayload>()
                                        {
                                            pending_actions.push(
                                                ManageChannelsAction::MoveBefore {
                                                    dragged: payload.channel_id,
                                                    target: pc.channel_id,
                                                },
                                            );
                                        }
                                    }

                                    let (name, unit, _, dec_places, enum_labels) =
                                        resolve_plotted_channel_display_meta(pc, shared);
                                    let row_label = if unit.is_empty() {
                                        name.clone()
                                    } else {
                                        format!("{name} [{unit}]")
                                    };
                                    let row_selected = pending_selection
                                        == Some(ManageChannelsSelection::Channel(pc.channel_id));
                                    let discrete = uses_discrete_values(&name, &enum_labels);
                                    let (mode_text, min_text, max_text) = if discrete {
                                        ("State".to_string(), "—".to_string(), "—".to_string())
                                    } else {
                                        let (min_v, max_v) = match pc.scale_mode {
                                            ScaleMode::Manual => (pc.manual_min, pc.manual_max),
                                            ScaleMode::Auto => {
                                                let a = pc.cached_min * pc.display_scale
                                                    + pc.display_offset;
                                                let b = pc.cached_max * pc.display_scale
                                                    + pc.display_offset;
                                                if a <= b { (a, b) } else { (b, a) }
                                            }
                                        };
                                        let dp = dec_places.clamp(0, 6) as usize;
                                        let mode = match pc.scale_mode {
                                            ScaleMode::Manual => "Manual",
                                            ScaleMode::Auto => "Auto",
                                        };
                                        (
                                            mode.to_string(),
                                            format!("{min_v:.dp$}"),
                                            format!("{max_v:.dp$}"),
                                        )
                                    };
                                    let drag_id = egui::Id::new((
                                        "manage_channel_row",
                                        self.id,
                                        Self::channel_id_key(pc.channel_id),
                                    ));
                                    let raw_unit = resolve_channel_meta(pc.channel_id, shared).1;
                                    ui.horizontal(|ui| {
                                        let row_response = clickable_drag_source(
                                            ui,
                                            drag_id,
                                            ManageChannelDragPayload {
                                                channel_id: pc.channel_id,
                                            },
                                            |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.label(egui::RichText::new("::").weak());
                                                    ui.colored_label(pc.color, "■");
                                                    ui.add_sized(
                                                        [MANAGE_NAME_COL_W - 34.0, row_h],
                                                        egui::Button::new(row_label)
                                                            .selected(row_selected)
                                                            .truncate(),
                                                    );
                                                });
                                            },
                                        );

                                        if row_response.clicked() {
                                            pending_selection = Some(
                                                ManageChannelsSelection::Channel(pc.channel_id),
                                            );
                                        }

                                        row_response.context_menu(|ui| {
                                            let mut action = None;
                                            Self::show_channel_menu(
                                                ui,
                                                pc,
                                                &raw_unit,
                                                shared,
                                                &mut action,
                                            );
                                            if let Some(action) = action {
                                                pending_actions
                                                    .push(ManageChannelsAction::Context(action));
                                            }
                                        });

                                        ui.add_sized(
                                            [MANAGE_MODE_COL_W, row_h],
                                            egui::Label::new(mode_text).truncate(),
                                        );
                                        ui.add_sized(
                                            [MANAGE_NUM_COL_W, row_h],
                                            egui::Label::new(min_text),
                                        );
                                        ui.add_sized(
                                            [MANAGE_NUM_COL_W, row_h],
                                            egui::Label::new(max_text),
                                        );
                                        if ui.button("Edit").clicked() {
                                            pending_selection = Some(
                                                ManageChannelsSelection::Channel(pc.channel_id),
                                            );
                                            edit_request = Some(pc.channel_id);
                                        }
                                        if ui
                                            .add(egui::Button::new(
                                                egui::RichText::new("X").small(),
                                            ))
                                            .on_hover_text("Remove channel from this graph")
                                            .clicked()
                                        {
                                            pending_actions.push(ManageChannelsAction::Remove(
                                                pc.channel_id,
                                            ));
                                        }
                                    });

                                    let drop_label = if row_pos + 1 == indices.len() {
                                        format!("Drop at end of Graph {}", visual_group_idx + 1)
                                    } else {
                                        "Drop here".to_string()
                                    };
                                    let row_drop =
                                        Self::manage_channel_drop_zone(ui, &drop_label);
                                    if let Some(payload) =
                                        row_drop.dnd_release_payload::<ManageChannelDragPayload>()
                                    {
                                        if row_pos + 1 < indices.len() {
                                            let next_idx = indices[row_pos + 1];
                                            let next_id =
                                                self.plotted_channels[next_idx].channel_id;
                                            pending_actions.push(
                                                ManageChannelsAction::MoveBefore {
                                                    dragged: payload.channel_id,
                                                    target: next_id,
                                                },
                                            );
                                        } else {
                                            pending_actions.push(
                                                ManageChannelsAction::MoveToGroupEnd {
                                                    dragged: payload.channel_id,
                                                    group: *tile_group,
                                                },
                                            );
                                        }
                                    }
                                }
                            });
                            ui.add_space(6.0);
                        }
                    });

                let selected_channel = match pending_selection {
                    Some(ManageChannelsSelection::Channel(channel_id))
                        if self.is_channel_plotted(channel_id) =>
                    {
                        Some(channel_id)
                    }
                    _ => None,
                };
                let selected_group = match pending_selection {
                    Some(ManageChannelsSelection::Group(group))
                        if self.plotted_channels.iter().any(|pc| pc.tile_group == group) =>
                    {
                        Some(group)
                    }
                    Some(ManageChannelsSelection::Channel(channel_id)) => self
                        .plotted_channels
                        .iter()
                        .find(|pc| pc.channel_id == channel_id)
                        .map(|pc| pc.tile_group),
                    _ => None,
                };

                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Add Graph").clicked() {
                        if let Some(channel_id) = selected_channel {
                            pending_actions.push(ManageChannelsAction::MoveToNewGraph(channel_id));
                        } else {
                            open_picker = Some(AddChannelPickerTarget::NewGraph);
                        }
                    }

                    if ui.button("Add Channel...").clicked() {
                        open_picker = Some(match selected_group {
                            Some(group) => AddChannelPickerTarget::ExistingGroup(group),
                            None => AddChannelPickerTarget::NewGraph,
                        });
                    }

                    if ui
                        .add_enabled(selected_channel.is_some(), egui::Button::new("Remove"))
                        .clicked()
                        && let Some(channel_id) = selected_channel
                    {
                        pending_actions.push(ManageChannelsAction::Remove(channel_id));
                    }
                });

                ui.small("Add Channel... goes to the selected graph, or creates a new graph at the bottom if nothing is selected.");

                if let Some(id) = edit_request {
                    self.editing_channel = Some(id);
                }
                self.show_channel_properties_window(ui.ctx(), shared);

                self.show_add_channel_picker_window(&picker_ctx, shared, &mut pending_actions);
            },
        );

        self.manage_channels_selection = pending_selection;
        if let Some(target) = open_picker {
            self.show_add_channel_picker = true;
            self.add_channel_target = Some(target);
            self.add_channel_filter.clear();
            self.add_channel_selection = None;
        }

        if !open {
            self.show_add_channel_picker = false;
            self.add_channel_target = None;
            self.add_channel_selection = None;
            self.add_channel_filter.clear();
            self.editing_channel = None;
        }

        self.show_manage_channels_window = open;

        for action in pending_actions {
            match action {
                ManageChannelsAction::Context(action) => self.apply_context_action(action, shared),
                ManageChannelsAction::MoveBefore { dragged, target } => {
                    if dragged != target {
                        self.move_channel_before(dragged, target);
                    }
                }
                ManageChannelsAction::MoveToGroupEnd { dragged, group } => {
                    self.move_channel_to_group_end(dragged, group);
                }
                ManageChannelsAction::MoveToNewGraph(channel_id) => {
                    self.move_channel_to_new_graph(channel_id);
                }
                ManageChannelsAction::AddToGroup { channel_id, group } => {
                    self.add_channel_to_group(channel_id, group, shared);
                }
                ManageChannelsAction::AddToNewGraph(channel_id) => {
                    self.add_channel(channel_id, shared);
                }
                ManageChannelsAction::Remove(channel_id) => self.remove_channel(channel_id),
            }
        }

        self.sync_manage_channels_state();
    }

    /// The "Channel Properties" editor window: color, unit, and display scaling.
    fn show_channel_properties_window(&mut self, ctx: &egui::Context, shared: &SharedState) {
        let Some(channel_id) = self.editing_channel else {
            return;
        };
        let Some(idx) = self
            .plotted_channels
            .iter()
            .position(|pc| pc.channel_id == channel_id)
        else {
            self.editing_channel = None;
            return;
        };

        let (name, raw_unit, freq, dec_places) = resolve_channel_meta(channel_id, shared);
        let source_label = match channel_id {
            ChannelId::Analysis(_) => "Analysis",
            ChannelId::Unresolved(_) => "Unavailable",
            ChannelId::Physical(_) => "Logged",
            ChannelId::Math(_) => "Math",
        };
        let sample_count = self.plotted_channels[idx].data.len();
        let presets = display_presets_for_unit(&raw_unit);

        // Estimate a reasonable drag speed from the channel's data range.
        let pc_ref = &self.plotted_channels[idx];
        let span = ((pc_ref.cached_max - pc_ref.cached_min) * pc_ref.display_scale).abs();
        let drag_speed = (span / 200.0).max(0.001);

        let mut open = true;
        let mut close_clicked = false;
        egui::Window::new("Channel Properties")
            .id(egui::Id::new(("channel_props", self.id)))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(340.0)
            .show(ctx, |ui| {
                let pc = &mut self.plotted_channels[idx];

                ui.label(egui::RichText::new("General").strong());
                egui::Grid::new("channel_props_general")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Name");
                        ui.label(&name);
                        ui.end_row();
                        ui.label("Source");
                        ui.label(source_label);
                        ui.end_row();
                        ui.label("Sample Rate");
                        ui.label(format!("{freq} Hz"));
                        ui.end_row();
                        ui.label("Sample Count");
                        ui.label(sample_count.to_string());
                        ui.end_row();
                    });

                ui.separator();
                ui.label(egui::RichText::new("Display").strong());
                egui::Grid::new("channel_props_display")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Unit");
                        let mut unit_str =
                            pc.display_unit.clone().unwrap_or_else(|| raw_unit.clone());
                        if ui.text_edit_singleline(&mut unit_str).changed() {
                            pc.display_unit = if unit_str.is_empty() || unit_str == raw_unit {
                                None
                            } else {
                                Some(unit_str)
                            };
                        }
                        ui.end_row();

                        ui.label("Colour");
                        ui.color_edit_button_srgba(&mut pc.color);
                        ui.end_row();
                    });

                if !presets.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Convert:");
                        let raw_selected = pc.display_scale == 1.0
                            && pc.display_offset == 0.0
                            && pc.display_unit.is_none();
                        if ui
                            .selectable_label(raw_selected, format!("Raw ({raw_unit})"))
                            .clicked()
                        {
                            set_plotted_channel_display_transform(pc, 1.0, 0.0, None);
                        }
                        for preset in &presets {
                            let selected = (pc.display_scale - preset.scale).abs() < 1e-9
                                && (pc.display_offset - preset.offset).abs() < 1e-9
                                && pc.display_unit.as_deref() == Some(preset.unit);
                            if ui.selectable_label(selected, preset.label).clicked() {
                                set_plotted_channel_display_transform(
                                    pc,
                                    preset.scale,
                                    preset.offset,
                                    Some(preset.unit.to_string()),
                                );
                            }
                        }
                    });
                }

                ui.separator();
                ui.label(egui::RichText::new("Display Limits").strong());
                let mut manual = pc.scale_mode == ScaleMode::Manual;
                ui.horizontal(|ui| {
                    ui.label("Mode");
                    ui.radio_value(&mut manual, false, "Auto");
                    ui.radio_value(&mut manual, true, "Manual");
                });
                // Seed manual bounds from the current auto range when first switching.
                if manual && pc.scale_mode == ScaleMode::Auto {
                    let a = pc.cached_min * pc.display_scale + pc.display_offset;
                    let b = pc.cached_max * pc.display_scale + pc.display_offset;
                    pc.manual_min = a.min(b);
                    pc.manual_max = a.max(b);
                }
                pc.scale_mode = if manual {
                    ScaleMode::Manual
                } else {
                    ScaleMode::Auto
                };
                let dp = dec_places.clamp(0, 6) as usize;
                ui.add_enabled_ui(manual, |ui| {
                    egui::Grid::new("channel_props_limits")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Min");
                            ui.add(
                                egui::DragValue::new(&mut pc.manual_min)
                                    .speed(drag_speed)
                                    .max_decimals(dp.max(1)),
                            );
                            ui.end_row();
                            ui.label("Max");
                            ui.add(
                                egui::DragValue::new(&mut pc.manual_max)
                                    .speed(drag_speed)
                                    .max_decimals(dp.max(1)),
                            );
                            ui.end_row();
                        });
                });

                ui.separator();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                });
            });

        if !open || close_clicked {
            self.editing_channel = None;
        }
    }

    fn show_add_channel_picker_window(
        &mut self,
        ctx: &egui::Context,
        shared: &SharedState,
        pending_actions: &mut Vec<ManageChannelsAction>,
    ) {
        if !self.show_add_channel_picker {
            return;
        }

        let Some(target) = self.add_channel_target else {
            self.show_add_channel_picker = false;
            return;
        };

        let mut open = self.show_add_channel_picker;
        let mut close_picker = false;
        let title = match target {
            AddChannelPickerTarget::ExistingGroup(group) => {
                let visual_idx = self
                    .tiled_channel_groups_with_keys()
                    .iter()
                    .position(|(tile_group, _)| *tile_group == group)
                    .map(|idx| idx + 1)
                    .unwrap_or(group + 1);
                format!("Add Channel to Graph {visual_idx}")
            }
            AddChannelPickerTarget::NewGraph => "Add Channel to New Graph".to_string(),
        };

        egui::Window::new(title)
            .open(&mut open)
            .resizable(true)
            .default_size([420.0, 520.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Filter:");
                    ui.text_edit_singleline(&mut self.add_channel_filter);
                });
                ui.separator();

                let filter = self.add_channel_filter.to_lowercase();
                egui::ScrollArea::vertical()
                    .max_height(400.0)
                    .show(ui, |ui| {
                        for (channel_id, label) in self.available_channel_entries(shared) {
                            if !filter.is_empty() && !label.to_lowercase().contains(&filter) {
                                continue;
                            }

                            let already_plotted = self.is_channel_plotted(channel_id);
                            let selected = self.add_channel_selection == Some(channel_id);
                            ui.horizontal(|ui| {
                                let response = ui.add_enabled(
                                    !already_plotted,
                                    egui::Button::new(label.clone()).selected(selected),
                                );
                                if response.clicked() {
                                    self.add_channel_selection = Some(channel_id);
                                }
                                if response.double_clicked() {
                                    match target {
                                        AddChannelPickerTarget::ExistingGroup(group) => {
                                            pending_actions.push(
                                                ManageChannelsAction::AddToGroup {
                                                    channel_id,
                                                    group,
                                                },
                                            );
                                        }
                                        AddChannelPickerTarget::NewGraph => {
                                            pending_actions.push(
                                                ManageChannelsAction::AddToNewGraph(channel_id),
                                            );
                                        }
                                    }
                                    close_picker = true;
                                }
                                if already_plotted {
                                    ui.weak("Already plotted");
                                }
                            });
                        }
                    });

                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            matches!(
                                self.add_channel_selection,
                                Some(channel_id) if !self.is_channel_plotted(channel_id)
                            ),
                            egui::Button::new("Add"),
                        )
                        .clicked()
                        && let Some(channel_id) = self.add_channel_selection
                    {
                        match target {
                            AddChannelPickerTarget::ExistingGroup(group) => {
                                pending_actions
                                    .push(ManageChannelsAction::AddToGroup { channel_id, group });
                            }
                            AddChannelPickerTarget::NewGraph => {
                                pending_actions
                                    .push(ManageChannelsAction::AddToNewGraph(channel_id));
                            }
                        }
                        close_picker = true;
                    }

                    if ui.button("Cancel").clicked() {
                        close_picker = true;
                    }
                });
            });

        if close_picker {
            open = false;
        }
        self.show_add_channel_picker = open;
        if !self.show_add_channel_picker {
            self.add_channel_target = None;
            self.add_channel_selection = None;
            self.add_channel_filter.clear();
        }
    }

    fn manage_channel_drop_zone(ui: &mut egui::Ui, label: &str) -> egui::Response {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::hover());
        if response
            .dnd_hover_payload::<ManageChannelDragPayload>()
            .is_some()
        {
            let fill = egui::Color32::from_rgba_premultiplied(70, 110, 170, 80);
            let stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(120, 170, 240));
            ui.painter().rect_filled(rect, 4.0, fill);
            ui.painter()
                .rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Outside);
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(11.0),
                egui::Color32::WHITE,
            );
        }
        response
    }

    fn available_channel_entries(&self, shared: &SharedState) -> Vec<(ChannelId, String)> {
        let mut entries = Vec::new();

        if let Some(ld) = &shared.ld_file {
            let mut physical: Vec<_> = ld.channels.iter().collect();
            physical.sort_by_key(|channel| channel.name.to_lowercase());
            for channel in physical {
                let label = format!(
                    "{} [{}] {}Hz",
                    channel.name,
                    if channel.unit.is_empty() {
                        "-"
                    } else {
                        &channel.unit
                    },
                    channel.freq
                );
                entries.push((ChannelId::Physical(channel.index), label));
            }
        }

        let mut math_entries: Vec<_> = shared
            .math_channels
            .iter()
            .enumerate()
            .filter(|(_, channel)| channel.data.is_some())
            .map(|(idx, channel)| {
                let label = format!(
                    "f {} [{}] {}Hz",
                    channel.name,
                    if channel.unit.is_empty() {
                        "-"
                    } else {
                        &channel.unit
                    },
                    channel.freq
                );
                (ChannelId::Math(idx), label)
            })
            .collect();
        math_entries.sort_by_key(|(_, label)| label.to_lowercase());
        entries.extend(math_entries);
        for candidate in shared.cached_channel_catalog().iter().filter(|c| {
            matches!(
                c.key,
                i3rs_core::ChannelKey::Constant(_) | i3rs_core::ChannelKey::Generated(_)
            )
        }) {
            let reference = format!("{}::{}", candidate.source, candidate.name);
            entries.push((
                shared.analysis_channel(&reference),
                format!("{} · {}", candidate.name, candidate.source),
            ));
        }

        entries
    }

    fn channel_id_key(channel_id: ChannelId) -> (u8, usize) {
        match channel_id {
            ChannelId::Analysis(idx) => (3, idx),
            ChannelId::Unresolved(idx) => (2, idx),
            ChannelId::Physical(idx) => (0, idx),
            ChannelId::Math(idx) => (1, idx),
        }
    }

    fn resolve_x_axis(
        shared: &mut SharedState,
        requested_mode: GraphXAxis,
    ) -> (ActiveGraphXAxis, Option<String>) {
        if requested_mode == GraphXAxis::Time {
            return (ActiveGraphXAxis::Time, None);
        }

        if let Some(cache) = shared.distance_axis_cache.clone() {
            return (
                ActiveGraphXAxis::Distance {
                    data: cache.data,
                    freq: cache.freq,
                    monotonic: cache.monotonic,
                },
                None,
            );
        }

        let (derived_cache, waiting_on_sources) = derive_distance_axis_cache(shared);
        if let Some(cache) = derived_cache {
            shared.distance_axis_cache = Some(cache.clone());
            return (
                ActiveGraphXAxis::Distance {
                    data: cache.data,
                    freq: cache.freq,
                    monotonic: cache.monotonic,
                },
                None,
            );
        }

        (
            ActiveGraphXAxis::Time,
            Some(
                if waiting_on_sources {
                    "Distance X-axis is still loading source channels; falling back to time."
                } else {
                    "Distance X-axis unavailable for this session; falling back to time."
                }
                .into(),
            ),
        )
    }

    fn time_range_from_plot_bounds(
        x_axis: &ActiveGraphXAxis,
        axis_min: f64,
        axis_max: f64,
        duration: f64,
    ) -> (f64, f64) {
        let t0 = x_axis
            .time_from_axis_value(axis_min, duration)
            .unwrap_or(0.0);
        let t1 = x_axis
            .time_from_axis_value(axis_max, duration)
            .unwrap_or(duration);
        let (min_t, max_t) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
        Self::clamp_x_range(min_t, max_t, duration)
    }

    fn resolve_overlay_render_data(
        &mut self,
        shared: &SharedState,
        overlay: &LapOverlay,
        channel_id: ChannelId,
    ) -> Option<ResolvedOverlayRenderData> {
        let (name, _, freq, _) = resolve_channel_meta(channel_id, shared);
        match overlay.source {
            OverlaySource::MainSession => {
                let lap = shared.laps.get(overlay.lap_idx)?.clone();
                let data = self
                    .plotted_channels
                    .iter()
                    .find(|pc| pc.channel_id == channel_id)?
                    .data
                    .clone();
                Some(ResolvedOverlayRenderData { data, freq, lap })
            }
            OverlaySource::External(session_idx) => {
                let session = self.overlay_sessions.get_mut(session_idx)?;
                let lap = session.laps.get(overlay.lap_idx)?.clone();
                let reference = match channel_id {
                    ChannelId::Analysis(i) | ChannelId::Unresolved(i) => {
                        shared.unresolved_references.borrow().get(i)?.0.clone()
                    }
                    ChannelId::Physical(idx) => shared.ld_file.as_ref()?.channels[idx].name.clone(),
                    ChannelId::Math(idx) => {
                        let mc = shared.math_channels.get(idx)?;
                        format!("{}::{}", mc.options.source, mc.name)
                    }
                };
                let _ = name;
                let (_, unit, _, _) = resolve_channel_meta(channel_id, shared);
                let (data, freq) = resolve_recording_channel(session, shared, &reference, &unit)?;
                Some(ResolvedOverlayRenderData { data, freq, lap })
            }
        }
    }

    fn prepare_overlay_series(
        &mut self,
        shared: &SharedState,
        x_axis: &ActiveGraphXAxis,
        viewport: &OverlayViewport,
        main_session_duration: f64,
    ) -> HashMap<ChannelId, Vec<PreparedLapOverlay>> {
        let mut prepared = HashMap::new();
        let channel_ids: Vec<ChannelId> = self
            .plotted_channels
            .iter()
            .map(|pc| pc.channel_id)
            .collect();

        for channel_id in channel_ids {
            let mut series = Vec::new();
            for overlay_idx in 0..self.lap_overlays.len() {
                let overlay = self.lap_overlays[overlay_idx];
                if !overlay.visible || (overlay.gps_align && !overlay.alignment_valid) {
                    continue;
                }
                if let Some(rendered) =
                    self.resolve_overlay_render_data(shared, &overlay, channel_id)
                    && let Some(source_axis) =
                        self.overlay_axis_for_source(&overlay, x_axis, main_session_duration)
                    && let Some(raw_len) = lap_axis_length(
                        &source_axis.axis,
                        &rendered.lap,
                        source_axis.session_duration,
                    )
                {
                    let scale = if overlay.stretch_to_reference && raw_len > 0.0 {
                        viewport.reference_axis_length / raw_len
                    } else {
                        1.0
                    };
                    let lap = rendered.lap;
                    let origin_axis = lap_axis_origin(&source_axis.axis, &lap);
                    let axis_offset = overlay_axis_offset(
                        &source_axis.axis,
                        &lap,
                        source_axis.session_duration,
                        overlay.manual_offset,
                    );
                    let base_color = self
                        .plotted_channels
                        .iter()
                        .find(|pc| pc.channel_id == channel_id)
                        .map(|pc| pc.color)
                        .unwrap_or(CHANNEL_COLORS[overlay_idx % CHANNEL_COLORS.len()]);
                    series.push(PreparedLapOverlay {
                        data: rendered.data,
                        freq: rendered.freq,
                        lap,
                        origin_axis,
                        axis: source_axis.axis,
                        scale,
                        offset: axis_offset,
                        color: overlay
                            .color
                            .unwrap_or_else(|| tint_color(base_color, overlay_idx + 1)),
                        width: 1.35,
                        overlay_idx,
                    });
                }
            }
            prepared.insert(channel_id, series);
        }

        prepared
    }

    fn overlay_axis_for_source(
        &self,
        overlay: &LapOverlay,
        x_axis: &ActiveGraphXAxis,
        session_duration: f64,
    ) -> Option<OverlayAxisHandle> {
        match overlay.source {
            OverlaySource::MainSession => Some(OverlayAxisHandle {
                axis: x_axis.clone(),
                session_duration,
            }),
            OverlaySource::External(session_idx) => {
                let session = self.overlay_sessions.get(session_idx)?;
                match self.x_axis_mode {
                    GraphXAxis::Time => Some(OverlayAxisHandle {
                        axis: ActiveGraphXAxis::Time,
                        session_duration: session.ld_file.duration_secs(),
                    }),
                    GraphXAxis::Distance => {
                        session
                            .distance_axis_cache
                            .as_ref()
                            .map(|cache| OverlayAxisHandle {
                                axis: ActiveGraphXAxis::Distance {
                                    data: Arc::clone(&cache.data),
                                    freq: cache.freq,
                                    monotonic: cache.monotonic,
                                },
                                session_duration: session.ld_file.duration_secs(),
                            })
                    }
                }
            }
        }
    }

    fn draw_overlay_summary(
        ui: &egui::Ui,
        plot_rect: egui::Rect,
        reference_lap: &Lap,
        overlays: &[LapOverlay],
        overlay_sessions: &[OverlaySession],
    ) {
        let painter = ui.painter();
        let mut lines = Vec::with_capacity(overlays.len() + 1);
        lines.push(format!(
            "Ref: {} ({})",
            reference_lap.name,
            i3rs_core::format_duration(reference_lap.duration())
        ));
        for overlay in overlays {
            let source = match overlay.source {
                OverlaySource::MainSession => "Current Session".to_string(),
                OverlaySource::External(session_idx) => overlay_sessions
                    .get(session_idx)
                    .map(|session| session.file_name.clone())
                    .unwrap_or_else(|| "External".into()),
            };
            lines.push(format!(
                "{}  offset {:+.2}s{}",
                source,
                overlay.manual_offset,
                if overlay.stretch_to_reference {
                    "  stretch"
                } else {
                    ""
                }
            ));
        }

        let font = egui::FontId::proportional(11.0);
        let line_height = 14.0;
        let width = 220.0;
        let height = line_height * lines.len() as f32 + 8.0;
        let rect = egui::Rect::from_min_size(
            egui::pos2(plot_rect.right() - width - 6.0, plot_rect.top() + 6.0),
            egui::vec2(width, height),
        );
        painter.rect_filled(
            rect,
            6.0,
            egui::Color32::from_rgba_premultiplied(8, 8, 12, 170),
        );
        for (idx, line) in lines.iter().enumerate() {
            painter.text(
                egui::pos2(
                    rect.left() + 8.0,
                    rect.top() + 4.0 + idx as f32 * line_height,
                ),
                egui::Align2::LEFT_TOP,
                line,
                font.clone(),
                egui::Color32::LIGHT_GRAY,
            );
        }
    }
}

struct OverlayAxisHandle {
    axis: ActiveGraphXAxis,
    session_duration: f64,
}

struct ResolvedOverlayRenderData {
    data: Arc<[f64]>,
    freq: f64,
    lap: Lap,
}

struct PreparedLapOverlay {
    data: Arc<[f64]>,
    freq: f64,
    lap: Lap,
    axis: ActiveGraphXAxis,
    origin_axis: f64,
    scale: f64,
    offset: f64,
    color: egui::Color32,
    width: f32,
    overlay_idx: usize,
}

#[derive(Clone)]
enum ActiveGraphXAxis {
    Time,
    Distance {
        data: Arc<[f64]>,
        freq: f64,
        monotonic: bool,
    },
}

impl ActiveGraphXAxis {
    #[cfg(test)]
    fn distance(data: Arc<[f64]>, freq: f64) -> Self {
        let monotonic = is_monotonic_non_decreasing(&data);
        Self::Distance {
            data,
            freq,
            monotonic,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Time => "Time (s)",
            Self::Distance { .. } => "Distance (m)",
        }
    }

    fn axis_value_at_time(&self, time: f64) -> f64 {
        match self {
            Self::Time => time,
            Self::Distance { data, freq, .. } => super::utils::interp_at_time(data, *freq, time)
                .unwrap_or_else(|| data.last().copied().unwrap_or(0.0)),
        }
    }

    fn axis_range_for_time_range(&self, time_min: f64, time_max: f64) -> (f64, f64) {
        let a = self.axis_value_at_time(time_min);
        let b = self.axis_value_at_time(time_max);
        if a <= b { (a, b) } else { (b, a) }
    }

    fn full_range(&self, duration: f64) -> (f64, f64) {
        match self {
            Self::Time => (0.0, duration),
            Self::Distance { data, .. } => (0.0, data.last().copied().unwrap_or(0.0)),
        }
    }

    fn time_from_axis_value(&self, axis_value: f64, duration: f64) -> Option<f64> {
        match self {
            Self::Time => Some(axis_value.clamp(0.0, duration)),
            Self::Distance {
                data,
                freq,
                monotonic,
            } => {
                if !*monotonic || *freq == 0.0 || data.is_empty() {
                    None
                } else {
                    time_from_valid_axis(data, *freq, axis_value)
                }
            }
        }
    }
}

struct OverlayViewport {
    reference_lap: Lap,
    reference_axis: ActiveGraphXAxis,
    reference_session_duration: f64,
    reference_origin_axis: f64,
    reference_axis_length: f64,
}

impl OverlayViewport {
    fn new(
        reference_lap: Lap,
        reference_axis: ActiveGraphXAxis,
        reference_session_duration: f64,
    ) -> Option<Self> {
        let reference_origin_axis = lap_axis_origin(&reference_axis, &reference_lap);
        let reference_axis_length =
            lap_axis_length(&reference_axis, &reference_lap, reference_session_duration)?;
        Some(Self {
            reference_lap,
            reference_axis,
            reference_session_duration,
            reference_origin_axis,
            reference_axis_length,
        })
    }

    fn axis_label(&self) -> &'static str {
        match self.reference_axis {
            ActiveGraphXAxis::Time => "Lap Time (s)",
            ActiveGraphXAxis::Distance { .. } => "Lap Distance (m)",
        }
    }

    fn full_range(&self) -> (f64, f64) {
        (0.0, self.reference_axis_length.max(0.001))
    }

    fn axis_value_for_time(&self, absolute_time: f64) -> f64 {
        self.reference_axis.axis_value_at_time(absolute_time) - self.reference_origin_axis
    }

    fn axis_range_for_time_range(&self, time_min: f64, time_max: f64) -> (f64, f64) {
        let a = self.axis_value_for_time(time_min);
        let b = self.axis_value_for_time(time_max);
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        let (full_min, full_max) = self.full_range();
        (a.clamp(full_min, full_max), b.clamp(full_min, full_max))
    }

    fn time_from_axis_value(&self, relative_axis_value: f64) -> Option<f64> {
        self.reference_axis
            .time_from_axis_value(
                relative_axis_value + self.reference_origin_axis,
                self.reference_session_duration,
            )
            .map(|time| time.clamp(self.reference_lap.start_time, self.reference_lap.end_time))
    }

    fn time_range_from_plot_bounds(&self, axis_min: f64, axis_max: f64) -> (f64, f64) {
        let t0 = self
            .time_from_axis_value(axis_min)
            .unwrap_or(self.reference_lap.start_time);
        let t1 = self
            .time_from_axis_value(axis_max)
            .unwrap_or(self.reference_lap.end_time);
        let (min_t, max_t) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
        (min_t, max_t)
    }
}

fn graph_axis_fingerprint(x_axis: &ActiveGraphXAxis) -> GraphAxisFingerprint {
    match x_axis {
        ActiveGraphXAxis::Time => GraphAxisFingerprint::Time,
        ActiveGraphXAxis::Distance { data, freq, .. } => GraphAxisFingerprint::Distance {
            data_ptr: data.as_ptr() as usize,
            data_len: data.len(),
            freq: *freq,
        },
    }
}

fn ensure_lap_series_cache(
    plot_ui: &egui_plot::PlotUi,
    render_cache: &mut HashMap<LapRenderCacheKey, LapRenderCacheEntry>,
    cache_key: LapRenderCacheKey,
    params: LapSeriesRenderParams<'_>,
) {
    let LapSeriesRenderParams {
        full_resolution,
        data,
        freq,
        lap,
        axis,
        transform,
    } = params;

    if freq == 0.0 || data.is_empty() {
        return;
    }

    let start_sample = ((lap.start_time * freq).floor() as usize).min(data.len());
    let end_sample = ((lap.end_time * freq).ceil() as usize + 1).min(data.len());
    if start_sample >= end_sample {
        return;
    }

    let bounds = plot_ui.plot_bounds();
    let x_min = bounds.min()[0];
    let x_max = bounds.max()[0];
    let fingerprint = LapRenderFingerprint {
        pixel_columns: reduction_columns(plot_ui, full_resolution),
        freq,
        data_ptr: data.as_ptr() as usize,
        data_len: data.len(),
        lap_bounds: (lap.start_time.to_bits(), lap.end_time.to_bits()),
        x_bounds: (x_min.to_bits(), x_max.to_bits()),
        axis: graph_axis_fingerprint(axis),
        origin_axis_bits: transform.origin_axis.to_bits(),
        x_scale_bits: transform.x_scale.to_bits(),
        x_offset_bits: transform.x_offset.to_bits(),
        transform: DisplayTransformFingerprint {
            scale_bits: transform.y_scale.to_bits(),
            offset_bits: transform.y_offset.to_bits(),
            unit: None,
        },
    };

    let cache_entry = render_cache
        .entry(cache_key)
        .or_insert_with(|| LapRenderCacheEntry {
            fingerprint: fingerprint.clone(),
            plot_points: Vec::new(),
        });

    if cache_entry.fingerprint != fingerprint || cache_entry.plot_points.is_empty() {
        let samples = SampleRange {
            start: start_sample,
            end: end_sample,
        };
        cache_entry.plot_points = display_trace_points(
            visible_plot_points(
                data,
                freq,
                samples,
                axis,
                PlotXRange {
                    min: x_min,
                    max: x_max,
                },
                transform,
            ),
            x_min,
            x_max,
            fingerprint.pixel_columns,
        );
        cache_entry.fingerprint = fingerprint;
    }
}

fn draw_cached_lap_series<'a>(
    plot_ui: &mut egui_plot::PlotUi<'a>,
    render_cache: &'a HashMap<LapRenderCacheKey, LapRenderCacheEntry>,
    cache_key: &LapRenderCacheKey,
    color: egui::Color32,
    width: f32,
) {
    if let Some(cache_entry) = render_cache.get(cache_key) {
        draw_gapped_line(plot_ui, &cache_entry.plot_points, color, width);
    }
}

fn lap_axis_origin(axis: &ActiveGraphXAxis, lap: &Lap) -> f64 {
    axis.axis_value_at_time(lap.start_time)
}

fn lap_axis_length(axis: &ActiveGraphXAxis, lap: &Lap, session_duration: f64) -> Option<f64> {
    let start = axis.axis_value_at_time(lap.start_time);
    let end = axis.axis_value_at_time(lap.end_time.min(session_duration));
    Some((end - start).abs())
}

fn overlay_axis_offset(
    axis: &ActiveGraphXAxis,
    lap: &Lap,
    session_duration: f64,
    manual_offset: f64,
) -> f64 {
    match axis {
        ActiveGraphXAxis::Time => manual_offset,
        ActiveGraphXAxis::Distance { .. } => {
            let shifted_time = (lap.start_time + manual_offset).clamp(0.0, session_duration);
            axis.axis_value_at_time(shifted_time) - axis.axis_value_at_time(lap.start_time)
        }
    }
}

fn time_variance_curve(
    main_axis: &ActiveGraphXAxis,
    main: &Lap,
    main_duration: f64,
    overlay_axis: &ActiveGraphXAxis,
    lap: &Lap,
    duration: f64,
    overlay: &LapOverlay,
) -> Vec<[f64; 2]> {
    let ActiveGraphXAxis::Distance {
        data,
        freq,
        monotonic,
    } = overlay_axis
    else {
        return Vec::new();
    };
    if *freq == 0.0 || !*monotonic || data.is_empty() {
        return Vec::new();
    }
    let origin = lap_axis_origin(overlay_axis, lap);
    let raw_length = lap_axis_length(overlay_axis, lap, duration).unwrap_or(0.);
    let main_length = lap_axis_length(main_axis, main, main_duration).unwrap_or(0.);
    if raw_length <= 0. || main_length <= 0. {
        return Vec::new();
    }
    let scale = if overlay.stretch_to_reference {
        main_length / raw_length
    } else {
        1.
    };
    let offset = overlay_axis_offset(overlay_axis, lap, duration, overlay.manual_offset);
    let main_origin = lap_axis_origin(main_axis, main);
    let native_hz = match main_axis {
        ActiveGraphXAxis::Distance { freq, .. } => *freq,
        ActiveGraphXAxis::Time => *freq,
    }
    .max(1.0);
    let start = (main.start_time * native_hz).floor() as usize + 1;
    let end = (main.end_time * native_hz).ceil() as usize;
    std::iter::once(main.start_time)
        .chain(
            (start..end)
                .map(|i| i as f64 / native_hz)
                .filter(|t| *t > main.start_time && *t < main.end_time),
        )
        .chain(std::iter::once(main.end_time))
        .filter_map(|time| {
            let distance = main_axis.axis_value_at_time(time) - main_origin;
            let source_distance = (distance - offset) / scale;
            if source_distance < 0. || source_distance > raw_length {
                return None;
            }
            let overlay_time = time_from_valid_axis(data, *freq, source_distance + origin)?;
            if overlay_time < lap.start_time || overlay_time > lap.end_time {
                return None;
            }
            Some([
                distance,
                (overlay_time - lap.start_time) - (time - main.start_time),
            ])
        })
        .collect()
}

fn tint_color(color: egui::Color32, offset: usize) -> egui::Color32 {
    let lighten = (offset as f32 * 0.12).min(0.45);
    let lerp =
        |component: u8| -> u8 { (component as f32 + (255.0 - component as f32) * lighten) as u8 };
    egui::Color32::from_rgba_premultiplied(lerp(color.r()), lerp(color.g()), lerp(color.b()), 220)
}

pub(crate) fn resolve_recording_channel(
    session: &mut OverlaySession,
    shared: &SharedState,
    reference: &str,
    target_unit: &str,
) -> Option<(Arc<[f64]>, f64)> {
    let settings_key =
        serde_json::to_string(&(shared.math_evaluation_key(0), &shared.recording_analyses))
            .expect("analysis settings");
    if session.settings_key != settings_key {
        session.settings_key = settings_key;
        session.channel_cache.clear();
        session.requests.clear();
        session.failures.clear();
    }
    let key = format!("{reference}:{target_unit}");
    if let Some(cached) = session.channel_cache.get(&key) {
        return Some((cached.data.clone(), cached.freq));
    }
    if session.failures.contains_key(&key) {
        return None;
    }
    if let Some(rx) = session.requests.get(&key) {
        let received = match rx.try_recv() {
            Ok(r) => Some(r),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err(
                "Overlay evaluation worker stopped before returning a result".into(),
            )),
        };
        if let Some(result) = received {
            session.requests.remove(&key);
            match result {
                Ok((data, freq)) => {
                    session.channel_cache.insert(
                        key,
                        OverlayChannelCacheEntry {
                            data: data.clone(),
                            freq,
                        },
                    );
                    return Some((data, freq));
                }
                Err(error) => {
                    shared.message(format!(
                        "Overlay {} · {}: {}",
                        session.file_name, reference, error
                    ));
                    session.failures.insert(key, error);
                }
            }
        }
        return None;
    }
    let context = crate::comparison::recording_context_from_path(
        shared,
        session.ld_file.clone(),
        &session.path,
    );
    let reference = reference.to_owned();
    let target_unit = target_unit.to_owned();
    let (tx, rx) = std::sync::mpsc::channel();
    session.requests.insert(key, rx);
    let work = move || {
        let result = crate::comparison::evaluate_channel(&context, &reference).and_then(
            |(mut samples, freq, unit)| {
                let (scale, offset) = i3rs_core::channels::unit_transform(&unit, &target_unit)?;
                for v in &mut samples {
                    *v = *v * scale + offset;
                }
                Ok((Arc::from(samples), freq))
            },
        );
        let _ = tx.send(result);
    };
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(work);
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        gloo_timers::future::TimeoutFuture::new(0).await;
        work();
    });
    None
}

fn default_overlay_lap_index(laps: &[Lap]) -> Option<usize> {
    laps.iter()
        .enumerate()
        .filter(|(_, lap)| lap.name.starts_with("Lap "))
        .min_by(|(_, a), (_, b)| a.duration().total_cmp(&b.duration()))
        .map(|(idx, _)| idx)
        .or_else(|| (!laps.is_empty()).then_some(0))
}

fn derive_distance_axis_cache(shared: &SharedState) -> (Option<DistanceAxisCache>, bool) {
    if shared.current_corrections() != i3rs_core::corrections::CorrectionSettings::default() {
        let settings = shared.current_corrections();
        if settings.distance_enabled
            && settings.distance_source == i3rs_core::corrections::DistanceSource::Automatic
        {
            let (distance, waiting) = find_distance_channel(shared);
            if let Some(mut cache) = distance {
                if settings.stretch_enabled
                    && let Some(length) = settings.track_length_m
                {
                    let mut samples = cache.data.to_vec();
                    i3rs_core::corrections::stretch_distance(
                        &mut samples,
                        cache.freq,
                        &shared.competition_laps(),
                        length,
                        settings.stretch_tolerance,
                    );
                    cache.data = Arc::from(samples);
                    cache.monotonic = is_monotonic_non_decreasing(&cache.data);
                }
                return (Some(cache), false);
            }
            if waiting {
                return (None, true);
            }
        }
        if let Some((data, freq)) = &shared.correction_distance {
            let monotonic = is_monotonic_non_decreasing(data);
            return (
                Some(DistanceAxisCache {
                    data: Arc::clone(data),
                    freq: *freq,
                    monotonic,
                }),
                false,
            );
        }
        if !shared.current_corrections().distance_enabled || shared.correction_error.is_some() {
            return (None, false);
        }
        shared.request_track_data_build();
        return (None, true);
    }
    let (distance_cache, waiting_on_distance) = find_distance_channel(shared);
    if let Some(cache) = distance_cache {
        return (Some(cache), false);
    }

    let (speed_series, waiting_on_speed) = find_speed_channel(shared);
    let Some(speed_series) = speed_series else {
        return (None, waiting_on_distance || waiting_on_speed);
    };

    (
        integrate_speed_series(&speed_series.0, speed_series.1, &speed_series.2).map(|data| {
            let monotonic = is_monotonic_non_decreasing(&data);
            DistanceAxisCache {
                data: Arc::from(data),
                freq: speed_series.1,
                monotonic,
            }
        }),
        waiting_on_distance || waiting_on_speed,
    )
}

struct OwnedDistanceAxisCache {
    data: Vec<f64>,
    freq: f64,
}

fn derive_distance_axis_cache_for_ld(ld: &LdFile) -> Option<OwnedDistanceAxisCache> {
    if let Some(cache) = find_distance_channel_in_ld(ld) {
        return Some(cache);
    }

    let (data, freq, unit) = find_speed_channel_in_ld(ld)?;
    integrate_speed_series(&data, freq, &unit).map(|integrated| OwnedDistanceAxisCache {
        data: integrated,
        freq,
    })
}

fn find_distance_channel(shared: &SharedState) -> (Option<DistanceAxisCache>, bool) {
    let distance_names = ["distance", "lap distance", "distance driven"];
    let mut waiting_on_sources = false;

    for mc in &shared.math_channels {
        if normalized_name(&mc.name).as_str().eq_any(&distance_names)
            && let Some(data) = &mc.data
            && mc.freq > 0.0
            && let Some(scale) = distance_unit_to_meters(&mc.unit)
            && is_monotonic_non_decreasing(data)
        {
            return (
                Some(DistanceAxisCache {
                    data: scaled_samples(data, scale),
                    freq: mc.freq,
                    monotonic: true,
                }),
                false,
            );
        } else if normalized_name(&mc.name).as_str().eq_any(&distance_names) && mc.error.is_none() {
            waiting_on_sources = true;
        }
    }

    let Some(ld) = shared.ld_file.as_ref() else {
        return (None, waiting_on_sources);
    };
    for ch in &ld.channels {
        if normalized_name(&ch.name).as_str().eq_any(&distance_names)
            && ch.freq > 0.0
            && let Some(scale) = distance_unit_to_meters(&ch.unit)
        {
            if let Some(decoded) = shared.decoded_physical_channel_if_ready(ch.index) {
                if is_monotonic_non_decreasing(&decoded.data) {
                    return (
                        Some(DistanceAxisCache {
                            data: scaled_samples(&decoded.data, scale),
                            freq: ch.freq,
                            monotonic: true,
                        }),
                        false,
                    );
                }
            } else {
                shared.request_physical_channel_decode(ch.index);
                waiting_on_sources = true;
            }
        }
    }

    (None, waiting_on_sources)
}

/// Share the buffer when no unit conversion is needed.
fn scaled_samples(data: &Arc<[f64]>, scale: f64) -> Arc<[f64]> {
    if scale == 1.0 {
        Arc::clone(data)
    } else {
        data.iter().map(|v| v * scale).collect()
    }
}

fn find_distance_channel_in_ld(ld: &LdFile) -> Option<OwnedDistanceAxisCache> {
    let distance_names = ["distance", "lap distance", "distance driven"];
    for channel in &ld.channels {
        if normalized_name(&channel.name)
            .as_str()
            .eq_any(&distance_names)
            && channel.freq > 0.0
            && let Some(scale) = distance_unit_to_meters(&channel.unit)
            && let Some(data) = ld.read_channel_data(channel)
            && is_monotonic_non_decreasing(&data)
        {
            return Some(OwnedDistanceAxisCache {
                data: data.into_iter().map(|v| v * scale).collect(),
                freq: channel.freq,
            });
        }
    }
    None
}

type SpeedChannelLookup = Option<(Arc<[f64]>, f64, String)>;

fn find_speed_channel(shared: &SharedState) -> (SpeedChannelLookup, bool) {
    let speed_names = [
        "gps speed",
        "vehicle speed",
        "corr speed",
        "ground speed",
        "speed",
    ];
    let mut waiting_on_sources = false;

    for mc in &shared.math_channels {
        if normalized_name(&mc.name).as_str().eq_any(&speed_names)
            && let Some(data) = &mc.data
            && mc.freq > 0.0
        {
            return (Some((Arc::clone(data), mc.freq, mc.unit.clone())), false);
        } else if normalized_name(&mc.name).as_str().eq_any(&speed_names) && mc.error.is_none() {
            waiting_on_sources = true;
        }
    }

    let Some(ld) = shared.ld_file.as_ref() else {
        return (None, waiting_on_sources);
    };
    let ready = |ch: &i3rs_core::ChannelMeta| {
        if let Some(decoded) = shared.decoded_physical_channel_if_ready(ch.index) {
            Some((Arc::clone(&decoded.data), ch.freq, ch.unit.clone()))
        } else {
            shared.request_physical_channel_decode(ch.index);
            None
        }
    };
    // Wait for the selected source instead of caching whichever decode
    // happens to finish first.
    match corrected_speed_source(ld) {
        Some(SpeedSource::Single(ch)) => {
            let data = ready(ch);
            let waiting = data.is_none();
            (data, waiting)
        }
        Some(SpeedSource::FrontWheels(a, b)) => {
            if let (Some(a), Some(b)) = (ready(a), ready(b))
                && let Some((d, f)) =
                    i3rs_core::distance::fastest_speed((&a.0, a.1, &a.2), (&b.0, b.1, &b.2))
            {
                return (Some((Arc::from(d), f, "m/s".into())), false);
            }
            (None, true)
        }
        None => (None, waiting_on_sources),
    }
}

fn find_speed_channel_in_ld(ld: &LdFile) -> Option<(Vec<f64>, f64, String)> {
    i3rs_core::distance::corrected_speed_from_ld(ld).map(|(data, freq)| (data, freq, "m/s".into()))
}

fn normalized_name(name: &str) -> String {
    i3rs_core::normalize_channel_name(name)
        .replace('-', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
fn time_from_monotonic_axis(data: &[f64], freq: f64, axis_value: f64) -> Option<f64> {
    if freq == 0.0 || data.is_empty() || !is_monotonic_non_decreasing(data) {
        return None;
    }

    time_from_valid_axis(data, freq, axis_value)
}

fn time_from_valid_axis(data: &[f64], freq: f64, axis_value: f64) -> Option<f64> {
    let first = data.first().copied()?;
    let last = data.last().copied()?;
    let clamped = axis_value.clamp(first.min(last), first.max(last));
    let idx = data.partition_point(|v| *v < clamped);

    if idx == 0 {
        return Some(0.0);
    }
    if idx >= data.len() {
        return Some((data.len().saturating_sub(1)) as f64 / freq);
    }

    let x0 = data[idx - 1];
    let x1 = data[idx];
    let t0 = (idx - 1) as f64 / freq;
    let t1 = idx as f64 / freq;

    if (x1 - x0).abs() < f64::EPSILON {
        Some(t1)
    } else {
        Some(t0 + (clamped - x0) / (x1 - x0) * (t1 - t0))
    }
}

fn is_monotonic_non_decreasing(data: &[f64]) -> bool {
    const EPSILON: f64 = 1e-6;

    !data.is_empty()
        && data[0].is_finite()
        && data.windows(2).all(|pair| {
            let prev = pair[0];
            let next = pair[1];
            prev.is_finite() && next.is_finite() && next + EPSILON >= prev
        })
}

trait NormalizedNameExt {
    fn eq_any(&self, values: &[&str]) -> bool;
}

impl NormalizedNameExt for str {
    fn eq_any(&self, values: &[&str]) -> bool {
        values.contains(&self)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActiveGraphXAxis, GraphAxisFingerprint, GraphPanel, GraphRenderFingerprint,
        LapRenderFingerprint, MIN_TILE_HEIGHT, OverlaySource, PlotTransform, PlotXRange,
        SampleRange, display_transform_fingerprint, integrate_speed_series,
        is_monotonic_non_decreasing, overlay_axis_offset, time_from_monotonic_axis,
        visible_plot_points,
    };
    use crate::state::{ChannelId, PlottedChannel, YAxis};
    use i3rs_core::Lap;
    use std::sync::Arc;

    fn native_plot_points_for_range(
        data: &[f64],
        freq: f64,
        samples: SampleRange,
        axis: &ActiveGraphXAxis,
        x_range: PlotXRange,
        y_scale: f64,
        y_offset: f64,
    ) -> Vec<egui_plot::PlotPoint> {
        let transform = PlotTransform::y_only(y_scale, y_offset);
        visible_plot_points(data, freq, samples, axis, x_range, transform).collect()
    }

    /// Adding a graph has to shrink the existing tiles to make room rather than
    /// appending a tile and overflowing the panel; removing one has to give the
    /// space back.
    #[test]
    #[ignore = "requires local i2 comparison recording"]
    fn i2_recording_primary_and_external_distance_resume_after_missing_speed() {
        let ld = Arc::new(
            i3rs_core::LdFile::open(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../S1_#28299_20260508_174455_02.ld"
            ))
            .unwrap(),
        );
        let mut shared = crate::state::SharedState::new();
        shared.ld_file = Some(Arc::clone(&ld));
        for name in [
            "Lap Distance",
            "Vehicle Speed",
            "GPS Speed",
            "Wheel Speed Front Left",
            "Wheel Speed Front Right",
        ] {
            if let Some(ch) = ld.find_channel_by_name(name) {
                let data = ld.read_channel_data(ch).unwrap();
                let stats = crate::state::compute_channel_stats(&data);
                shared.store_decoded_physical_channel(ch.index, data, stats);
            }
        }
        let (primary, _) = super::derive_distance_axis_cache(&shared);
        let primary = primary.unwrap();
        let external = super::derive_distance_axis_cache_for_ld(&ld).unwrap();
        assert_eq!(primary.freq, external.freq);
        assert_eq!(&*primary.data, &external.data);
        assert!(primary.data.iter().all(|v| v.is_finite()));
        assert!(primary.data.windows(2).all(|p| p[1] >= p[0]));
        assert!((*primary.data.last().unwrap() - 89966.9479318924).abs() < 0.001);
        println!(
            "Integrated outing distance: {:.3} m",
            primary.data.last().unwrap()
        );
    }

    #[test]
    fn changing_the_tile_count_reflows_the_stack_to_fit() {
        let panel_height = 600.0;
        let mut panel = GraphPanel::new(0, "test");

        panel.ensure_tile_heights(3, panel_height);
        assert_eq!(panel.tile_heights, vec![200.0, 200.0, 200.0]);

        for count in [4, 3, 7, 2] {
            panel.ensure_tile_heights(count, panel_height);
            assert_eq!(panel.tile_heights.len(), count);
            let total: f32 = panel.tile_heights.iter().sum();
            assert!(
                (total - panel_height).abs() < 0.01,
                "{count} tiles should fill the panel, got {total} for {:?}",
                panel.tile_heights
            );
        }
    }

    /// Reflowing must not discard proportions the user set by dragging handles.
    #[test]
    fn reflow_preserves_user_dragged_proportions() {
        let panel_height = 600.0;
        let mut panel = GraphPanel::new(0, "test");
        panel.tile_heights = vec![300.0, 150.0, 150.0];

        panel.ensure_tile_heights(4, panel_height);

        let total: f32 = panel.tile_heights.iter().sum();
        assert!((total - panel_height).abs() < 0.01, "got {total}");
        // The first tile stayed twice the height of its two original neighbours.
        assert!(
            (panel.tile_heights[0] / panel.tile_heights[1] - 2.0).abs() < 0.01,
            "expected 2:1 ratio to survive, got {:?}",
            panel.tile_heights
        );
    }

    /// A tile already near the floor can't absorb its share of the shrink, so the
    /// height has to come from the tiles that do have slack. Scaling everything
    /// and then clamping would overflow the panel.
    #[test]
    fn a_tile_at_the_floor_does_not_push_the_stack_over() {
        let panel_height = 600.0;
        let mut panel = GraphPanel::new(0, "test");
        panel.tile_heights = vec![440.0, MIN_TILE_HEIGHT, MIN_TILE_HEIGHT];

        panel.ensure_tile_heights(4, panel_height);

        let total: f32 = panel.tile_heights.iter().sum();
        assert!(
            (total - panel_height).abs() < 0.01,
            "expected an exact fit, got {total} for {:?}",
            panel.tile_heights
        );
        assert!(
            panel.tile_heights.iter().all(|h| *h >= MIN_TILE_HEIGHT),
            "no tile may go under the floor, got {:?}",
            panel.tile_heights
        );
    }

    /// Past the point where every tile can hold its floor the stack scrolls
    /// instead, so heights stop shrinking.
    #[test]
    fn tiles_stop_shrinking_at_the_minimum_height() {
        let panel_height = 300.0;
        let mut panel = GraphPanel::new(0, "test");
        panel.ensure_tile_heights(10, panel_height);

        assert_eq!(panel.tile_heights.len(), 10);
        assert!(
            panel.tile_heights.iter().all(|h| *h >= MIN_TILE_HEIGHT),
            "no tile may go under the floor, got {:?}",
            panel.tile_heights
        );
    }

    /// A resize drag is zero-sum, so a stack that already fits stays fitting and
    /// `ensure_tile_heights` must leave dragged heights alone.
    #[test]
    fn unchanged_tile_count_preserves_dragged_heights() {
        let panel_height = 600.0;
        let mut panel = GraphPanel::new(0, "test");
        panel.ensure_tile_heights(3, panel_height);

        GraphPanel::apply_adjacent_tile_resize(&mut panel.tile_heights, 0, 50.0);
        assert_eq!(panel.tile_heights, vec![250.0, 150.0, 200.0]);

        let before = panel.tile_heights.clone();
        panel.ensure_tile_heights(3, panel_height);
        assert_eq!(
            panel.tile_heights, before,
            "an unchanged tile count must not disturb dragged heights"
        );
    }

    #[test]
    fn integrates_kmh_speed_into_distance() {
        let speed = vec![36.0, 36.0, 36.0];
        let distance = integrate_speed_series(&speed, 1.0, "km/h").unwrap();
        assert_eq!(distance, vec![0.0, 10.0, 20.0]);
    }

    #[test]
    fn distance_resumes_after_startup_and_mid_session_outages() {
        let speed = [f64::NAN, 36.0, 36.0, f64::NAN, 72.0, 72.0];
        let distance = integrate_speed_series(&speed, 1.0, "km/h").unwrap();
        assert_eq!(distance, [0.0, 0.0, 10.0, 10.0, 10.0, 30.0]);
        assert_eq!(time_from_monotonic_axis(&distance, 1.0, 20.0), Some(4.5));
    }

    #[test]
    fn distance_never_runs_backward_on_negative_speed_noise() {
        assert_eq!(
            integrate_speed_series(&[-1.0, 1.0, 1.0], 1.0, "m/s").unwrap(),
            [0.0, 0.5, 1.5]
        );
    }

    #[test]
    fn maps_distance_back_to_time() {
        let distance = vec![0.0, 10.0, 20.0, 30.0];
        let time = time_from_monotonic_axis(&distance, 2.0, 15.0).unwrap();
        assert!((time - 0.75).abs() < 1e-6);
    }

    #[test]
    fn zoom_between_samples_retains_edge_segments_on_distance_axis() {
        let points = native_plot_points_for_range(
            &[0.0, 10.0, 20.0, 30.0],
            1.0,
            SampleRange { start: 0, end: 4 },
            &ActiveGraphXAxis::distance(Arc::from(vec![0.0, 100.0, 200.0, 300.0]), 1.0),
            PlotXRange {
                min: 110.0,
                max: 190.0,
            },
            1.0,
            0.0,
        );
        assert_eq!(
            points.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>(),
            vec![(100.0, 10.0), (200.0, 20.0)]
        );
        let stationary = native_plot_points_for_range(
            &[0.0, 10.0, 20.0, 30.0, 40.0],
            1.0,
            SampleRange { start: 0, end: 5 },
            &ActiveGraphXAxis::distance(Arc::from(vec![0.0, 100.0, 100.0, 100.0, 200.0]), 1.0),
            PlotXRange {
                min: 100.0,
                max: 100.0,
            },
            1.0,
            0.0,
        );
        assert_eq!(
            stationary
                .iter()
                .filter(|p| p.x == 100.0)
                .map(|p| p.y)
                .collect::<Vec<_>>(),
            vec![10.0, 20.0, 30.0]
        );
    }

    #[test]
    fn dense_graph_retains_spike_time_gap_and_display_units() {
        let mut data = vec![0.0; 20_000];
        data[10_001] = 100.0;
        data[10_002] = f64::NAN;
        let mut channel = sample_channel(Arc::from(data));
        channel.display_scale = 1.8;
        channel.display_offset = 32.0;
        let ctx = egui::Context::default();
        for full_resolution in [false, true] {
            let mut cache = std::collections::HashMap::new();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 300.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        egui_plot::Plot::new("dense regression")
                            .default_x_bounds(0.0, 200.0)
                            .show(ui, |plot_ui| {
                                plot_ui.set_plot_bounds_x(0.0..=200.0);
                                GraphPanel::draw_channels(
                                    plot_ui,
                                    &[&channel],
                                    &std::collections::HashMap::from([(channel.channel_id, 100.0)]),
                                    &ActiveGraphXAxis::Time,
                                    full_resolution,
                                    &mut cache,
                                );
                            });
                    });
                },
            );
            // Headless test: there is no GPU texture manager to consume these updates.
            output.textures_delta.clear();
            let points = &cache[&channel.channel_id].plot_points;
            if full_resolution {
                assert_eq!(points.len(), 20_000);
                assert_eq!((points[10_001].x, points[10_001].y), (100.01, 212.0));
                assert!(points[10_002].y.is_nan());
                assert_eq!(points[10_003].y, 32.0);
            } else {
                assert!(points.len() <= 4 * 600);
                let spike = points
                    .iter()
                    .position(|p| p.x == 100.01 && p.y == 212.0)
                    .expect("spike retained");
                assert!(points[spike + 1].y.is_nan());
                assert_eq!(points[spike + 2].y, 32.0);
            }
        }
    }

    #[test]
    fn dense_lap_overlay_retains_samples_and_both_axis_transforms() {
        let data: Arc<[f64]> = Arc::from(vec![10.0; 20_000]);
        let ctx = egui::Context::default();
        let key = super::LapRenderCacheKey::Reference(ChannelId::Physical(0));
        let lap = Lap {
            number: 1,
            name: "test".into(),
            start_time: 10.0,
            end_time: 150.0,
        };
        for full_resolution in [false, true] {
            let mut cache = std::collections::HashMap::new();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 300.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        egui_plot::Plot::new("overlay regression")
                            .default_x_bounds(0.0, 300.0)
                            .show(ui, |plot_ui| {
                                plot_ui.set_plot_bounds_x(0.0..=300.0);
                                super::ensure_lap_series_cache(
                                    plot_ui,
                                    &mut cache,
                                    key,
                                    super::LapSeriesRenderParams {
                                        full_resolution,
                                        data: &data,
                                        freq: 100.0,
                                        lap: &lap,
                                        axis: &ActiveGraphXAxis::Time,
                                        transform: super::PlotTransform {
                                            origin_axis: 10.0,
                                            x_scale: 2.0,
                                            x_offset: 3.0,
                                            y_scale: 1.8,
                                            y_offset: 32.0,
                                        },
                                    },
                                );
                            });
                    });
                },
            );
            output.textures_delta.clear();
            let points = &cache[&key].plot_points;
            if full_resolution {
                assert_eq!(points.len(), 14_001);
                assert!((points[1].x - 3.02).abs() < 1e-10);
            } else {
                assert!(points.len() <= 4 * 600);
            }
            assert_eq!((points[0].x, points[0].y), (3.0, 50.0));
            assert_eq!(points.last().unwrap().x, 283.0);
            assert!(points.iter().all(|p| p.y == 50.0));
        }
    }

    #[test]
    fn overview_reduction_and_native_override_update_both_render_caches() {
        let mut data = vec![0.0; 200_000];
        data[12_345] = 1000.0;
        data[12_346] = f64::NAN;
        let channel = sample_channel(Arc::from(data));
        let mut cache = std::collections::HashMap::new();
        let mut lap_cache = std::collections::HashMap::new();
        let key = super::LapRenderCacheKey::Reference(channel.channel_id);
        let lap = Lap {
            number: 1,
            name: "long".into(),
            start_time: 0.,
            end_time: 1999.99,
        };
        let ctx = egui::Context::default();
        for full_resolution in [false, true, false] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600., 300.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        egui_plot::Plot::new("overview toggle")
                            .default_x_bounds(0., 2000.)
                            .show(ui, |plot_ui| {
                                GraphPanel::draw_channels(
                                    plot_ui,
                                    &[&channel],
                                    &std::collections::HashMap::from([(channel.channel_id, 100.0)]),
                                    &ActiveGraphXAxis::Time,
                                    full_resolution,
                                    &mut cache,
                                );
                                super::ensure_lap_series_cache(
                                    plot_ui,
                                    &mut lap_cache,
                                    key,
                                    super::LapSeriesRenderParams {
                                        full_resolution,
                                        data: &channel.data,
                                        freq: 100.0,
                                        lap: &lap,
                                        axis: &ActiveGraphXAxis::Time,
                                        transform: super::PlotTransform {
                                            origin_axis: 0.,
                                            x_scale: 1.,
                                            x_offset: 0.,
                                            y_scale: 1.,
                                            y_offset: 0.,
                                        },
                                    },
                                );
                            });
                    });
                },
            );
            output.textures_delta.clear();
            for points in [
                &cache[&channel.channel_id].plot_points,
                &lap_cache[&key].plot_points,
            ] {
                if full_resolution {
                    assert_eq!(points.len(), 200_000);
                } else {
                    assert!(points.len() < 10_000);
                }
                assert!(points.iter().any(|p| p.x == 123.45 && p.y == 1000.));
                assert!(points.iter().any(|p| p.x == 123.46 && p.y.is_nan()));
            }
        }
    }

    /// CPU plot + tessellation measurement; intentionally no CI time threshold.
    /// Run with --release --ignored --nocapture --test-threads=1.
    #[test]
    #[ignore = "requires local recording; manual release performance measurement"]
    fn native_sampling_render_benchmark() {
        use std::time::Instant;
        let ld = i3rs_core::LdFile::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../S1_#28299_20260508_174455_02.ld"
        ))
        .unwrap();
        let mut channels = ld
            .channels
            .iter()
            .filter(|ch| ch.freq > 0.0)
            .collect::<Vec<_>>();
        channels.sort_by(|a, b| b.freq.total_cmp(&a.freq));
        let channels = channels
            .into_iter()
            .take(6)
            .map(|ch| {
                println!("benchmark channel: {} @ {} Hz", ch.name, ch.freq);
                (ld.read_channel_data(ch).unwrap(), ch.freq)
            })
            .collect::<Vec<_>>();
        for duration in [134.114, ld.duration_secs()] {
            for mode in ["reduced", "native", "adaptive"] {
                let native = mode != "reduced";
                let prep = Instant::now();
                let series = channels
                    .iter()
                    .map(|(data, freq)| {
                        let end = ((duration * *freq).ceil() as usize).min(data.len());
                        if native {
                            let axis = ActiveGraphXAxis::Time;
                            let points = visible_plot_points(
                                data,
                                *freq,
                                SampleRange { start: 0, end },
                                &axis,
                                PlotXRange {
                                    min: 0.0,
                                    max: duration,
                                },
                                PlotTransform::y_only(1.0, 0.0),
                            );
                            if mode == "adaptive" {
                                super::display_trace_points(points, 0.0, duration, 1200)
                            } else {
                                points.collect()
                            }
                        } else {
                            i3rs_core::downsample_minmax(&data[..end], *freq, 0, 1200)
                                .into_iter()
                                .map(|p| egui_plot::PlotPoint::new(p.time, (p.min + p.max) / 2.0))
                                .collect()
                        }
                    })
                    .collect::<Vec<_>>();
                let prep_ms = prep.elapsed().as_secs_f64() * 1000.;
                let ctx = egui::Context::default();
                let mut times = Vec::new();
                for frame in 0..30 {
                    let start = Instant::now();
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(1200., 800.),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            egui::CentralPanel::default().show(ui, |ui| {
                                egui_plot::Plot::new("benchmark").show(ui, |plot_ui| {
                                    plot_ui.set_plot_bounds_x(0.0..=duration);
                                    for points in &series {
                                        for segment in
                                            points.split(|p| !p.y.is_finite() || !p.x.is_finite())
                                        {
                                            if !segment.is_empty() {
                                                plot_ui.line(egui_plot::Line::new(
                                                    "",
                                                    egui_plot::PlotPoints::Borrowed(segment),
                                                ));
                                            }
                                        }
                                    }
                                });
                            });
                        },
                    );
                    // This benchmark measures CPU drawing, without a GPU texture manager.
                    output.textures_delta.clear();
                    std::hint::black_box(ctx.tessellate(output.shapes, output.pixels_per_point));
                    if frame >= 5 {
                        times.push(start.elapsed().as_secs_f64() * 1000.);
                    }
                }
                times.sort_by(f64::total_cmp);
                println!(
                    "duration={duration:.3}s mode={mode} points={} prep={prep_ms:.3}ms CPU p50={:.3}ms p95={:.3}ms",
                    series.iter().map(Vec::len).sum::<usize>(),
                    times[times.len() / 2],
                    times[times.len() * 95 / 100]
                );
            }
        }
    }

    #[test]
    fn native_plot_points_preserve_short_enum_events() {
        let points = native_plot_points_for_range(
            &[0.0, 1.0, 1.0, 0.0],
            10.0,
            SampleRange { start: 0, end: 4 },
            &ActiveGraphXAxis::Time,
            PlotXRange { min: 0.0, max: 1.0 },
            1.0,
            0.0,
        );

        assert_eq!(points.len(), 4);
        assert!(points.iter().any(|point| point.y == 1.0));
    }

    #[test]
    fn rejects_non_monotonic_distance_axis() {
        let distance = vec![0.0, 10.0, 5.0, 15.0];
        assert!(!is_monotonic_non_decreasing(&distance));
        assert!(time_from_monotonic_axis(&distance, 1.0, 7.0).is_none());
        let non_mono = ActiveGraphXAxis::distance(Arc::from(distance), 1.0);
        assert!(non_mono.time_from_axis_value(7.0, 4.0).is_none());
        let mono = ActiveGraphXAxis::distance(Arc::from(vec![0.0, 10.0, 20.0, 30.0]), 2.0);
        assert_eq!(
            mono.time_from_axis_value(15.0, 2.0),
            time_from_monotonic_axis(&[0.0, 10.0, 20.0, 30.0], 2.0, 15.0)
        );
    }

    #[test]
    fn legend_stats_cache_reuses_entries_and_invalidates_on_range_or_data_change() {
        let mut cache = std::collections::HashMap::new();
        let labels = std::collections::HashMap::new();
        let pc = sample_channel(Arc::from(vec![1.0, 3.0, 5.0, 9.0]));
        let s1 = GraphPanel::display_stats_for_time_range(
            &pc,
            "Speed",
            &labels,
            1.0,
            Some((0.0, 2.0)),
            &mut cache,
        )
        .unwrap();
        assert_eq!((s1.min, s1.max, s1.avg), (1.0, 5.0, 3.0));
        let fp1 = cache[&pc.channel_id].fingerprint;

        // Same inputs keep the exact cached fingerprint and stats.
        let s2 = GraphPanel::display_stats_for_time_range(
            &pc,
            "Speed",
            &labels,
            1.0,
            Some((0.0, 2.0)),
            &mut cache,
        )
        .unwrap();
        assert_eq!((s2.min, s2.max, s2.avg), (1.0, 5.0, 3.0));
        assert_eq!(cache[&pc.channel_id].fingerprint, fp1);

        // Changing visible range refreshes stats.
        let s3 = GraphPanel::display_stats_for_time_range(
            &pc,
            "Speed",
            &labels,
            1.0,
            Some((1.0, 3.0)),
            &mut cache,
        )
        .unwrap();
        assert_eq!((s3.min, s3.max, s3.avg), (3.0, 9.0, 17.0 / 3.0));
        assert_ne!(cache[&pc.channel_id].fingerprint, fp1);

        // Changing backing buffer refreshes stats even with identical range/length.
        let pc2 = sample_channel(Arc::from(vec![10.0, 20.0, 30.0, 40.0]));
        let s4 = GraphPanel::display_stats_for_time_range(
            &pc2,
            "Speed",
            &labels,
            1.0,
            Some((1.0, 3.0)),
            &mut cache,
        )
        .unwrap();
        assert_eq!((s4.min, s4.max, s4.avg), (20.0, 40.0, 30.0));
    }

    #[test]
    fn converts_overlay_offset_into_distance_units() {
        let lap = Lap {
            number: 1,
            name: "Lap 1".into(),
            start_time: 5.0,
            end_time: 8.0,
        };
        let axis = ActiveGraphXAxis::distance(
            Arc::from(vec![0.0, 10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0]),
            1.0,
        );

        assert!((overlay_axis_offset(&axis, &lap, 8.0, 1.0) - 10.0).abs() < 1e-6);
        assert!((overlay_axis_offset(&axis, &lap, 8.0, -1.0) + 10.0).abs() < 1e-6);
    }

    fn sample_channel(data: Arc<[f64]>) -> PlottedChannel {
        PlottedChannel {
            channel_id: ChannelId::Physical(0),
            color: egui::Color32::WHITE,
            data,
            tile_group: 0,
            y_axis: YAxis::Left,
            display_scale: 1.0,
            display_offset: 0.0,
            display_unit: None,
            math_id: None,
            requested_reference: None,
            portable_source_unit: None,
            recording_display_base: None,
            math_display_signature: None,
            scale_mode: crate::state::ScaleMode::Auto,
            manual_min: 0.0,
            manual_max: 1.0,
            cached_min: 0.0,
            cached_max: 1.0,
            cached_avg: 0.5,
        }
    }

    #[test]
    fn graph_render_fingerprint_invalidates_for_zoom_transform_and_data_replacement() {
        let channel = sample_channel(Arc::from(vec![0.0, 1.0, 2.0]));
        let base = GraphRenderFingerprint {
            pixel_columns: 320,
            freq: 10.0,
            data_ptr: channel.data.as_ptr() as usize,
            data_len: channel.data.len(),
            x_bounds: (0.0f64.to_bits(), 5.0f64.to_bits()),
            axis: GraphAxisFingerprint::Time,
            transform: display_transform_fingerprint(&channel),
        };

        let zoom_changed = GraphRenderFingerprint {
            x_bounds: (1.0f64.to_bits(), 6.0f64.to_bits()),
            ..base.clone()
        };
        assert!(base != zoom_changed);
        assert!(
            base != GraphRenderFingerprint {
                pixel_columns: 640,
                ..base.clone()
            }
        );
        assert!(
            base != GraphRenderFingerprint {
                freq: 20.0,
                ..base.clone()
            }
        );

        let mut transformed_channel = sample_channel(Arc::from(vec![0.0, 1.0, 2.0]));
        transformed_channel.display_scale = 2.0;
        let transform_changed = GraphRenderFingerprint {
            transform: display_transform_fingerprint(&transformed_channel),
            ..base.clone()
        };
        assert!(base != transform_changed);

        let replaced_channel = sample_channel(Arc::from(vec![0.0, 1.0, 2.0]));
        let replacement_changed = GraphRenderFingerprint {
            data_ptr: replaced_channel.data.as_ptr() as usize,
            ..base
        };
        assert!(transform_changed != replacement_changed);
    }

    #[test]
    fn lap_render_fingerprint_invalidates_for_zoom_and_overlay_offset() {
        let base = LapRenderFingerprint {
            pixel_columns: 320,
            freq: 10.0,
            data_ptr: 11,
            data_len: 64,
            lap_bounds: (1.0f64.to_bits(), 2.0f64.to_bits()),
            x_bounds: (0.0f64.to_bits(), 10.0f64.to_bits()),
            axis: GraphAxisFingerprint::Time,
            origin_axis_bits: 0.0f64.to_bits(),
            x_scale_bits: 1.0f64.to_bits(),
            x_offset_bits: 0.0f64.to_bits(),
            transform: super::DisplayTransformFingerprint {
                scale_bits: 1.0f64.to_bits(),
                offset_bits: 0.0f64.to_bits(),
                unit: None,
            },
        };

        let zoom_changed = LapRenderFingerprint {
            x_bounds: (2.0f64.to_bits(), 12.0f64.to_bits()),
            ..base.clone()
        };
        let offset_changed = LapRenderFingerprint {
            x_offset_bits: 5.0f64.to_bits(),
            ..base.clone()
        };

        assert!(base != zoom_changed);
        assert!(base != offset_changed);
    }

    #[test]
    fn automatic_y_range_gets_headroom() {
        let channel = sample_channel(Arc::from(vec![0.0, 1.0]));

        let range = GraphPanel::compute_y_range(&[&channel]).unwrap();

        assert!((range.0 + 0.05).abs() < 1e-9);
        assert!((range.1 - 1.05).abs() < 1e-9);
    }

    #[test]
    fn manual_y_range_remains_exact() {
        let mut channel = sample_channel(Arc::from(vec![0.0, 1.0]));
        channel.scale_mode = crate::state::ScaleMode::Manual;
        channel.manual_min = -10.0;
        channel.manual_max = 20.0;

        let range = GraphPanel::compute_y_range(&[&channel]).unwrap();

        assert_eq!(range, (-10.0, 20.0));
    }

    #[test]
    fn mixed_y_range_only_pads_automatic_extrema() {
        let mut automatic = sample_channel(Arc::from(vec![-2.0, 0.5]));
        automatic.cached_min = -2.0;
        automatic.cached_max = 0.5;
        let mut manual = sample_channel(Arc::from(vec![0.0, 1.0]));
        manual.scale_mode = crate::state::ScaleMode::Manual;
        manual.manual_min = 0.0;
        manual.manual_max = 1.0;

        let range = GraphPanel::compute_y_range(&[&automatic, &manual]).unwrap();

        assert!((range.0 + 2.15).abs() < 1e-9);
        assert_eq!(range.1, 1.0);
    }

    #[test]
    fn reset_for_new_session_clears_all_render_caches() {
        let mut panel = GraphPanel::new(7, "Graph");
        panel.render_cache.insert(
            ChannelId::Physical(0),
            super::GraphRenderCacheEntry {
                fingerprint: GraphRenderFingerprint {
                    pixel_columns: 320,
                    freq: 10.0,
                    data_ptr: 1,
                    data_len: 2,
                    x_bounds: (0, 1),
                    axis: GraphAxisFingerprint::Time,
                    transform: super::DisplayTransformFingerprint {
                        scale_bits: 1.0f64.to_bits(),
                        offset_bits: 0.0f64.to_bits(),
                        unit: None,
                    },
                },
                plot_points: Vec::new(),
            },
        );
        panel.lap_render_cache.insert(
            super::LapRenderCacheKey::Overlay {
                channel_id: ChannelId::Physical(0),
                overlay_idx: 0,
            },
            super::LapRenderCacheEntry {
                fingerprint: LapRenderFingerprint {
                    pixel_columns: 320,
                    freq: 10.0,
                    data_ptr: 1,
                    data_len: 2,
                    lap_bounds: (0, 1),
                    x_bounds: (0, 1),
                    axis: GraphAxisFingerprint::Time,
                    origin_axis_bits: 0,
                    x_scale_bits: 0,
                    x_offset_bits: 0,
                    transform: super::DisplayTransformFingerprint {
                        scale_bits: 1,
                        offset_bits: 0,
                        unit: None,
                    },
                },
                plot_points: Vec::new(),
            },
        );
        panel.lap_overlays.push(super::LapOverlay {
            alignment_valid: false,
            gps_align: false,
            visible: true,
            color: None,
            source: OverlaySource::MainSession,
            lap_idx: 0,
            manual_offset: 0.0,
            stretch_to_reference: false,
        });

        panel.reset_for_new_main_session();

        assert!(panel.render_cache.is_empty());
        assert!(panel.lap_render_cache.is_empty());
        assert!(panel.lap_overlays.is_empty());
    }
}

#[cfg(test)]
mod comparison_contract_tests {
    use super::*;
    #[test]
    fn overlay_controls_wrap_without_expanding_a_narrow_panel() {
        let mut shared = SharedState::new();
        shared.laps = vec![lap(0., 10.), lap(10., 20.)];
        shared.selected_lap = Some(1);
        let mut graph = GraphPanel::new(1, "Narrow");
        graph.reference_lap = Some(0);
        graph.lap_overlays.push(LapOverlay {
            alignment_valid: false,
            gps_align: false,
            visible: true,
            color: None,
            source: OverlaySource::MainSession,
            lap_idx: 1,
            manual_offset: 0.,
            stretch_to_reference: false,
        });
        let context = egui::Context::default();
        for _ in 0..2 {
            let mut output = context.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640., 800.),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let width = ui.available_width();
                        graph.show_toolbar(ui, &mut shared);
                        assert!(
                            ui.min_rect().width() <= width + 1.,
                            "toolbar width {} exceeds panel {width}",
                            ui.min_rect().width()
                        );
                    });
                },
            );
            output.textures_delta.clear();
        }
    }
    fn lap(start: f64, end: f64) -> Lap {
        Lap {
            number: 1,
            name: "Test".into(),
            start_time: start,
            end_time: end,
        }
    }
    #[test]
    fn variance_matches_distance_alignment_with_offset_and_stretch() {
        let main_axis = ActiveGraphXAxis::distance(
            Arc::from((0..=20).map(|i| i as f64 * 10.).collect::<Vec<_>>()),
            1.0,
        );
        let slow_axis = ActiveGraphXAxis::distance(
            Arc::from((0..=20).map(|i| i as f64 * 5.).collect::<Vec<_>>()),
            1.0,
        );
        let main = lap(0., 10.);
        let slow = lap(0., 20.);
        let mut overlay = LapOverlay {
            alignment_valid: false,
            gps_align: false,
            source: OverlaySource::MainSession,
            lap_idx: 0,
            visible: true,
            color: None,
            manual_offset: 0.,
            stretch_to_reference: false,
        };
        let curve = time_variance_curve(&main_axis, &main, 20., &slow_axis, &slow, 20., &overlay);
        assert_eq!(curve.first(), Some(&[0., 0.]));
        assert_eq!(curve.last(), Some(&[100., 10.]));
        overlay.manual_offset = 2.;
        let shifted = time_variance_curve(&main_axis, &main, 20., &slow_axis, &slow, 20., &overlay);
        assert_eq!(shifted.last(), Some(&[100., 8.]));
        overlay.manual_offset = 0.;
        overlay.stretch_to_reference = true;
        let short = lap(0., 10.);
        let stretched =
            time_variance_curve(&main_axis, &main, 20., &slow_axis, &short, 20., &overlay);
        assert!(stretched.iter().all(|p| p[1].abs() < 1e-10));
    }
}

#[cfg(test)]
mod shared_view_tests {
    use super::*;
    #[test]
    fn graphs_share_comparisons_without_publishing_overview_zoom() {
        let mut shared = SharedState::new();
        let ld = Arc::new(
            LdFile::open(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test_data/VIR_LAP.ld"
            ))
            .unwrap(),
        );
        shared.data_duration = Some(ld.duration_secs());
        shared.laps = detect_laps(&ld);
        let idx = ld.find_channel_by_name("Engine Speed").unwrap().index;
        let data = ld.read_channel_data(&ld.channels[idx]).unwrap();
        shared.decoded_channel_cache.borrow_mut().insert(
            idx,
            Arc::new(crate::state::DecodedChannel {
                stats: crate::state::compute_channel_stats(&data),
                data: Arc::from(data),
            }),
        );
        shared.ld_file = Some(ld);
        shared.zoom_range = Some((10., 20.));
        shared.comparisons.main_lap = Some(1);
        shared.comparisons.overlays.push(LapOverlay {
            alignment_valid: false,
            gps_align: false,
            source: OverlaySource::MainSession,
            lap_idx: 0,
            manual_offset: 0.,
            stretch_to_reference: false,
            visible: true,
            color: None,
        });
        let mut graph = GraphPanel::new(1, "Overview");
        graph.add_channel(ChannelId::Physical(idx), &shared);
        graph.view.mode = crate::comparison::ViewMode::Overview;
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| graph.ui(ui, &mut shared));
        });
        output.textures_delta.clear();
        assert_eq!(shared.zoom_range, Some((10., 20.)));
        assert_eq!(shared.comparisons.main_lap, Some(1));
        assert_eq!(shared.comparisons.overlays.len(), 1);
        assert!(graph.lap_overlays.is_empty());
        assert!(graph.reference_lap.is_none());
    }
}

pub(crate) fn gps_alignment_offset(
    shared: &SharedState,
    sessions: &mut [OverlaySession],
    overlay: &LapOverlay,
    main: Option<usize>,
) -> Result<Option<f64>, String> {
    let main_lap = main
        .and_then(|i| shared.laps.get(i))
        .ok_or("Select a Main range for GPS alignment")?;
    let reference = "GPS Time";
    let id = shared
        .resolve_slot(reference, false)
        .ok_or("GPS Time unavailable in Main; configure a W02 alias to a seconds clock channel")?;
    let pc = create_plotted_channel(id, shared, 0).ok_or("GPS Time unavailable in Main")?;
    let info = crate::panels::utils::build_plotted_channel_info(&pc, shared);
    let unit = crate::panels::utils::resolve_channel_meta(id, shared).1;
    let (scale, offset) = i3rs_core::channels::unit_transform(&unit, "s")
        .map_err(|_| "GPS Time must have time units (seconds or milliseconds)")?;
    let Some(main_clock) = i3rs_core::sample_at_time(&info.data, info.freq, main_lap.start_time)
        .map(|v| v * scale + offset)
        .filter(|v| v.is_finite())
    else {
        return Ok(None);
    };
    let (source_clock, same_date) = match overlay.source {
        OverlaySource::MainSession => {
            let lap = shared
                .laps
                .get(overlay.lap_idx)
                .ok_or("Overlay range unavailable")?;
            (
                i3rs_core::sample_at_time(&info.data, info.freq, lap.start_time)
                    .map(|v| v * scale + offset),
                true,
            )
        }
        OverlaySource::External(i) => {
            let session = sessions.get_mut(i).ok_or("Overlay recording unavailable")?;
            let context = crate::comparison::recording_context_from_path(
                shared,
                session.ld_file.clone(),
                &session.path,
            );
            if matches!(
                context.resolve_analysis_reference(reference),
                i3rs_core::ChannelResolution::Unresolved { .. }
            ) {
                return Err(
                    "GPS Time unavailable in Overlay; configure its recording alias".into(),
                );
            }
            let same_date = shared.ld_file.as_ref().is_some_and(|ld| {
                !ld.session.date.is_empty() && ld.session.date == session.ld_file.session.date
            });
            let lap = session
                .laps
                .get(overlay.lap_idx)
                .ok_or("Overlay range unavailable")?
                .clone();
            let Some((data, hz)) = resolve_recording_channel(session, shared, reference, "s")
            else {
                if let Some(error) = session.failures.get("GPS Time:s") {
                    return Err(error.clone());
                }
                return Ok(None);
            };
            (
                i3rs_core::sample_at_time(&data, hz, lap.start_time),
                same_date,
            )
        }
    };
    let Some(source_clock) = source_clock.filter(|v| v.is_finite()) else {
        return Err("GPS clock has a missing value at the range start".into());
    };
    if main_clock < 86400. && source_clock < 86400. && !same_date {
        return Err("Time-of-day GPS clocks require matching recording dates; use an epoch clock for different dates".into());
    }
    Ok(Some(source_clock - main_clock))
}

#[cfg(test)]
mod gps_clock_tests {
    use super::*;
    #[test]
    fn gps_clock_uses_raw_seconds_and_reports_missing_clocks() {
        let mut shared = SharedState::new();
        shared.data_duration = Some(20.);
        shared.laps = vec![
            Lap {
                number: 0,
                name: "Main".into(),
                start_time: 0.,
                end_time: 10.,
            },
            Lap {
                number: 1,
                name: "Overlay".into(),
                start_time: 10.,
                end_time: 20.,
            },
        ];
        let overlay = LapOverlay {
            alignment_valid: false,
            gps_align: true,
            visible: true,
            color: None,
            source: OverlaySource::MainSession,
            lap_idx: 1,
            manual_offset: 0.,
            stretch_to_reference: false,
        };
        assert!(gps_alignment_offset(&shared, &mut [], &overlay, Some(0)).is_err());
        let mut clock =
            shared.create_math_channel_def("GPS Time".into(), "0".into(), "ms".into(), 0);
        clock.freq = 1.0;
        clock.data = Some(Arc::from(
            (0..=20)
                .map(|i| 100_000_000. + 1000. * i as f64)
                .collect::<Vec<_>>(),
        ));
        shared.math_channels.push(clock);
        assert_eq!(
            gps_alignment_offset(&shared, &mut [], &overlay, Some(0)).unwrap(),
            Some(10.)
        );
        shared.math_channels[0].unit = "rpm".into();
        assert!(gps_alignment_offset(&shared, &mut [], &overlay, Some(0)).is_err());
    }
}

#[cfg(test)]
mod live_variance_tests {
    use super::*;
    #[test]
    #[ignore = "requires local May 8 reference recording"]
    fn i2_lap_three_four_variance_reference() {
        let ld = LdFile::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../S1_#28299_20260508_174455_02.ld"
        ))
        .unwrap();
        let laps = detect_laps(&ld);
        let corrected =
            i3rs_core::corrections::build_corrected_recording(&ld, &Default::default(), &laps)
                .unwrap();
        let (data, freq) = corrected.distance.unwrap();
        let axis = ActiveGraphXAxis::distance(Arc::from(data), freq);
        let overlay = LapOverlay {
            alignment_valid: true,
            gps_align: false,
            visible: true,
            color: None,
            source: OverlaySource::MainSession,
            lap_idx: 4,
            manual_offset: 0.,
            stretch_to_reference: false,
        };
        let curve = time_variance_curve(
            &axis,
            &laps[3],
            ld.duration_secs(),
            &axis,
            &laps[4],
            ld.duration_secs(),
            &overlay,
        );
        // i2 Standard 1.1.4.457, Main Lap 3 / Overlay Lap 4, no offset or
        // stretch. Distances are rounded to metres in the status bar. Allow one
        // native 20 Hz distance interval (50 ms), not pixel/display precision.
        for (distance, expected) in [
            (975., -3.129),
            (2626., -2.377),
            (3909., -2.894),
            (4276., -4.932),
        ] {
            let point = curve
                .iter()
                .min_by(|a, b| (a[0] - distance).abs().total_cmp(&(b[0] - distance).abs()))
                .unwrap();
            assert!(
                (point[1] - expected).abs() < 0.050,
                "at {distance} m: i3rs {} s, i2 {expected} s",
                point[1]
            );
        }
        let min = curve.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
        let max = curve.iter().map(|p| p[1]).fold(f64::NEG_INFINITY, f64::max);
        assert!((min - -5.459).abs() < 0.050);
        assert!((max - 0.015).abs() < 0.050);
    }
}
