//! Native acquisition and conversion UI with bounded background workers.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use egui::Context;
use i3rs_core::m1::{
    capture::{
        CaptureError, CaptureErrorKind, CaptureLimits, CaptureProgress, CaptureStage,
        DeviceInspection, EraseProgress, EraseResult, EraseStage, SystemSummary, download_raw,
        erase_logging_systems, inspect_device,
    },
    conversion::{
        ConversionError, ConversionLimits, ConversionProgress, ConversionResult, ConversionStage,
        ConversionState, convert_capture_directory, convert_image_file, recover_capture_directory,
    },
    discovery::{DiscoveryReport, discover},
    transport::CancellationToken,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const ERASE_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConversionMode {
    Image,
    RawBundle,
    PartialRawBundle,
}

enum PostDownloadClear {
    NotRequested,
    SkippedPartial,
    Outcome(SocketAddr, Box<Result<EraseResult, CaptureError>>),
}

enum Finished {
    Scan(Result<DiscoveryReport, String>),
    Inspect(SocketAddr, Result<DeviceInspection, CaptureError>),
    Cleared(SocketAddr, Result<EraseResult, CaptureError>),
    DownloadFailed(CaptureError),
    Converted {
        raw: Option<PathBuf>,
        raw_diagnostics: Vec<String>,
        result: Result<ConversionResult, ConversionError>,
        clear: PostDownloadClear,
    },
    WorkerFailed,
}

enum JobEvent {
    Progress(CaptureProgress),
    Converting(ConversionProgress),
    Erasing(EraseProgress),
    Finished(Box<Finished>),
}

struct Job {
    events: Receiver<JobEvent>,
    cancellation: CancellationToken,
    label: &'static str,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancellation.cancel();
        // Dropping the receiver releases a worker blocked on its final send.
        // Worker handles are detached; the GUI never waits for network cleanup.
    }
}

struct InspectedDevice {
    endpoint: SocketAddr,
    summary: DeviceInspection,
}

