//! Track map panel: GPS track visualization with rainbow coloring and sector editing.

use std::sync::Arc;

use eframe::egui;
use egui_plot::{Line, MarkerShape, Plot, PlotPoint, PlotPoints, Points};
use i3rs_core::{
    Sector, SectorTime, TrackData, compute_color_map, compute_sector_times,
    find_nearest_sample_in_range,
};

use i3rs_core::Lap;

use super::utils::{
    DisplayTransformFingerprint, create_plotted_channel, display_transform_fingerprint,
    resolve_plotted_channel_display_meta,
};
use crate::state::{CHANNEL_COLORS, ChannelId, PlottedChannel, SharedState};

pub struct TrackMapPanel {
    pub id: u64,
    pub title: String,
    pub section_times_only: bool,
    pub show_annotations: bool,
    pub annotation_settings: i3rs_core::annotations::AnnotationSettings,
    section_count: usize,
    trend_sector: usize,
    status: Option<String>,
    track_data: Option<Arc<TrackData>>,
    /// Channel index for rainbow coloring (None = solid color).
    pub color_channel_idx: Option<usize>,
    pub requested_color: Option<String>,
    /// Cached per-sample RGBA colors.
    cached_colors: Option<Arc<[[u8; 4]]>>,
    cached_color_range: Option<(f64, f64)>,
    color_channel_name: String,
    editing_sectors: bool,
    pending_sector_start: Option<usize>,
    /// Cached sector time report (invalidated when sectors/laps change).
    cached_sector_times: Option<CachedSectorReport>,
    /// Fingerprint for track/color cache invalidation.
    cache_fingerprint: Option<(usize, Option<usize>)>,
    track_line_cache: Option<CachedTrackLine>,
    viewport_line_cache: Option<CachedViewportTrackLines>,
    cursor_marker_cache: Option<CachedTrackMarker>,
    sector_marker_cache: Option<CachedSectorMarkers>,
    annotation_cache: Option<CachedAnnotations>,
    /// Search filter for the color channel dropdown.
    color_filter: String,
    /// Whether this panel is currently in a popped-out OS window.
    pub is_popped_out: bool,
    pub window: crate::workspace::WorksheetWindow,
    /// Set by the "Pop Out" button; consumed by App to move panel to its own window.
    pub pop_out_requested: bool,
    /// Set by the "Dock" button or window close; consumed by App to move panel back to dock.
    pub dock_requested: bool,
    /// Worksheet index this track map belongs to when docked.
    pub home_worksheet: usize,
}

struct CachedSectorReport {
    sectors: Vec<Sector>,
    laps: Vec<(u64, u64)>,
    times: Vec<Vec<SectorTime>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TrackLineFingerprint {
    track_ptr: usize,
    track_len: usize,
    colors_ptr: usize,
    colors_len: usize,
    sample_range: (usize, usize),
}

struct CachedTrackLine {
    fingerprint: TrackLineFingerprint,
    bounds: Option<([f64; 2], [f64; 2])>,
    solid_segments: Vec<Vec<PlotPoint>>,
    colored_segments: Vec<CachedColoredTrackRun>,
    total_solid_points: usize,
    total_colored_points: usize,
}

struct CachedColoredTrackRun {
    color: egui::Color32,
    points: Vec<PlotPoint>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ViewportTrackFingerprint {
    line: TrackLineFingerprint,
    bounds_bits: [u64; 4],
    width_px: usize,
    height_px: usize,
}

struct CachedViewportTrackLines {
    fingerprint: ViewportTrackFingerprint,
    solid_segments: Vec<Vec<PlotPoint>>,
    colored_segments: Vec<CachedColoredTrackRun>,
}

const TRACK_VIEWPORT_RUN_THRESHOLD: usize = 256;
const TRACK_VIEWPORT_POINT_THRESHOLD: usize = 4_000;
const TRACK_MAX_GRID_DIM: usize = 1_024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct TrackMarkerFingerprint {
    track_ptr: usize,
    track_len: usize,
    sample_idx: usize,
}

struct CachedTrackMarker {
    fingerprint: TrackMarkerFingerprint,
    points: [PlotPoint; 1],
}

#[derive(Clone, PartialEq, Eq)]
struct SectorMarkersFingerprint {
    track_ptr: usize,
    track_len: usize,
    sectors: Vec<Sector>,
}

struct CachedSectorMarkers {
    fingerprint: SectorMarkersFingerprint,
    markers: Vec<CachedSectorMarker>,
}

struct CachedSectorMarker {
    name: String,
    color: egui::Color32,
    points: [PlotPoint; 1],
}

impl TrackMapPanel {
    pub fn new(id: u64, title: impl Into<String>) -> Self {
        Self {
            id,
            title: title.into(),
            section_times_only: false,
            show_annotations: true,
            annotation_settings: Default::default(),
            section_count: 4,
            trend_sector: 0,
            status: None,
            track_data: None,
            color_channel_idx: None,
            requested_color: None,
            cached_colors: None,
            cached_color_range: None,
            color_channel_name: String::new(),
            editing_sectors: false,
            pending_sector_start: None,
            cached_sector_times: None,
            cache_fingerprint: None,
            track_line_cache: None,
            viewport_line_cache: None,
            cursor_marker_cache: None,
            sector_marker_cache: None,
            annotation_cache: None,
            color_filter: String::new(),
            is_popped_out: false,
            window: crate::workspace::WorksheetWindow {
                size: [800., 600.],
                ..Default::default()
            },
            pop_out_requested: false,
            dock_requested: false,
            home_worksheet: 0,
        }
    }

    /// Clear cached data (called when a new file is opened).
    pub fn clear_cache(&mut self) {
        self.track_data = None;
        self.cached_colors = None;
        self.cached_color_range = None;
        self.cached_sector_times = None;
        self.color_channel_idx = None;
        self.cache_fingerprint = None;
        self.clear_render_caches();
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        let _perf = crate::perf_metrics::scope("track-map draw");
        if let Some(reference) = &self.requested_color {
            self.color_channel_idx = match shared.resolve_analysis_reference(reference) {
                i3rs_core::ChannelResolution::Resolved {
                    key: i3rs_core::ChannelKey::Physical(i),
                    ..
                } => Some(i),
                _ => None,
            };
            if self.color_channel_idx.is_none() {
                ui.weak(format!("Colour channel unavailable: {reference}"));
            }
        }

        // If popped out, handle OS window close → dock back
        if self.is_popped_out && ui.input(|i| i.viewport().close_requested()) {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.dock_requested = true;
        }

        self.ensure_track_data(shared);
        if let Some(error) = &shared.track_definition_error {
            ui.colored_label(
                egui::Color32::LIGHT_RED,
                format!("Could not restore sections: {error}"),
            );
        }

        let Some(track) = &self.track_data else {
            ui.centered_and_justified(|ui| {
                if shared.is_track_data_build_pending() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Building GPS track...");
                    });
                } else {
                    ui.label(
                        "No GPS data found (requires GPS Latitude and GPS Longitude channels)",
                    );
                }
            });
            return;
        };

