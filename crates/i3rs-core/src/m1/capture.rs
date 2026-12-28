//! Acquisition into an i3rs raw investigation bundle and explicit log clearing.
//!
//! Files contain exact received Mo records. This format is deliberately distinct
//! from MoTeC `.m1dli` and `.ld`. Acquisition (`inspect_device`, `download_raw`)
//! is strictly read-only; log clearing is only invoked through
//! `erase_logging_systems` after checking active-user erase permissions.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::log_image::MO_HEADER_SIZE;
use super::log_info::{LogInfo, LogInfoError, SectorPlan, encode_erase_system_command};
use super::transport::{CancellationToken, XcpClient, XcpError};

mod recovery;
#[cfg(test)]
#[path = "capture/recovery_tests.rs"]
mod recovery_tests;
use recovery::{CommittedRecord, CommittedValidationSet, RecoveringReader, RecoverySettings};

pub const RAW_CAPTURE_FORMAT: &str = "i3rs.m1.raw-capture.v1";
const LOG_INFO_SELECTOR: u32 = 0x0001_0062;
const PERMISSIONS_SELECTOR: u32 = 0x0001_0040;
const COMMAND_MAILBOX_EXTENSION: u8 = 0x20;
const COMMAND_MAILBOX_ADDRESS: u32 = 0;
const WRITER_QUEUE_CAPACITY: usize = 8;
const MANIFEST_CHECKPOINT_RECORDS: usize = 64;
const MANIFEST_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);
static DIRECTORY_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct CaptureLimits {
    pub max_info_bytes: usize,
    pub max_config_bytes: usize,
    pub max_sector_bytes: usize,
    pub max_total_bytes: u64,
    pub max_sectors: u64,
    pub max_records: usize,
    /// Global reconnect budget for a capture; zero disables automatic recovery.
    pub max_reconnects: u8,
    /// Verify MoTeC Fast Upload against a standard configuration read before use.
    pub fast_upload: bool,
}

impl Default for CaptureLimits {
    fn default() -> Self {
        Self {
            max_info_bytes: 4 * 1024 * 1024,
            max_config_bytes: 64 * 1024 * 1024,
            max_sector_bytes: 16 * 1024 * 1024,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
            max_sectors: 10_000,
            max_records: 4096,
            max_reconnects: 3,
            fast_upload: true,
        }
    }
}