struct DownloadSnapshot {
    endpoint: SocketAddr,
    systems: Vec<u8>,
    destination: PathBuf,
    clear_after_download: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct ClearSnapshot {
    endpoint: SocketAddr,
    systems: Vec<u8>,
}

#[derive(Default)]
pub struct M1DownloadUi {
    pub open: bool,
    endpoint: String,
    discovery: Option<DiscoveryReport>,
    inspected: Option<InspectedDevice>,
    selected: [bool; 8],
    destination: Option<PathBuf>,
    clear_after_download: bool,
    confirm_clear: Option<ClearSnapshot>,
    job: Option<Job>,
    download_started: Option<Instant>,
    progress: Option<CaptureProgress>,
    erase_progress: Option<EraseProgress>,
    status: String,
    details: Vec<String>,
    result_directory: Option<PathBuf>,
    recoverable_bundle: Option<PathBuf>,
    conversion_progress: Option<ConversionProgress>,
    recordings: Vec<PathBuf>,
    pending_open: Option<PathBuf>,
}

impl M1DownloadUi {
    /// Cancel any active M1 worker on application exit and wait briefly for it
    /// to flush its incomplete manifest before the process terminates.
    pub fn shutdown_gracefully(&mut self) {
        let Some(job) = self.job.take() else {
            return;
        };
        job.cancellation.cancel();
        let deadline = std::time::Instant::now() + EXIT_FLUSH_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match job.events.recv_timeout(remaining) {
                Ok(JobEvent::Finished(finished)) => {
                    self.finish(*finished);
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }

    /// Poll workers even while the window is closed, so completion and retained
    /// partial-bundle paths remain available when it is reopened.
    pub fn show(&mut self, ctx: &Context) -> Option<PathBuf> {
        self.poll(ctx);
        if !self.open {
            self.cancel();
            return self.pending_open.take();
        }
        let mut open = self.open;
        egui::Window::new("Download M1 Logs")
            .open(&mut open)
            .default_size([560., 460.])
            .vscroll(true)
            .show(ctx, |ui| self.contents(ui));
        self.open = open;
        if !open {
            self.confirm_clear = None;
            self.cancel();
        }
        self.pending_open.take()
    }

    fn contents(&mut self, ui: &mut egui::Ui) {
        let busy = self.job.is_some();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Scan for devices"))
                .clicked()
            {
                self.start_scan(ui.ctx());
            }
        });
        let mut chosen_endpoint = None;
        if let Some(report) = &self.discovery {
            if report.devices.is_empty() {
                ui.weak("No devices found. Check your Ethernet connection.");
            }
            for device in &report.devices {
                ui.label(&device.fullname);
                for endpoint in &device.endpoints {
                    let interfaces = endpoint
                        .interfaces
                        .iter()
                        .map(|interface| interface.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let label = if interfaces.is_empty() {
                        endpoint.address.to_string()
                    } else {
                        format!("{} · {interfaces}", endpoint.address)
                    };
                    if ui.add_enabled(!busy, egui::Button::new(label)).clicked() {
                        chosen_endpoint = Some(endpoint.address.to_string());
                    }
                }
                for address in &device.unusable_endpoints {
                    ui.weak(format!("Unavailable: {address}"));
                }
            }
            for warning in &report.warnings {
                ui.colored_label(ui.visuals().warn_fg_color, warning);
            }
        }
        if let Some(endpoint) = chosen_endpoint {
            self.set_endpoint(endpoint);
        }
        ui.separator();
        ui.label("Device address");
        let response = ui.add_enabled(
            !busy,
            egui::TextEdit::singleline(&mut self.endpoint)
                .hint_text("IP:port (e.g. 192.168.1.10:5555)")
                .desired_width(f32::INFINITY),
        );
        if response.changed() {
            self.invalidate_inspection();
        }
        let endpoint = parse_endpoint(&self.endpoint);
        if !self.endpoint.trim().is_empty()
            && let Err(error) = &endpoint
        {
            ui.colored_label(ui.visuals().warn_fg_color, error);
        }
        if ui
            .add_enabled(!busy && endpoint.is_ok(), egui::Button::new("Check device"))
            .clicked()
            && let Ok(endpoint) = endpoint
        {
            self.start_inspect(endpoint, ui.ctx());
        }
        self.show_systems(ui, busy);
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Choose folder…"))
                .clicked()
                && let Some(folder) = rfd::FileDialog::new()
                    .set_title("Choose download folder")
                    .pick_folder()
            {
                self.destination = Some(folder);
            }
            match &self.destination {
                Some(folder) => {
                    ui.label(folder.display().to_string());
                }
                None => {
                    ui.weak("No folder selected");
                }
            }
        });
        let clear_snapshot = self.clear_snapshot();
        if clear_snapshot.is_err() {
            self.clear_after_download = false;
        }
        if self.confirm_clear.as_ref() != clear_snapshot.as_ref().ok() {
            self.confirm_clear = None;
        }
        if self.inspected.is_some() {
            ui.add_enabled(
                !busy && clear_snapshot.is_ok(),
                egui::Checkbox::new(
                    &mut self.clear_after_download,
                    "Clear logs from device after download",
                ),
            );
        }
        let snapshot = self.download_snapshot();
        let reason = snapshot.as_ref().err().cloned();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !busy && snapshot.is_ok(),
                    egui::Button::new("Download logs"),
                )
                .clicked()
                && let Ok(snapshot) = snapshot
            {
                self.confirm_clear = None;
                self.start_download(snapshot, ui.ctx());
            }
            if ui
                .add_enabled(
                    !busy && clear_snapshot.is_ok() && self.confirm_clear.is_none(),
                    egui::Button::new("Clear logs…"),
                )
                .clicked()
                && let Ok(clear) = clear_snapshot
            {
                self.confirm_clear = Some(clear);
            }
        });
        if let Some(pending) = self.confirm_clear.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "Clear saved logs on {}?",
                        format_system_list(&pending.systems)
                    ),
                );
                if ui.add_enabled(!busy, egui::Button::new("Clear")).clicked() {
                    self.confirm_clear = None;
                    self.start_clear(pending, ui.ctx());
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_clear = None;
                }
            });
        }
        if !busy
            && endpoint.is_ok()
            && let Some(reason) = reason
        {
            ui.weak(reason);
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            let ready = !busy && self.destination.is_some();
            if ui
                .add_enabled(ready, egui::Button::new("Convert M1 image…"))
                .clicked()
                && let Some(source) = rfd::FileDialog::new()
                    .set_title("Choose M1 image")
                    .add_filter("M1 image", &["m1dli"])
                    .pick_file()
            {
                self.start_conversion(source, ConversionMode::Image, ui.ctx());
            }
            if ui
                .add_enabled(ready, egui::Button::new("Convert raw capture…"))
                .clicked()
                && let Some(source) = rfd::FileDialog::new()
                    .set_title("Choose raw capture folder")
                    .pick_folder()
            {
                self.start_conversion(source, ConversionMode::RawBundle, ui.ctx());
            }
            if ui
                .add_enabled(ready, egui::Button::new("Recover incomplete capture…"))
                .clicked()
                && let Some(source) = rfd::FileDialog::new()
                    .set_title("Choose incomplete capture folder")
                    .pick_folder()
            {
                self.start_conversion(source, ConversionMode::PartialRawBundle, ui.ctx());
            }
        });
        if let Some(job) = &self.job {
            let cancelling = job.cancellation.is_cancelled();
            let active_label = if cancelling {
                "Cancelling…"
            } else if let Some(progress) = &self.progress {
                capture_stage_label(progress.stage)
            } else if let Some(progress) = &self.conversion_progress {
                conversion_stage_label(progress.stage)
            } else if let Some(progress) = &self.erase_progress {
                erase_stage_label(progress.stage)
            } else {
                job.label
            };
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(active_label);
                if ui
                    .add_enabled(!cancelling, egui::Button::new("Cancel"))
                    .clicked()
                {
                    job.cancellation.cancel();
                }
            });
        }
        if let Some(progress) = &self.progress {
            if progress.sectors_total > 0 {
                let fraction = (progress.sectors_complete as f32 / progress.sectors_total as f32)
                    .clamp(0.0, 1.0);
                ui.add(egui::ProgressBar::new(fraction).show_percentage());
            }
            let rate = self
                .download_started
                .map(|started| format_rate(progress.bytes, started.elapsed()))
                .filter(|rate| !rate.is_empty())
                .map(|rate| format!(" · {rate}"))
                .unwrap_or_default();
            if progress.sectors_total > 0 {
                ui.label(format!(
                    "{} / {} sectors · {}{rate}",
                    progress.sectors_complete,
                    progress.sectors_total,
                    format_bytes(progress.bytes),
                ));
            } else if progress.bytes > 0 {
                ui.label(format!("{}{rate}", format_bytes(progress.bytes)));
            }
            if let Some(system) = progress.system {
                ui.weak(format!("System {}", u16::from(system) + 1));
            }
        }
        if let Some(progress) = &self.conversion_progress
            && progress.files_total > 0
        {
            ui.label(format!(
                "{} / {} recordings · {}",
                progress.files_complete,
                progress.files_total,
                format_bytes(progress.bytes_written),
            ));
        }
        if let Some(progress) = &self.erase_progress
            && let Some(system) = progress.system
        {
            ui.weak(format!(
                "System {} ({} / {})",
                u16::from(system) + 1,
                progress.systems_complete + 1,
                progress.systems_total,
            ));
        }
        if !self.status.is_empty() {
            ui.separator();
            ui.label(&self.status);
        }
        if let Some(bundle) = self.recoverable_bundle.clone() {
            let ready = !busy && self.destination.is_some();
            if ui
                .add_enabled(ready, egui::Button::new("Recover partial logs"))
                .clicked()
            {
                self.start_conversion(bundle, ConversionMode::PartialRawBundle, ui.ctx());
            }
        }
        if let Some(directory) = &self.result_directory {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Saved to: {}", directory.display()));
                if ui.button("Copy path").clicked() {
                    ui.ctx().copy_text(directory.to_string_lossy().into_owned());
                }
            });
        }
        for path in &self.recordings {
            if ui
                .button(format!(
                    "Open {}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ))
                .clicked()
            {
                self.pending_open = Some(path.clone());
            }
        }
        if !self.details.is_empty() {
            egui::CollapsingHeader::new("Details")
                .default_open(false)
                .show(ui, |ui| {
                    for line in &self.details {
                        ui.weak(line);
                    }
                });
        }
    }

    fn show_systems(&mut self, ui: &mut egui::Ui, busy: bool) {
        let Some(inspected) = &self.inspected else {
            return;
        };
        ui.separator();
        ui.label("Logging systems");
        if !inspected.summary.permissions_available {
            ui.colored_label(ui.visuals().warn_fg_color, "Permissions unavailable.");
        }
        if inspected.summary.systems.is_empty() {
            ui.weak("No logging systems found.");
        }
        for system in &inspected.summary.systems {
            let Some(selected) = self.selected.get_mut(usize::from(system.id)) else {
                ui.colored_label(ui.visuals().warn_fg_color, "Unrecognized logging system.");
                continue;
            };
            let eligible =
                can_download(&inspected.summary, system) || can_erase(&inspected.summary, system);
            let detail = system_reason(&inspected.summary, system);
            ui.add_enabled(
                !busy && eligible,
                egui::Checkbox::new(
                    selected,
                    format!("System {} · {detail}", u16::from(system.id) + 1),
                ),
            );
            if let Some(error) = &system.plan_error {
                ui.colored_label(ui.visuals().warn_fg_color, error);
            }
        }
        if let Some(diagnostic) = &inspected.summary.disconnect_diagnostic {
            ui.colored_label(ui.visuals().warn_fg_color, diagnostic);
        }
    }

    fn set_endpoint(&mut self, endpoint: String) {
        if self.endpoint != endpoint {
            self.endpoint = endpoint;
            self.invalidate_inspection();
        }
    }

    fn invalidate_inspection(&mut self) {
        self.inspected = None;
        self.selected = [false; 8];
        self.clear_after_download = false;
        self.confirm_clear = None;
    }

    fn clear_snapshot(&self) -> Result<ClearSnapshot, String> {
        let endpoint = parse_endpoint(&self.endpoint)?;
        let inspected = self.inspected.as_ref().ok_or("Check the device first.")?;
        if inspected.endpoint != endpoint
            || inspected.summary.endpoint.parse::<SocketAddr>() != Ok(endpoint)
        {
            return Err("Address changed — check the device again.".into());
        }
        let mut systems = Vec::new();
        for (id, selected) in self.selected.iter().enumerate() {
            if !selected {
                continue;
            }
            let system = inspected
                .summary
                .systems
                .iter()
                .find(|system| usize::from(system.id) == id)
                .ok_or("Selected system is no longer available.")?;
            if !can_erase(&inspected.summary, system) {
                return Err("Selected system cannot be cleared.".into());
            }
            systems.push(id as u8);
        }
        if systems.is_empty() {
            return Err("Select a logging system.".into());
        }
        Ok(ClearSnapshot { endpoint, systems })
    }

    fn download_snapshot(&self) -> Result<DownloadSnapshot, String> {
        let endpoint = parse_endpoint(&self.endpoint)?;
        let inspected = self.inspected.as_ref().ok_or("Check the device first.")?;
        if inspected.endpoint != endpoint
            || inspected.summary.endpoint.parse::<SocketAddr>() != Ok(endpoint)
        {
            return Err("Address changed — check the device again.".into());
        }
        let mut systems = Vec::new();
        let mut sectors = 0u64;
        for (id, selected) in self.selected.iter().enumerate() {
            if !selected {
                continue;
            }
            let system = inspected
                .summary
                .systems
                .iter()
                .find(|system| usize::from(system.id) == id)
                .ok_or("Selected system is no longer available.")?;
            if !can_download(&inspected.summary, system) {
                return Err("Selected system cannot be downloaded.".into());
            }
            sectors = sectors
                .checked_add(system.sector_count.unwrap_or_default())
                .ok_or("Selection is too large — select fewer systems.")?;
            systems.push(id as u8);
        }
        if systems.is_empty() {
            return Err("Select a logging system.".into());
        }
        if sectors > CaptureLimits::default().max_sectors {
            return Err("Selection is too large — select fewer systems.".into());
        }
        let destination = self
            .destination
            .clone()
            .ok_or("Choose a destination folder.")?;
        let clear_after_download = self.clear_after_download && self.clear_snapshot().is_ok();
        Ok(DownloadSnapshot {
            endpoint,
            systems,
            destination,
            clear_after_download,
        })
    }

    fn start_scan(&mut self, ctx: &Context) {
        self.discovery = None;
        self.download_started = None;
        self.start_job("Scanning for devices…", ctx, |cancellation, _, _| {
            Finished::Scan(
                discover(Duration::from_secs(5), &cancellation).map_err(|error| error.to_string()),
            )
        });
    }

    fn start_inspect(&mut self, endpoint: SocketAddr, ctx: &Context) {
        self.invalidate_inspection();
        self.download_started = None;
        self.start_job("Checking device…", ctx, move |cancellation, _, _| {
            Finished::Inspect(
                endpoint,
                inspect_device(
                    endpoint,
                    COMMAND_TIMEOUT,
                    cancellation,
                    &CaptureLimits::default(),
                ),
            )
        });
    }

    fn start_clear(&mut self, snapshot: ClearSnapshot, ctx: &Context) {
        self.download_started = None;
        self.start_job("Clearing logs…", ctx, move |cancellation, tx, ctx| {
            let result = erase_logging_systems(
                snapshot.endpoint,
                snapshot.systems,
                &CaptureLimits::default(),
                ERASE_TIMEOUT,
                cancellation,
                |progress| {
                    if tx.try_send(JobEvent::Erasing(progress)).is_ok() {
                        ctx.request_repaint();
                    }
                },
            );
            Finished::Cleared(snapshot.endpoint, result)
        });
    }

    fn start_download(&mut self, snapshot: DownloadSnapshot, ctx: &Context) {
        self.result_directory = None;
        self.download_started = Some(Instant::now());
        self.start_job("Downloading logs…", ctx, move |cancellation, tx, ctx| {
            let mut last_capture_emit: Option<(CaptureStage, Instant)> = None;
            let result = download_raw(
                snapshot.endpoint,
                snapshot.systems.clone(),
                &snapshot.destination,
                &CaptureLimits::default(),
                COMMAND_TIMEOUT,
                cancellation.clone(),
                |progress| {
                    let now = Instant::now();
                    let stage = progress.stage;
                    let should_emit = last_capture_emit.is_none_or(|(prev_stage, time)| {
                        prev_stage != stage
                            || progress.sectors_complete == progress.sectors_total
                            || now.saturating_duration_since(time) >= PROGRESS_EMIT_INTERVAL
                    });
                    if should_emit && tx.try_send(JobEvent::Progress(progress)).is_ok() {
                        last_capture_emit = Some((stage, now));
                        ctx.request_repaint();
                    }
                },
            );
            match result {
                Err(error) => Finished::DownloadFailed(error),
                Ok(raw) => {
                    let mut last_conv_emit: Option<(ConversionStage, Instant)> = None;
                    let converted = convert_capture_directory(
                        &raw.directory,
                        &snapshot.destination,
                        &ConversionLimits::default(),
                        cancellation.clone(),
                        |progress| {
                            let now = Instant::now();
                            let stage = progress.stage;
                            let should_emit = last_conv_emit.is_none_or(|(prev_stage, time)| {
                                prev_stage != stage
                                    || progress.files_complete == progress.files_total
                                    || now.saturating_duration_since(time) >= PROGRESS_EMIT_INTERVAL
                            });
                            if should_emit && tx.try_send(JobEvent::Converting(progress)).is_ok() {
                                last_conv_emit = Some((stage, now));
                                ctx.request_repaint();
                            }
                        },
                    );
                    let clear = if !snapshot.clear_after_download {
                        PostDownloadClear::NotRequested
                    } else {
                        match &converted {
                            Ok(done) if done.manifest.state == ConversionState::Complete => {
                                let erase = erase_logging_systems(
                                    snapshot.endpoint,
                                    snapshot.systems,
                                    &CaptureLimits::default(),
                                    ERASE_TIMEOUT,
                                    cancellation,
                                    |progress| {
                                        if tx.try_send(JobEvent::Erasing(progress)).is_ok() {
                                            ctx.request_repaint();
                                        }
                                    },
                                );
                                PostDownloadClear::Outcome(snapshot.endpoint, Box::new(erase))
                            }
                            Ok(_) => PostDownloadClear::SkippedPartial,
                            Err(_) => PostDownloadClear::NotRequested,
                        }
                    };
                    Finished::Converted {
                        raw: Some(raw.directory),
                        raw_diagnostics: raw.manifest.diagnostics,
                        result: converted,
                        clear,
                    }
                }
            }
        });
    }

    fn start_conversion(&mut self, source: PathBuf, mode: ConversionMode, ctx: &Context) {
        let Some(destination) = self.destination.clone() else {
            return;
        };
        let label = match mode {
            ConversionMode::PartialRawBundle => "Recovering logs…",
            ConversionMode::Image | ConversionMode::RawBundle => "Converting logs…",
        };
        self.download_started = None;
        self.start_job(label, ctx, move |cancellation, tx, ctx| {
            let mut last_emit: Option<(ConversionStage, Instant)> = None;
            let progress = |progress: ConversionProgress| {
                let now = Instant::now();
                let stage = progress.stage;
                let should_emit = last_emit.is_none_or(|(prev_stage, time)| {
                    prev_stage != stage
                        || progress.files_complete == progress.files_total
                        || now.saturating_duration_since(time) >= PROGRESS_EMIT_INTERVAL
                });
                if should_emit && tx.try_send(JobEvent::Converting(progress)).is_ok() {
                    last_emit = Some((stage, now));
                    ctx.request_repaint();
                }
            };
            let result = match mode {
                ConversionMode::Image => convert_image_file(
                    &source,
                    &destination,
                    &ConversionLimits::default(),
                    cancellation,
                    progress,
                ),
                ConversionMode::RawBundle => convert_capture_directory(
                    &source,
                    &destination,
                    &ConversionLimits::default(),
                    cancellation,
                    progress,
                ),
                ConversionMode::PartialRawBundle => recover_capture_directory(
                    &source,
                    &destination,
                    &ConversionLimits::default(),
                    cancellation,
                    progress,
                ),
            };
            Finished::Converted {
                raw: matches!(
                    mode,
                    ConversionMode::RawBundle | ConversionMode::PartialRawBundle
                )
                .then_some(source),
                raw_diagnostics: Vec::new(),
                result,
                clear: PostDownloadClear::NotRequested,
            }
        });
    }

    fn start_job(
        &mut self,
        label: &'static str,
        ctx: &Context,
        operation: impl FnOnce(CancellationToken, &SyncSender<JobEvent>, &Context) -> Finished
        + Send
        + 'static,
    ) {
        if self.job.is_some() {
            return;
        }
        let (tx, events) = mpsc::sync_channel(32);
        let cancellation = CancellationToken::default();
        let worker_cancellation = cancellation.clone();
        let ctx = ctx.clone();
        self.status.clear();
        self.details.clear();
        self.progress = None;
        self.conversion_progress = None;
        self.erase_progress = None;
        self.confirm_clear = None;
        self.result_directory = None;
        self.recoverable_bundle = None;
        self.recordings.clear();
        match std::thread::Builder::new()
            .name("i3rs-m1-download".into())
            .spawn(move || {
                let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    operation(worker_cancellation, &tx, &ctx)
                }))
                .unwrap_or(Finished::WorkerFailed);
                // Progress may be dropped under pressure; completion is delivered
                // reliably unless the UI/receiver has itself been dropped.
                let _ = tx.send(JobEvent::Finished(Box::new(finished)));
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    events,
                    cancellation,
                    label,
                })
            }
            Err(error) => {
                self.download_started = None;
                self.status = format!("Could not start download: {error}");
            }
        }
    }

    fn cancel(&self) {
        if let Some(job) = &self.job {
            job.cancellation.cancel();
        }
    }

    fn poll(&mut self, ctx: &Context) {
        for _ in 0..32 {
            let Some(job) = &self.job else {
                break;
            };
            match job.events.try_recv() {
                Ok(JobEvent::Progress(progress)) => self.progress = Some(progress),
                Ok(JobEvent::Converting(progress)) => {
                    self.progress = None;
                    self.erase_progress = None;
                    self.conversion_progress = Some(progress);
                    if let Some(job) = self.job.as_mut() {
                        job.label = "Converting logs…";
                    }
                }
                Ok(JobEvent::Erasing(progress)) => {
                    self.progress = None;
                    self.conversion_progress = None;
                    self.erase_progress = Some(progress);
                    if let Some(job) = self.job.as_mut() {
                        job.label = "Clearing logs…";
                    }
                }
                Ok(JobEvent::Finished(finished)) => {
                    self.job = None;
                    self.finish(*finished);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.job = None;
                    self.download_started = None;
                    self.progress = None;
                    self.conversion_progress = None;
                    self.erase_progress = None;
                    self.status = "Operation stopped unexpectedly.".into();
                    break;
                }
            }
        }
        if self.job.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn apply_refreshed_inspection(&mut self, endpoint: SocketAddr, summary: DeviceInspection) {
        if parse_endpoint(&self.endpoint) != Ok(endpoint)
            || summary.endpoint.parse::<SocketAddr>() != Ok(endpoint)
        {
            return;
        }
        self.selected = [false; 8];
        for system in &summary.systems {
            if can_download(&summary, system) {
                self.selected[usize::from(system.id)] = true;
            }
        }
        self.inspected = Some(InspectedDevice { endpoint, summary });
    }

    fn finish(&mut self, finished: Finished) {
        self.download_started = None;
        self.progress = None;
        self.conversion_progress = None;
        self.erase_progress = None;
        self.recoverable_bundle = None;
        self.details.clear();
        match finished {
            Finished::Scan(Ok(report)) => {
                self.status.clear();
                self.discovery = Some(report);
            }
            Finished::Scan(Err(error)) => self.status = error,
            Finished::Inspect(endpoint, Ok(summary)) => {
                if parse_endpoint(&self.endpoint) != Ok(endpoint)
                    || summary.endpoint.parse::<SocketAddr>() != Ok(endpoint)
                {
                    self.status = "Address changed — check the device again.".into();
                    return;
                }
                self.apply_refreshed_inspection(endpoint, summary);
                self.status.clear();
            }
            Finished::Inspect(_, Err(error)) => {
                self.result_directory = error.bundle_directory.clone();
                self.status = error.kind.to_string();
                if let Some(diagnostic) = error.manifest_diagnostic {
                    self.details.push(diagnostic);
                }
            }
            Finished::Cleared(endpoint, Ok(result)) => {
                self.clear_after_download = false;
                if let Some(after) = result.after {
                    self.apply_refreshed_inspection(endpoint, after);
                } else {
                    self.invalidate_inspection();
                }
                self.status = format!(
                    "Cleared logs on {}.",
                    format_system_list(&result.cleared_systems)
                );
                self.details.extend(result.diagnostics);
            }
            Finished::Cleared(_, Err(error)) => {
                if !matches!(
                    error.kind,
                    CaptureErrorKind::ErasePermissionDenied(_) | CaptureErrorKind::InvalidInput(_)
                ) {
                    self.invalidate_inspection();
                }
                self.status = match &error.kind {
                    CaptureErrorKind::Cancelled => "Clearing cancelled.".into(),
                    kind => format!("Could not clear logs: {kind}"),
                };
            }
            Finished::DownloadFailed(error) => {
                self.result_directory = error.bundle_directory.clone();
                self.recoverable_bundle = error.bundle_directory.clone();
                self.status = match &error.kind {
                    CaptureErrorKind::Cancelled => "Download cancelled.".into(),
                    CaptureErrorKind::BoundariesChanged(_) => {
                        "Logging changed on the device during download.".into()
                    }
                    kind => format!("Download failed: {kind}"),
                };
                if let Some(diagnostic) = error.manifest_diagnostic {
                    self.details.push(diagnostic);
                }
            }
            Finished::Converted {
                raw,
                raw_diagnostics,
                result,
                clear,
            } => {
                self.clear_after_download = false;
                match result {
                    Ok(result) => {
                        let count = result.manifest.files.len();
                        let noun = if count == 1 {
                            "recording"
                        } else {
                            "recordings"
                        };
                        let base_status = if result.manifest.state == ConversionState::Partial {
                            format!("Recovered {count} {noun} (partial).")
                        } else {
                            format!("Saved {count} {noun}.")
                        };
                        self.details.extend(raw_diagnostics);
                        self.details.extend(result.manifest.warnings);
                        self.status = match clear {
                            PostDownloadClear::NotRequested => base_status,
                            PostDownloadClear::SkippedPartial => {
                                format!("{base_status} Device logs were not cleared.")
                            }
                            PostDownloadClear::Outcome(endpoint, outcome) => match *outcome {
                                Ok(erase) => {
                                    if let Some(after) = erase.after {
                                        self.apply_refreshed_inspection(endpoint, after);
                                    } else {
                                        self.invalidate_inspection();
                                    }
                                    self.details.extend(erase.diagnostics);
                                    format!("Saved {count} {noun} and cleared device logs.")
                                }
                                Err(error) => {
                                    if !matches!(
                                        error.kind,
                                        CaptureErrorKind::ErasePermissionDenied(_)
                                            | CaptureErrorKind::InvalidInput(_)
                                    ) {
                                        self.invalidate_inspection();
                                    }
                                    match &error.kind {
                                        CaptureErrorKind::Cancelled => {
                                            format!("{base_status} Clearing cancelled.")
                                        }
                                        kind => {
                                            format!(
                                                "{base_status} Could not clear device logs: {kind}"
                                            )
                                        }
                                    }
                                }
                            },
                        };
                        self.recordings = result
                            .manifest
                            .files
                            .iter()
                            .filter(|file| file.complete)
                            .map(|file| result.directory.join(&file.file_name))
                            .collect();
                        self.result_directory = Some(result.directory);
                    }
                    Err(error) => {
                        self.result_directory = error.directory.clone().or_else(|| raw.clone());
                        if error.message.contains("cancelled") {
                            self.status = "Conversion cancelled.".into();
                        } else {
                            self.status = format!("Conversion failed: {}", error.message);
                        }
                        if let Some(diagnostic) = error.manifest_diagnostic {
                            self.details.push(diagnostic);
                        }
                        self.details.extend(raw_diagnostics);
                    }
                }
                if let Some(raw) = raw {
                    self.details.push(format!("Raw capture: {}", raw.display()));
                }
            }
            Finished::WorkerFailed => {
                self.invalidate_inspection();
                self.status =
                    "Download failed unexpectedly. Check the device again before retrying.".into();
            }
        }
    }
}