        if track.x.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label("GPS track data is empty");
            });
            return;
        }

        self.show_toolbar(ui, shared);
        ui.separator();

        if self.section_times_only {
            self.show_sector_report(ui, shared);
            return;
        }
        if self.show_annotations {
            if shared.selected_lap.is_none() {
                ui.label("Select a lap in the lap browser to show track annotations.");
            } else if shared.sectors.is_empty() {
                ui.label(
                    "Load or create track sections to show corner names and speed annotations.",
                );
            }
        }
        self.ensure_color_map(shared);

        let track = Arc::clone(self.track_data.as_ref().unwrap());
        let cursor_time = shared.cursor_time;
        let sectors = &shared.sectors;
        let time_range = shared
            .zoom_range
            .unwrap_or((0.0, shared.data_duration.unwrap_or(f64::INFINITY)));
        let sample_range = (
            track.time.partition_point(|t| *t < time_range.0),
            track.time.partition_point(|t| *t < time_range.1),
        );

        let mut hover_idx: Option<usize> = None;
        let mut clicked_idx: Option<usize> = None;
        let editing = self.editing_sectors;

        let annotations = if self.show_annotations {
            self.section_annotations(&track, shared)
        } else {
            Arc::from([])
        };
        let range_changed = self
            .track_line_cache
            .as_ref()
            .is_none_or(|c| c.fingerprint.sample_range != sample_range);
        let mut plot = Plot::new(format!("trackmap_{}", self.id))
            .data_aspect(1.0)
            .allow_drag(true)
            .allow_zoom(true)
            .allow_scroll(false)
            .show_axes(false)
            .show_grid(false)
            .height(
                (ui.available_height() - if sectors.is_empty() { 0.0 } else { 230.0 }).max(180.0),
            );

        let colors = self.cached_colors.clone();
        let line_fingerprint = TrackLineFingerprint {
            track_ptr: Arc::as_ptr(&track) as usize,
            track_len: track.x.len(),
            colors_ptr: colors.as_deref().map_or(0, |c| c.as_ptr() as usize),
            colors_len: colors.as_deref().map_or(0, |c| c.len()),
            sample_range,
        };
        let cached_line = self.track_line_cache.get_or_insert_with(|| {
            CachedTrackLine::build(&track, colors.as_deref(), line_fingerprint)
        });
        if cached_line.fingerprint != line_fingerprint {
            *cached_line = CachedTrackLine::build(&track, colors.as_deref(), line_fingerprint);
            self.viewport_line_cache = None;
        }
        if let Some(([min_x, min_y], [max_x, max_y])) = cached_line.bounds {
            plot = plot
                .include_x(min_x)
                .include_x(max_x)
                .include_y(min_y)
                .include_y(max_y);
        }
        if range_changed {
            plot = plot.reset();
        }
        let response = plot.show(ui, |plot_ui| {
            Self::draw_track_line(
                plot_ui,
                cached_line,
                &mut self.viewport_line_cache,
                range_changed,
            );

            Self::draw_sector_markers(plot_ui, &mut self.sector_marker_cache, &track, sectors);

            if let Some(t) = cursor_time.filter(|t| *t >= time_range.0 && *t < time_range.1) {
                Self::draw_cursor_marker(plot_ui, &mut self.cursor_marker_cache, &track, t);
            }

            if let Some(coord) = plot_ui.pointer_coordinate() {
                let _hover_perf = crate::perf_metrics::scope("track hover lookup");
                let idx = find_nearest_sample_in_range(&track, coord.x, coord.y, time_range);
                hover_idx = idx;

                if plot_ui.response().clicked() {
                    // Reuse the already-computed index instead of calling find_nearest_sample again
                    clicked_idx = idx;
                }
            }
        });

        // Add columns when the panel is short rather than compressing labels
        // into overlapping rows. Labels do not affect the track's auto-fit bounds.
        let frame = *response.transform.frame();
        let painter = ui.painter().with_clip_rect(frame);
        for right in [false, true] {
            let mut labels: Vec<_> = annotations
                .iter()
                .filter_map(|(point, label)| {
                    let pos = response.transform.position_from_point(point);
                    (frame.contains(pos) && (pos.x >= frame.center().x) == right)
                        .then_some((pos, label))
                })
                .collect();
            labels.sort_by(|a, b| a.0.y.total_cmp(&b.0.y));
            let galleys: Vec<_> = labels
                .iter()
                .map(|(_, label)| {
                    painter.layout_no_wrap(
                        label.to_string(),
                        egui::FontId::proportional(11.),
                        egui::Color32::LIGHT_GRAY,
                    )
                })
                .collect();
            let anchors: Vec<_> = labels.iter().map(|(point, _)| *point).collect();
            let sizes: Vec<_> = galleys.iter().map(|galley| galley.size()).collect();
            let rects = annotation_label_rects(frame, &anchors, &sizes, right);
            for ((point, _), rect) in labels.iter().zip(&rects) {
                let edge = egui::pos2(
                    if right {
                        rect.left() - 4.
                    } else {
                        rect.right() + 4.
                    },
                    rect.center().y,
                );
                painter.line_segment(
                    [*point, edge],
                    egui::Stroke::new(0.5, egui::Color32::from_gray(65)),
                );
            }
            for (rect, galley) in rects.into_iter().zip(galleys) {
                painter.rect_filled(rect.expand(1.), 1., egui::Color32::from_black_alpha(220));
                painter.galley(rect.min, galley, egui::Color32::LIGHT_GRAY);
            }
        }

        if response.response.hovered()
            && let Some(idx) = hover_idx
        {
            shared.set_hover_cursor(track.time[idx]);
        }

        if editing && let Some(idx) = clicked_idx {
            if let Some(start) = self.pending_sector_start.take() {
                let sector_num = shared.sectors.len() + 1;
                shared.sectors.push(Sector {
                    semantics: i3rs_core::track::SectionSemantics {
                        id: format!("picked-{start}-{idx}"),
                        ..Default::default()
                    },
                    distance: None,
                    name: format!("S{}", sector_num),
                    start_index: start,
                    end_index: idx,
                });
                self.cached_sector_times = None;
            } else {
                self.pending_sector_start = Some(idx);
            }
        }

        ui.separator();

        self.show_sector_report(ui, shared);
    }

    fn ensure_track_data(&mut self, shared: &SharedState) {
        let ld_ptr = shared
            .ld_file
            .as_ref()
            .map(|ld| Arc::as_ptr(ld) as usize)
            .unwrap_or(0);

        let fingerprint = (ld_ptr, self.color_channel_idx);
        let shared_track = shared.track_data_if_ready();
        let track_stale = self.cache_fingerprint.is_none_or(|(p, _)| p != ld_ptr)
            || match (&self.track_data, &shared_track) {
                (Some(local), Some(current)) => !Arc::ptr_eq(local, current),
                (None, None) => false,
                _ => true,
            };

        if track_stale {
            self.track_data = shared_track;
            self.cached_colors = None;
            self.cached_color_range = None;
            self.cached_sector_times = None;
            self.clear_render_caches();
        }
        if self.track_data.is_none() && shared.ld_file.is_some() {
            shared.request_track_data_build();
        }

        if self.cache_fingerprint != Some(fingerprint) {
            self.cached_colors = None;
            self.cached_color_range = None;
            self.track_line_cache = None;
            self.viewport_line_cache = None;
        }

        self.cache_fingerprint = Some(fingerprint);
    }

    fn ensure_color_map(&mut self, shared: &SharedState) {
        if self.cached_colors.is_some() {
            return;
        }

        let Some(track) = &self.track_data else {
            return;
        };
        let Some(ch_idx) = self.color_channel_idx else {
            return;
        };
        let Some(ld) = &shared.ld_file else { return };
        let Some(ch) = ld.channels.get(ch_idx) else {
            return;
        };
        let Some(decoded) = shared.decoded_physical_channel_if_ready(ch_idx) else {
            shared.request_physical_channel_decode(ch_idx);
            return;
        };

        self.color_channel_name = ch.name.clone();
        let (colors, vmin, vmax) = compute_color_map(track, &decoded.data, ch.freq);
        self.cached_color_range = Some((vmin, vmax));
        self.cached_colors = Some(Arc::from(colors));
        self.track_line_cache = None;
        self.viewport_line_cache = None;
    }

    fn draw_track_line<'a>(
        plot_ui: &mut egui_plot::PlotUi<'a>,
        cached: &'a CachedTrackLine,
        viewport_cache: &'a mut Option<CachedViewportTrackLines>,
        range_changed: bool,
    ) {
        let frame = plot_ui.transform().frame();
        let width_px = frame.width().max(1.0).ceil() as usize;
        let height_px = frame.height().max(1.0).ceil() as usize;
        let plot_bounds = plot_ui.plot_bounds();
        let effective_bounds =
            if range_changed && let Some(([min_x, min_y], [max_x, max_y])) = cached.bounds {
                ([min_x, min_y], [max_x, max_y])
            } else {
                (
                    [plot_bounds.min()[0], plot_bounds.min()[1]],
                    [plot_bounds.max()[0], plot_bounds.max()[1]],
                )
            };

        let is_colored = !cached.colored_segments.is_empty();
        let needs_viewport_reduction = if is_colored {
            cached.colored_segments.len() > TRACK_VIEWPORT_RUN_THRESHOLD
                || cached.total_colored_points > TRACK_VIEWPORT_POINT_THRESHOLD
        } else {
            cached.total_solid_points > TRACK_VIEWPORT_POINT_THRESHOLD
        };

        if !needs_viewport_reduction {
            if !is_colored {
                for segment in &cached.solid_segments {
                    let line = Line::new("Track", PlotPoints::Borrowed(segment.as_slice()))
                        .width(2.5_f32)
                        .color(egui::Color32::from_rgb(50, 255, 200));
                    plot_ui.line(line);
                }
            } else {
                for run in &cached.colored_segments {
                    let line = Line::new("", PlotPoints::Borrowed(run.points.as_slice()))
                        .width(3.0_f32)
                        .color(run.color);
                    plot_ui.line(line);
                }
            }
            return;
        }

        let vp_fp = ViewportTrackFingerprint {
            line: cached.fingerprint,
            bounds_bits: [
                effective_bounds.0[0].to_bits(),
                effective_bounds.0[1].to_bits(),
                effective_bounds.1[0].to_bits(),
                effective_bounds.1[1].to_bits(),
            ],
            width_px,
            height_px,
        };
        let needs_rebuild = viewport_cache
            .as_ref()
            .is_none_or(|vc| vc.fingerprint != vp_fp);
        if needs_rebuild {
            let (solid_segments, colored_segments) = if is_colored {
                (
                    Vec::new(),
                    build_viewport_colored_runs(
                        &cached.colored_segments,
                        effective_bounds,
                        width_px as f32,
                        height_px as f32,
                    ),
                )
            } else {
                (
                    build_viewport_solid_segments(
                        &cached.solid_segments,
                        effective_bounds,
                        width_px as f32,
                        height_px as f32,
                    ),
                    Vec::new(),
                )
            };
            *viewport_cache = Some(CachedViewportTrackLines {
                fingerprint: vp_fp,
                solid_segments,
                colored_segments,
            });
        }
        let vp = viewport_cache.as_ref().unwrap();
        if !is_colored {
            for segment in &vp.solid_segments {
                let line = Line::new("Track", PlotPoints::Borrowed(segment.as_slice()))
                    .width(2.5_f32)
                    .color(egui::Color32::from_rgb(50, 255, 200));
                plot_ui.line(line);
            }
        } else {
            for run in &vp.colored_segments {
                let line = Line::new("", PlotPoints::Borrowed(run.points.as_slice()))
                    .width(3.0_f32)
                    .color(run.color);
                plot_ui.line(line);
            }
        }
    }

    fn draw_cursor_marker<'a>(
        plot_ui: &mut egui_plot::PlotUi<'a>,
        cache: &'a mut Option<CachedTrackMarker>,
        track: &TrackData,
        time: f64,
    ) {
        let sample_idx = (time * track.freq).round() as usize;
        let sample_idx = sample_idx.min(track.x.len().saturating_sub(1));

        if sample_idx >= track.x.len()
            || !track.x[sample_idx].is_finite()
            || !track.y[sample_idx].is_finite()
        {
            return;
        }

        let fingerprint = TrackMarkerFingerprint {
            track_ptr: track as *const TrackData as usize,
            track_len: track.x.len(),
            sample_idx,
        };
        let cached =
            cache.get_or_insert_with(|| CachedTrackMarker::build(track, sample_idx, fingerprint));
        if cached.fingerprint != fingerprint {
            *cached = CachedTrackMarker::build(track, sample_idx, fingerprint);
        }

        let marker = Points::new("cursor", PlotPoints::Borrowed(cached.points.as_slice()))
            .shape(MarkerShape::Circle)
            .radius(6.0_f32)
            .color(egui::Color32::from_rgb(255, 255, 0))
            .filled(true);
        plot_ui.points(marker);
    }

    fn draw_sector_markers<'a>(
        plot_ui: &mut egui_plot::PlotUi<'a>,
        cache: &'a mut Option<CachedSectorMarkers>,
        track: &TrackData,
        sectors: &[Sector],
    ) {
        let track_ptr = track as *const TrackData as usize;
        let current = cache.as_ref().is_some_and(|c| {
            c.fingerprint.track_ptr == track_ptr
                && c.fingerprint.track_len == track.x.len()
                && c.fingerprint.sectors == sectors
        });
        if !current {
            let fingerprint = SectorMarkersFingerprint {
                track_ptr,
                track_len: track.x.len(),
                sectors: sectors.to_vec(),
            };
            *cache = Some(CachedSectorMarkers::build(track, sectors, fingerprint));
        }
        let cached = cache.as_ref().unwrap();

        for marker in &cached.markers {
            let points = Points::new(&marker.name, PlotPoints::Borrowed(marker.points.as_slice()))
                .shape(MarkerShape::Diamond)
                .radius(8.0_f32)
                .color(marker.color)
                .filled(true);
            plot_ui.points(points);
        }
    }

    fn show_toolbar(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Color by:");
            let current_name = if self.color_channel_idx.is_some() {
                &self.color_channel_name
            } else {
                "None"
            };
            egui::ComboBox::from_id_salt(format!("color_ch_{}", self.id))
                .selected_text(current_name)
                .width(160.0)
                .show_ui(ui, |ui| {
                    ui.text_edit_singleline(&mut self.color_filter)
                        .request_focus();
                    ui.separator();

                    let filter = self.color_filter.to_lowercase();
                    if ui
                        .selectable_value(&mut self.color_channel_idx, None, "None")
                        .clicked()
                    {
                        self.requested_color = None;
                        self.invalidate_color_cache();
                        self.color_filter.clear();
                    }
                    if let Some(ld) = &shared.ld_file {
                        for (i, ch) in ld.channels.iter().enumerate() {
                            if !filter.is_empty()
                                && !ch.name.to_lowercase().contains(&filter)
                                && !ch.unit.to_lowercase().contains(&filter)
                            {
                                continue;
                            }
                            let label = if ch.unit.is_empty() {
                                ch.name.clone()
                            } else {
                                format!("{} ({})", ch.name, ch.unit)
                            };
                            if ui
                                .selectable_value(&mut self.color_channel_idx, Some(i), label)
                                .clicked()
                            {
                                self.requested_color = Some(ch.name.clone());
                                self.invalidate_color_cache();
                                self.color_filter.clear();
                            }
                        }
                    }
                });

            if let Some((vmin, vmax)) = self.cached_color_range {
                ui.separator();
                Self::draw_color_legend(ui, vmin, vmax);
            }

            ui.separator();

            let edit_label = if self.editing_sectors {
                if self.pending_sector_start.is_some() {
                    "Click end point..."
                } else {
                    "Click start point..."
                }
            } else {
                "Edit Sectors"
            };
            if ui
                .selectable_label(self.editing_sectors, edit_label)
                .clicked()
            {
                self.editing_sectors = !self.editing_sectors;
                self.pending_sector_start = None;
            }

            if !shared.sectors.is_empty() && ui.small_button("Clear Sectors").clicked() {
                shared.sectors.clear();
                self.cached_sector_times = None;
            }

            ui.separator();

            ui.label("Ref lap:");
            let ref_label = shared
                .reference_lap
                .map(|i| {
                    shared
                        .laps
                        .get(i)
                        .map(|l| l.name.clone())
                        .unwrap_or_default()
                })
                .unwrap_or_else(|| "None".into());
            egui::ComboBox::from_id_salt(format!("ref_lap_{}", self.id))
                .selected_text(ref_label)
                .width(80.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut shared.reference_lap, None, "None");
                    for (i, lap) in shared.laps.iter().enumerate() {
                        let dur = lap.end_time - lap.start_time;
                        let label = format!("{} ({})", lap.name, i3rs_core::format_duration(dur));
                        ui.selectable_value(&mut shared.reference_lap, Some(i), label);
                    }
                });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.is_popped_out {
                    if ui
                        .small_button("\u{2B73} Dock")
                        .on_hover_text("Return to main window")
                        .clicked()
                    {
                        self.dock_requested = true;
                    }
                } else if ui
                    .small_button("\u{2B71} Pop Out")
                    .on_hover_text("Open in separate window")
                    .clicked()
                {
                    self.pop_out_requested = true;
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.show_annotations, "Annotations");
            ui.menu_button("Annotation properties", |ui| {
                let a = &mut self.annotation_settings;
                ui.checkbox(&mut a.section_names,"Section names");
                ui.checkbox(&mut a.corner_minima,"Minimum speed on corners");
                ui.checkbox(&mut a.straight_maxima,"Maximum speed on straights");
                ui.checkbox(&mut a.gear_changes,"Gear changes");
                egui::ComboBox::from_id_salt("annotation-unit").selected_text(&a.speed_unit).show_ui(ui,|ui|{for unit in ["mph","km/h","m/s"] {ui.selectable_value(&mut a.speed_unit,unit.into(),unit);}});
                ui.add(egui::DragValue::new(&mut a.precision).range(0..=4).prefix("Decimals "));
            });
            ui.add(egui::DragValue::new(&mut self.section_count).range(2..=20).prefix("Sections "));
            if ui
                .button("Split selected lap")
                .on_hover_text("Create generic sections of equal distance; rename them below")
                .clicked()
                && let Some(track) = &self.track_data
            {
                let result = selected_lap(shared, "Select a complete lap before splitting sections")
                    .map(|lap| i3rs_core::split_lap_into_sectors(track, lap, self.section_count));
                let ok = if result.as_ref().is_ok_and(Vec::is_empty) {
                    "Not enough valid GPS movement in this lap"
                } else {
                    "Sections created; rename them below or edit their boundaries on the map"
                };
                self.apply_sections(shared, result, ok);
            }
            if ui
                .button("VIR Full sections")
                .on_hover_text("Apply the named distance sections from the VIR Full model to the selected complete lap")
                .clicked()
            {
                let vir = i3rs_core::track::vir_full_definition();
                let result = self
                    .track_data
                    .as_ref()
                    .ok_or_else(|| "GPS track is unavailable".to_string())
                    .and_then(|track| {
                        let lap = selected_lap(shared, "Select a complete VIR lap first")?;
                        i3rs_core::track::sectors_from_distance_definition(track, lap, &vir)
                    });
                let ok = format!(
                    "{}: {} distance sections; laps within {:.0}% stretch to {} m",
                    vir.name,
                    vir.sections.len(),
                    i3rs_core::track::DISTANCE_STRETCH_TOLERANCE * 100.0,
                    vir.length_m
                );
                self.apply_sections(shared, result, &ok);
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                if ui.button("Import sections…").clicked()
                    && let Some(path) = rfd::FileDialog::new().add_filter("Track sections", &["json"]).pick_file() {
                    let result = std::fs::read_to_string(path).map_err(|e| e.to_string())
                        .and_then(|json| serde_json::from_str::<i3rs_core::TrackDefinition>(&json).map_err(|e| e.to_string()))
                        .and_then(|definition| {
                            let track = self.track_data.as_ref().ok_or("GPS track is unavailable")?;
                            i3rs_core::import_track_definition(track, &definition)
                        });
                    self.apply_sections(shared, result, "Sections imported");
                }
                if ui.add_enabled(!shared.sectors.is_empty(),egui::Button::new("Export sections…")).clicked()
                    && let Some(track) = &self.track_data
                    && let Some(definition) = i3rs_core::export_track_definition(track,&shared.sectors,shared.file_name.clone())
                    && let Some(path) = rfd::FileDialog::new().add_filter("Track sections", &["json"]).set_file_name("track-sections.json").save_file() {
                    self.status = Some(match serde_json::to_string_pretty(&definition).map_err(|e| e.to_string())
                        .and_then(|json| std::fs::write(path,json).map_err(|e|e.to_string())) {
                        Ok(()) => "Sections exported".into(), Err(error) => error,
                    });
                }
            }
        });
        if let Some(status) = &self.status {
            ui.label(status);
        }
        if !shared.sectors.is_empty() {
            ui.collapsing("Section names, categories and boundaries", |ui| {
                ui.label("Distance-defined sections retain their model boundaries when renamed.");
                let mut remove = None;
                let lap = shared
                    .selected_lap
                    .and_then(|i| shared.laps.get(i))
                    .cloned();
                for (i, sector) in shared.sectors.iter_mut().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("{}.", i + 1));
                        ui.text_edit_singleline(&mut sector.name);
                        use i3rs_core::track::SectionKind;
                        egui::ComboBox::from_id_salt((self.id, i, "section-kind"))
                            .selected_text(format!("{:?}", sector.semantics.kind))
                            .show_ui(ui, |ui| {
                                for kind in [
                                    SectionKind::Corner,
                                    SectionKind::Straight,
                                    SectionKind::Other,
                                ] {
                                    ui.selectable_value(
                                        &mut sector.semantics.kind,
                                        kind,
                                        format!("{kind:?}"),
                                    );
                                }
                            });
                        let mut categories = sector
                            .semantics
                            .categories
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ");
                        if ui
                            .add(egui::TextEdit::singleline(&mut categories).desired_width(110.))
                            .on_hover_text("Categories separated by commas")
                            .changed()
                        {
                            sector.semantics.categories = categories
                                .split(',')
                                .map(str::trim)
                                .filter(|v| !v.is_empty())
                                .map(String::from)
                                .collect();
                        }
                        if let Some(boundary) = &mut sector.distance {
                            let mut changed = ui
                                .add(
                                    egui::DragValue::new(&mut boundary.start_mm)
                                        .range(0..=boundary.track_length_mm)
                                        .prefix("Start mm "),
                                )
                                .changed();
                            changed |= ui
                                .add(
                                    egui::DragValue::new(&mut boundary.end_mm)
                                        .range(0..=boundary.track_length_mm)
                                        .prefix("End mm "),
                                )
                                .changed();
                            if changed
                                && boundary.is_valid()
                                && let (Some(track), Some(lap)) = (&self.track_data, &lap)
                            {
                                let definition = i3rs_core::track::DistanceTrackDefinition {
                                    version: 2,
                                    name: "Edited section".into(),
                                    length_m: boundary.track_length_mm as f64 / 1000.,
                                    sections: vec![i3rs_core::track::DistanceSectionDefinition {
                                        name: sector.name.clone(),
                                        semantics: sector.semantics.clone(),
                                        start_m: boundary.start_mm as f64 / 1000.,
                                        end_m: boundary.end_mm as f64 / 1000.,
                                    }],
                                };
                                match i3rs_core::track::sectors_from_distance_definition(
                                    track,
                                    lap,
                                    &definition,
                                ) {
                                    Ok(sections) => {
                                        sector.start_index = sections[0].start_index;
                                        sector.end_index = sections[0].end_index;
                                    }
                                    Err(error) => {
                                        self.status = Some(error);
                                    }
                                }
                            }
                            if !boundary.is_valid() {
                                ui.colored_label(
                                    egui::Color32::LIGHT_RED,
                                    "Boundaries must differ",
                                );
                            }
                        } else if let Some(track) = &self.track_data {
                            ui.add(
                                egui::DragValue::new(&mut sector.start_index)
                                    .range(0..=track.time.len().saturating_sub(1))
                                    .prefix("Start GPS sample "),
                            );
                            ui.add(
                                egui::DragValue::new(&mut sector.end_index)
                                    .range(0..=track.time.len().saturating_sub(1))
                                    .prefix("End GPS sample "),
                            );
                        }
                        if ui.small_button("Remove").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    shared.sectors.remove(i);
                }
            });
        }
    }

    fn section_annotations(
        &mut self,
        track: &Arc<TrackData>,
        shared: &SharedState,
    ) -> Arc<[(PlotPoint, String)]> {
        let lap = shared.selected_lap.and_then(|i| shared.laps.get(i));
        let gear = shared
            .ld_file
            .as_ref()
            .and_then(|ld| ld.find_channel_by_name("Gear"))
            .and_then(|c| create_plotted_channel(ChannelId::Physical(c.index), shared, 0));
        let track_ptr = Arc::as_ptr(track) as usize;
        let lap_key = lap.map(|l| (l.start_time.to_bits(), l.end_time.to_bits()));
        let gear_key = gear.as_ref().map(|ch| {
            (
                ch.data.as_ptr() as usize,
                ch.data.len(),
                display_transform_fingerprint(ch),
            )
        });
        if let Some(cached) = &self.annotation_cache
            && cached.track_ptr == track_ptr
            && cached.lap == lap_key
            && cached.sectors == shared.sectors
            && cached.gear == gear_key
            && cached.settings == self.annotation_settings
        {
            return Arc::clone(&cached.labels);
        }
        let labels: Arc<[_]> = match lap {
            Some(lap) => build_section_annotations(
                track,
                lap,
                &shared.sectors,
                gear.as_ref(),
                shared,
                &self.annotation_settings,
            )
            .into(),
            None => Arc::from([]),
        };
        self.annotation_cache = Some(CachedAnnotations {
            track_ptr,
            lap: lap_key,
            sectors: shared.sectors.clone(),
            gear: gear_key,
            settings: self.annotation_settings.clone(),
            labels: Arc::clone(&labels),
        });
        labels
    }

    /// Replace the sections with `result`, reporting `ok` or the error as status.
    fn apply_sections(
        &mut self,
        shared: &mut SharedState,
        result: Result<Vec<Sector>, String>,
        ok: &str,
    ) {
        match result {
            Ok(sectors) => {
                shared.sectors = sectors;
                for (i, sector) in shared.sectors.iter_mut().enumerate() {
                    if sector.semantics.id.is_empty() {
                        sector.semantics.id =
                            format!("section-{i}-{}-{}", sector.start_index, sector.end_index);
                    }
                }
                self.status = Some(ok.into());
            }
            Err(error) => self.status = Some(error),
        }
    }

    fn invalidate_color_cache(&mut self) {
        self.cached_colors = None;
        self.cached_color_range = None;
        self.cache_fingerprint = None;
        self.track_line_cache = None;
        self.viewport_line_cache = None;
    }

    fn clear_render_caches(&mut self) {
        self.track_line_cache = None;
        self.viewport_line_cache = None;
        self.cursor_marker_cache = None;
        self.sector_marker_cache = None;
        self.annotation_cache = None;
    }

    fn draw_color_legend(ui: &mut egui::Ui, vmin: f64, vmax: f64) {
        let gradient_h = 12.0;
        let label_h = 11.0;
        let gap = 1.0;
        let total_h = gradient_h + gap + label_h;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(120.0, total_h), egui::Sense::hover());
        let painter = ui.painter();

        let grad_rect = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), gradient_h));
        let n_steps = 60;
        let step_width = grad_rect.width() / n_steps as f32;
        for i in 0..n_steps {
            let t = i as f32 / (n_steps - 1) as f32;
            let hue = (1.0 - t) * 240.0;
            let (r, g, b) = i3rs_core::track::hsv_to_rgb(hue, 1.0, 1.0);
            let color = egui::Color32::from_rgb(r, g, b);
            let x = grad_rect.left() + i as f32 * step_width;
            let step_rect = egui::Rect::from_min_size(
                egui::pos2(x, grad_rect.top()),
                egui::vec2(step_width + 0.5, gradient_h),
            );
            painter.rect_filled(step_rect, 0.0, color);
        }

        let font = egui::FontId::proportional(9.0);
        let label_y = grad_rect.bottom() + gap;
        painter.text(
            egui::pos2(rect.left(), label_y),
            egui::Align2::LEFT_TOP,
            format!("{:.1}", vmin),
            font.clone(),
            egui::Color32::from_gray(200),
        );
        painter.text(
            egui::pos2(rect.right(), label_y),
            egui::Align2::RIGHT_TOP,
            format!("{:.1}", vmax),
            font,
            egui::Color32::from_gray(200),
        );
    }

    fn show_sector_report(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        if shared.sectors.is_empty() || shared.laps.is_empty() {
            ui.label("Select a lap, then split it into sections or import named sections. Boundaries can also be picked on Track Report.");
            return;
        }
        let Some(track) = &self.track_data else {
            return;
        };
        let laps: Vec<_> = shared
            .laps
            .iter()
            .map(|l| (l.start_time.to_bits(), l.end_time.to_bits()))
            .collect();
        if self
            .cached_sector_times
            .as_ref()
            .is_none_or(|c| c.sectors != shared.sectors || c.laps != laps)
        {
            self.cached_sector_times = Some(CachedSectorReport {
                sectors: shared.sectors.clone(),
                laps,
                times: compute_sector_times(&shared.sectors, &shared.laps, track),
            });
        }
        let times = &self.cached_sector_times.as_ref().unwrap().times;
        let best: Vec<f64> = (0..shared.sectors.len())
            .map(|s| {
                times
                    .iter()
                    .filter_map(|row| row.get(s))
                    .map(|t| t.time_secs)
                    .filter(|t| t.is_finite() && *t > 0.0)
                    .fold(f64::INFINITY, f64::min)
            })
            .collect();
        ui.strong("Section Times");
        let max_height = if self.section_times_only {
            ui.available_height() * 0.6
        } else {
            190.0
        };
        egui::ScrollArea::both()
            .id_salt(("sections", self.id))
            .max_height(max_height)
            .show(ui, |ui| {
                egui::Grid::new(("section_matrix", self.id))
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Lap");
                        for sector in &shared.sectors {
                            ui.strong(&sector.name);
                        }
                        ui.strong("Total");
                        ui.end_row();
                        for (li, row) in times.iter().enumerate() {
                            let lap = &shared.laps[li];
                            if ui
                                .selectable_label(shared.selected_lap == Some(li), &lap.name)
                                .clicked()
                            {
                                shared.select_lap(Some(li));
                            }
                            for (si, st) in row.iter().enumerate() {
                                if !st.time_secs.is_finite() {
                                    ui.weak("—");
                                    continue;
                                }
                                let delta = shared
                                    .reference_lap
                                    .and_then(|i| times.get(i))
                                    .and_then(|r| r.get(si))
                                    .map(|r| st.time_secs - r.time_secs)
                                    .filter(|d| d.is_finite());
                                let mut label = format!("{:.3}", st.time_secs);
                                if let Some(d) = delta {
                                    label.push_str(&format!(" ({d:+.3})"));
                                }
                                let is_best = (st.time_secs - best[si]).abs() < 1e-7;
                                let color = if is_best {
                                    egui::Color32::LIGHT_GREEN
                                } else {
                                    delta.map_or(ui.visuals().text_color(), delta_color)
                                };
                                ui.colored_label(
                                    color,
                                    if is_best {
                                        format!("★ {label}")
                                    } else {
                                        label
                                    },
                                );
                            }
                            let sum: f64 = row.iter().map(|s| s.time_secs).sum();
                            ui.label(if sum.is_finite() {
                                format!("{sum:.3}")
                            } else {
                                "—".into()
                            });
                            ui.end_row();
                        }
                    });
            });
        if self.section_times_only {
            self.trend_sector = self.trend_sector.min(shared.sectors.len() - 1);
            egui::ComboBox::from_id_salt(("section_trend", self.id))
                .selected_text(&shared.sectors[self.trend_sector].name)
                .show_ui(ui, |ui| {
                    for (i, s) in shared.sectors.iter().enumerate() {
                        ui.selectable_value(&mut self.trend_sector, i, &s.name);
                    }
                });
            let mut runs = Vec::new();
            let mut run = Vec::new();
            for (i, row) in times.iter().enumerate() {
                let t = row[self.trend_sector].time_secs;
                if t.is_finite() {
                    run.push([i as f64, t]);
                } else if !run.is_empty() {
                    runs.push(std::mem::take(&mut run));
                }
            }
            if !run.is_empty() {
                runs.push(run);
            }
            Plot::new(("section_trend_plot", self.id))
                .height(ui.available_height().max(100.0))
                .x_axis_label("Lap index (0 = Out Lap)")
                .y_axis_label("Section time (s)")
                .show(ui, |p| {
                    for run in runs {
                        p.line(Line::new("Section time", run.clone()));
                        p.points(Points::new("", run).radius(3.0));
                    }
                });
        }
    }
}

