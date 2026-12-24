//! Scatter/XY plot panel: channel vs channel visualization.

use eframe::egui;
use egui_plot::{Legend, Line, MarkerShape, Plot, PlotBounds, PlotPoint, PlotPoints, Points};

use crate::state::{ChannelId, PlottedChannel, SharedState};

use super::utils::{
    DisplayTransformFingerprint, build_plotted_channel_info, create_plotted_channel,
    display_transform_fingerprint, interp_at_time, refresh_plotted_channel,
    resolve_plotted_channel_display_meta, resolve_plotted_channel_interpolation,
    segmented_channel_button, show_plotted_channel_display_menu, transform_channel_value,
};

#[derive(PartialEq)]
struct ScatterFingerprint {
    filter: String,
    policies: [i3rs_core::Interpolation; 2],
    x_data_ptr: usize,
    x_data_len: usize,
    y_data_ptr: usize,
    y_data_len: usize,
    frequencies: (f64, f64),
    zoom_key: Option<(u64, u64)>,
    x_transform: DisplayTransformFingerprint,
    y_transform: DisplayTransformFingerprint,
}

const SCATTER_DEDUP_THRESHOLD: usize = 4_000;
const SCATTER_MAX_GRID_DIM: usize = 2_048;

struct ScatterCache {
    fingerprint: ScatterFingerprint,
    points: Vec<ScatterPoint>,
    plot_points: Vec<PlotPoint>,
    /// Unpadded ((x_min, x_max), (y_min, y_max)) of `plot_points`.
    data_bounds: Option<((f64, f64), (f64, f64))>,
    regression: Option<Option<i3rs_core::distribution::Regression>>,
}

#[derive(PartialEq, Eq)]
struct IntervalCacheKey {
    generation: u64,
    width_bits: u64,
    origin_bits: u64,
}

struct CachedIntervalAverages {
    key: IntervalCacheKey,
    rows: Vec<i3rs_core::distribution::XIntervalAverage>,
}

#[derive(PartialEq)]
struct ColorBandCacheKey {
    generation: u64,
    color_data_ptr: usize,
    color_data_len: usize,
    color_freq_bits: u64,
    color_interp: i3rs_core::Interpolation,
    color_transform: DisplayTransformFingerprint,
    color_bands: super::distribution::ColorBands,
}

struct CachedScatterColorBands {
    key: ColorBandCacheKey,
    generation: u64,
    bands: Vec<Vec<PlotPoint>>,
}

#[derive(PartialEq)]
struct ScatterOverlayEntryKey {
    recording: String,
    label: String,
    color: egui::Color32,
    channels: Vec<super::utils::OverlayChannelKey>,
    range_bits: (u64, u64),
    filter_key: String,
}

type DensityGroups = Vec<(usize, Vec<PlotPoint>)>;

#[derive(PartialEq)]
struct ScatterOverlayKey {
    overlays: Vec<ScatterOverlayEntryKey>,
    color_bands: super::distribution::ColorBands,
    show_regression: bool,
    show_interval_averages: bool,
    interval_width_bits: u64,
    interval_origin_bits: u64,
    main_data_bounds: Option<((u64, u64), (u64, u64))>,
}

struct CachedScatterOverlay {
    label: String,
    color: egui::Color32,
    range: (f64, f64),
    recording: String,
    freq: f64,
    trusted_ranges: Option<Vec<(f64, f64)>>,
    points: Vec<ScatterPoint>,
    plot_points: Vec<PlotPoint>,
    fit: Option<i3rs_core::distribution::Regression>,
    averages: Vec<i3rs_core::distribution::XIntervalAverage>,
    bands: Option<Vec<Vec<PlotPoint>>>,
    density_plain: Option<DensityGroups>,
    density_bands: Option<Vec<DensityGroups>>,
}

struct CachedScatterOverlays {
    key: ScatterOverlayKey,
    entries: Vec<CachedScatterOverlay>,
}

#[derive(PartialEq, Eq)]
struct ScatterDisplayKey {
    cache_generation: u64,
    color_bands_generation: u64,
    overlay_generation: u64,
    density: bool,
    bounds_bits: [u64; 4],
    grid_w: usize,
    grid_h: usize,
}

struct CachedOverlayDisplay {
    plain_points: Vec<PlotPoint>,
    band_points: Vec<Vec<PlotPoint>>,
}

struct CachedScatterDisplay {
    key: ScatterDisplayKey,
    plain_points: Vec<PlotPoint>,
    band_points: Vec<Vec<PlotPoint>>,
    density_plain: DensityGroups,
    density_bands: Vec<DensityGroups>,
    overlays: Vec<CachedOverlayDisplay>,
}

#[derive(Clone, Copy)]
struct ScatterPoint {
    x: f64,
    y: f64,
    time: f64,
}

pub struct ScatterPanel {
    pub band_presentation: super::distribution::BandPresentation,
    pub filter: super::distribution::ComponentFilter,
    pub color_channel: Option<PlottedChannel>,
    pub color_bands: super::distribution::ColorBands,
    pub show_regression: bool,
    pub show_interval_averages: bool,
    pub interval_width: f64,
    pub interval_origin: f64,
    pub density: bool,
    color_filter: String,
    pub id: u64,
    pub title: String,
    /// X-axis channel.
    pub x_channel: Option<PlottedChannel>,
    /// Y-axis channel.
    pub y_channel: Option<PlottedChannel>,
    /// Point size.
    pub point_size: f32,
    /// Optional fractional padding applied to the data bounds on each axis.
    pub bounds_padding_frac: f64,
    /// When true, the plot stays fixed to its computed bounds.
    pub lock_bounds: bool,
    generation: u64,
    color_band_generation: u64,
    overlay_generation: u64,
    cache: Option<ScatterCache>,
    interval_cache: Option<CachedIntervalAverages>,
    color_band_cache: Option<CachedScatterColorBands>,
    overlay_cache: Option<CachedScatterOverlays>,
    display_cache: Option<CachedScatterDisplay>,
}

impl ScatterPanel {
    pub fn new(id: u64, title: impl Into<String>) -> Self {
        Self {
            band_presentation: Default::default(),
            filter: Default::default(),
            color_channel: None,
            color_bands: Default::default(),
            show_regression: false,
            show_interval_averages: false,
            interval_width: 100.,
            interval_origin: 0.,
            density: false,
            color_filter: String::new(),
            id,
            title: title.into(),
            x_channel: None,
            y_channel: None,
            point_size: 1.5,
            bounds_padding_frac: 0.0,
            lock_bounds: false,
            generation: 0,
            color_band_generation: 0,
            overlay_generation: 0,
            cache: None,
            interval_cache: None,
            color_band_cache: None,
            overlay_cache: None,
            display_cache: None,
        }
    }

    pub fn clear_channels(&mut self) {
        self.x_channel = None;
        self.y_channel = None;
        self.clear_caches();
    }

    fn clear_caches(&mut self) {
        self.cache = None;
        self.interval_cache = None;
        self.color_band_cache = None;
        self.overlay_cache = None;
        self.display_cache = None;
    }

    fn add_channel(&mut self, channel_id: ChannelId, shared: &SharedState) {
        if let Some(pc) = create_plotted_channel(channel_id, shared, 0) {
            if self.x_channel.is_none() {
                self.x_channel = Some(pc);
            } else if self.y_channel.is_none()
                || self
                    .y_channel
                    .as_ref()
                    .is_some_and(|y| y.channel_id != channel_id)
            {
                self.y_channel = Some(pc);
            }
        }
    }

    fn sync_series_color_from_x(&mut self) {
        let Some(color) = self.x_channel.as_ref().map(|channel| channel.color) else {
            return;
        };
        if let Some(channel) = self.y_channel.as_mut() {
            channel.color = color;
        }
    }