fn capture_stage_label(stage: CaptureStage) -> &'static str {
    match stage {
        CaptureStage::Inspecting => "Preparing download…",
        CaptureStage::ReadingSetups => "Reading setup…",
        CaptureStage::ReadingMetadata => "Reading metadata…",
        CaptureStage::ReadingSector => "Downloading logs…",
        CaptureStage::Reconnecting => "Reconnecting…",
        CaptureStage::CheckingConsistency => "Verifying download…",
        CaptureStage::Finished => "Download complete",
    }
}

fn conversion_stage_label(stage: ConversionStage) -> &'static str {
    match stage {
        ConversionStage::ReadingInput => "Reading file…",
        ConversionStage::Decoding => "Decoding…",
        ConversionStage::PreparingOutput => "Preparing recordings…",
        ConversionStage::WritingOutput => "Saving recordings…",
        ConversionStage::Finished => "Done",
    }
}

fn erase_stage_label(stage: EraseStage) -> &'static str {
    match stage {
        EraseStage::Inspecting => "Checking device…",
        EraseStage::ErasingSystem => "Clearing logs…",
        EraseStage::Refreshing => "Refreshing device…",
        EraseStage::Finished => "Done",
    }
}

fn format_system_list(systems: &[u8]) -> String {
    let labels: Vec<String> = systems
        .iter()
        .map(|id| (u16::from(*id) + 1).to_string())
        .collect();
    if labels.len() == 1 {
        format!("System {}", labels[0])
    } else {
        format!("Systems {}", labels.join(", "))
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.2} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} kB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_rate(bytes: u64, elapsed: Duration) -> String {
    if bytes == 0 || elapsed < Duration::from_millis(50) {
        return String::new();
    }
    let kbps = bytes as f64 / elapsed.as_secs_f64() / 1_000.0;
    if kbps >= 1_000.0 {
        format!("{:.2} MB/s", kbps / 1_000.0)
    } else {
        format!("{kbps:.0} kB/s")
    }
}