/// Quantize an RGBA rainbow color to 64-ish smooth discrete steps (16-level per channel)
/// so consecutive samples along smooth gradients coalesce into long polylines.
fn quantize_track_color(rgba: [u8; 4]) -> egui::Color32 {
    let q = |c: u8| ((u16::from(c) + 8) & !15).min(255) as u8;
    egui::Color32::from_rgb(q(rgba[0]), q(rgba[1]), q(rgba[2]))
}

fn same_plot_point(a: PlotPoint, b: PlotPoint) -> bool {
    a.x == b.x && a.y == b.y
}

/// Reduce overlapping colored runs to the visible viewport at ~1.5 px resolution.
/// Walks runs and segments in reverse so later laps win over earlier overlapping laps.
fn build_viewport_colored_runs(
    runs: &[CachedColoredTrackRun],
    ([raw_min_x, raw_min_y], [raw_max_x, raw_max_y]): ([f64; 2], [f64; 2]),
    width_px: f32,
    height_px: f32,
) -> Vec<CachedColoredTrackRun> {
    let x_span = raw_max_x - raw_min_x;
    let y_span = raw_max_y - raw_min_y;
    if !x_span.is_finite() || !y_span.is_finite() || x_span <= 0.0 || y_span <= 0.0 {
        return runs
            .iter()
            .map(|r| CachedColoredTrackRun {
                color: r.color,
                points: r.points.clone(),
            })
            .collect();
    }
    let cell_px = 1.5_f32;
    let grid_w = ((width_px / cell_px).ceil() as usize).clamp(1, TRACK_MAX_GRID_DIM);
    let grid_h = ((height_px / cell_px).ceil() as usize).clamp(1, TRACK_MAX_GRID_DIM);
    let x_margin = x_span * 0.05;
    let y_margin = y_span * 0.05;
    let min_x = raw_min_x - x_margin;
    let max_x = raw_max_x + x_margin;
    let min_y = raw_min_y - y_margin;
    let max_y = raw_max_y + y_margin;
    let inv_x = grid_w as f64 / (max_x - min_x);
    let inv_y = grid_h as f64 / (max_y - min_y);

    let mut seen = vec![0u64; grid_w.saturating_mul(grid_h).div_ceil(64)];
    let cell_of = |p: PlotPoint| -> (usize, usize) {
        let cx = ((p.x - min_x) * inv_x).clamp(0.0, (grid_w - 1) as f64) as usize;
        let cy = ((p.y - min_y) * inv_y).clamp(0.0, (grid_h - 1) as f64) as usize;
        (cx, cy)
    };
    let is_seen = |seen: &[u64], (cx, cy): (usize, usize)| -> bool {
        let bit = cy * grid_w + cx;
        (seen[bit / 64] & (1u64 << (bit % 64))) != 0
    };
    let mark = |seen: &mut [u64], (cx, cy): (usize, usize)| {
        let bit = cy * grid_w + cx;
        seen[bit / 64] |= 1u64 << (bit % 64);
    };

    let mut out_rev: Vec<CachedColoredTrackRun> = Vec::new();
    for run in runs.iter().rev() {
        for pair in run.points.windows(2).rev() {
            let p0 = pair[0];
            let p1 = pair[1];
            let seg_min_x = p0.x.min(p1.x);
            let seg_max_x = p0.x.max(p1.x);
            let seg_min_y = p0.y.min(p1.y);
            let seg_max_y = p0.y.max(p1.y);
            if seg_max_x < min_x || seg_min_x > max_x || seg_max_y < min_y || seg_min_y > max_y {
                continue;
            }
            let c0 = cell_of(p0);
            let c1 = cell_of(p1);
            let span_x = c0.0.abs_diff(c1.0);
            let span_y = c0.1.abs_diff(c1.1);
            if span_x <= 1 && span_y <= 1 && is_seen(&seen, c0) && is_seen(&seen, c1) {
                continue;
            }
            mark(&mut seen, c0);
            mark(&mut seen, c1);
            if span_x > 2 || span_y > 2 {
                mark(&mut seen, ((c0.0 + c1.0) / 2, (c0.1 + c1.1) / 2));
            }
            // In reverse walk we push [p1, p0] so reversing each run restores [p0, p1].
            if let Some(last_run) = out_rev.last_mut()
                && last_run.color == run.color
                && last_run
                    .points
                    .last()
                    .is_some_and(|last| same_plot_point(*last, p1))
            {
                last_run.points.push(p0);
            } else {
                out_rev.push(CachedColoredTrackRun {
                    color: run.color,
                    points: vec![p1, p0],
                });
            }
        }
    }
    for run in &mut out_rev {
        run.points.reverse();
    }
    out_rev.reverse();
    out_rev
}