    fn sync_series_color_from_y(&mut self) {
        let Some(color) = self.y_channel.as_ref().map(|channel| channel.color) else {
            return;
        };
        if let Some(channel) = self.x_channel.as_mut() {
            channel.color = color;
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &mut SharedState) {
        let _perf = crate::perf_metrics::scope("scatter draw");

        // Handle drop from channel browser
        if shared.dragging_channel.is_some()
            && ui.input(|i| i.pointer.any_released())
            && ui.ui_contains_pointer()
            && let Some(ch_id) = shared.dragging_channel.take()
        {
            self.add_channel(ch_id, shared);
        }

        // Handle pending toggle
        if let Some(ch_id) = shared.pending_toggle_channel.take() {
            self.add_channel(ch_id, shared);
        }

        if let Some(channel) = self.x_channel.as_mut() {
            refresh_plotted_channel(channel, shared);
        }
        if let Some(channel) = self.y_channel.as_mut() {
            refresh_plotted_channel(channel, shared);
        }

        // Toolbar
        ui.horizontal(|ui| {
            ui.label("X:");
            let mut clear_x = false;
            let mut sync_x_color = false;
            if let Some(channel) = self.x_channel.as_mut() {
                let (x_name, _, _, _, _) = resolve_plotted_channel_display_meta(channel, shared);
                let (x_resp, clear_clicked) =
                    segmented_channel_button(ui, &x_name, None, "Clear X channel");
                x_resp.context_menu(|ui| {
                    let old_color = channel.color;
                    if show_plotted_channel_display_menu(ui, channel, shared) {
                        clear_x = true;
                    } else if channel.color != old_color {
                        sync_x_color = true;
                    }
                });
                if clear_clicked {
                    clear_x = true;
                }
            } else {
                ui.add_enabled(false, egui::Button::new("Drop X channel"));
            }
            if clear_x {
                self.x_channel = None;
                self.clear_caches();
            } else if sync_x_color {
                self.sync_series_color_from_x();
            }

            ui.label("Y:");
            let mut clear_y = false;
            let mut sync_y_color = false;
            if let Some(channel) = self.y_channel.as_mut() {
                let (y_name, _, _, _, _) = resolve_plotted_channel_display_meta(channel, shared);
                let (y_resp, clear_clicked) =
                    segmented_channel_button(ui, &y_name, None, "Clear Y channel");
                y_resp.context_menu(|ui| {
                    let old_color = channel.color;
                    if show_plotted_channel_display_menu(ui, channel, shared) {
                        clear_y = true;
                    } else if channel.color != old_color {
                        sync_y_color = true;
                    }
                });
                if clear_clicked {
                    clear_y = true;
                }
            } else {
                ui.add_enabled(false, egui::Button::new("Drop Y channel"));
            }
            if clear_y {
                self.y_channel = None;
                self.clear_caches();
            } else if sync_y_color {
                self.sync_series_color_from_y();
            }

            ui.label("Size:");
            ui.add(
                egui::DragValue::new(&mut self.point_size)
                    .range(0.5..=10.0)
                    .speed(0.1),
            );
        });
        ui.separator();

        // Register channels for readout
        for pc in self.x_channel.iter().chain(self.y_channel.iter()) {
            shared
                .plotted_channel_registry
                .push(build_plotted_channel_info(pc, shared));
        }

        ui.checkbox(
            &mut self.density,
            "Density display (native population retained)",
        );
        self.band_presentation.controls(ui, self.color_bands);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.show_interval_averages, "X interval averages");
            if self.show_interval_averages {
                ui.label("Width (X units)");
                ui.add(egui::DragValue::new(&mut self.interval_width).range(0.000001..=1e9));
                ui.label("Origin");
                ui.add(egui::DragValue::new(&mut self.interval_origin));
            }
        });
        self.filter.controls(ui);
        let filter = self.filter.prepare(ui, shared);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut self.show_regression, "Linear regression");
            let mut selected = self.color_channel.as_ref().map(|c| c.channel_id);
            if super::utils::channel_picker(
                ui,
                ("scatter_color", self.id),
                &mut selected,
                &mut self.color_filter,
                shared,
            ) {
                self.color_channel = selected.and_then(|id| create_plotted_channel(id, shared, 0));
            }
            if let Some(c) = &mut self.color_channel {
                refresh_plotted_channel(c, shared);
                ui.label(format!(
                    "Color: {}",
                    resolve_plotted_channel_display_meta(c, shared).0
                ));
            }
            if ui.small_button("Clear color").clicked() {
                self.color_channel = None;
            }
        });
        if self.color_channel.is_some() {
            ui.horizontal_wrapped(|ui| self.color_bands.controls(ui));
        }

        let (Some(x_ch), Some(y_ch)) = (&self.x_channel, &self.y_channel) else {
            ui.centered_and_justified(|ui| {
                ui.label("Drop two channels: first for X axis, second for Y axis");
            });
            return;
        };

        let (x_name, x_unit, x_freq, _, _) = resolve_plotted_channel_display_meta(x_ch, shared);
        let (y_name, y_unit, y_freq, _, _) = resolve_plotted_channel_display_meta(y_ch, shared);

        let x_label = if x_unit.is_empty() {
            x_name.clone()
        } else {
            format!("{} ({})", x_name, x_unit)
        };
        let y_label = if y_unit.is_empty() {
            y_name.clone()
        } else {
            format!("{} ({})", y_name, y_unit)
        };

        let plot = Plot::new(format!("scatter_{}", self.id))
            .legend(Legend::default())
            .x_axis_label(x_label)
            .y_axis_label(y_label);

        let point_size = self.point_size;

        // Preserve each sample of the faster signal; interpolate the slower axis.
        let target_freq = x_freq.max(y_freq);
        let color = self
            .y_channel
            .as_ref()
            .map(|channel| channel.color)
            .unwrap_or(egui::Color32::WHITE);

        // Get time range for visible data
        let (t0, t1) = shared.analysis_range();

        let x_interp = resolve_plotted_channel_interpolation(x_ch, shared);
        let y_interp = resolve_plotted_channel_interpolation(y_ch, shared);
        let zoom_key = Some((t0.to_bits(), t1.to_bits()));
        let fingerprint = ScatterFingerprint {
            filter: filter.key.clone(),
            policies: [x_interp, y_interp],
            x_data_ptr: x_ch.data.as_ptr() as usize,
            x_data_len: x_ch.data.len(),
            y_data_ptr: y_ch.data.as_ptr() as usize,
            y_data_len: y_ch.data.len(),
            frequencies: (x_freq, y_freq),
            zoom_key,
            x_transform: display_transform_fingerprint(x_ch),
            y_transform: display_transform_fingerprint(y_ch),
        };

        if self
            .cache
            .as_ref()
            .is_none_or(|c| c.fingerprint != fingerprint)
        {
            let points: Vec<_> = scatter_info_points(
                &build_plotted_channel_info(x_ch, shared),
                &build_plotted_channel_info(y_ch, shared),
                target_freq,
                (t0, t1),
            )
            .into_iter()
            .filter(|p| filter.includes(p.time))
            .collect();
            let plot_points: Vec<_> = points.iter().map(|p| PlotPoint::new(p.x, p.y)).collect();
            let data_bounds = data_bounds(&plot_points);
            self.generation = self.generation.wrapping_add(1);
            self.cache = Some(ScatterCache {
                fingerprint,
                points,
                plot_points,
                data_bounds,
                regression: None,
            });
            self.interval_cache = None;
            self.color_band_cache = None;
            self.display_cache = None;
        }
        let cache_generation = self.generation;
        let overlay_slots: Vec<_> = self
            .x_channel
            .iter()
            .chain(self.y_channel.iter())
            .chain(self.color_channel.iter())
            .collect();
        let overlays = crate::comparison::overlay_populations(shared, &overlay_slots, &self.filter);
        if !shared.comparisons.overlays.is_empty() {
            ui.weak(format!("{} comparison populations ready", overlays.len()));
            if shared
                .comparisons
                .sessions
                .iter()
                .any(|s| !s.requests.is_empty())
            {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
        let main_data_bounds = self.cache.as_ref().unwrap().data_bounds;
        let overlay_key = ScatterOverlayKey {
            overlays: overlays
                .iter()
                .map(|o| ScatterOverlayEntryKey {
                    recording: o.recording.clone(),
                    label: o.label.clone(),
                    color: o.color,
                    channels: o
                        .channels
                        .iter()
                        .map(super::utils::OverlayChannelKey::from_info)
                        .collect(),
                    range_bits: (o.range.0.to_bits(), o.range.1.to_bits()),
                    filter_key: o.filter.key.clone(),
                })
                .collect(),
            color_bands: self.color_bands,
            show_regression: self.show_regression,
            show_interval_averages: self.show_interval_averages,
            interval_width_bits: self.interval_width.to_bits(),
            interval_origin_bits: self.interval_origin.to_bits(),
            main_data_bounds: main_data_bounds.map(|((x0, x1), (y0, y1))| {
                ((x0.to_bits(), x1.to_bits()), (y0.to_bits(), y1.to_bits()))
            }),
        };
        if self
            .overlay_cache
            .as_ref()
            .is_none_or(|c| c.key != overlay_key)
        {
            let entries = overlays
                .iter()
                .map(|overlay| {
                    let x = &overlay.channels[0];
                    let y = &overlay.channels[1];
                    let freq = x.freq.max(y.freq);
                    let points: Vec<_> = scatter_info_points(x, y, freq, overlay.range)
                        .into_iter()
                        .filter(|p| overlay.filter.includes(p.time))
                        .collect();
                    let plot_points: Vec<_> =
                        points.iter().map(|p| PlotPoint::new(p.x, p.y)).collect();
                    let fit = self.show_regression.then(|| {
                        i3rs_core::distribution::linear_regression(
                            points.iter().map(|p| (p.x, p.y)),
                        )
                    });
                    let fit = fit.flatten();
                    let averages = if self.show_interval_averages {
                        i3rs_core::distribution::x_interval_averages(
                            points.iter().map(|p| (p.x, p.y)),
                            self.interval_width,
                            self.interval_origin,
                        )
                    } else {
                        Vec::new()
                    };
                    let bands = overlay.channels.get(2).map(|c| {
                        let mut bands = vec![Vec::new(); self.color_bands.len()];
                        for p in &points {
                            let value = i3rs_core::channels::sample_with_policy(
                                &c.data,
                                c.freq,
                                p.time,
                                c.interpolation,
                            )
                            .map(|v| c.transform_value(v))
                            .unwrap_or(f64::NAN);
                            bands[self.color_bands.index(value)].push(PlotPoint::new(p.x, p.y));
                        }
                        bands
                    });
                    CachedScatterOverlay {
                        label: overlay.label.clone(),
                        color: overlay.color,
                        range: overlay.range,
                        recording: overlay.recording.clone(),
                        freq,
                        trusted_ranges: overlay.filter.trusted_ranges.clone(),
                        points,
                        plot_points,
                        fit,
                        averages,
                        bands,
                        density_plain: None,
                        density_bands: None,
                    }
                })
                .collect();
            self.overlay_generation = self.overlay_generation.wrapping_add(1);
            self.overlay_cache = Some(CachedScatterOverlays {
                key: overlay_key,
                entries,
            });
            self.display_cache = None;
        }
        let overlay_generation = self.overlay_generation;
        if self.density
            && let Some(overlay_cache) = &mut self.overlay_cache
        {
            for entry in &mut overlay_cache.entries {
                if let Some(bands) = &entry.bands {
                    if entry.density_bands.is_none() {
                        entry.density_bands = Some(
                            bands
                                .iter()
                                .map(|b| {
                                    let pairs: Vec<[f64; 2]> =
                                        b.iter().map(|p| [p.x, p.y]).collect();
                                    group_density_cells(&pairs, main_data_bounds)
                                })
                                .collect(),
                        );
                    }
                } else if entry.density_plain.is_none() {
                    let pairs: Vec<[f64; 2]> =
                        entry.plot_points.iter().map(|p| [p.x, p.y]).collect();
                    entry.density_plain = Some(group_density_cells(&pairs, main_data_bounds));
                }
            }
        }
        let cache = self.cache.as_mut().unwrap();
        let regression = if self.show_regression {
            *cache.regression.get_or_insert_with(|| {
                i3rs_core::distribution::linear_regression(cache.points.iter().map(|p| (p.x, p.y)))
            })
        } else {
            None
        };
        let cache = self.cache.as_ref().unwrap();
        let points = &cache.points;
        let overlay_entries = &self.overlay_cache.as_ref().unwrap().entries;
        ui.label(format!(
            "{} samples · range follows lap / zoom",
            points.len()
        ));
        if self.show_regression {
            if let Some(r) = &regression {
                ui.label(format!(
                    "y = {:.6} x {:+.6} · R² {} · n={}",
                    r.slope,
                    r.intercept,
                    r.r_squared
                        .map_or_else(|| "undefined".into(), |v| format!("{v:.6}")),
                    r.count
                ));
            } else {
                ui.weak("Regression requires two finite samples with different X values");
            }
            let mut rows = Vec::new();
            if let Some(r) = &regression {
                rows.extend(regression_rows(
                    &format!("{} vs {}", y_name, x_name),
                    r,
                    shared.analysis_range(),
                    &x_unit,
                    &y_unit,
                ));
            }
            for overlay in overlay_entries {
                ui.colored_label(
                    overlay.color,
                    format!("{} · {} samples", overlay.label, overlay.points.len()),
                );
                if let Some(r) = &overlay.fit {
                    ui.label(format!(
                        "y = {:.6} x {:+.6} · R² {} · n={}",
                        r.slope,
                        r.intercept,
                        r.r_squared
                            .map_or_else(|| "undefined".into(), |v| format!("{v:.6}")),
                        r.count
                    ));
                    rows.extend(regression_rows(
                        &format!("{} · {} vs {}", overlay.label, y_name, x_name),
                        r,
                        overlay.range,
                        &x_unit,
                        &y_unit,
                    ));
                } else {
                    ui.weak("Regression undefined for this comparison population");
                }
            }
            super::calculations::export_buttons(ui, &super::calculations::result_csv(&rows));
            if ui.button("Create scoped regression maths").on_hover_text("Creates editable slope, intercept and R² channels for each recording using this range and current gate/trust settings.").clicked() {
                let x_expression=channel_expression(x_ch,shared);let y_expression=channel_expression(y_ch,shared);
                match x_expression.zip(y_expression) {
                    Some((x,y))=>{
                        let mut definitions=Vec::new();
                        if regression.is_some(){definitions.push((shared.recording_key().to_owned(),shared.analysis_range(),target_freq,filter.trusted_ranges.clone()));}
                        for o in overlay_entries {if o.fit.is_some(){definitions.push((o.recording.clone(),o.range,o.freq,o.trusted_ranges.clone()));}}
                        for (recording,range,hz,trusted) in definitions {
                            let Some(gate)=regression_gate_expression(&self.filter.gate,trusted.as_deref())else{shared.message("Cannot quote gate reference containing both quote characters");continue;};
                            for (suffix,function,unit) in [("Slope","regression_slope",format!("{y_unit}/({x_unit})")),("Intercept","regression_intercept",y_unit.clone()),("R squared","regression_r_squared",String::new())] {
                                let name=format!("{} regression {} {suffix}",self.title,self.id);
                                let expression=format!("{function}({x},{y},{gate},{:.12},{:.12})",range.0,range.1);
                                let id=shared.math_channels.iter().position(|m|m.name==name&&m.options.recording.as_deref()==Some(&recording));
                                if let Some(index)=id {let def=&mut shared.math_channels[index];def.expression=expression;def.unit=unit;def.options.output_freq=Some(hz);def.options.comment="Regression over the captured component range and gate/trust configuration".into();}
                                else{let mut def=shared.create_math_channel_def(name,expression,unit,6);def.options.recording=Some(recording.clone());def.options.output_freq=Some(hz);def.options.comment="Regression over the captured component range and gate/trust configuration".into();shared.math_channels.push(def);}
                            }
                        }
                        crate::panels::math_editor::evaluate_all_math_channels(shared);
                        shared.message("Scoped regression channels created; the expressions retain the selected range and gate/trust configuration");
                    },None=>shared.message("Cannot quote channel reference containing both quote characters"),
                }
            }
        }
        let averages: &[i3rs_core::distribution::XIntervalAverage] = if self.show_interval_averages
        {
            let key = IntervalCacheKey {
                generation: cache_generation,
                width_bits: self.interval_width.to_bits(),
                origin_bits: self.interval_origin.to_bits(),
            };
            if self.interval_cache.as_ref().is_none_or(|c| c.key != key) {
                let rows = i3rs_core::distribution::x_interval_averages(
                    points.iter().map(|p| (p.x, p.y)),
                    self.interval_width,
                    self.interval_origin,
                );
                self.interval_cache = Some(CachedIntervalAverages { key, rows });
            }
            &self.interval_cache.as_ref().unwrap().rows
        } else {
            &[]
        };
        if self.show_interval_averages {
            ui.label(format!(
                "{} populated X intervals · {} native samples",
                averages.len(),
                points.len()
            ));
            let mut csv = i3rs_core::distribution::x_interval_csv(
                &format!("{} · {} vs {}", shared.file_name, y_name, x_name),
                &x_unit,
                &y_unit,
                shared.analysis_range(),
                averages,
                true,
            );
            for o in overlay_entries {
                csv.push_str(&i3rs_core::distribution::x_interval_csv(
                    &o.label,
                    &x_unit,
                    &y_unit,
                    o.range,
                    &o.averages,
                    false,
                ));
            }
            super::calculations::export_buttons(ui, &csv);
        }
        let (colored, color_bands_generation) = if let Some(c) = &self.color_channel {
            let color_freq = resolve_plotted_channel_display_meta(c, shared).2;
            let color_interp = resolve_plotted_channel_interpolation(c, shared);
            let key = ColorBandCacheKey {
                generation: cache_generation,
                color_data_ptr: c.data.as_ptr() as usize,
                color_data_len: c.data.len(),
                color_freq_bits: color_freq.to_bits(),
                color_interp,
                color_transform: display_transform_fingerprint(c),
                color_bands: self.color_bands,
            };
            if self
                .color_band_cache
                .as_ref()
                .is_none_or(|cached| cached.key != key)
            {
                let mut bands = vec![Vec::new(); self.color_bands.len()];
                for p in points {
                    let v = i3rs_core::channels::sample_with_policy(
                        &c.data,
                        color_freq,
                        p.time,
                        color_interp,
                    )
                    .map(|v| transform_channel_value(c, v))
                    .unwrap_or(f64::NAN);
                    bands[self.color_bands.index(v)].push(PlotPoint::new(p.x, p.y));
                }
                self.color_band_generation = self.color_band_generation.wrapping_add(1);
                self.color_band_cache = Some(CachedScatterColorBands {
                    key,
                    generation: self.color_band_generation,
                    bands,
                });
            }
            let cached = self.color_band_cache.as_ref().unwrap();
            (Some(cached.bands.as_slice()), cached.generation)
        } else {
            self.color_band_cache = None;
            (None, 0)
        };
        let plot_points = &cache.plot_points;
        let data_bounds_opt = cache.data_bounds;

        let allowed_bounds = padded_bounds(data_bounds_opt, self.bounds_padding_frac).map(
            |((x_min, x_max), (y_min, y_max))| {
                PlotBounds::from_min_max([x_min, y_min], [x_max, y_max])
            },
        );
        let plot = if let Some(bounds) = allowed_bounds {
            plot.default_x_bounds(bounds.min()[0], bounds.max()[0])
                .default_y_bounds(bounds.min()[1], bounds.max()[1])
        } else {
            plot
        };

        // Cursor highlight point
        let cursor_point = shared.cursor_time.and_then(|t| {
            let x_val = transform_channel_value(x_ch, interp_at_time(&x_ch.data, x_freq, t)?);
            let y_val = transform_channel_value(y_ch, interp_at_time(&y_ch.data, y_freq, t)?);
            Some([x_val, y_val])
        });
        let mut clicked_cursor_time = None;

        let series_name = format!("{} vs {}", y_name, x_name);
        let display_cache = &mut self.display_cache;

        let plot_response = plot.show(ui, |plot_ui| {
            let plot_bounds = plot_ui.plot_bounds();
            let frame = plot_ui.transform().frame();
            let ppp = plot_ui.response().ctx.pixels_per_point();
            let grid_w = ((frame.width() * ppp).ceil() as usize).clamp(1, SCATTER_MAX_GRID_DIM);
            let grid_h = ((frame.height() * ppp).ceil() as usize).clamp(1, SCATTER_MAX_GRID_DIM);
            let bounds_bits = [
                plot_bounds.min()[0].to_bits(),
                plot_bounds.min()[1].to_bits(),
                plot_bounds.max()[0].to_bits(),
                plot_bounds.max()[1].to_bits(),
            ];
            let display_key = ScatterDisplayKey {
                cache_generation,
                color_bands_generation,
                overlay_generation,
                density: self.density,
                bounds_bits,
                grid_w,
                grid_h,
            };
            let need_display_rebuild = display_cache.as_ref().is_none_or(|c| c.key != display_key);
            if need_display_rebuild {
                let (plain_points, band_points, density_plain, density_bands) = if self.density {
                    if let Some(bands) = colored {
                        let grouped = bands
                            .iter()
                            .map(|b| {
                                let pairs: Vec<[f64; 2]> = b.iter().map(|p| [p.x, p.y]).collect();
                                group_density_cells(&pairs, data_bounds_opt)
                            })
                            .collect();
                        (Vec::new(), Vec::new(), Vec::new(), grouped)
                    } else {
                        let pairs: Vec<[f64; 2]> = plot_points.iter().map(|p| [p.x, p.y]).collect();
                        (
                            Vec::new(),
                            Vec::new(),
                            group_density_cells(&pairs, data_bounds_opt),
                            Vec::new(),
                        )
                    }
                } else if let Some(bands) = colored {
                    let dedup_bands = bands
                        .iter()
                        .map(|b| {
                            if b.len() > SCATTER_DEDUP_THRESHOLD {
                                deduplicate_scatter_points(b, plot_bounds, grid_w, grid_h)
                            } else {
                                Vec::new()
                            }
                        })
                        .collect();
                    (Vec::new(), dedup_bands, Vec::new(), Vec::new())
                } else if plot_points.len() > SCATTER_DEDUP_THRESHOLD {
                    let dedup =
                        deduplicate_scatter_points(plot_points, plot_bounds, grid_w, grid_h);
                    (dedup, Vec::new(), Vec::new(), Vec::new())
                } else {
                    (Vec::new(), Vec::new(), Vec::new(), Vec::new())
                };
                let overlays = if self.density {
                    Vec::new()
                } else {
                    overlay_entries
                        .iter()
                        .map(|overlay| {
                            if let Some(bands) = &overlay.bands {
                                let band_points = bands
                                    .iter()
                                    .map(|values| {
                                        if values.len() > SCATTER_DEDUP_THRESHOLD {
                                            deduplicate_scatter_points(
                                                values,
                                                plot_bounds,
                                                grid_w,
                                                grid_h,
                                            )
                                        } else {
                                            Vec::new()
                                        }
                                    })
                                    .collect();
                                CachedOverlayDisplay {
                                    plain_points: Vec::new(),
                                    band_points,
                                }
                            } else if overlay.plot_points.len() > SCATTER_DEDUP_THRESHOLD {
                                CachedOverlayDisplay {
                                    plain_points: deduplicate_scatter_points(
                                        &overlay.plot_points,
                                        plot_bounds,
                                        grid_w,
                                        grid_h,
                                    ),
                                    band_points: Vec::new(),
                                }
                            } else {
                                CachedOverlayDisplay {
                                    plain_points: Vec::new(),
                                    band_points: Vec::new(),
                                }
                            }
                        })
                        .collect()
                };
                *display_cache = Some(CachedScatterDisplay {
                    key: display_key,
                    plain_points,
                    band_points,
                    density_plain,
                    density_bands,
                    overlays,
                });
            }
            let display = display_cache.as_ref().unwrap();

            for (overlay_idx, overlay) in overlay_entries.iter().enumerate() {
                if self.show_regression
                    && let Some(r) = &overlay.fit
                {
                    let low = overlay
                        .points
                        .iter()
                        .map(|p| p.x)
                        .fold(f64::INFINITY, f64::min);
                    let high = overlay
                        .points
                        .iter()
                        .map(|p| p.x)
                        .fold(f64::NEG_INFINITY, f64::max);
                    if high > low {
                        plot_ui.line(
                            Line::new(
                                format!("{} · regression", overlay.label),
                                vec![
                                    [low, low * r.slope + r.intercept],
                                    [high, high * r.slope + r.intercept],
                                ],
                            )
                            .color(overlay.color),
                        );
                    }
                }
                if let Some(bands) = &overlay.bands {
                    for (band, values) in bands.iter().enumerate() {
                        if !self.band_presentation.visible(band) {
                            continue;
                        }
                        if self.density {
                            if let Some(groups) = &overlay.density_bands {
                                draw_density_groups(
                                    plot_ui,
                                    &groups[band],
                                    self.band_presentation.color(self.color_bands, band),
                                    point_size,
                                    &format!(
                                        "{} · {}",
                                        overlay.label,
                                        self.color_bands.label(band)
                                    ),
                                );
                            }
                            continue;
                        }
                        let name = format!(
                            "{} · {} · {} samples",
                            overlay.label,
                            self.color_bands.label(band),
                            values.len()
                        );
                        let slice = if values.len() > SCATTER_DEDUP_THRESHOLD {
                            display.overlays[overlay_idx].band_points[band].as_slice()
                        } else {
                            values.as_slice()
                        };
                        plot_ui.points(
                            Points::new(name, PlotPoints::Borrowed(slice))
                                .radius(point_size)
                                .filled(false)
                                .color(self.band_presentation.color(self.color_bands, band)),
                        );
                    }
                } else if self.density {
                    if let Some(groups) = &overlay.density_plain {
                        draw_density_groups(
                            plot_ui,
                            groups,
                            overlay.color,
                            point_size,
                            &overlay.label,
                        );
                    }
                } else {
                    let name = format!("{} · {} samples", overlay.label, overlay.points.len());
                    let slice = if overlay.plot_points.len() > SCATTER_DEDUP_THRESHOLD {
                        display.overlays[overlay_idx].plain_points.as_slice()
                    } else {
                        overlay.plot_points.as_slice()
                    };
                    plot_ui.points(
                        Points::new(name, PlotPoints::Borrowed(slice))
                            .radius(point_size)
                            .color(overlay.color),
                    );
                }
            }
            if self.show_interval_averages {
                draw_interval_averages(
                    plot_ui,
                    "X interval averages",
                    averages,
                    egui::Color32::LIGHT_RED,
                );
                for o in overlay_entries {
                    draw_interval_averages(
                        plot_ui,
                        &format!("{} · averages", o.label),
                        &o.averages,
                        o.color,
                    );
                }
            }
            if let Some(bands) = colored {
                for (i, values) in bands.iter().enumerate() {
                    if !self.band_presentation.visible(i) {
                        continue;
                    }
                    if self.density {
                        draw_density_groups(
                            plot_ui,
                            &display.density_bands[i],
                            self.band_presentation.color(self.color_bands, i),
                            point_size,
                            &self.color_bands.label(i),
                        );
                        continue;
                    }
                    let slice = if values.len() > SCATTER_DEDUP_THRESHOLD {
                        display.band_points[i].as_slice()
                    } else {
                        values.as_slice()
                    };
                    plot_ui.points(
                        Points::new(
                            format!("{} · n={}", self.color_bands.label(i), values.len()),
                            PlotPoints::Borrowed(slice),
                        )
                        .radius(point_size)
                        .color(self.band_presentation.color(self.color_bands, i)),
                    );
                }
            } else if self.density {
                draw_density_groups(
                    plot_ui,
                    &display.density_plain,
                    color,
                    point_size,
                    &series_name,
                );
            } else {
                let slice = if plot_points.len() > SCATTER_DEDUP_THRESHOLD {
                    display.plain_points.as_slice()
                } else {
                    plot_points.as_slice()
                };
                plot_ui.points(
                    Points::new(&series_name, PlotPoints::Borrowed(slice))
                        .shape(MarkerShape::Circle)
                        .radius(point_size)
                        .color(color),
                );
            }
            if self.show_regression
                && let (Some(r), Some(((lo, hi), _))) = (&regression, cache.data_bounds)
            {
                plot_ui.line(
                    Line::new(
                        "Regression",
                        vec![
                            [lo, lo * r.slope + r.intercept],
                            [hi, hi * r.slope + r.intercept],
                        ],
                    )
                    .color(egui::Color32::WHITE),
                );
            }

            if let Some(cp) = cursor_point {
                plot_ui.points(
                    Points::new("", PlotPoints::new(vec![cp]))
                        .radius(point_size * 4.0)
                        .color(egui::Color32::WHITE),
                );
            }

            if plot_ui.response().clicked()
                && let Some(pointer_pos) = plot_ui.response().interact_pointer_pos()
                && let Some(point) = nearest_scatter_point(
                    points,
                    pointer_pos,
                    plot_ui,
                    point_size.max(1.0) * 2.5 + 4.0,
                )
            {
                clicked_cursor_time = Some(point.time);
            }

            if self.lock_bounds
                && let Some(allowed_bounds) = allowed_bounds
            {
                let clamped = clamp_plot_bounds(plot_ui.plot_bounds(), allowed_bounds);
                plot_ui.set_plot_bounds(clamped);
            }
        });

        plot_response.response.context_menu(|ui| {
            let mut clear_x = false;
            let mut sync_x_color = false;
            if let Some(channel) = self.x_channel.as_mut() {
                ui.menu_button("X Channel", |ui| {
                    let old_color = channel.color;
                    if show_plotted_channel_display_menu(ui, channel, shared) {
                        clear_x = true;
                    } else if channel.color != old_color {
                        sync_x_color = true;
                    }
                });
            }

            let mut clear_y = false;
            let mut sync_y_color = false;
            if let Some(channel) = self.y_channel.as_mut() {
                ui.menu_button("Y Channel", |ui| {
                    let old_color = channel.color;
                    if show_plotted_channel_display_menu(ui, channel, shared) {
                        clear_y = true;
                    } else if channel.color != old_color {
                        sync_y_color = true;
                    }
                });
            }

            if clear_x {
                self.x_channel = None;
                self.clear_caches();
                ui.close();
            } else if sync_x_color {
                self.sync_series_color_from_x();
            }
            if clear_y {
                self.y_channel = None;
                self.clear_caches();
                ui.close();
            } else if sync_y_color {
                self.sync_series_color_from_y();
            }
        });

        if let Some(cursor_time) = clicked_cursor_time {
            shared.seek(cursor_time);
        }
    }
}