impl CaptureLimits {
    fn validate(&self) -> Result<(), CaptureErrorKind> {
        if self.max_info_bytes < MO_HEADER_SIZE
            || self.max_config_bytes < MO_HEADER_SIZE
            || self.max_sector_bytes < MO_HEADER_SIZE
            || self.max_total_bytes < MO_HEADER_SIZE as u64
            || self.max_records == 0
            || self.max_reconnects > 8
        {
            return Err(CaptureErrorKind::InvalidInput(
                "record limits must allow a 12-byte header and a nonzero record budget; max reconnects is 8".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceMapping {
    pub last_sector: Option<u32>,
    pub address_numerator: Option<u32>,
    pub address_denominator: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemSummary {
    pub id: u8,
    pub boundary_a: u32,
    pub boundary_b: u32,
    pub sector_count: Option<u64>,
    pub plan_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInspection {
    pub endpoint: String,
    pub permissions_available: bool,
    pub download_allowed: [bool; 8],
    #[serde(default)]
    pub erase_allowed: [bool; 8],
    pub device: Option<DeviceMapping>,
    pub systems: Vec<SystemSummary>,
    pub disconnect_diagnostic: Option<String>,
}

/// Inspect metadata and active-user permissions without reading logging sectors.
pub fn inspect_device(
    endpoint: SocketAddr,
    timeout: Duration,
    cancellation: CancellationToken,
    limits: &CaptureLimits,
) -> Result<DeviceInspection, CaptureError> {
    let result = (|| {
        limits.validate()?;
        let mut budget = TransferBudget::new(limits.max_total_bytes);
        let mut client = XcpClient::connect(endpoint, timeout, cancellation)?;
        let prepared = read_inspection(&mut client, endpoint, limits, &mut budget)?;
        let mut summary = prepared.summary;
        if let Err(error) = client.disconnect() {
            summary.disconnect_diagnostic = Some(error.to_string());
        }
        Ok(summary)
    })();
    result.map_err(|kind| CaptureError {
        kind,
        bundle_directory: None,
        manifest_diagnostic: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureState {
    Incomplete,
    Inconsistent,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedFile {
    pub file_name: String,
    pub expected_bytes: u64,
    pub bytes: u64,
    pub complete: bool,
    pub system: Option<u8>,
    pub sector: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureManifest {
    pub format: String,
    pub state: CaptureState,
    pub endpoint: String,
    pub started_unix_millis: u64,
    pub selected_systems: Vec<u8>,
    pub initial: DeviceInspection,
    pub files: Vec<CapturedFile>,
    pub total_bytes: u64,
    /// True means selected boundaries were equal before and after acquisition;
    /// it does not establish an atomic or checksum-validated ECU snapshot.
    pub boundaries_unchanged: Option<bool>,
    pub converter_validated: bool,
    pub produces_ld: bool,
    pub error: Option<String>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub directory: PathBuf,
    pub manifest: CaptureManifest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStage {
    Inspecting,
    ReadingSetups,
    ReadingMetadata,
    ReadingSector,
    CheckingConsistency,
    Reconnecting,
    Finished,
}

#[derive(Debug, Clone)]
pub struct CaptureProgress {
    pub stage: CaptureStage,
    pub system: Option<u8>,
    pub sector: Option<u32>,
    pub sectors_complete: u64,
    pub sectors_total: u64,
    pub bytes: u64,
}

/// Download selected logging systems into a fresh child of `destination_base`.
///
/// Permission and plan checks precede directory creation and all sector reads.
/// After creation, failure/cancellation retains an incomplete manifest and any
/// received files. All filenames are generated locally from validated integers.
/// Byte limits include initial/fallback/final info, configuration, recovery
/// verification and requested UPLOAD data whose reply may have been lost.
/// After initial inspection succeeds, transient reads can reconnect up to the
/// global max_reconnects limit. Each reconnect rechecks permissions, exact info,
/// configuration records, and boundary (first and last) committed sectors per
/// logging system before restarting the interrupted record.
/// A disconnect failure after acquisition is a diagnostic, not lost data.
pub fn download_raw(
    endpoint: SocketAddr,
    mut systems: Vec<u8>,
    destination_base: &Path,
    limits: &CaptureLimits,
    timeout: Duration,
    cancellation: CancellationToken,
    mut progress: impl FnMut(CaptureProgress),
) -> Result<CaptureResult, CaptureError> {
    let started = Instant::now();
    let mut directory = None;
    let mut manifest: Option<CaptureManifest> = None;
    let mut writer: Option<RecordWriter> = None;
    let result = (|| -> Result<CaptureResult, CaptureErrorKind> {
        limits.validate()?;
        validate_systems(&mut systems)?;
        if !fs::metadata(destination_base)?.is_dir() {
            return Err(CaptureErrorKind::InvalidInput(
                "capture destination is not a directory".into(),
            ));
        }
        check_cancelled(&cancellation)?;
        progress(CaptureProgress {
            stage: CaptureStage::Inspecting,
            system: None,
            sector: None,
            sectors_complete: 0,
            sectors_total: 0,
            bytes: 0,
        });
        let mut budget = TransferBudget::new(limits.max_total_bytes);
        let mut client = XcpClient::connect(endpoint, timeout, cancellation.clone())?;
        let prepared = read_inspection(&mut client, endpoint, limits, &mut budget)?;
        let initial_info = LogInfo::parse_with_limit(&prepared.info_bytes, limits.max_records)?;
        let plans = selected_plans(
            &initial_info,
            &prepared.summary,
            &systems,
            limits.max_sectors,
        )?;
        let total_sectors = plans.iter().map(SectorPlan::len).sum();
        check_cancelled(&cancellation)?;
        let child = create_capture_directory(destination_base)?;
        directory = Some(child.clone());
        manifest = Some(CaptureManifest {
            format: RAW_CAPTURE_FORMAT.into(), state: CaptureState::Incomplete,
            endpoint: endpoint.to_string(), started_unix_millis: unix_millis(),
            selected_systems: systems.clone(), initial: prepared.summary.clone(),
            files: Vec::new(), total_bytes: 0, boundaries_unchanged: None,
            converter_validated: false, produces_ld: false, error: None,
            diagnostics: vec!["Raw Mo records; conversion, package completeness, signatures and checksums are unvalidated. Boundary comparison does not establish an atomic snapshot.".into()],
        });
        let current = manifest.as_mut().unwrap();
        let parameters = client.parameters();
        let recv_buf = client
            .receive_buffer_bytes()
            .map(|n| format!(", SO_RCVBUF {n} bytes"))
            .unwrap_or_default();
        current.diagnostics.push(format!(
            "XCP negotiated max CTO {}, max DTO {}, address granularity {} bytes, communication flags 0x{:02x}{recv_buf}.",
            parameters.max_cto, parameters.max_dto, parameters.address_granularity.bytes(),
            parameters.communication_mode
        ));
        if limits.fast_upload && limits.max_reconnects == 0 {
            current.diagnostics.push(
                "M1 Fast Upload is disabled when max_reconnects is 0 (no fallback reconnect budget); using standard XCP reads."
                    .into(),
            );
        }
        create_manifest(&child, current)?;
        save_record_sync(
            &child,
            current,
            "logging-info-before.mo",
            &prepared.info_bytes,
            None,
            None,
        )?;
        if let Some(bytes) = &prepared.permissions_bytes {
            save_record_sync(
                &child,
                current,
                "active-user-permissions.mo",
                bytes,
                None,
                None,
            )?;
        }
        update_manifest(&child, current, false)?;
        let mut record_writer = RecordWriter::spawn(child.clone(), current.clone())?;
        let mut reader = RecoveringReader::new(
            client,
            budget,
            prepared,
            limits,
            RecoverySettings {
                endpoint,
                timeout,
                cancellation: cancellation.clone(),
                systems: systems.clone(),
            },
        );
        let mut completed = 0;
        for (stage, extension, name) in [
            (CaptureStage::ReadingSetups, 0x27, "logging-setups.mo"),
            (CaptureStage::ReadingMetadata, 0x2a, "logging-metadata.mo"),
        ] {
            let position = CaptureProgress {
                stage,
                system: None,
                sector: None,
                sectors_complete: completed,
                sectors_total: total_sectors,
                bytes: reader.budget.used,
            };
            progress(position.clone());
            if let Err(error) = check_cancelled(&cancellation) {
                writer = Some(record_writer);
                return Err(error);
            }
            let read = reader.read_record(
                extension,
                0,
                limits.max_config_bytes,
                &position,
                &mut record_writer,
                &mut current.diagnostics,
                &mut progress,
            );
            let bytes = match read {
                Ok(bytes) => bytes,
                Err(error) => {
                    writer = Some(record_writer);
                    return Err(error);
                }
            };
            let probe = reader
                .needs_fast_upload_verification()
                .then(|| bytes.clone());
            if let Err(error) = record_writer.enqueue(SaveJob {
                name: name.into(),
                bytes,
                system: None,
                sector: None,
                commit: Some((extension, 0)),
            }) {
                writer = Some(record_writer);
                return Err(error);
            }
            if let Some(standard) = probe
                && let Err(error) = reader.verify_fast_upload(
                    (extension, 0),
                    &standard,
                    &position,
                    &mut record_writer,
                    &mut current.diagnostics,
                    &mut progress,
                )
            {
                writer = Some(record_writer);
                return Err(error);
            }
        }
        for plan in &plans {
            for sector in plan.sectors() {
                let position = CaptureProgress {
                    stage: CaptureStage::ReadingSector,
                    system: Some(plan.system()),
                    sector: Some(sector),
                    sectors_complete: completed,
                    sectors_total: total_sectors,
                    bytes: reader.budget.used,
                };
                progress(position.clone());
                if let Err(error) = check_cancelled(&cancellation) {
                    writer = Some(record_writer);
                    return Err(error);
                }
                if record_writer.has_failed() {
                    writer = Some(record_writer);
                    return writer.take().unwrap().finish(current).and_then(|()| {
                        Err(io::Error::other("capture writer stopped unexpectedly").into())
                    });
                }
                let address = match plan.address(sector) {
                    Ok(address) => address,
                    Err(error) => {
                        writer = Some(record_writer);
                        return Err(error.into());
                    }
                };
                let bytes = match reader.read_record(
                    address.extension,
                    address.address,
                    limits.max_sector_bytes,
                    &position,
                    &mut record_writer,
                    &mut current.diagnostics,
                    &mut progress,
                ) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        current.diagnostics.push(format!(
                            "Reading logging system {}, sector {sector} (extension 0x{:02x}, selector 0x{:08x}) stopped after {completed}/{total_sectors} sectors: {error}",
                            plan.system() + 1, address.extension, address.address,
                        ));
                        writer = Some(record_writer);
                        return Err(error);
                    }
                };
                let name = format!("system-{:02}-sector-{sector:010}.mo", plan.system());
                let probe = reader
                    .needs_fast_upload_verification()
                    .then(|| bytes.clone());
                if let Err(error) = record_writer.enqueue(SaveJob {
                    name,
                    bytes,
                    system: Some(plan.system()),
                    sector: Some(sector),
                    commit: Some((address.extension, address.address)),
                }) {
                    writer = Some(record_writer);
                    return Err(error);
                }
                completed += 1;
                if let Some(standard) = probe
                    && let Err(error) = reader.verify_fast_upload(
                        (address.extension, address.address),
                        &standard,
                        &CaptureProgress {
                            sectors_complete: completed,
                            ..position
                        },
                        &mut record_writer,
                        &mut current.diagnostics,
                        &mut progress,
                    )
                {
                    writer = Some(record_writer);
                    return Err(error);
                }
            }
        }
        let position = CaptureProgress {
            stage: CaptureStage::CheckingConsistency,
            system: None,
            sector: None,
            sectors_complete: completed,
            sectors_total: total_sectors,
            bytes: reader.budget.used,
        };
        progress(position.clone());
        if let Err(error) = check_cancelled(&cancellation) {
            writer = Some(record_writer);
            return Err(error);
        }
        let final_bytes = match reader.read_record(
            0x26,
            LOG_INFO_SELECTOR,
            limits.max_info_bytes,
            &position,
            &mut record_writer,
            &mut current.diagnostics,
            &mut progress,
        ) {
            Ok(bytes) => bytes,
            Err(error) => {
                writer = Some(record_writer);
                return Err(error);
            }
        };
        // Join the background writer before saving final info and checking
        // boundaries so every sector file is written cleanly and any disk
        // error surfaces before marking Complete.
        record_writer.finish(current)?;
        save_record_sync(
            &child,
            current,
            "logging-info-after.mo",
            &final_bytes,
            None,
            None,
        )?;
        let final_info = LogInfo::parse_with_limit(&final_bytes, limits.max_records)?;
        let initial_info = LogInfo::parse_with_limit(reader.initial_info(), limits.max_records)?;
        let device_mapping = |info: &LogInfo<'_>| {
            info.device.as_ref().map(|device| {
                (
                    device.last_sector(),
                    device.address_numerator(),
                    device.address_denominator(),
                )
            })
        };
        if device_mapping(&initial_info) != device_mapping(&final_info) {
            current.boundaries_unchanged = Some(false);
            current.state = CaptureState::Inconsistent;
            return Err(CaptureErrorKind::SourceChanged(
                "device sector mapping".into(),
            ));
        }
        let changed = systems
            .iter()
            .copied()
            .filter(
                |id| match (initial_info.system(*id), final_info.system(*id)) {
                    (Some(before), Some(after)) => {
                        before.boundary_a != after.boundary_a
                            || before.boundary_b != after.boundary_b
                    }
                    _ => true,
                },
            )
            .collect::<Vec<_>>();
        current.boundaries_unchanged = Some(changed.is_empty());
        if !changed.is_empty() {
            current.state = CaptureState::Inconsistent;
            return Err(CaptureErrorKind::BoundariesChanged(changed));
        }
        check_cancelled(&cancellation)?;
        if let Err(error) = reader.client.disconnect() {
            current
                .diagnostics
                .push(format!("Acquisition finished; DISCONNECT failed: {error}"));
        }
        record_transfer_rate(current, started);
        current.state = CaptureState::Complete;
        update_manifest(&child, current, true)?;
        progress(CaptureProgress {
            stage: CaptureStage::Finished,
            system: None,
            sector: None,
            sectors_complete: completed,
            sectors_total: total_sectors,
            bytes: reader.budget.used,
        });
        Ok(CaptureResult {
            directory: child,
            manifest: current.clone(),
        })
    })();
    match result {
        Ok(result) => Ok(result),
        Err(kind) => {
            let mut manifest_diagnostic = None;
            if let (Some(path), Some(current)) = (&directory, &mut manifest) {
                if let Some(pending) = writer.take()
                    && let Err(write_error) = pending.finish(current)
                {
                    current.diagnostics.push(format!(
                        "Capture writer error during cleanup: {write_error}"
                    ));
                }
                if matches!(kind, CaptureErrorKind::SourceChanged(_)) {
                    current.state = CaptureState::Inconsistent;
                }
                if current.state == CaptureState::Complete {
                    current.state = CaptureState::Incomplete;
                }
                current.error = Some(kind.to_string());
                if !current
                    .diagnostics
                    .iter()
                    .any(|entry| entry.starts_with("Acquisition wrote "))
                {
                    record_transfer_rate(current, started);
                }
                if let Err(error) = update_manifest(path, current, true) {
                    manifest_diagnostic = Some(format!("Could not save failure state: {error}"));
                }
            }
            Err(CaptureError {
                kind,
                bundle_directory: directory,
                manifest_diagnostic,
            })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EraseStage {
    Inspecting,
    ErasingSystem,
    Refreshing,
    Finished,
}

#[derive(Debug, Clone)]
pub struct EraseProgress {
    pub stage: EraseStage,
    pub system: Option<u8>,
    pub systems_complete: usize,
    pub systems_total: usize,
}

#[derive(Debug, Clone)]
pub struct EraseResult {
    pub endpoint: String,
    pub cleared_systems: Vec<u8>,
    pub after: Option<DeviceInspection>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug)]
pub struct EraseError {
    pub kind: CaptureErrorKind,
    /// Wire system IDs (0..8) whose erase command was acknowledged by the ECU before failure.
    pub cleared_systems: Vec<u8>,
    /// Wire system ID (0..8) whose erase command was in flight when failure or cancellation occurred.
    pub uncertain_system: Option<u8>,
}

impl fmt::Display for EraseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.cleared_systems.is_empty() && self.uncertain_system.is_none() {
            return self.kind.fmt(f);
        }
        let mut wrote_prefix = false;
        if !self.cleared_systems.is_empty() {
            let labels: Vec<String> = self
                .cleared_systems
                .iter()
                .map(|id| (u16::from(*id) + 1).to_string())
                .collect();
            if labels.len() == 1 {
                write!(f, "cleared System {}", labels[0])?;
            } else {
                write!(f, "cleared Systems {}", labels.join(", "))?;
            }
            wrote_prefix = true;
        }
        if let Some(uncertain) = self.uncertain_system {
            if wrote_prefix {
                f.write_str("; ")?;
            }
            write!(
                f,
                "System {} state unknown ({}) — reconnect to check",
                u16::from(uncertain) + 1,
                self.kind
            )
        } else {
            write!(
                f,
                "; stopped before remaining systems ({}) — reconnect to check",
                self.kind
            )
        }
    }
}

impl std::error::Error for EraseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.kind)
    }
}

/// Clear saved logs on selected logging systems (wire IDs 0..8).
///
/// Checks active-user erase permissions for every requested system on the
/// connection before issuing any write command. Missing, short or denied
/// permissions fail closed without sending `DOWNLOAD`. After clearing, re-reads
/// device logging info so callers can refresh displayed sector counts.
///
/// On failure or cancellation mid-operation, [`EraseError`] reports any systems
/// already acknowledged as cleared and any system whose erase was in flight.
pub fn erase_logging_systems(
    endpoint: SocketAddr,
    mut systems: Vec<u8>,
    limits: &CaptureLimits,
    timeout: Duration,
    cancellation: CancellationToken,
    mut progress: impl FnMut(EraseProgress),
) -> Result<EraseResult, EraseError> {
    let mut cleared = Vec::new();
    let mut uncertain = None;
    let result = (|| -> Result<EraseResult, CaptureErrorKind> {
        limits.validate()?;
        validate_systems(&mut systems)?;
        check_cancelled(&cancellation)?;
        let total = systems.len();
        progress(EraseProgress {
            stage: EraseStage::Inspecting,
            system: None,
            systems_complete: 0,
            systems_total: total,
        });
        let mut budget = TransferBudget::new(limits.max_total_bytes);
        let mut client = XcpClient::connect(endpoint, timeout, cancellation.clone())?;
        let prepared = read_inspection(&mut client, endpoint, limits, &mut budget)?;
        for &id in &systems {
            if !prepared.summary.permissions_available
                || !prepared.summary.erase_allowed[usize::from(id)]
            {
                return Err(CaptureErrorKind::ErasePermissionDenied(id));
            }
            if !prepared
                .summary
                .systems
                .iter()
                .any(|system| system.id == id)
            {
                return Err(CaptureErrorKind::MissingSystem(id));
            }
        }
        check_cancelled(&cancellation)?;
        for (index, &id) in systems.iter().enumerate() {
            check_cancelled(&cancellation)?;
            progress(EraseProgress {
                stage: EraseStage::ErasingSystem,
                system: Some(id),
                systems_complete: index,
                systems_total: total,
            });
            check_cancelled(&cancellation)?;
            let record = encode_erase_system_command(id)?;
            uncertain = Some(id);
            client.write_command_record(
                COMMAND_MAILBOX_EXTENSION,
                COMMAND_MAILBOX_ADDRESS,
                &record,
            )?;
            uncertain = None;
            cleared.push(id);
        }
        progress(EraseProgress {
            stage: EraseStage::Refreshing,
            system: None,
            systems_complete: total,
            systems_total: total,
        });
        let mut diagnostics = Vec::new();
        let mut after = match read_inspection(&mut client, endpoint, limits, &mut budget) {
            Ok(refreshed) => Some(refreshed.summary),
            Err(error) => {
                diagnostics.push(format!(
                    "Logs cleared, but post-clear status refresh failed: {error}"
                ));
                None
            }
        };
        if !client.is_poisoned()
            && let Err(error) = client.disconnect()
        {
            let message = format!("Logs cleared; DISCONNECT failed: {error}");
            if let Some(summary) = after.as_mut() {
                summary.disconnect_diagnostic = Some(message.clone());
            }
            diagnostics.push(message);
        }
        progress(EraseProgress {
            stage: EraseStage::Finished,
            system: None,
            systems_complete: total,
            systems_total: total,
        });
        Ok(EraseResult {
            endpoint: endpoint.to_string(),
            cleared_systems: systems,
            after,
            diagnostics,
        })
    })();
    result.map_err(|kind| EraseError {
        kind,
        cleared_systems: cleared,
        uncertain_system: uncertain,
    })
}

fn record_transfer_rate(manifest: &mut CaptureManifest, started: Instant) {
    let seconds = started.elapsed().as_secs_f64();
    let kb_per_second = manifest.total_bytes as f64 / (1000.0 * seconds.max(0.001));
    manifest.diagnostics.push(format!(
        "Acquisition wrote {} bytes in {seconds:.2} s ({kb_per_second:.0} kB/s average).",
        manifest.total_bytes
    ));
}

struct PreparedInspection {
    summary: DeviceInspection,
    info_bytes: Vec<u8>,
    permissions_bytes: Option<Vec<u8>>,
}

fn read_inspection(
    client: &mut XcpClient,
    endpoint: SocketAddr,
    limits: &CaptureLimits,
    budget: &mut TransferBudget,
) -> Result<PreparedInspection, CaptureErrorKind> {
    let info_bytes = budget.read_record(client, 0x26, LOG_INFO_SELECTOR, limits.max_info_bytes)?;
    let info = LogInfo::parse_with_limit(&info_bytes, limits.max_records)?;
    let permissions_bytes = if info.permissions.is_none() {
        Some(budget.read_record(client, 0x26, PERMISSIONS_SELECTOR, limits.max_info_bytes)?)
    } else {
        None
    };
    let fallback = permissions_bytes
        .as_ref()
        .map(|bytes| LogInfo::parse_with_limit(bytes, limits.max_records))
        .transpose()?;
    let permissions = info
        .permissions
        .or_else(|| fallback.as_ref().and_then(|info| info.permissions));
    let mut download_allowed = [false; 8];
    let mut erase_allowed = [false; 8];
    if let Some(permissions) = permissions {
        for id in 0..8 {
            download_allowed[usize::from(id)] = permissions.can_download(id);
            erase_allowed[usize::from(id)] = permissions.can_erase(id);
        }
    }
    let device = info.device.as_ref().map(|device| DeviceMapping {
        last_sector: device.last_sector(),
        address_numerator: device.address_numerator(),
        address_denominator: device.address_denominator(),
    });
    let systems = info
        .systems
        .iter()
        .map(|system| {
            let plan = system.plan(info.device.as_ref(), limits.max_sectors);
            SystemSummary {
                id: system.id,
                boundary_a: system.boundary_a,
                boundary_b: system.boundary_b,
                sector_count: plan.as_ref().ok().map(SectorPlan::len),
                plan_error: plan.err().map(|error| error.to_string()),
            }
        })
        .collect();
    Ok(PreparedInspection {
        summary: DeviceInspection {
            endpoint: endpoint.to_string(),
            permissions_available: permissions.is_some(),
            download_allowed,
            erase_allowed,
            device,
            systems,
            disconnect_diagnostic: None,
        },
        info_bytes,
        permissions_bytes,
    })
}

fn selected_plans(
    info: &LogInfo<'_>,
    summary: &DeviceInspection,
    systems: &[u8],
    limit: u64,
) -> Result<Vec<SectorPlan>, CaptureErrorKind> {
    let mut remaining = limit;
    let mut plans = Vec::with_capacity(systems.len());
    for id in systems {
        if !summary.download_allowed[usize::from(*id)] {
            return Err(CaptureErrorKind::PermissionDenied(*id));
        }
        let system = info
            .system(*id)
            .ok_or(CaptureErrorKind::MissingSystem(*id))?;
        let plan = system.plan(info.device.as_ref(), remaining)?;
        remaining -= plan.len();
        plans.push(plan);
    }
    Ok(plans)
}

fn validate_systems(systems: &mut [u8]) -> Result<(), CaptureErrorKind> {
    if systems.is_empty() || systems.len() > 8 || systems.iter().any(|id| *id >= 8) {
        return Err(CaptureErrorKind::InvalidInput(
            "select one to eight logging system IDs in 0..8".into(),
        ));
    }
    systems.sort_unstable();
    if systems.windows(2).any(|ids| ids[0] == ids[1]) {
        return Err(CaptureErrorKind::InvalidInput(
            "logging system IDs must be distinct".into(),
        ));
    }
    Ok(())
}

struct TransferBudget {
    limit: u64,
    used: u64,
}
impl TransferBudget {
    fn new(limit: u64) -> Self {
        Self { limit, used: 0 }
    }
    fn read_record(
        &mut self,
        client: &mut XcpClient,
        extension: u8,
        address: u32,
        record_limit: usize,
    ) -> Result<Vec<u8>, CaptureErrorKind> {
        self.read_record_with_upload(client, extension, address, record_limit, false)
    }

    fn read_record_with_upload(
        &mut self,
        client: &mut XcpClient,
        extension: u8,
        address: u32,
        record_limit: usize,
        fast: bool,
    ) -> Result<Vec<u8>, CaptureErrorKind> {
        let remaining = self.limit - self.used;
        let cap = record_limit.min(usize::try_from(remaining).unwrap_or(usize::MAX));
        if cap < MO_HEADER_SIZE {
            return Err(CaptureErrorKind::ByteLimit { remaining });
        }
        // XcpClient reads the fixed header, then checks declared total length
        // against cap before payload allocation or transfer.
        let before = client.requested_upload_bytes();
        let result = client.read_record_with_upload(extension, address, cap, fast);
        self.used += client.requested_upload_bytes() - before;
        result.map_err(Into::into)
    }
}

fn check_cancelled(token: &CancellationToken) -> Result<(), CaptureErrorKind> {
    if token.is_cancelled() {
        Err(CaptureErrorKind::Cancelled)
    } else {
        Ok(())
    }
}
fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .unwrap_or(0)
}
fn create_capture_directory(base: &Path) -> Result<PathBuf, CaptureErrorKind> {
    for _ in 0..32 {
        let sequence = DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!(
            "i3rs-m1-raw-{}-{}-{sequence}",
            unix_millis(),
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(CaptureErrorKind::InvalidInput(
        "could not create a unique capture directory".into(),
    ))
}
fn serialize_manifest(manifest: &CaptureManifest) -> Result<Vec<u8>, CaptureErrorKind> {
    let mut bytes = serde_json::to_vec_pretty(manifest)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn create_manifest(directory: &Path, manifest: &CaptureManifest) -> Result<(), CaptureErrorKind> {
    let encoded = serialize_manifest(manifest)?;
    let path = directory.join("manifest.json");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    if let Err(error) = file.write_all(&encoded).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(error.into());
    }
    Ok(())
}

fn update_manifest(
    directory: &Path,
    manifest: &CaptureManifest,
    full_sync: bool,
) -> Result<(), CaptureErrorKind> {
    // Serialize in memory first so writing uses one syscall instead of
    // thousands of unbuffered JSON tokens, then stage into a fresh sibling.
    let encoded = serialize_manifest(manifest)?;
    let next = directory.join("manifest.next.json");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&next)?;
    let written = file.write_all(&encoded).and_then(|_| {
        if full_sync {
            file.sync_all()
        } else {
            file.sync_data()
        }
    });
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&next);
        return Err(error.into());
    }
    let current = directory.join("manifest.json");
    if let Err(error) = fs::rename(&next, current) {
        let _ = fs::remove_file(&next);
        return Err(error.into());
    }
    Ok(())
}

fn write_record_file(
    directory: &Path,
    files: &mut Vec<CapturedFile>,
    total_bytes: &mut u64,
    name: &str,
    bytes: &[u8],
    system: Option<u8>,
    sector: Option<u32>,
) -> Result<(), CaptureErrorKind> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join(name))?;
    files.push(CapturedFile {
        file_name: name.into(),
        expected_bytes: bytes.len() as u64,
        bytes: 0,
        complete: false,
        system,
        sector,
    });
    let result = file.write_all(bytes).and_then(|_| file.sync_data());
    let entry = files.last_mut().unwrap();
    entry.bytes = file.metadata()?.len();
    entry.complete = result.is_ok() && entry.bytes == entry.expected_bytes;
    *total_bytes += entry.bytes;
    result?;
    if !entry.complete {
        return Err(io::Error::other(format!(
            "persisted record {name} length {} differs from expected {}",
            entry.bytes, entry.expected_bytes
        ))
        .into());
    }
    Ok(())
}

fn save_record_sync(
    directory: &Path,
    manifest: &mut CaptureManifest,
    name: &str,
    bytes: &[u8],
    system: Option<u8>,
    sector: Option<u32>,
) -> Result<(), CaptureErrorKind> {
    write_record_file(
        directory,
        &mut manifest.files,
        &mut manifest.total_bytes,
        name,
        bytes,
        system,
        sector,
    )
}

struct SaveJob {
    name: String,
    bytes: Vec<u8>,
    system: Option<u8>,
    sector: Option<u32>,
    commit: Option<(u8, u32)>,
}

enum WriterCommand {
    Save(SaveJob),
    Flush(mpsc::SyncSender<Result<CommittedValidationSet, CaptureErrorKind>>),
}

struct WriterState {
    files: Vec<CapturedFile>,
    total_bytes: u64,
    error: Option<CaptureErrorKind>,
}

/// Bounded background writer that overlaps `.mo` persistence, SHA-256 hashing,
/// and periodic buffered manifest checkpoints with XCP network acquisition.
pub(super) struct RecordWriter {
    tx: Option<mpsc::SyncSender<WriterCommand>>,
    failed: Arc<AtomicBool>,
    handle: Option<JoinHandle<WriterState>>,
}

impl RecordWriter {
    fn spawn(
        directory: PathBuf,
        mut checkpoint_manifest: CaptureManifest,
    ) -> Result<Self, CaptureErrorKind> {
        let (tx, rx) = mpsc::sync_channel::<WriterCommand>(WRITER_QUEUE_CAPACITY);
        let failed = Arc::new(AtomicBool::new(false));
        let worker_failed = failed.clone();
        let handle = thread::Builder::new()
            .name("i3rs-m1-writer".into())
            .spawn(move || {
                let mut files = Vec::new();
                let mut total_bytes = 0u64;
                let mut pending_commits = CommittedValidationSet::default();
                let mut error: Option<CaptureErrorKind> = None;
                let mut since_checkpoint = 0usize;
                let mut last_checkpoint = Instant::now();
                let mut stopped = false;

                while let Ok(command) = rx.recv() {
                    match command {
                        WriterCommand::Save(job) => {
                            if stopped {
                                continue;
                            }
                            match write_record_file(
                                &directory,
                                &mut files,
                                &mut total_bytes,
                                &job.name,
                                &job.bytes,
                                job.system,
                                job.sector,
                            ) {
                                Ok(()) => {
                                    if let Some((extension, address)) = job.commit {
                                        pending_commits.push(CommittedRecord::from_bytes(
                                            extension, address, job.system, job.name, &job.bytes,
                                        ));
                                    }
                                    since_checkpoint += 1;
                                    if since_checkpoint >= MANIFEST_CHECKPOINT_RECORDS
                                        || last_checkpoint.elapsed() >= MANIFEST_CHECKPOINT_INTERVAL
                                    {
                                        let start_idx = files.len() - since_checkpoint;
                                        for entry in &files[start_idx..] {
                                            checkpoint_manifest.total_bytes += entry.bytes;
                                            checkpoint_manifest.files.push(entry.clone());
                                        }
                                        if let Err(err) =
                                            update_manifest(&directory, &checkpoint_manifest, false)
                                        {
                                            error = Some(err);
                                            stopped = true;
                                            worker_failed.store(true, Ordering::Release);
                                        }
                                        since_checkpoint = 0;
                                        last_checkpoint = Instant::now();
                                    }
                                }
                                Err(err) => {
                                    error = Some(err);
                                    stopped = true;
                                    worker_failed.store(true, Ordering::Release);
                                }
                            }
                        }
                        WriterCommand::Flush(reply) => {
                            if let Some(err) = error.take() {
                                let _ = reply.send(Err(err));
                            } else if stopped {
                                let _ = reply
                                    .send(Err(
                                        io::Error::other("capture writer failed earlier").into()
                                    ));
                            } else {
                                let _ = reply.send(Ok(std::mem::take(&mut pending_commits)));
                            }
                        }
                    }
                }
                WriterState {
                    files,
                    total_bytes,
                    error,
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            failed,
            handle: Some(handle),
        })
    }

    fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    fn enqueue(&mut self, job: SaveJob) -> Result<(), CaptureErrorKind> {
        if self.has_failed() {
            let _ = self.flush()?;
            return Err(io::Error::other("capture writer failed").into());
        }
        let Some(tx) = &self.tx else {
            return Err(io::Error::other("capture writer is closed").into());
        };
        if tx.send(WriterCommand::Save(job)).is_err() {
            return Err(io::Error::other("capture writer stopped unexpectedly").into());
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<CommittedValidationSet, CaptureErrorKind> {
        let Some(tx) = &self.tx else {
            return Ok(CommittedValidationSet::default());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if tx.send(WriterCommand::Flush(reply_tx)).is_err() {
            return Err(io::Error::other("capture writer stopped unexpectedly").into());
        }
        match reply_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(io::Error::other("capture writer dropped flush reply").into()),
        }
    }

    fn finish(mut self, manifest: &mut CaptureManifest) -> Result<(), CaptureErrorKind> {
        self.tx.take();
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        let state = handle
            .join()
            .map_err(|_| io::Error::other("capture writer thread panicked"))?;
        manifest.files.extend(state.files);
        manifest.total_bytes += state.total_bytes;
        if let Some(error) = state.error {
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for RecordWriter {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug)]
pub struct CaptureError {
    pub kind: CaptureErrorKind,
    pub bundle_directory: Option<PathBuf>,
    pub manifest_diagnostic: Option<String>,
}
impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)?;
        if let Some(path) = &self.bundle_directory {
            write!(f, "; incomplete raw bundle retained at {}", path.display())?;
        }
        if let Some(diagnostic) = &self.manifest_diagnostic {
            write!(f, "; {diagnostic}")?;
        }
        Ok(())
    }
}
impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.kind)
    }
}
#[derive(Debug)]
pub enum CaptureErrorKind {
    Transport(XcpError),
    Info(LogInfoError),
    Io(io::Error),
    Json(serde_json::Error),
    InvalidInput(String),
    PermissionDenied(u8),
    ErasePermissionDenied(u8),
    MissingSystem(u8),
    ByteLimit { remaining: u64 },
    Cancelled,
    BoundariesChanged(Vec<u8>),
    SourceChanged(String),
    RecoveryExhausted(u8),
}
impl fmt::Display for CaptureErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(f),
            Self::Info(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
            Self::Json(error) => error.fmt(f),
            Self::InvalidInput(message) => f.write_str(message),
            Self::PermissionDenied(id) => write!(
                f,
                "active user does not grant logging download for system {} (wire ID {id})",
                u16::from(*id) + 1
            ),
            Self::ErasePermissionDenied(id) => write!(
                f,
                "active user does not grant logging erase for system {} (wire ID {id})",
                u16::from(*id) + 1
            ),
            Self::MissingSystem(id) => write!(
                f,
                "logging system {} (wire ID {id}) is absent from device info",
                u16::from(*id) + 1
            ),
            Self::ByteLimit { remaining } => write!(
                f,
                "raw capture byte budget has {remaining} bytes left; a Mo header needs 12"
            ),
            Self::Cancelled => f.write_str("raw capture was cancelled"),
            Self::SourceChanged(record) => write!(
                f,
                "source changed during recovery ({record}); capture cannot safely continue"
            ),
            Self::RecoveryExhausted(attempts) => write!(
                f,
                "transient communication failure; reconnect budget exhausted after {attempts} attempts"
            ),
            Self::BoundariesChanged(systems) => write!(
                f,
                "logging boundaries changed during acquisition for systems {systems:?}; raw capture is inconsistent"
            ),
        }
    }
}
impl std::error::Error for CaptureErrorKind {}
impl From<XcpError> for CaptureErrorKind {
    fn from(error: XcpError) -> Self {
        Self::Transport(error)
    }
}
impl From<LogInfoError> for CaptureErrorKind {
    fn from(error: LogInfoError) -> Self {
        Self::Info(error)
    }
}
impl From<io::Error> for CaptureErrorKind {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
impl From<serde_json::Error> for CaptureErrorKind {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

#[cfg(test)]
mod tests {
    use super::super::log_info::{
        ACTIVE_USER_RECORD_TYPE, DEVICE_INFO_RECORD_TYPE, INFO_RECORD_TYPE, LOG_SYSTEM_RECORD_TYPE,
        PERMISSIONS_RECORD_TYPE,
    };
    use super::super::xcp::{decode_datagram, encode_frame};
    use super::*;
    use std::collections::HashMap;
    use std::net::UdpSocket;
    use std::sync::{Arc, Mutex};
    use std::thread;