fn can_download(summary: &DeviceInspection, system: &SystemSummary) -> bool {
    summary.permissions_available
        && summary
            .download_allowed
            .get(usize::from(system.id))
            .copied()
            .unwrap_or(false)
        && system.plan_error.is_none()
        && system.sector_count.is_some_and(|count| count > 0)
}

fn can_erase(summary: &DeviceInspection, system: &SystemSummary) -> bool {
    summary.permissions_available
        && summary
            .erase_allowed
            .get(usize::from(system.id))
            .copied()
            .unwrap_or(false)
        && system.sector_count != Some(0)
}

fn system_reason(summary: &DeviceInspection, system: &SystemSummary) -> String {
    if !summary.permissions_available {
        return "unavailable".into();
    }
    let download = summary
        .download_allowed
        .get(usize::from(system.id))
        .copied()
        .unwrap_or(false);
    let erase = summary
        .erase_allowed
        .get(usize::from(system.id))
        .copied()
        .unwrap_or(false);
    if !download && !erase {
        return "not permitted".into();
    }
    if system.plan_error.is_some() {
        return if erase {
            "clear only".into()
        } else {
            "unavailable".into()
        };
    }
    let count = match system.sector_count {
        Some(0) => return "empty".into(),
        Some(1) => "1 sector".into(),
        Some(count) => format!("{count} sectors"),
        None => return "unavailable".into(),
    };
    if !download {
        format!("{count} · clear only")
    } else {
        count
    }
}