fn data_bounds(points: &[PlotPoint]) -> Option<((f64, f64), (f64, f64))> {
    let mut x_min = f64::INFINITY;
    let mut x_max = f64::NEG_INFINITY;
    let mut y_min = f64::INFINITY;
    let mut y_max = f64::NEG_INFINITY;

    for point in points {
        x_min = x_min.min(point.x);
        x_max = x_max.max(point.x);
        y_min = y_min.min(point.y);
        y_max = y_max.max(point.y);
    }

    (x_min.is_finite() && x_max.is_finite() && y_min.is_finite() && y_max.is_finite())
        .then_some(((x_min, x_max), (y_min, y_max)))
}

fn padded_bounds(
    bounds: Option<((f64, f64), (f64, f64))>,
    padding_frac: f64,
) -> Option<((f64, f64), (f64, f64))> {
    let ((x_min, x_max), (y_min, y_max)) = bounds?;
    let x_pad = axis_padding(x_min, x_max, padding_frac);
    let y_pad = axis_padding(y_min, y_max, padding_frac);
    Some((
        (x_min - x_pad, x_max + x_pad),
        (y_min - y_pad, y_max + y_pad),
    ))
}

fn axis_padding(min: f64, max: f64, padding_frac: f64) -> f64 {
    let span = (max - min).abs();
    if span > f64::EPSILON {
        span * padding_frac.max(0.0)
    } else {
        let anchor = max.abs().max(1.0);
        anchor * padding_frac.max(0.0)
    }
}