    pub(super) fn record(kind: u32, index: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = b"Mo".to_vec();
        bytes.extend_from_slice(&[index, 0]);
        bytes.extend_from_slice(&kind.to_be_bytes());
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }
    pub(super) fn info(end: u32) -> Vec<u8> {
        let mut system = [0; 16];
        system[12..16].copy_from_slice(&end.to_be_bytes());
        let children = [
            record(DEVICE_INFO_RECORD_TYPE, 0, &[0; 56]),
            record(LOG_SYSTEM_RECORD_TYPE, 0, &system),
        ]
        .concat();
        record(INFO_RECORD_TYPE, 0, &children)
    }
    pub(super) fn permissions(allowed: bool) -> Vec<u8> {
        let mut payload = [0; 72];
        payload[64] = u8::from(allowed);
        let leaf = record(PERMISSIONS_RECORD_TYPE, 0, &payload);
        record(
            INFO_RECORD_TYPE,
            0,
            &record(ACTIVE_USER_RECORD_TYPE, 0, &leaf),
        )
    }
    const SECTOR_DATA: &[u8] = b"raw-packets";
    struct MockDevice {
        endpoint: SocketAddr,
        commands: Arc<Mutex<Vec<Vec<u8>>>>,
        handle: thread::JoinHandle<()>,
    }
    fn mock_device(allowed: bool, changed_boundaries: bool) -> MockDevice {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let endpoint = socket.local_addr().unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let observed = commands.clone();
        let handle = thread::spawn(move || {
            let records = HashMap::from([
                ((0x26, LOG_INFO_SELECTOR), info(1)),
                ((0x26, PERMISSIONS_SELECTOR), permissions(allowed)),
                ((0x27, 0), record(0x0200_0034, 0, b"set!")),
                ((0x2a, 0), record(0x0200_0035, 0, b"meta!")),
                ((0x25, 0), record(0x0200_004c, 0, SECTOR_DATA)),
            ]);
            let mut current = Vec::new();
            let mut offset = 0;
            let mut info_reads = 0;
            let mut input = [0; 1024];
            loop {
                let (len, peer) = socket.recv_from(&mut input).unwrap();
                let frames = decode_datagram(&input[..len]).unwrap();
                assert_eq!(frames.len(), 1);
                let request = frames[0];
                let command = request.payload;
                observed.lock().unwrap().push(command.to_vec());
                let response = match command[0] {
                    0xff => {
                        assert_eq!(command, [0xff, 0]);
                        vec![0xff, 0, 0, 64, 64, 0]
                    }
                    0xfe => {
                        assert_eq!(command, [0xfe]);
                        socket
                            .send_to(&encode_frame(request.counter, &[0xff]).unwrap(), peer)
                            .unwrap();
                        break;
                    }
                    0xf6 => {
                        assert_eq!(command.len(), 8);
                        let key = (
                            command[3],
                            u32::from_le_bytes(command[4..8].try_into().unwrap()),
                        );
                        if key == (0x26, LOG_INFO_SELECTOR) {
                            info_reads += 1;
                            current = if changed_boundaries && info_reads > 1 {
                                info(2)
                            } else {
                                records[&key].clone()
                            };
                        } else {
                            current = records
                                .get(&key)
                                .expect("unexpected memory selector")
                                .clone();
                        }
                        offset = 0;
                        vec![0xff]
                    }
                    0xf5 => {
                        assert_eq!(command.len(), 2);
                        assert!(command[1] > 0);
                        let end = offset + usize::from(command[1]);
                        let mut response = vec![0xff];
                        response.extend_from_slice(
                            current
                                .get(offset..end)
                                .expect("read beyond selected record"),
                        );
                        offset = end;
                        response
                    }
                    opcode => panic!("unexpected state-changing command 0x{opcode:02x}"),
                };
                socket
                    .send_to(&encode_frame(request.counter, &response).unwrap(), peer)
                    .unwrap();
            }
        });
        MockDevice {
            endpoint,
            commands,
            handle,
        }
    }
    impl MockDevice {
        fn finish(self) -> Vec<Vec<u8>> {
            self.handle.join().unwrap();
            Arc::try_unwrap(self.commands)
                .unwrap()
                .into_inner()
                .unwrap()
        }
    }
    pub(super) struct TestDirectory(pub PathBuf);
    impl TestDirectory {
        pub(super) fn new() -> Self {
            let base = std::env::temp_dir().join(format!(
                "i3rs-capture-test-{}-{}-{}",
                std::process::id(),
                unix_millis(),
                DIRECTORY_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&base).unwrap();
            Self(base)
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    pub(super) fn manifest(path: &Path) -> CaptureManifest {
        serde_json::from_reader(fs::File::open(path.join("manifest.json")).unwrap()).unwrap()
    }
    pub(super) fn assert_read_only(commands: &[Vec<u8>]) {
        assert!(
            commands
                .iter()
                .all(|command| matches!(command[0], 0xff | 0xfe | 0xf6 | 0xf5))
        );
    }
    fn has_selector(commands: &[Vec<u8>], extension: u8, address: u32) -> bool {
        commands.iter().any(|command| {
            command.len() == 8
                && command[0] == 0xf6
                && command[3] == extension
                && command[4..8] == address.to_le_bytes()
        })
    }

    #[test]
    fn loopback_download_preserves_raw_records_and_reopens_complete_manifest() {
        let device = mock_device(true, false);
        let base = TestDirectory::new();
        // An unrelated existing file in the selected base is never overwritten.
        fs::write(base.0.join("manifest.json"), b"existing").unwrap();
        let mut stages = Vec::new();
        let result = download_raw(
            device.endpoint,
            vec![0],
            &base.0,
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |progress| stages.push(progress.stage),
        )
        .unwrap();
        let saved = manifest(&result.directory);
        assert_eq!(saved.format, RAW_CAPTURE_FORMAT);
        assert_eq!(saved.state, CaptureState::Complete);
        assert_eq!(saved.boundaries_unchanged, Some(true));
        assert!(!saved.converter_validated);
        assert!(!saved.produces_ld);
        assert_eq!(saved.files.len(), 6);
        assert_eq!(
            saved.total_bytes,
            saved.files.iter().map(|file| file.bytes).sum::<u64>()
        );
        for file in &saved.files {
            assert!(file.complete);
            assert_eq!(file.bytes, file.expected_bytes);
            assert_eq!(
                fs::metadata(result.directory.join(&file.file_name))
                    .unwrap()
                    .len(),
                file.bytes
            );
            assert!(file.file_name.ends_with(".mo"));
        }
        let sector = saved
            .files
            .iter()
            .find(|file| file.sector == Some(0))
            .unwrap();
        assert_eq!(
            fs::read(result.directory.join(&sector.file_name)).unwrap(),
            record(0x0200_004c, 0, SECTOR_DATA)
        );
        assert_eq!(fs::read(base.0.join("manifest.json")).unwrap(), b"existing");
        assert_eq!(stages.last(), Some(&CaptureStage::Finished));
        let commands = device.finish();
        assert_read_only(&commands);
        assert!(has_selector(&commands, 0x26, PERMISSIONS_SELECTOR));
        assert!(has_selector(&commands, 0x25, 0));
    }

    #[test]
    fn inspection_fetches_active_user_permissions_without_sector_reads() {
        let device = mock_device(true, false);
        let summary = inspect_device(
            device.endpoint,
            Duration::from_secs(1),
            CancellationToken::default(),
            &CaptureLimits::default(),
        )
        .unwrap();
        assert!(summary.permissions_available);
        assert!(summary.download_allowed[0]);
        assert!(!summary.download_allowed[1]);
        assert_eq!(summary.systems[0].sector_count, Some(1));
        let commands = device.finish();
        assert_read_only(&commands);
        assert!(!has_selector(&commands, 0x25, 0));
        assert!(!has_selector(&commands, 0x27, 0));
    }

    #[test]
    fn denied_permissions_prevent_capture_directory_and_sector_commands() {
        let device = mock_device(false, false);
        let base = TestDirectory::new();
        let error = download_raw(
            device.endpoint,
            vec![0],
            &base.0,
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(error.kind, CaptureErrorKind::PermissionDenied(0)));
        assert!(error.bundle_directory.is_none());
        assert_eq!(fs::read_dir(&base.0).unwrap().count(), 0);
        let commands = device.finish();
        assert_read_only(&commands);
        assert!(!has_selector(&commands, 0x25, 0));
        assert!(!has_selector(&commands, 0x27, 0));
    }

    #[test]
    fn cancellation_retains_received_sector_in_incomplete_bundle() {
        let device = mock_device(true, false);
        let base = TestDirectory::new();
        let cancellation = CancellationToken::default();
        let token = cancellation.clone();
        let error = download_raw(
            device.endpoint,
            vec![0],
            &base.0,
            &CaptureLimits::default(),
            Duration::from_secs(1),
            cancellation,
            |progress| {
                if progress.stage == CaptureStage::CheckingConsistency {
                    token.cancel();
                }
            },
        )
        .unwrap_err();
        assert!(matches!(error.kind, CaptureErrorKind::Cancelled));
        let path = error.bundle_directory.unwrap();
        let saved = manifest(&path);
        assert_eq!(saved.state, CaptureState::Incomplete);
        assert!(saved.error.unwrap().contains("cancelled"));
        assert!(
            saved
                .files
                .iter()
                .any(|file| file.sector == Some(0) && file.complete)
        );
        assert_eq!(saved.boundaries_unchanged, None);
        assert_read_only(&device.finish());
    }

    #[test]
    fn aggregate_byte_cap_stops_before_next_record_and_retains_info() {
        let device = mock_device(true, false);
        let base = TestDirectory::new();
        let limits = CaptureLimits {
            max_total_bytes: (info(1).len() + permissions(true).len() + 11) as u64,
            ..CaptureLimits::default()
        };
        let error = download_raw(
            device.endpoint,
            vec![0],
            &base.0,
            &limits,
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            error.kind,
            CaptureErrorKind::ByteLimit { remaining: 11 }
        ));
        let saved = manifest(&error.bundle_directory.unwrap());
        assert_eq!(saved.state, CaptureState::Incomplete);
        assert_eq!(saved.files.len(), 2);
        assert!(saved.total_bytes <= limits.max_total_bytes);
        let commands = device.finish();
        assert_read_only(&commands);
        assert!(!has_selector(&commands, 0x27, 0));
        assert!(!has_selector(&commands, 0x25, 0));
    }

    #[test]
    fn changed_boundaries_mark_persisted_bundle_inconsistent() {
        let device = mock_device(true, true);
        let base = TestDirectory::new();
        let error = download_raw(
            device.endpoint,
            vec![0],
            &base.0,
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(error.kind, CaptureErrorKind::BoundariesChanged(ref systems) if systems == &[0])
        );
        let saved = manifest(&error.bundle_directory.unwrap());
        assert_eq!(saved.state, CaptureState::Inconsistent);
        assert_eq!(saved.boundaries_unchanged, Some(false));
        assert_eq!(saved.files.len(), 6);
        assert_read_only(&device.finish());
    }

    #[test]
    fn invalid_and_duplicate_system_ids_fail_before_connecting() {
        let base = TestDirectory::new();
        for systems in [vec![], vec![8], vec![0, 0]] {
            let error = download_raw(
                "127.0.0.1:9".parse().unwrap(),
                systems,
                &base.0,
                &CaptureLimits::default(),
                Duration::from_secs(1),
                CancellationToken::default(),
                |_| {},
            )
            .unwrap_err();
            assert!(matches!(error.kind, CaptureErrorKind::InvalidInput(_)));
            assert!(error.bundle_directory.is_none());
        }
        assert_eq!(fs::read_dir(&base.0).unwrap().count(), 0);
    }
    #[test]
    fn declared_record_limit_stops_after_header_before_payload_upload() {
        let device = mock_device(true, false);
        let base = TestDirectory::new();
        let limits = CaptureLimits {
            max_config_bytes: 16, // Setups fit; metadata declares 17 bytes.
            ..CaptureLimits::default()
        };
        let error = download_raw(
            device.endpoint,
            vec![0],
            &base.0,
            &limits,
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            error.kind,
            CaptureErrorKind::Transport(XcpError::ReadLimitExceeded {
                requested: 17,
                limit: 16
            })
        ));
        let saved = manifest(&error.bundle_directory.unwrap());
        assert_eq!(saved.state, CaptureState::Incomplete);
        assert_eq!(saved.files.len(), 3);
        let commands = device.finish();
        let metadata_start = commands
            .iter()
            .position(|command| command.len() == 8 && command[0] == 0xf6 && command[3] == 0x2a)
            .unwrap();
        assert_eq!(
            &commands[metadata_start + 1..],
            &[vec![0xf5, 12], vec![0xfe]]
        );
        assert_read_only(&commands);
    }