fn parse_endpoint(text: &str) -> Result<SocketAddr, String> {
    let endpoint = text
        .trim()
        .parse::<SocketAddr>()
        .map_err(|_| "Enter an IP address and port.".to_string())?;
    if endpoint.port() == 0 {
        return Err("Port must be greater than 0.".into());
    }
    if let SocketAddr::V6(address) = endpoint
        && let Some(ip) = address.ip().to_ipv4_mapped()
        && (ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast())
    {
        return Err("Enter a valid device IP address.".into());
    }
    match endpoint {
        SocketAddr::V4(address)
            if address.ip().is_unspecified()
                || address.ip().is_multicast()
                || address.ip().is_broadcast() =>
        {
            Err("Enter a valid device IP address.".into())
        }
        SocketAddr::V6(address) if address.ip().is_unspecified() || address.ip().is_multicast() => {
            Err("Enter a valid device IP address.".into())
        }
        SocketAddr::V6(address)
            if address.ip().is_unicast_link_local() && address.scope_id() == 0 =>
        {
            Err("Link-local IPv6 addresses need a scope number, e.g. [fe80::1%4]:5555.".into())
        }
        _ => Ok(endpoint),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_failures_keep_recovery_paths_and_open_requests_are_consumed_once() {
        let raw = PathBuf::from("/raw-capture");
        let partial = PathBuf::from("/partial-conversion");
        let mut ui = M1DownloadUi::default();
        for output in [None, Some(partial.clone())] {
            ui.finish(Finished::Converted {
                raw: Some(raw.clone()),
                raw_diagnostics: vec!["Verified M1 Fast Upload".into()],
                result: Err(ConversionError {
                    message: "unsupported recording".into(),
                    directory: output.clone(),
                    manifest_diagnostic: None,
                }),
                clear: PostDownloadClear::NotRequested,
            });
            assert_eq!(ui.result_directory, output.or_else(|| Some(raw.clone())));
            assert!(ui.status.contains("unsupported recording"));
            assert!(ui.details.iter().any(|line| line.contains("/raw-capture")));
            assert!(
                ui.details
                    .iter()
                    .any(|line| line.contains("Verified M1 Fast Upload"))
            );
            assert!(ui.recordings.is_empty());
        }
        let recording = PathBuf::from("/converted/system-1.ld");
        ui.pending_open = Some(recording.clone());
        let ctx = Context::default();
        assert_eq!(ui.show(&ctx), Some(recording));
        assert_eq!(ui.show(&ctx), None);
    }

    fn inspected_ui() -> M1DownloadUi {
        let endpoint: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        let summary = DeviceInspection {
            endpoint: endpoint.to_string(),
            permissions_available: true,
            download_allowed: [true; 8],
            erase_allowed: [true; 8],
            device: None,
            systems: vec![SystemSummary {
                id: 0,
                boundary_a: 0,
                boundary_b: 2,
                sector_count: Some(2),
                plan_error: None,
            }],
            disconnect_diagnostic: None,
        };
        M1DownloadUi {
            endpoint: endpoint.to_string(),
            inspected: Some(InspectedDevice { endpoint, summary }),
            selected: [true, false, false, false, false, false, false, false],
            destination: Some(std::env::temp_dir()),
            ..Default::default()
        }
    }

    #[test]
    fn endpoint_validation_requires_unicast_port_and_ipv6_link_local_scope() {
        for invalid in [
            "",
            "192.0.2.1",
            "0.0.0.0:1",
            "224.0.0.1:1",
            "255.255.255.255:1",
            "[::]:1",
            "[ff02::1%4]:1",
            "[fe80::1]:1",
            "[fe80::1%0]:1",
            "[::ffff:224.0.0.1]:1",
            "127.0.0.1:0",
        ] {
            assert!(parse_endpoint(invalid).is_err(), "{invalid}");
        }
        assert_eq!(
            parse_endpoint("[fe80::1%7]:12345").unwrap(),
            "[fe80::1%7]:12345".parse().unwrap()
        );
        assert!(parse_endpoint("127.0.0.1:12345").is_ok());
    }

    #[test]
    fn stale_inspection_permissions_and_empty_plans_cannot_start_downloads() {
        let mut ui = inspected_ui();
        assert_eq!(ui.download_snapshot().unwrap().systems, [0]);
        ui.endpoint = "127.0.0.2:12345".into();
        assert!(ui.download_snapshot().is_err());
        ui.endpoint = "127.0.0.1:12345".into();
        ui.inspected.as_mut().unwrap().summary.download_allowed[0] = false;
        assert!(ui.download_snapshot().is_err());
        ui.inspected.as_mut().unwrap().summary.download_allowed[0] = true;
        ui.inspected.as_mut().unwrap().summary.permissions_available = false;
        assert!(ui.download_snapshot().is_err());
        ui.inspected.as_mut().unwrap().summary.permissions_available = true;
        ui.inspected.as_mut().unwrap().summary.systems[0].plan_error = Some("invalid range".into());
        assert!(ui.download_snapshot().is_err());
        ui.inspected.as_mut().unwrap().summary.systems[0].plan_error = None;
        ui.inspected.as_mut().unwrap().summary.systems[0].sector_count = Some(0);
        assert!(ui.download_snapshot().is_err());
        ui.set_endpoint("127.0.0.2:12345".into());
        assert!(ui.inspected.is_none());
        assert_eq!(ui.selected, [false; 8]);
    }

    #[test]
    fn sequential_jobs_clear_stale_result_directory_and_progress_and_update_label() {
        let mut ui = M1DownloadUi {
            result_directory: Some(PathBuf::from("/previous-output")),
            progress: Some(CaptureProgress {
                stage: CaptureStage::ReadingSector,
                system: Some(0),
                sector: Some(1),
                sectors_complete: 1,
                sectors_total: 2,
                bytes: 100,
            }),
            ..Default::default()
        };
        let (tx, events) = mpsc::sync_channel(8);
        let cancellation = CancellationToken::default();
        ui.job = Some(Job {
            events,
            cancellation,
            label: "Downloading logs…",
        });
        tx.send(JobEvent::Converting(ConversionProgress {
            stage: ConversionStage::Decoding,
            system: None,
            segment: None,
            files_complete: 0,
            files_total: 2,
            bytes_written: 0,
        }))
        .unwrap();
        let ctx = Context::default();
        ui.poll(&ctx);
        assert!(ui.progress.is_none());
        assert!(ui.conversion_progress.is_some());
        assert_eq!(ui.job.as_ref().unwrap().label, "Converting logs…");

        tx.send(JobEvent::Finished(Box::new(Finished::WorkerFailed)))
            .unwrap();
        ui.poll(&ctx);
        assert!(ui.job.is_none());
        assert!(ui.progress.is_none());
        assert!(ui.conversion_progress.is_none());

        // Starting a new scan clears any stale result_directory from a prior job.
        ui.result_directory = Some(PathBuf::from("/stale"));
        ui.start_job("Test job", &ctx, |_, _, _| Finished::WorkerFailed);
        assert!(ui.result_directory.is_none());
        ui.shutdown_gracefully();
        assert!(ui.job.is_none());
    }

    #[test]
    fn download_failure_retains_recoverable_bundle_and_formats_rates() {
        let mut ui = M1DownloadUi::default();
        let bundle = PathBuf::from("/tmp/interrupted-m1-bundle");
        ui.finish(Finished::DownloadFailed(CaptureError {
            kind: i3rs_core::m1::capture::CaptureErrorKind::BoundariesChanged(vec![0]),
            bundle_directory: Some(bundle.clone()),
            manifest_diagnostic: None,
        }));
        assert_eq!(ui.result_directory, Some(bundle.clone()));
        assert_eq!(ui.recoverable_bundle, Some(bundle));

        // Successful scan or conversion clears the stale recoverable bundle.
        ui.finish(Finished::Scan(Err("network unavailable".into())));
        assert!(ui.recoverable_bundle.is_none());

        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2_500), "2.5 kB");
        assert_eq!(format_bytes(2_500_000), "2.50 MB");
        assert_eq!(format_rate(1_000_000, Duration::from_millis(10)), "");
        assert_eq!(format_rate(500_000, Duration::from_secs(1)), "500 kB/s");
        assert_eq!(format_rate(2_440_000, Duration::from_secs(1)), "2.44 MB/s");
    }

    #[test]
    fn clear_snapshot_enforces_erase_permission_and_refreshes_after_clearing() {
        let mut ui = inspected_ui();
        let endpoint: SocketAddr = "127.0.0.1:12345".parse().unwrap();
        assert_eq!(ui.clear_snapshot().unwrap().systems, [0]);

        // Clearing does not require a destination folder.
        ui.destination = None;
        assert!(ui.download_snapshot().is_err());
        assert_eq!(ui.clear_snapshot().unwrap().systems, [0]);

        // Revoking erase permission blocks clearing immediately.
        ui.inspected.as_mut().unwrap().summary.erase_allowed[0] = false;
        assert!(ui.clear_snapshot().is_err());
        ui.inspected.as_mut().unwrap().summary.erase_allowed[0] = true;

        // Post-clear refresh updates inspected sector counts and unselects empty systems.
        ui.clear_after_download = true;
        let after = DeviceInspection {
            endpoint: endpoint.to_string(),
            permissions_available: true,
            download_allowed: [true; 8],
            erase_allowed: [true; 8],
            device: None,
            systems: vec![SystemSummary {
                id: 0,
                boundary_a: 0,
                boundary_b: 0,
                sector_count: Some(0),
                plan_error: None,
            }],
            disconnect_diagnostic: None,
        };
        ui.finish(Finished::Cleared(
            endpoint,
            Ok(EraseResult {
                endpoint: endpoint.to_string(),
                cleared_systems: vec![0],
                after: Some(after),
                diagnostics: vec![],
            }),
        ));
        assert_eq!(ui.status, "Cleared logs on System 1.");
        assert!(!ui.clear_after_download);
        assert_eq!(ui.selected, [false; 8]);
        assert_eq!(
            ui.inspected.as_ref().unwrap().summary.systems[0].sector_count,
            Some(0)
        );
        assert!(ui.clear_snapshot().is_err());
        assert_eq!(format_system_list(&[0]), "System 1");
        assert_eq!(format_system_list(&[0, 2]), "Systems 1, 3");
    }
}