fn clamp_plot_bounds(current: PlotBounds, allowed: PlotBounds) -> PlotBounds {
    PlotBounds::from_min_max(
        [
            clamp_axis_bounds(
                current.min()[0],
                current.max()[0],
                allowed.min()[0],
                allowed.max()[0],
            )
            .0,
            clamp_axis_bounds(
                current.min()[1],
                current.max()[1],
                allowed.min()[1],
                allowed.max()[1],
            )
            .0,
        ],
        [
            clamp_axis_bounds(
                current.min()[0],
                current.max()[0],
                allowed.min()[0],
                allowed.max()[0],
            )
            .1,
            clamp_axis_bounds(
                current.min()[1],
                current.max()[1],
                allowed.min()[1],
                allowed.max()[1],
            )
            .1,
        ],
    )
}

fn clamp_axis_bounds(
    current_min: f64,
    current_max: f64,
    allowed_min: f64,
    allowed_max: f64,
) -> (f64, f64) {
    let allowed_span = allowed_max - allowed_min;
    let current_span = current_max - current_min;

    if !allowed_span.is_finite() || allowed_span <= 0.0 {
        return (current_min, current_max);
    }

    if !current_span.is_finite() || current_span >= allowed_span {
        return (allowed_min, allowed_max);
    }

    let mut min = current_min;
    let mut max = current_max;

    if min < allowed_min {
        let delta = allowed_min - min;
        min += delta;
        max += delta;
    }
    if max > allowed_max {
        let delta = max - allowed_max;
        min -= delta;
        max -= delta;
    }

    (min, max)
}