    #[test]
    fn selected_sector_count_is_checked_before_creating_a_bundle() {
        let device = mock_device(true, false);
        let base = TestDirectory::new();
        let limits = CaptureLimits {
            max_sectors: 0,
            ..CaptureLimits::default()
        };
        let error = download_raw(
            device.endpoint,
            vec![0],
            &base.0,
            &limits,
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            error.kind,
            CaptureErrorKind::Info(LogInfoError::SectorLimitExceeded { count: 1, limit: 0 })
        ));
        assert!(error.bundle_directory.is_none());
        assert_eq!(fs::read_dir(&base.0).unwrap().count(), 0);
        let commands = device.finish();
        assert!(!has_selector(&commands, 0x27, 0));
        assert!(!has_selector(&commands, 0x25, 0));
        assert_read_only(&commands);
    }

    fn erase_info(sectors: &[(u8, u32)], erase_mask: u8) -> Vec<u8> {
        let mut children = vec![record(DEVICE_INFO_RECORD_TYPE, 0, &[0; 56])];
        for &(id, end) in sectors {
            let mut system = [0; 16];
            system[12..16].copy_from_slice(&end.to_be_bytes());
            children.push(record(LOG_SYSTEM_RECORD_TYPE, id, &system));
        }
        let mut perm_payload = [0u8; 102];
        for id in 0u8..8 {
            perm_payload[64 + usize::from(id)] = 0x11;
            if (erase_mask & (1 << id)) != 0 {
                perm_payload[83 + usize::from(id)] = 0x0c;
            }
        }
        children.push(record(
            ACTIVE_USER_RECORD_TYPE,
            0,
            &record(PERMISSIONS_RECORD_TYPE, 0, &perm_payload),
        ));
        let mut payload = Vec::new();
        for child in children {
            payload.resize(payload.len().next_multiple_of(4), 0);
            payload.extend_from_slice(&child);
        }
        record(INFO_RECORD_TYPE, 0, &payload)
    }