/// Cull solid track segments to the viewport and skip consecutive points closer
/// than `0.75` logical px to the previous emitted point.
fn build_viewport_solid_segments(
    segments: &[Vec<PlotPoint>],
    ([raw_min_x, raw_min_y], [raw_max_x, raw_max_y]): ([f64; 2], [f64; 2]),
    width_px: f32,
    height_px: f32,
) -> Vec<Vec<PlotPoint>> {
    let x_span = raw_max_x - raw_min_x;
    let y_span = raw_max_y - raw_min_y;
    if !x_span.is_finite() || !y_span.is_finite() || x_span <= 0.0 || y_span <= 0.0 {
        return segments.to_vec();
    }
    let x_margin = x_span * 0.05;
    let y_margin = y_span * 0.05;
    let min_x = raw_min_x - x_margin;
    let max_x = raw_max_x + x_margin;
    let min_y = raw_min_y - y_margin;
    let max_y = raw_max_y + y_margin;
    let px_per_x = width_px.max(1.0) as f64 / x_span;
    let px_per_y = height_px.max(1.0) as f64 / y_span;
    let min_dist_sq = 0.75_f64 * 0.75_f64;

    let mut out = Vec::new();
    for segment in segments {
        if segment.is_empty() {
            continue;
        }
        if segment.len() == 1 {
            let p = segment[0];
            if p.x >= min_x && p.x <= max_x && p.y >= min_y && p.y <= max_y {
                out.push(vec![p]);
            }
            continue;
        }
        let mut cur: Vec<PlotPoint> = Vec::new();
        let mut last_emitted: Option<PlotPoint> = None;
        let pair_count = segment.len() - 1;
        for (i, pair) in segment.windows(2).enumerate() {
            let p0 = pair[0];
            let p1 = pair[1];
            let intersects = !(p0.x.max(p1.x) < min_x
                || p0.x.min(p1.x) > max_x
                || p0.y.max(p1.y) < min_y
                || p0.y.min(p1.y) > max_y);
            if !intersects {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    last_emitted = None;
                }
                continue;
            }
            if cur.is_empty() {
                cur.push(p0);
                cur.push(p1);
                last_emitted = Some(p1);
                continue;
            }
            let p1_outside = p1.x < min_x || p1.x > max_x || p1.y < min_y || p1.y > max_y;
            let is_end = i + 1 == pair_count;
            let far_enough = last_emitted.is_none_or(|prev| {
                let dx = (p1.x - prev.x) * px_per_x;
                let dy = (p1.y - prev.y) * px_per_y;
                dx * dx + dy * dy >= min_dist_sq
            });
            if p1_outside || is_end || far_enough {
                cur.push(p1);
                last_emitted = Some(p1);
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

impl CachedTrackLine {
    fn build(
        track: &TrackData,
        colors: Option<&[[u8; 4]]>,
        fingerprint: TrackLineFingerprint,
    ) -> Self {
        let (start, end) = fingerprint.sample_range;
        let end = end.min(track.x.len());
        let mut solid_segments = Vec::new();
        let mut run = Vec::new();
        let mut colored_segments: Vec<CachedColoredTrackRun> = Vec::new();
        let mut total_solid_points = 0usize;
        let mut total_colored_points = 0usize;
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;

        for idx in start..end {
            let x = track.x[idx];
            let y = track.y[idx];
            let valid = x.is_finite() && y.is_finite();
            if !valid {
                if !run.is_empty() {
                    total_solid_points += run.len();
                    solid_segments.push(std::mem::take(&mut run));
                }
                continue;
            }
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
            let p0 = PlotPoint::new(x, y);
            if let Some(colors) = colors {
                if idx + 1 < end {
                    let nx = track.x[idx + 1];
                    let ny = track.y[idx + 1];
                    if nx.is_finite()
                        && ny.is_finite()
                        && let Some(raw_color) = colors.get(idx)
                    {
                        if x == nx && y == ny {
                            continue;
                        }
                        let p1 = PlotPoint::new(nx, ny);
                        let color = quantize_track_color(*raw_color);
                        if let Some(last_run) = colored_segments.last_mut()
                            && last_run.color == color
                            && last_run
                                .points
                                .last()
                                .is_some_and(|last| same_plot_point(*last, p0))
                        {
                            last_run.points.push(p1);
                            total_colored_points += 1;
                        } else {
                            colored_segments.push(CachedColoredTrackRun {
                                color,
                                points: vec![p0, p1],
                            });
                            total_colored_points += 2;
                        }
                    }
                }
            } else {
                if run.last().is_some_and(|last| same_plot_point(*last, p0)) {
                    continue;
                }
                run.push(p0);
            }
        }
        if !run.is_empty() {
            total_solid_points += run.len();
            solid_segments.push(run);
        }
        let bounds =
            (min_x.is_finite() && max_x.is_finite() && min_y.is_finite() && max_y.is_finite())
                .then_some(([min_x, min_y], [max_x, max_y]));
        Self {
            fingerprint,
            bounds,
            solid_segments,
            colored_segments,
            total_solid_points,
            total_colored_points,
        }
    }
}

impl CachedTrackMarker {
    fn build(track: &TrackData, sample_idx: usize, fingerprint: TrackMarkerFingerprint) -> Self {
        Self {
            fingerprint,
            points: [PlotPoint::new(track.x[sample_idx], track.y[sample_idx])],
        }
    }
}

impl CachedSectorMarkers {
    fn build(track: &TrackData, sectors: &[Sector], fingerprint: SectorMarkersFingerprint) -> Self {
        let markers = sectors
            .iter()
            .enumerate()
            .filter(|(_, sector)| {
                sector.start_index < track.x.len()
                    && track.x[sector.start_index].is_finite()
                    && track.y[sector.start_index].is_finite()
            })
            .map(|(idx, sector)| CachedSectorMarker {
                name: format!("{} start", sector.name),
                color: CHANNEL_COLORS[idx % CHANNEL_COLORS.len()],
                points: [PlotPoint::new(
                    track.x[sector.start_index],
                    track.y[sector.start_index],
                )],
            })
            .collect();

        Self {
            fingerprint,
            markers,
        }
    }
}

/// Section names and event labels, rebuilt only when their inputs change.
struct CachedAnnotations {
    track_ptr: usize,
    lap: Option<(u64, u64)>,
    sectors: Vec<Sector>,
    gear: Option<(usize, usize, DisplayTransformFingerprint)>,
    settings: i3rs_core::annotations::AnnotationSettings,
    labels: Arc<[(PlotPoint, String)]>,
}

fn build_section_annotations(
    track: &TrackData,
    lap: &Lap,
    sectors: &[Sector],
    gear: Option<&PlottedChannel>,
    shared: &SharedState,
    settings: &i3rs_core::annotations::AnnotationSettings,
) -> Vec<(PlotPoint, String)> {
    use i3rs_core::annotations::AnnotationKind;
    let gear_samples = gear.map(|ch| {
        (
            ch.data.as_ref(),
            resolve_plotted_channel_display_meta(ch, shared).2,
        )
    });
    let transform = i3rs_core::channels::unit_transform("m/s", &settings.speed_unit).ok();
    let mut labels = vec![];
    if settings.section_names {
        for s in sectors {
            if let Some((x, y)) = track.x.get(s.start_index).zip(track.y.get(s.start_index))
                && x.is_finite()
                && y.is_finite()
            {
                labels.push((PlotPoint::new(*x, *y), s.name.clone()));
            }
        }
    }
    for event in
        i3rs_core::annotations::track_annotations(track, lap, sectors, gear_samples, settings)
    {
        let text = match event.kind {
            AnnotationKind::MinimumSpeed(v) | AnnotationKind::MaximumSpeed(v) => {
                let Some((scale, offset)) = transform else {
                    continue;
                };
                let label = if matches!(event.kind, AnnotationKind::MinimumSpeed(_)) {
                    "Min"
                } else {
                    "Max"
                };
                format!(
                    "{label} {:.precision$} {}",
                    v * scale + offset,
                    settings.speed_unit,
                    precision = settings.precision as usize
                )
            }
            AnnotationKind::GearChange { from, to } => format!("G{from} -> G{to}"),
        };
        labels.push((PlotPoint::new(event.x, event.y), text));
    }
    labels
}

fn selected_lap<'a>(shared: &'a SharedState, missing: &str) -> Result<&'a Lap, String> {
    shared
        .selected_lap
        .and_then(|i| shared.laps.get(i))
        .ok_or_else(|| missing.to_string())
}

fn annotation_label_rects(
    frame: egui::Rect,
    anchors: &[egui::Pos2],
    sizes: &[egui::Vec2],
    right: bool,
) -> Vec<egui::Rect> {
    let margin = 8.;
    let row_height = sizes.iter().map(|size| size.y + 4.).fold(16., f32::max);
    let column_width = sizes.iter().map(|size| size.x + 12.).fold(0., f32::max);
    let rows = ((frame.height() - margin * 2.).max(0.) / row_height)
        .floor()
        .max(1.) as usize;
    let mut rects = Vec::with_capacity(anchors.len());
    for (column, points) in anchors.chunks(rows).enumerate() {
        let mut ys = Vec::with_capacity(points.len());
        for point in points {
            ys.push(
                point.y.max(
                    ys.last()
                        .map_or(frame.top() + margin + row_height / 2., |y| y + row_height),
                ),
            );
        }
        if let Some(last) = ys.last_mut() {
            *last = last.min(frame.bottom() - margin - row_height / 2.);
        }
        for index in (0..ys.len().saturating_sub(1)).rev() {
            ys[index] = ys[index].min(ys[index + 1] - row_height);
        }
        for (row, y) in ys.into_iter().enumerate() {
            let size = sizes[column * rows + row];
            let x = if right {
                frame.right() - margin - column as f32 * column_width - size.x
            } else {
                frame.left() + margin + column as f32 * column_width
            };
            rects.push(egui::Rect::from_min_size(
                egui::pos2(x, y - size.y / 2.),
                size,
            ));
        }
    }
    rects
}

fn delta_color(delta: f64) -> egui::Color32 {
    if delta < -0.01 {
        egui::Color32::from_rgb(100, 255, 100) // green = faster
    } else if delta > 0.01 {
        egui::Color32::from_rgb(255, 100, 100) // red = slower
    } else {
        egui::Color32::from_gray(200)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_panel() -> TrackMapPanel {
        TrackMapPanel::new(1, "Track")
    }

    #[test]
    fn dense_annotations_keep_every_label_readable_in_short_embedded_panels() {
        for height in [180., 320., 700.] {
            let frame = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., height));
            let anchors = vec![frame.center(); 55];
            let sizes = vec![egui::vec2(90., 13.); anchors.len()];
            for right in [false, true] {
                let rects = annotation_label_rects(frame, &anchors, &sizes, right);
                assert_eq!(rects.len(), anchors.len());
                for (index, rect) in rects.iter().enumerate() {
                    assert!(frame.contains_rect(*rect));
                    for other in &rects[index + 1..] {
                        assert!(!rect.expand(1.).intersects(other.expand(1.)));
                    }
                }
            }
        }
    }

    #[test]
    fn open_panels_refresh_when_corrected_track_is_replaced_or_unavailable() {
        let mut shared = SharedState::new();
        let ld = i3rs_core::LdFile::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test_data/VIR_LAP.ld"
        ))
        .unwrap();
        shared.ld_file = Some(Arc::new(ld));
        let install = |shared: &mut SharedState, x, speed| {
            let mut track = TrackData::from_normalized_parts(
                vec![x, x + 1., x + 2.],
                vec![0.; 3],
                vec![0., 1., 2.],
                1.0,
            );
            track.corrected_speed = Some((vec![speed; 3], 1.0));
            track.distance = Some((vec![0., speed, 2. * speed], 1.0));
            let key = shared.correction_key();
            assert!(shared.apply_correction_result(
                &key,
                Ok(i3rs_core::corrections::CorrectedRecording {
                    speed: track.corrected_speed.clone(),
                    distance: track.distance.clone(),
                    gps_speed: None,
                    track: Some(track),
                    messages: vec![],
                })
            ));
        };
        install(&mut shared, 0., 10.);
        let mut panels = [sample_panel(), TrackMapPanel::new(2, "Other track")];
        panels[1].is_popped_out = true;
        for panel in &mut panels {
            panel.ensure_track_data(&shared);
            let track = panel.track_data.clone().unwrap();
            panel.section_annotations(&track, &shared);
            panel.cached_colors = Some(Arc::from(vec![[1, 2, 3, 255]; 3]));
            panel.cached_sector_times = Some(CachedSectorReport {
                sectors: vec![],
                laps: vec![],
                times: vec![],
            });
            // An unchanged frame must retain the expensive caches.
            panel.ensure_track_data(&shared);
            assert!(panel.cached_colors.is_some());
            assert!(panel.cached_sector_times.is_some());
            assert!(panel.annotation_cache.is_some());
        }

        // Install a result for the same .ld without recreating either panel.
        install(&mut shared, 100., 20.);
        let current = shared.track_data_if_ready().unwrap();
        for panel in &mut panels {
            panel.ensure_track_data(&shared);
            let track = panel.track_data.as_ref().unwrap();
            assert!(Arc::ptr_eq(track, &current));
            assert_eq!(track.x[0], 100.);
            assert_eq!(track.corrected_speed.as_ref().unwrap().0[0], 20.);
            assert_eq!(track.distance.as_ref().unwrap().0[2], 40.);
            assert!(panel.cached_colors.is_none());
            assert!(panel.cached_sector_times.is_none());
            assert!(panel.annotation_cache.is_none());
        }

        shared.invalidate_correction_caches();
        for panel in &mut panels {
            panel.ensure_track_data(&shared);
            assert!(panel.track_data.is_none());
        }
        assert!(shared.take_requested_track_data_build());

        install(&mut shared, 200., 30.);
        for panel in &mut panels {
            panel.ensure_track_data(&shared);
            assert_eq!(panel.track_data.as_ref().unwrap().x[0], 200.);
        }
        let key = shared.correction_key();
        assert!(shared.apply_correction_result(&key, Err("GPS source unavailable".into())));
        for panel in &mut panels {
            panel.ensure_track_data(&shared);
            assert!(panel.track_data.is_none());
        }
        assert!(!shared.take_requested_track_data_build());

        install(&mut shared, 300., 40.);
        for panel in &mut panels {
            panel.ensure_track_data(&shared);
        }
        let key = shared.correction_key();
        assert!(shared.apply_correction_result(
            &key,
            Ok(i3rs_core::corrections::CorrectedRecording {
                gps_speed: None,
                speed: None,
                distance: None,
                track: None,
                messages: vec![],
            })
        ));
        for panel in &mut panels {
            panel.ensure_track_data(&shared);
            assert!(panel.track_data.is_none());
        }
        assert!(!shared.take_requested_track_data_build());
    }

    #[test]
    fn annotations_reuse_labels_and_refresh_after_gear_decode_lap_or_section_changes() {
        let mut panel = sample_panel();
        let mut shared = SharedState::new();
        let mut ld = i3rs_core::LdFile::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test_data/VIR_LAP.ld"
        ))
        .unwrap();
        let gear_index = ld.find_channel_by_name("Gear").unwrap().index;
        ld.channels[gear_index].freq = 1.0;
        shared.ld_file = Some(Arc::new(ld));
        shared.laps = vec![Lap {
            name: "Lap 1".into(),
            number: 1,
            start_time: 0.0,
            end_time: 4.0,
        }];
        shared.selected_lap = Some(0);
        shared.sectors = vec![Sector {
            semantics: i3rs_core::track::SectionSemantics::default(),
            name: "Straight".into(),
            start_index: 0,
            end_index: 2,
            distance: Some(i3rs_core::track::DistanceSection {
                start_mm: 0,
                end_mm: 20_000,
                track_length_mm: 40_000,
            }),
        }];
        let mut track = TrackData::from_normalized_parts(
            vec![0.0; 5],
            vec![0.0; 5],
            vec![0.0, 1.0, 2.0, 3.0, 4.0],
            1.0,
        );
        track.distance = Some((vec![0.0, 10.0, 20.0, 30.0, 40.0], 1.0));
        track.corrected_speed = Some((vec![10.0, 20.0, 30.0, 40.0, 50.0], 1.0));
        let track = Arc::new(track);
        let before = panel.section_annotations(&track, &shared);
        assert_eq!(before.len(), 1);
        assert!(!before[0].1.contains(" · G"));
        assert!(Arc::ptr_eq(
            &before,
            &panel.section_annotations(&track, &shared)
        ));
        let gear = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        let stats = crate::state::compute_channel_stats(&gear);
        shared.store_decoded_physical_channel(gear_index, gear, stats);
        let decoded = panel.section_annotations(&track, &shared);
        assert!(decoded.iter().any(|(_, label)| label == "G1 -> G2"));
        assert!(!Arc::ptr_eq(&before, &decoded));
        shared.sectors[0].name = "Renamed".into();
        let renamed = panel.section_annotations(&track, &shared);
        assert!(renamed[0].1.starts_with("Renamed"));
        shared.laps[0].start_time = 2.0;
        let next_lap = panel.section_annotations(&track, &shared);
        assert!(next_lap.iter().any(|(_, label)| label == "G3 -> G4"));
        assert!(!next_lap.iter().any(|(_, label)| label == "G1 -> G2"));
        shared.selected_lap = None;
        assert!(panel.section_annotations(&track, &shared).is_empty());
        panel.clear_cache();
        assert!(panel.annotation_cache.is_none());
    }

    #[test]
    fn clear_cache_clears_track_render_caches() {
        let mut panel = sample_panel();
        panel.track_line_cache = Some(CachedTrackLine {
            fingerprint: TrackLineFingerprint {
                track_ptr: 1,
                track_len: 2,
                colors_ptr: 3,
                colors_len: 4,
                sample_range: (0, 2),
            },
            bounds: Some(([0.0, 0.0], [0.0, 0.0])),
            solid_segments: vec![vec![PlotPoint::new(0.0, 0.0)]],
            colored_segments: Vec::new(),
            total_solid_points: 1,
            total_colored_points: 0,
        });
        panel.cursor_marker_cache = Some(CachedTrackMarker {
            fingerprint: TrackMarkerFingerprint {
                track_ptr: 1,
                track_len: 2,
                sample_idx: 0,
            },
            points: [PlotPoint::new(0.0, 0.0)],
        });
        panel.sector_marker_cache = Some(CachedSectorMarkers {
            fingerprint: SectorMarkersFingerprint {
                track_ptr: 1,
                track_len: 2,
                sectors: vec![],
            },
            markers: Vec::new(),
        });

        panel.clear_cache();

        assert!(panel.track_line_cache.is_none());
        assert!(panel.viewport_line_cache.is_none());
        assert!(panel.cursor_marker_cache.is_none());
        assert!(panel.sector_marker_cache.is_none());
    }

    #[test]
    fn invalidate_color_cache_only_drops_track_line_geometry() {
        let mut panel = sample_panel();
        panel.track_line_cache = Some(CachedTrackLine {
            fingerprint: TrackLineFingerprint {
                track_ptr: 1,
                track_len: 2,
                colors_ptr: 3,
                colors_len: 4,
                sample_range: (0, 2),
            },
            bounds: Some(([0.0, 0.0], [0.0, 0.0])),
            solid_segments: vec![vec![PlotPoint::new(0.0, 0.0)]],
            colored_segments: Vec::new(),
            total_solid_points: 1,
            total_colored_points: 0,
        });
        panel.cursor_marker_cache = Some(CachedTrackMarker {
            fingerprint: TrackMarkerFingerprint {
                track_ptr: 1,
                track_len: 2,
                sample_idx: 0,
            },
            points: [PlotPoint::new(0.0, 0.0)],
        });

        panel.invalidate_color_cache();

        assert!(panel.track_line_cache.is_none());
        assert!(panel.viewport_line_cache.is_none());
        assert!(panel.cursor_marker_cache.is_some());
    }

    #[test]
    fn colored_track_coalesces_smooth_rainbow_runs_and_preserves_gaps_and_joins() {
        let n = 10_000usize;
        let mut x = Vec::with_capacity(n);
        let mut y = Vec::with_capacity(n);
        let mut time = Vec::with_capacity(n);
        let mut colors = Vec::with_capacity(n);
        for i in 0..n {
            if i == 5_000 {
                x.push(f64::NAN);
                y.push(f64::NAN);
            } else {
                let angle = i as f64 / n as f64 * std::f64::consts::TAU;
                x.push(angle.cos());
                y.push(angle.sin());
            }
            time.push(i as f64 * 0.05);
            let hue = (i as f32 / n as f32) * 240.0;
            let (r, g, b) = i3rs_core::track::hsv_to_rgb(hue, 1.0, 1.0);
            colors.push([r, g, b, 255]);
        }
        let track = TrackData::from_normalized_parts(x, y, time, 20.0);
        let fp = TrackLineFingerprint {
            track_ptr: 0,
            track_len: n,
            colors_ptr: 0,
            colors_len: n,
            sample_range: (0, n),
        };
        let cached = CachedTrackLine::build(&track, Some(&colors), fp);
        assert!(
            cached.colored_segments.len() < n / 20,
            "expected >20x coalescing, got {} runs",
            cached.colored_segments.len()
        );
        // No point in any run should be non-finite.
        for run in &cached.colored_segments {
            assert!(run.points.len() >= 2);
            assert!(
                run.points
                    .iter()
                    .all(|p| p.x.is_finite() && p.y.is_finite())
            );
        }
        // Adjacent runs on the same side of the NaN gap share their exact join point.
        let mut joins_found = 0usize;
        let mut gap_breaks = 0usize;
        for pair in cached.colored_segments.windows(2) {
            if same_plot_point(*pair[0].points.last().unwrap(), pair[1].points[0]) {
                joins_found += 1;
            } else {
                gap_breaks += 1;
            }
        }
        assert!(joins_found > 0);
        assert_eq!(gap_breaks, 1);
    }

    #[test]
    fn viewport_dedup_bounds_overlapping_40_lap_colored_track_and_expands_on_zoom() {
        let laps = 40usize;
        let pts_per_lap = 2_500usize;
        let n = laps * pts_per_lap;
        let mut x = Vec::with_capacity(n);
        let mut y = Vec::with_capacity(n);
        let mut time = Vec::with_capacity(n);
        let mut colors = Vec::with_capacity(n);
        for lap in 0..laps {
            for j in 0..pts_per_lap {
                let t = j as f64 / pts_per_lap as f64 * std::f64::consts::TAU;
                x.push(t.cos() + (lap % 3) as f64 * 0.0001);
                y.push(t.sin());
                time.push((lap * pts_per_lap + j) as f64 * 0.05);
                let hue = ((j as f32 / pts_per_lap as f32) * 240.0).clamp(0.0, 240.0);
                let (r, g, b) = i3rs_core::track::hsv_to_rgb(hue, 1.0, 1.0);
                colors.push([r, g, b, 255]);
            }
        }
        let track = TrackData::from_normalized_parts(x, y, time, 20.0);
        let fp = TrackLineFingerprint {
            track_ptr: 0,
            track_len: n,
            colors_ptr: 0,
            colors_len: n,
            sample_range: (0, n),
        };
        let cached = CachedTrackLine::build(&track, Some(&colors), fp);
        let bounds = cached.bounds.unwrap();
        let full = build_viewport_colored_runs(&cached.colored_segments, bounds, 800.0, 600.0);
        assert!(
            full.len() < cached.colored_segments.len() / 2 || full.len() < 1_000,
            "expected massive reduction on 40-lap track, got {} runs (from {} coalesced / {} raw segments)",
            full.len(),
            cached.colored_segments.len(),
            n
        );
        assert!(
            full.len() * 100 < n,
            "expected >100x fewer Line items than 100k raw segments, got {}",
            full.len()
        );
        // Zooming into a small corner keeps points only inside/near that viewport.
        let zoom_bounds = ([0.85, -0.15], [1.05, 0.15]);
        let zoomed =
            build_viewport_colored_runs(&cached.colored_segments, zoom_bounds, 800.0, 600.0);
        assert!(!zoomed.is_empty());
        assert!(zoomed.iter().flat_map(|r| &r.points).all(|p| p.x > 0.7));
    }

    #[test]
    fn quantize_track_color_preserves_full_saturation_and_solid_cull_keeps_crossing_segments() {
        assert_eq!(
            quantize_track_color([255, 0, 128, 255]),
            egui::Color32::from_rgb(255, 0, 128)
        );
        let segment = vec![PlotPoint::new(0.0, 0.0), PlotPoint::new(1.0, 0.0)];
        let zoomed =
            build_viewport_solid_segments(&[segment], ([0.4, -0.1], [0.6, 0.1]), 800.0, 600.0);
        assert_eq!(zoomed.len(), 1);
        assert_eq!(zoomed[0].len(), 2);
        assert_eq!(zoomed[0][0], PlotPoint::new(0.0, 0.0));
        assert_eq!(zoomed[0][1], PlotPoint::new(1.0, 0.0));
    }
}