#[cfg(test)]
/// Build scatter plot points by resampling both channels to a common frequency.
fn build_scatter_points(
    x_channel: &PlottedChannel,
    x_freq: f64,
    y_channel: &PlottedChannel,
    y_freq: f64,
    target_freq: f64,
    t0: f64,
    t1: f64,
) -> Vec<ScatterPoint> {
    if target_freq == 0.0
        || x_freq == 0.0
        || y_freq == 0.0
        || !t0.is_finite()
        || !t1.is_finite()
        || t1 <= t0
    {
        return Vec::new();
    }

    let start_sample = (t0.max(0.0) * target_freq).ceil() as usize;
    let end_sample = (t1 * target_freq).ceil() as usize;
    let end_sample = end_sample
        .min((x_channel.data.len() as f64 * target_freq / x_freq) as usize)
        .min((y_channel.data.len() as f64 * target_freq / y_freq) as usize);

    (start_sample..end_sample)
        .filter_map(|i| {
            let time = i as f64 / target_freq;
            let x =
                transform_channel_value(x_channel, interp_at_time(&x_channel.data, x_freq, time)?);
            let y =
                transform_channel_value(y_channel, interp_at_time(&y_channel.data, y_freq, time)?);
            (x.is_finite() && y.is_finite()).then_some(ScatterPoint { x, y, time })
        })
        .collect()
}