    struct EraseMockDevice {
        endpoint: SocketAddr,
        commands: Arc<Mutex<Vec<Vec<u8>>>>,
        erased: Arc<Mutex<Vec<u8>>>,
        handle: thread::JoinHandle<()>,
    }

    fn mock_erase_device(
        initial_sectors: Vec<(u8, u32)>,
        erase_mask: u8,
        fail_refresh: bool,
    ) -> EraseMockDevice {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let endpoint = socket.local_addr().unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let erased = Arc::new(Mutex::new(Vec::new()));
        let observed = commands.clone();
        let erased_log = erased.clone();
        let handle = thread::spawn(move || {
            let mut sectors = initial_sectors;
            let mut current = Vec::new();
            let mut offset = 0usize;
            let mut write_target: Option<(u8, u32)> = None;
            let mut mailbox_buf = Vec::new();
            let mut info_reads = 0usize;
            let mut input = [0u8; 1024];
            loop {
                let (len, peer) = socket.recv_from(&mut input).unwrap();
                let frames = decode_datagram(&input[..len]).unwrap();
                assert_eq!(frames.len(), 1);
                let request = frames[0];
                let command = request.payload;
                observed.lock().unwrap().push(command.to_vec());
                let response = match command[0] {
                    0xff => vec![0xff, 0, 0, 64, 64, 0],
                    0xfe => {
                        socket
                            .send_to(&encode_frame(request.counter, &[0xff]).unwrap(), peer)
                            .unwrap();
                        break;
                    }
                    0xf6 => {
                        let key = (
                            command[3],
                            u32::from_le_bytes(command[4..8].try_into().unwrap()),
                        );
                        write_target = Some(key);
                        if key == (0x26, LOG_INFO_SELECTOR) {
                            info_reads += 1;
                            if fail_refresh && info_reads > 1 {
                                vec![0xfe, 0x31]
                            } else {
                                current = erase_info(&sectors, erase_mask);
                                offset = 0;
                                vec![0xff]
                            }
                        } else if key == (COMMAND_MAILBOX_EXTENSION, COMMAND_MAILBOX_ADDRESS) {
                            mailbox_buf.clear();
                            vec![0xff]
                        } else {
                            panic!("unexpected SET_MTA target {key:?}");
                        }
                    }
                    0xf5 => {
                        let end = offset + usize::from(command[1]);
                        let mut response = vec![0xff];
                        response.extend_from_slice(&current[offset..end]);
                        offset = end;
                        response
                    }
                    0xf0 => {
                        assert_eq!(
                            write_target,
                            Some((COMMAND_MAILBOX_EXTENSION, COMMAND_MAILBOX_ADDRESS))
                        );
                        assert_eq!(command.len(), 64);
                        let count = usize::from(command[1]);
                        if count == 0 {
                            assert_eq!(mailbox_buf.len(), 12);
                            assert_eq!(&mailbox_buf[0..2], b"Mo");
                            let sys_id = mailbox_buf[2];
                            assert_eq!(mailbox_buf[3], 0);
                            assert_eq!(&mailbox_buf[4..8], &0x0201_001du32.to_be_bytes());
                            assert_eq!(&mailbox_buf[8..12], &0u32.to_be_bytes());
                            erased_log.lock().unwrap().push(sys_id);
                            for (id, end) in &mut sectors {
                                if *id == sys_id {
                                    *end = 0;
                                }
                            }
                            mailbox_buf.clear();
                        } else {
                            mailbox_buf.extend_from_slice(&command[2..2 + count]);
                        }
                        vec![0xff]
                    }
                    opcode => panic!("unexpected opcode 0x{opcode:02x}"),
                };
                socket
                    .send_to(&encode_frame(request.counter, &response).unwrap(), peer)
                    .unwrap();
            }
        });
        EraseMockDevice {
            endpoint,
            commands,
            erased,
            handle,
        }
    }