fn nearest_scatter_point(
    points: &[ScatterPoint],
    pointer_pos: egui::Pos2,
    plot_ui: &egui_plot::PlotUi<'_>,
    max_dist_px: f32,
) -> Option<ScatterPoint> {
    let max_dist_sq = max_dist_px * max_dist_px;
    points
        .iter()
        .copied()
        .filter_map(|point| {
            let screen_pos = plot_ui.screen_from_plot(PlotPoint::new(point.x, point.y));
            let dist_sq = screen_pos.distance_sq(pointer_pos);
            (dist_sq <= max_dist_sq).then_some((point, dist_sq))
        })
        .min_by(|(_, da), (_, db)| da.partial_cmp(db).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(point, _)| point)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::YAxis;
    use std::sync::Arc;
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
    fn faster_samples_are_preserved_and_empty_ranges_are_safe() {
        let x = sample_channel(Arc::from(vec![0., 1., 2.]));
        let y = sample_channel(Arc::from(vec![0., 9., 0., 8., 0., 7.]));
        let points = build_scatter_points(&x, 1.0, &y, 2.0, 2.0, 0., 3.);
        assert_eq!(points.len(), 6);
        assert_eq!(points[1].x, 0.5);
        assert_eq!(points[1].y, 9.);
        assert!(build_scatter_points(&x, 1.0, &y, 2.0, 2.0, 10., 11.).is_empty());
        assert!(build_scatter_points(&x, 0.0, &y, 2.0, 2.0, 0., 1.).is_empty());
        let long = sample_channel(Arc::from(vec![1.; 120_001]));
        assert_eq!(
            build_scatter_points(&long, 1.0, &long, 1.0, 1.0, 0., 120_001.).len(),
            120_001
        );
    }
    #[test]
    #[ignore = "requires local i2 comparison recording"]
    fn i2_oil_scatter_counts() {
        let ld = i3rs_core::LdFile::open(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../S1_#28299_20260508_174455_02.ld"
        ))
        .unwrap();
        let x = ld
            .find_channel_by_name("CP Lotus ESP Lateral Acceleration")
            .unwrap();
        let y = ld.find_channel_by_name("Engine Oil Pressure").unwrap();
        let xc = sample_channel(Arc::from(ld.read_channel_data(x).unwrap()));
        let yc = sample_channel(Arc::from(ld.read_channel_data(y).unwrap()));
        let points =
            build_scatter_points(&xc, x.freq, &yc, y.freq, x.freq.max(y.freq), 0., 351.680);
        println!(
            "Oil samples {}, first {:.3}, last {:.3}",
            points.len(),
            points[0].time,
            points.last().unwrap().time
        );
        assert_eq!(points.len(), 17576);
        let laps = i3rs_core::detect_laps(&ld);
        let lap = &laps[3];
        let timed = build_scatter_points(
            &xc,
            x.freq,
            &yc,
            y.freq,
            x.freq.max(y.freq),
            lap.start_time,
            lap.end_time,
        );
        assert_eq!(timed.len(), 6706);
    }
}

fn density_cells(
    points: &[[f64; 2]],
    bounds: Option<((f64, f64), (f64, f64))>,
) -> Vec<([f64; 2], usize)> {
    let Some(((x0, x1), (y0, y1))) = bounds else {
        return Vec::new();
    };
    let mut cells = std::collections::BTreeMap::<(usize, usize), (f64, f64, usize)>::new();
    for &[x, y] in points {
        let key = (
            ((x - x0) / (x1 - x0).max(f64::EPSILON) * 100.).clamp(0., 99.) as usize,
            ((y - y0) / (y1 - y0).max(f64::EPSILON) * 100.).clamp(0., 99.) as usize,
        );
        let cell = cells.entry(key).or_default();
        cell.0 += x;
        cell.1 += y;
        cell.2 += 1;
    }
    cells
        .values()
        .map(|(x, y, n)| ([x / *n as f64, y / *n as f64], *n))
        .collect()
}
/// Display-only pixel-grid deduplication for dense scatter plots.
/// Always preserves the 4 global extreme points so auto-bounds stay exact.
fn deduplicate_scatter_points(
    points: &[PlotPoint],
    bounds: PlotBounds,
    grid_w: usize,
    grid_h: usize,
) -> Vec<PlotPoint> {
    if points.len() <= SCATTER_DEDUP_THRESHOLD || grid_w == 0 || grid_h == 0 {
        return points.to_vec();
    }
    let grid_w = grid_w.clamp(1, SCATTER_MAX_GRID_DIM);
    let grid_h = grid_h.clamp(1, SCATTER_MAX_GRID_DIM);
    let raw_x_min = bounds.min()[0];
    let raw_x_max = bounds.max()[0];
    let raw_y_min = bounds.min()[1];
    let raw_y_max = bounds.max()[1];
    let x_span = raw_x_max - raw_x_min;
    let y_span = raw_y_max - raw_y_min;
    if !x_span.is_finite() || !y_span.is_finite() || x_span <= 0.0 || y_span <= 0.0 {
        return points.to_vec();
    }

    let x_margin = x_span * 0.02;
    let y_margin = y_span * 0.02;
    let x_min = raw_x_min - x_margin;
    let x_max = raw_x_max + x_margin;
    let y_min = raw_y_min - y_margin;
    let y_max = raw_y_max + y_margin;
    let inv_x = grid_w as f64 / (x_max - x_min);
    let inv_y = grid_h as f64 / (y_max - y_min);

    let total_bits = grid_w.saturating_mul(grid_h);
    let mut seen = vec![0u64; total_bits.div_ceil(64)];
    let mut out = Vec::with_capacity(points.len().min(total_bits.min(16_384)));

    let mut min_x_pt: Option<PlotPoint> = None;
    let mut max_x_pt: Option<PlotPoint> = None;
    let mut min_y_pt: Option<PlotPoint> = None;
    let mut max_y_pt: Option<PlotPoint> = None;

    for &pt in points {
        if !pt.x.is_finite() || !pt.y.is_finite() {
            continue;
        }
        if min_x_pt.is_none_or(|m| pt.x < m.x) {
            min_x_pt = Some(pt);
        }
        if max_x_pt.is_none_or(|m| pt.x > m.x) {
            max_x_pt = Some(pt);
        }
        if min_y_pt.is_none_or(|m| pt.y < m.y) {
            min_y_pt = Some(pt);
        }
        if max_y_pt.is_none_or(|m| pt.y > m.y) {
            max_y_pt = Some(pt);
        }
        if pt.x < x_min || pt.x > x_max || pt.y < y_min || pt.y > y_max {
            continue;
        }
        let px = ((pt.x - x_min) * inv_x).clamp(0.0, (grid_w - 1) as f64) as usize;
        let py = ((pt.y - y_min) * inv_y).clamp(0.0, (grid_h - 1) as f64) as usize;
        let bit = py * grid_w + px;
        let word = &mut seen[bit / 64];
        let mask = 1u64 << (bit % 64);
        if (*word & mask) == 0 {
            *word |= mask;
            out.push(pt);
        }
    }

    // Ensure the 4 global extrema remain present even if outside the current view
    // so egui_plot auto-bounds / double-click-to-reset stays exact.
    for extreme in [min_x_pt, max_x_pt, min_y_pt, max_y_pt]
        .into_iter()
        .flatten()
    {
        if !out.contains(&extreme) {
            out.push(extreme);
        }
    }
    out
}