    #[test]
    fn erase_logging_systems_verifies_permissions_sends_exact_commands_and_refreshes() {
        let device = mock_erase_device(vec![(0, 5), (1, 3), (2, 7)], 0b0000_0101, false);
        let mut stages = Vec::new();
        let result = erase_logging_systems(
            device.endpoint,
            vec![2, 0],
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |progress| stages.push((progress.stage, progress.system)),
        )
        .unwrap();
        device.handle.join().unwrap();
        assert_eq!(result.cleared_systems, vec![0, 2]);
        assert!(result.diagnostics.is_empty());
        assert_eq!(*device.erased.lock().unwrap(), vec![0, 2]);
        let after = result.after.unwrap();
        assert!(after.erase_allowed[0]);
        assert!(!after.erase_allowed[1]);
        assert!(after.erase_allowed[2]);
        assert_eq!(after.systems[0].sector_count, Some(0));
        assert_eq!(after.systems[1].sector_count, Some(3));
        assert_eq!(after.systems[2].sector_count, Some(0));
        assert_eq!(
            stages,
            vec![
                (EraseStage::Inspecting, None),
                (EraseStage::ErasingSystem, Some(0)),
                (EraseStage::ErasingSystem, Some(2)),
                (EraseStage::Refreshing, None),
                (EraseStage::Finished, None),
            ]
        );
    }

    #[test]
    fn erase_fails_closed_before_any_write_when_any_system_lacks_permission_or_is_short() {
        // Short 72-byte permissions from mock_device only grant download, not erase.
        let device = mock_device(true, false);
        let err = erase_logging_systems(
            device.endpoint,
            vec![0],
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            err.kind,
            CaptureErrorKind::ErasePermissionDenied(0)
        ));
        assert_read_only(&device.finish());

        // Multi-system request where system 0 allows erase but system 1 does not:
        // zero DOWNLOAD commands may be sent even for system 0.
        let device = mock_erase_device(vec![(0, 5), (1, 3)], 0b0000_0001, false);
        let err = erase_logging_systems(
            device.endpoint,
            vec![0, 1],
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        device.handle.join().unwrap();
        assert!(matches!(
            err.kind,
            CaptureErrorKind::ErasePermissionDenied(1)
        ));
        assert!(device.erased.lock().unwrap().is_empty());
        assert_read_only(&device.commands.lock().unwrap());

        // Invalid system lists fail before connecting.
        for systems in [vec![], vec![8], vec![0, 0]] {
            let err = erase_logging_systems(
                "127.0.0.1:9".parse().unwrap(),
                systems,
                &CaptureLimits::default(),
                Duration::from_secs(1),
                CancellationToken::default(),
                |_| {},
            )
            .unwrap_err();
            assert!(matches!(err.kind, CaptureErrorKind::InvalidInput(_)));
        }
    }