fn group_density_cells(
    points: &[[f64; 2]],
    bounds: Option<((f64, f64), (f64, f64))>,
) -> Vec<(usize, Vec<PlotPoint>)> {
    let cells = density_cells(points, bounds);
    // Bucket equal occupancies to keep rendering bounded without losing weights.
    let mut groups = std::collections::BTreeMap::<usize, Vec<PlotPoint>>::new();
    for (point, n) in cells {
        groups
            .entry(n)
            .or_default()
            .push(PlotPoint::new(point[0], point[1]));
    }
    groups.into_iter().collect()
}

fn draw_density_groups<'a>(
    plot: &mut egui_plot::PlotUi<'a>,
    groups: &'a [(usize, Vec<PlotPoint>)],
    color: egui::Color32,
    size: f32,
    name: &str,
) {
    let maximum = groups.iter().map(|(n, _)| *n).max().unwrap_or(1) as f32;
    for (n, points) in groups {
        let weight = (1. + *n as f32).ln() / (1. + maximum).ln();
        plot.points(
            Points::new(
                format!("{name} · {n} samples/cell"),
                PlotPoints::Borrowed(points.as_slice()),
            )
            .radius(size * (1. + weight * 3.))
            .color(color.gamma_multiply(0.2 + 0.8 * weight)),
        );
    }
}

fn scatter_info_points(
    x: &crate::state::PlottedChannelInfo,
    y: &crate::state::PlottedChannelInfo,
    hz: f64,
    range: (f64, f64),
) -> Vec<ScatterPoint> {
    if hz == 0.0 || x.freq == 0.0 || y.freq == 0.0 {
        return Vec::new();
    }
    let duration = (x.data.len() as f64 / x.freq).min(y.data.len() as f64 / y.freq);
    let window = i3rs_core::sample_window_for_time(
        hz,
        (duration * hz).ceil() as usize,
        range.0,
        range.1.min(duration),
    );
    (window.start_sample..window.end_sample)
        .filter_map(|i| {
            let time = i as f64 / hz;
            let sample = |info: &crate::state::PlottedChannelInfo| {
                i3rs_core::channels::sample_with_policy(
                    &info.data,
                    info.freq,
                    time,
                    info.interpolation,
                )
                .map(|v| info.transform_value(v))
            };
            let (x, y) = (sample(x)?, sample(y)?);
            (x.is_finite() && y.is_finite()).then_some(ScatterPoint { x, y, time })
        })
        .collect()
}

#[cfg(test)]
mod presentation_tests {
    use super::*;
    #[test]
    fn density_occupancies_sum_to_native_population() {
        let points = [[0., 0.], [0., 0.], [1., 1.], [1., 1.], [1., 1.]];
        let cells = density_cells(&points, Some(((0., 1.), (0., 1.))));
        assert_eq!(cells.len(), 2);
        assert_eq!(cells.iter().map(|(_, n)| *n).sum::<usize>(), 5);
    }

    #[test]
    fn deduplicate_scatter_points_reduces_dense_clusters_and_keeps_extrema() {
        let points: Vec<PlotPoint> = (0..192_000)
            .map(|i| {
                let x = ((i * 17) % 100) as f64 / 100.0;
                let y = ((i * 31) % 100) as f64 / 100.0;
                PlotPoint::new(x, y)
            })
            .collect();
        let bounds = PlotBounds::from_min_max([0.0, 0.0], [1.0, 1.0]);
        let dedup = deduplicate_scatter_points(&points, bounds, 800, 600);
        assert!(dedup.len() < 12_000, "got {} points", dedup.len());
        assert_eq!(data_bounds(&dedup), data_bounds(&points));

        // Leading NaN points must not stick as extrema.
        let mut with_leading_nan = vec![PlotPoint::new(f64::NAN, f64::NAN); 10];
        with_leading_nan.extend_from_slice(&points[..5_000]);
        let dedup_nan = deduplicate_scatter_points(&with_leading_nan, bounds, 800, 600);
        assert!(dedup_nan.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
        assert_eq!(data_bounds(&dedup_nan), data_bounds(&points[..5_000]));

        // Sparse sets pass through verbatim.
        let sparse: Vec<PlotPoint> = (0..100).map(|i| PlotPoint::new(i as f64, 0.0)).collect();
        assert_eq!(
            deduplicate_scatter_points(&sparse, bounds, 800, 600),
            sparse
        );
    }
}

fn regression_rows(
    name: &str,
    r: &i3rs_core::distribution::Regression,
    range: (f64, f64),
    x_unit: &str,
    y_unit: &str,
) -> Vec<super::calculations::ResultRow> {
    [
        ("slope", Some(r.slope)),
        ("intercept", Some(r.intercept)),
        ("R squared", r.r_squared),
    ]
    .into_iter()
    .map(|(result, value)| super::calculations::ResultRow {
        channel: name.into(),
        result: result.into(),
        start: range.0,
        end: range.1,
        count: r.count,
        value,
        unit: match result {
            "slope" => format!("{y_unit}/({x_unit})"),
            "intercept" => y_unit.into(),
            _ => String::new(),
        },
    })
    .collect()
}

#[cfg(test)]
mod export_tests {
    use super::*;
    #[test]
    fn regression_export_includes_source_range_population_and_units() {
        let r =
            i3rs_core::distribution::linear_regression([(1., 5.), (2., 8.), (3., 11.)]).unwrap();
        let rows = regression_rows(
            "Overlay A · pressure vs speed",
            &r,
            (10., 13.),
            "m/s",
            "kPa",
        );
        let csv = super::super::calculations::result_csv(&rows);
        assert_eq!(rows.len(), 3);
        assert!(csv.contains("10.000000000,13.000000000,3,3.000000000000,\"kPa/(m/s)\""));
        assert!(csv.contains("\"R squared\",10.000000000,13.000000000,3,1.000000000000"));
    }

    #[test]
    fn overlay_cache_invalidates_on_transform_color_and_filter_changes() {
        use crate::panels::graph::{LapOverlay, OverlaySource};
        use crate::state::ChannelId;

        let ld = std::sync::Arc::new(
            i3rs_core::LdFile::open(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test_data/VIR_LAP.ld"
            ))
            .unwrap(),
        );
        let mut shared = SharedState::new();
        shared.ld_file = Some(ld.clone());
        shared.data_duration = Some(ld.duration_secs());
        for idx in [1, 4, 5] {
            let data = ld.read_channel_data(&ld.channels[idx]).unwrap();
            let stats = crate::state::ChannelStats {
                min: data.iter().copied().fold(f64::INFINITY, f64::min),
                max: data.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                avg: if data.is_empty() {
                    0.0
                } else {
                    data.iter().sum::<f64>() / data.len() as f64
                },
            };
            shared.store_decoded_physical_channel(idx, data, stats);
        }
        let laps = i3rs_core::detect_laps(&ld);
        shared.activate_recording_analysis(&laps);
        shared.select_lap(Some(0));
        shared.comparisons.main_lap = Some(0);
        shared.comparisons.overlays.push(LapOverlay {
            alignment_valid: true,
            gps_align: false,
            visible: true,
            color: Some(egui::Color32::RED),
            source: OverlaySource::MainSession,
            lap_idx: 0,
            manual_offset: 0.0,
            stretch_to_reference: false,
        });