    #[test]
    fn erase_succeeds_with_diagnostic_when_post_clear_refresh_fails() {
        let device = mock_erase_device(vec![(0, 5)], 0b0000_0001, true);
        let result = erase_logging_systems(
            device.endpoint,
            vec![0],
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap();
        device.handle.join().unwrap();
        assert_eq!(result.cleared_systems, vec![0]);
        assert!(result.after.is_none());
        assert!(!result.diagnostics.is_empty());
        assert_eq!(*device.erased.lock().unwrap(), vec![0]);
    }

    #[test]
    fn legacy_device_inspection_json_without_erase_allowed_defaults_to_false() {
        let legacy = serde_json::json!({
            "endpoint": "127.0.0.1:5555",
            "permissions_available": true,
            "download_allowed": [true, false, false, false, false, false, false, false],
            "device": null,
            "systems": [],
            "disconnect_diagnostic": null
        });
        let parsed: DeviceInspection = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.erase_allowed, [false; 8]);
    }

    #[test]
    fn erase_error_reports_already_cleared_and_uncertain_systems_on_midway_failure_or_cancel() {
        // Case 1: System 0 succeeds, System 1 fails during DOWNLOAD(0) commit.
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let endpoint = socket.local_addr().unwrap();
        let server = thread::spawn(move || {
            let info_bytes = erase_info(&[(0, 5), (1, 3)], 0b0000_0011);
            let mut offset = 0usize;
            let mut commits = 0usize;
            let mut input = [0u8; 1024];
            loop {
                let (len, peer) = socket.recv_from(&mut input).unwrap();
                let frames = decode_datagram(&input[..len]).unwrap();
                let req = frames[0];
                let reply = match req.payload[0] {
                    0xff => vec![0xff, 0, 0, 64, 64, 0],
                    0xf6 => {
                        offset = 0;
                        vec![0xff]
                    }
                    0xf5 => {
                        let end = offset + usize::from(req.payload[1]);
                        let mut r = vec![0xff];
                        r.extend_from_slice(&info_bytes[offset..end]);
                        offset = end;
                        r
                    }
                    0xf0 => {
                        if req.payload[1] == 0 {
                            commits += 1;
                            if commits == 2 {
                                vec![0xfe, 0x31]
                            } else {
                                vec![0xff]
                            }
                        } else {
                            vec![0xff]
                        }
                    }
                    0xfe => {
                        let _ = socket.send_to(&encode_frame(req.counter, &[0xff]).unwrap(), peer);
                        break;
                    }
                    other => panic!("unexpected opcode 0x{other:02x}"),
                };
                socket
                    .send_to(&encode_frame(req.counter, &reply).unwrap(), peer)
                    .unwrap();
            }
        });
        let err = erase_logging_systems(
            endpoint,
            vec![0, 1],
            &CaptureLimits::default(),
            Duration::from_secs(1),
            CancellationToken::default(),
            |_| {},
        )
        .unwrap_err();
        server.join().unwrap();
        assert_eq!(err.cleared_systems, vec![0]);
        assert_eq!(err.uncertain_system, Some(1));
        let rendered = err.to_string();
        assert!(rendered.contains("cleared System 1"), "{rendered}");
        assert!(rendered.contains("System 2 state unknown"), "{rendered}");

        // Case 2: Cancelled cleanly between System 0 and System 1.
        let device = mock_erase_device(vec![(0, 5), (1, 3)], 0b0000_0011, false);
        let cancel = CancellationToken::default();
        let cancel_handle = cancel.clone();
        let err = erase_logging_systems(
            device.endpoint,
            vec![0, 1],
            &CaptureLimits::default(),
            Duration::from_secs(1),
            cancel,
            |progress| {
                if progress.stage == EraseStage::ErasingSystem && progress.system == Some(1) {
                    cancel_handle.cancel();
                }
            },
        )
        .unwrap_err();
        device.handle.join().unwrap();
        assert_eq!(err.cleared_systems, vec![0]);
        assert_eq!(err.uncertain_system, None);
        assert!(matches!(err.kind, CaptureErrorKind::Cancelled));
        let rendered = err.to_string();
        assert!(rendered.contains("cleared System 1"), "{rendered}");
        assert!(
            rendered.contains("stopped before remaining systems"),
            "{rendered}"
        );
    }
}