        let mut panel = ScatterPanel::new(1, "Overlay cache test");
        panel.bounds_padding_frac = 0.10;
        panel.x_channel = create_plotted_channel(ChannelId::Physical(1), &shared, 0);
        panel.y_channel = create_plotted_channel(ChannelId::Physical(4), &shared, 1);
        panel.color_channel = create_plotted_channel(ChannelId::Physical(5), &shared, 2);
        panel.color_bands = super::super::distribution::ColorBands {
            min: 0.0,
            max: 10.0,
            count: 5,
            ..Default::default()
        };

        let ctx = egui::Context::default();
        let render = |panel: &mut ScatterPanel, shared: &mut SharedState| {
            let mut out = ctx.run_ui(Default::default(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| panel.ui(ui, shared));
            });
            out.textures_delta.clear();
        };

        render(&mut panel, &mut shared);
        let entry0 = &panel.overlay_cache.as_ref().unwrap().entries[0];
        assert_eq!(entry0.color, egui::Color32::RED);
        let bands_before: Vec<usize> = entry0
            .bands
            .as_ref()
            .unwrap()
            .iter()
            .map(Vec::len)
            .collect();

        // Changing overlay color invalidates cache.
        shared.comparisons.overlays[0].color = Some(egui::Color32::GREEN);
        render(&mut panel, &mut shared);
        assert_eq!(
            panel.overlay_cache.as_ref().unwrap().entries[0].color,
            egui::Color32::GREEN
        );

        // Changing color channel display transform invalidates cache and reclassifies bands.
        let cc = panel.color_channel.as_mut().unwrap();
        cc.display_scale = 0.0;
        cc.display_offset = 9.0;
        cc.display_unit = Some("shifted".into());
        render(&mut panel, &mut shared);
        let bands_after: Vec<usize> = panel.overlay_cache.as_ref().unwrap().entries[0]
            .bands
            .as_ref()
            .unwrap()
            .iter()
            .map(Vec::len)
            .collect();
        assert_ne!(bands_before, bands_after);

        // Changing filter (trusted_only) invalidates cache via populated filter.key.
        let key_before = panel.overlay_cache.as_ref().unwrap().key.overlays[0]
            .filter_key
            .clone();
        panel.filter.trusted_only = true;
        render(&mut panel, &mut shared);
        let key_after = panel.overlay_cache.as_ref().unwrap().key.overlays[0]
            .filter_key
            .clone();
        assert_ne!(key_before, key_after);
        assert!(
            panel.overlay_cache.as_ref().unwrap().entries[0]
                .points
                .is_empty()
        );
    }

    #[test]
    fn overlay_display_points_are_cached_and_reused_across_frames() {
        use crate::panels::graph::{LapOverlay, OverlaySource};
        use crate::state::ChannelId;

        let n = 6_000usize;
        let x_data: Vec<f64> = (0..n).map(|i| ((i * 17) % 100) as f64).collect();
        let y_data: Vec<f64> = (0..n).map(|i| ((i * 31) % 100) as f64).collect();
        let mut shared = SharedState::new();
        shared.data_duration = Some(n as f64);
        shared.laps = vec![i3rs_core::Lap {
            number: 1,
            name: "Lap 1".into(),
            start_time: 0.0,
            end_time: n as f64,
        }];
        shared.select_lap(Some(0));
        shared.comparisons.main_lap = Some(0);
        shared.comparisons.overlays.push(LapOverlay {
            alignment_valid: true,
            gps_align: false,
            visible: true,
            color: Some(egui::Color32::RED),
            source: OverlaySource::MainSession,
            lap_idx: 0,
            manual_offset: 0.0,
            stretch_to_reference: false,
        });
        shared.store_decoded_physical_channel(
            0,
            x_data,
            crate::state::ChannelStats {
                min: 0.0,
                max: 99.0,
                avg: 49.5,
            },
        );
        shared.store_decoded_physical_channel(
            1,
            y_data,
            crate::state::ChannelStats {
                min: 0.0,
                max: 99.0,
                avg: 49.5,
            },
        );

        let mut panel = ScatterPanel::new(2, "Overlay dedup cache");
        panel.bounds_padding_frac = 0.10;
        let make_math = |shared: &mut SharedState, name: &str, data: Vec<f64>| {
            let mut mc = shared.create_math_channel_def(name.into(), "0".into(), "".into(), 2);
            mc.data = Some(std::sync::Arc::from(data));
            mc.freq = 1.0;
            mc.options.output_freq = Some(1.0);
            mc.cached_min = 0.0;
            mc.cached_max = 99.0;
            mc.cached_avg = 49.5;
            let idx = shared.math_channels.len();
            shared.math_channels.push(mc);
            create_plotted_channel(ChannelId::Math(idx), shared, idx)
        };
        panel.x_channel = make_math(
            &mut shared,
            "X",
            (0..n).map(|i| ((i * 17) % 100) as f64).collect(),
        );
        panel.y_channel = make_math(
            &mut shared,
            "Y",
            (0..n).map(|i| ((i * 31) % 100) as f64).collect(),
        );

        let ctx = egui::Context::default();
        let render = |panel: &mut ScatterPanel, shared: &mut SharedState| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| panel.ui(ui, shared));
                },
            );
            out.textures_delta.clear();
        };

        render(&mut panel, &mut shared);
        let first_ptr = panel.display_cache.as_ref().unwrap().overlays[0]
            .plain_points
            .as_ptr();
        let first_len = panel.display_cache.as_ref().unwrap().overlays[0]
            .plain_points
            .len();
        assert!(first_len > 0 && first_len < n);

        render(&mut panel, &mut shared);
        let second_ptr = panel.display_cache.as_ref().unwrap().overlays[0]
            .plain_points
            .as_ptr();
        assert_eq!(first_ptr, second_ptr);
    }
}

fn draw_interval_averages(
    plot: &mut egui_plot::PlotUi,
    label: &str,
    rows: &[i3rs_core::distribution::XIntervalAverage],
    color: egui::Color32,
) {
    let points: Vec<_> = rows
        .iter()
        .map(|r| [(r.lower + r.upper) / 2., r.mean_y])
        .collect();
    plot.line(
        Line::new(label, points.clone())
            .color(color)
            .style(egui_plot::LineStyle::dashed_dense()),
    );
    plot.points(
        Points::new(label, points)
            .shape(MarkerShape::Diamond)
            .radius(4.)
            .color(color),
    );
}

fn quoted_reference(name: &str) -> Option<String> {
    if !name.contains('"') {
        Some(format!("\"{name}\""))
    } else if !name.contains('\'') {
        Some(format!("'{name}'"))
    } else {
        None
    }
}
fn channel_expression(pc: &PlottedChannel, shared: &SharedState) -> Option<String> {
    let (name, unit, _, _) = super::utils::resolve_channel_meta(pc.channel_id, shared);
    let reference = pc
        .requested_reference
        .as_ref()
        .map_or(name.as_str(), |r| r.0.as_str());
    let quoted = quoted_reference(reference)?;
    let explicit_unit = if unit.is_empty() {
        quoted
    } else {
        format!("{quoted}[{unit}]")
    };
    Some(format!(
        "(({explicit_unit})*{:.15}+{:.15})",
        pc.display_scale, pc.display_offset
    ))
}
fn regression_gate_expression(gate: &str, trusted: Option<&[(f64, f64)]>) -> Option<String> {
    let base = if gate.trim().is_empty() {
        "1".into()
    } else {
        quoted_reference(gate.trim())?
    };
    Some(if let Some(ranges) = trusted {
        let mask = ranges.iter().fold("0".to_owned(), |acc, (a, b)| {
            format!("max({acc},((time()>={a:.12})*(time()<{b:.12})))")
        });
        format!("({base})*({mask})")
    } else {
        base
    })
}
