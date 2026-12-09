// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#![forbid(unsafe_code)]

//! This module provides resources and traits for a TDISP client device
//! interface for OpenHCL devices.
//!
//! See: `vm/devices/tdisp` for more information.

use parking_lot::Mutex;
use std::future::Future;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

const REPORT_RECOLLECTION_TIMEOUT: Duration = Duration::from_secs(120);

struct PendingReportRecollection {
    request_id: u64,
    gfunction_id: u64,
    started_at: Instant,
    response: Option<Result<TeeIoDeviceReports, String>>,
}

/// One-time report snapshots for a TEE-IO device.
#[derive(Clone, Debug, Default)]
pub struct TeeIoDeviceReports {
    /// The unique GFunctionID assigned to the device.
    pub gfunction_id: u64,
    /// The first interface report received for the device.
    pub interface_report: Option<Vec<u8>>,
    /// The first attestation report received for the device.
    pub attestation_report: Option<Vec<u8>>,
    /// The first bind report received for the device.
    pub bind_report: Option<Vec<u8>>,
}

/// Identifies a report stored in [`TeeIoDeviceReports`].
#[derive(Clone, Copy, Debug)]
pub enum TeeIoReportKind {
    /// TDISP interface report.
    Interface,
    /// SPDM device attestation report.
    Attestation,
    /// TDISP bind report.
    Bind,
}

/// Status data cached for an assigned TEE-IO device.
#[derive(Clone, Debug)]
pub struct TeeIoDeviceData {
    /// The unique GFunctionID assigned to the device.
    pub gfunction_id: u64,
    /// Provider-defined status bytes.
    pub status_data: Vec<u8>,
}

/// Shared cache of TEE-IO device data for a partition.
#[derive(Clone)]
pub struct TeeIoDeviceDataStore {
    devices: Arc<Mutex<Vec<TeeIoDeviceData>>>,
    reports: Arc<Mutex<Vec<TeeIoDeviceReports>>>,
    recollect_request_send: mesh::Sender<(u64, u64)>,
    recollect_request_recv: Arc<Mutex<Option<mesh::Receiver<(u64, u64)>>>>,
    next_recollect_request_id: Arc<AtomicU64>,
    pending_recollection: Arc<Mutex<Option<PendingReportRecollection>>>,
}

impl Default for TeeIoDeviceDataStore {
    fn default() -> Self {
        let (recollect_request_send, recollect_request_recv) = mesh::channel();
        Self {
            devices: Arc::new(Mutex::new(Vec::new())),
            reports: Arc::new(Mutex::new(Vec::new())),
            recollect_request_send,
            recollect_request_recv: Arc::new(Mutex::new(Some(recollect_request_recv))),
            next_recollect_request_id: Arc::new(AtomicU64::new(0)),
            pending_recollection: Arc::new(Mutex::new(None)),
        }
    }
}

impl TeeIoDeviceDataStore {
    /// Returns a snapshot of the cached device data.
    pub fn snapshot(&self) -> Vec<TeeIoDeviceData> {
        self.devices.lock().clone()
    }

    /// Returns snapshots of the first reports received for each device.
    pub fn reports_snapshot(&self) -> Vec<TeeIoDeviceReports> {
        self.reports.lock().clone()
    }

    /// Starts or polls a fresh report request without blocking the caller.
    pub fn poll_report_recollection(
        &self,
        gfunction_id: u64,
    ) -> anyhow::Result<Option<TeeIoDeviceReports>> {
        anyhow::ensure!(
            !self.recollect_request_send.is_closed(),
            "VPCI relay report recollection receiver is closed"
        );
        let mut pending = self.pending_recollection.lock();
        if pending
            .as_ref()
            .is_some_and(|request| request.started_at.elapsed() >= REPORT_RECOLLECTION_TIMEOUT)
        {
            if pending.take().map(|request| request.gfunction_id) == Some(gfunction_id) {
                anyhow::bail!("timed out waiting for TEE-IO report recollection");
            }
        }
        if let Some(request) = pending.as_mut() {
            anyhow::ensure!(
                request.gfunction_id == gfunction_id,
                "another TEE-IO report recollection is already in progress"
            );
            if let Some(response) = request.response.take() {
                *pending = None;
                return response.map(Some).map_err(anyhow::Error::msg);
            }
            return Ok(None);
        }

        let request_id = self
            .next_recollect_request_id
            .fetch_add(1, Ordering::Relaxed);
        *pending = Some(PendingReportRecollection {
            request_id,
            gfunction_id,
            started_at: Instant::now(),
            response: None,
        });
        drop(pending);
        self.recollect_request_send.send((request_id, gfunction_id));
        Ok(None)
    }

    /// Takes the VPCI relay's recollection request receiver.
    pub fn take_report_recollection_receiver(&self) -> Option<mesh::Receiver<(u64, u64)>> {
        self.recollect_request_recv.lock().take()
    }

    /// Completes a pending report recollection request.
    pub fn complete_report_recollection(
        &self,
        request_id: u64,
        result: anyhow::Result<TeeIoDeviceReports>,
    ) {
        let mut pending = self.pending_recollection.lock();
        if let Some(request) = pending.as_mut() {
            if request.request_id == request_id {
                request.response = Some(result.map_err(|err| format!("{err:#}")));
            }
        }
    }

    /// Stores the first report of this kind for a device, discarding later copies.
    pub fn cache_first_report(
        &self,
        gfunction_id: u64,
        kind: TeeIoReportKind,
        report: Vec<u8>,
    ) {
        let mut reports = self.reports.lock();
        let index = match reports
            .iter()
            .position(|cached| cached.gfunction_id == gfunction_id)
        {
            Some(index) => index,
            None => {
                reports.push(TeeIoDeviceReports {
                    gfunction_id,
                    ..Default::default()
                });
                reports.len() - 1
            }
        };
        let device = &mut reports[index];
        let slot = match kind {
            TeeIoReportKind::Interface => &mut device.interface_report,
            TeeIoReportKind::Attestation => &mut device.attestation_report,
            TeeIoReportKind::Bind => &mut device.bind_report,
        };
        if slot.is_none() {
            *slot = Some(report);
        }
    }

    /// Adds data for an assigned TEE-IO device.
    pub fn insert(&self, device: TeeIoDeviceData) -> anyhow::Result<()> {
        let mut devices = self.devices.lock();
        anyhow::ensure!(
            !devices
                .iter()
                .any(|cached| cached.gfunction_id == device.gfunction_id),
            "duplicate cached TEE-IO device GFunctionID {:#x}",
            device.gfunction_id
        );
        devices.push(device);
        Ok(())
    }

    /// Updates the provider-defined status bytes for a cached device.
    pub fn update_status_data(
        &self,
        gfunction_id: u64,
        status_data: Vec<u8>,
    ) -> anyhow::Result<()> {
        let mut devices = self.devices.lock();
        let Some(index) = devices
            .iter()
            .position(|device| device.gfunction_id == gfunction_id)
        else {
            anyhow::bail!("no cached TEE-IO device with GFunctionID {gfunction_id:#x}");
        };
        anyhow::ensure!(
            !devices[index + 1..]
                .iter()
                .any(|device| device.gfunction_id == gfunction_id),
            "multiple cached TEE-IO devices with GFunctionID {gfunction_id:#x}"
        );
        devices[index].status_data = status_data;
        Ok(())
    }

    /// Removes data for a device that is no longer assigned.
    pub fn remove(&self, gfunction_id: u64) -> anyhow::Result<()> {
        let mut devices = self.devices.lock();
        let Some(index) = devices
            .iter()
            .position(|device| device.gfunction_id == gfunction_id)
        else {
            anyhow::bail!("no cached TEE-IO device with GFunctionID {gfunction_id:#x}");
        };
        anyhow::ensure!(
            !devices[index + 1..]
                .iter()
                .any(|device| device.gfunction_id == gfunction_id),
            "multiple cached TEE-IO devices with GFunctionID {gfunction_id:#x}"
        );
        devices.remove(index);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_recollection_can_be_polled() {
        let store = TeeIoDeviceDataStore::default();
        let gfunction_id = 0xb803;

        assert!(
            store
                .poll_report_recollection(gfunction_id)
                .unwrap()
                .is_none()
        );
        assert!(store.poll_report_recollection(0xb804).is_err());

        store.complete_report_recollection(
            0,
            Ok(TeeIoDeviceReports {
                gfunction_id,
                ..Default::default()
            }),
        );
        let reports = store
            .poll_report_recollection(gfunction_id)
            .unwrap()
            .unwrap();
        assert_eq!(reports.gfunction_id, gfunction_id);
        assert!(
            store
                .poll_report_recollection(gfunction_id)
                .unwrap()
                .is_none()
        );
    }
}

// Re-export the TDISP protocol types necessary for OpenHCL from top level tdisp crates
// to avoid a direct dependency on tdisp_proto and tdisp.
pub use tdisp::TdispGuestOperationError;
pub use tdisp::devicereport::TdiReportStruct;
pub use tdisp::serialize_proto::deserialize_command;
pub use tdisp::serialize_proto::deserialize_response;
pub use tdisp::serialize_proto::serialize_command;
pub use tdisp::serialize_proto::serialize_response;
pub use tdisp_proto::GuestToHostCommand;
pub use tdisp_proto::GuestToHostCommandExt;
pub use tdisp_proto::GuestToHostResponse;
pub use tdisp_proto::GuestToHostResponseExt;
pub use tdisp_proto::TdispCommandRequestGetDeviceInterfaceInfo;
pub use tdisp_proto::TdispCommandRequestGetDeviceInfo;
pub use tdisp_proto::TdispCommandResponseBind;
pub use tdisp_proto::TdispCommandResponseGetDeviceInterfaceInfo;
pub use tdisp_proto::TdispCommandResponseGetDeviceInfo;
pub use tdisp_proto::TdispCommandResponseGetTdiReport;
pub use tdisp_proto::TdispCommandResponseStartTdi;
pub use tdisp_proto::TdispCommandResponseUnbind;
pub use tdisp_proto::TdispDeviceInfoType;
pub use tdisp_proto::TdispDeviceInterfaceInfo;
pub use tdisp_proto::TdispGuestOperationErrorCode;
pub use tdisp_proto::TdispGuestProtocolType;
pub use tdisp_proto::TdispGuestUnbindReason;
pub use tdisp_proto::TdispReportType;

use tdisp_proto::TdispCommandRequestBind;
use tdisp_proto::TdispCommandRequestGetTdiReport;
use tdisp_proto::TdispCommandRequestStartTdi;
use tdisp_proto::TdispCommandRequestUnbind;
use tdisp_proto::guest_to_host_command::Command;

/// Represents a TDISP device assigned to a guest partition. This trait allows
/// implementations to send TDISP commands to the host through a backing interface
/// such as a VPCI channel.
///
pub trait TdispVirtualDeviceInterface: Send + Sync {
    /// Sends a TDISP command to the device through the VPCI channel.
    fn send_tdisp_command(
        &self,
        payload: GuestToHostCommand,
    ) -> impl Future<Output = Result<GuestToHostResponse, anyhow::Error>> + Send;

    /// Get the TDISP interface info for the device.
    fn tdisp_get_device_interface_info(
        &self,
    ) -> impl Future<Output = anyhow::Result<TdispDeviceInterfaceInfo>> + Send;

    /// Bind the device to the current partition and transition to Locked.
    /// NOTE: While the device is in the Locked state, it can continue to
    /// perform unencrypted operations until it is moved to the Running state.
    /// The Locked state is a transitional state that is designed to keep
    /// the device from modifying its resources prior to attestation.
    fn tdisp_bind_interface(&self) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Start a bound device by transitioning it to the Run state from the Locked state.
    /// This allows for attestation and for resources to be accepted into the guest context.
    fn tdisp_start_device(&self) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Request a device report from the TDI or physical device depending on the report type.
    /// [`TdispReportType::DeviceInfoRecollection`] returns raw device-info bytes,
    /// not an interface report.
    fn tdisp_get_device_report(
        &self,
        report_type: &TdispReportType,
    ) -> impl Future<Output = anyhow::Result<Vec<u8>>> + Send;

    /// Request device info from the physical device depending on the info type.
    /// Use [`TdispDeviceInfoType::TdispReportDeviceInfoRecollect`] for fresh info.
    fn tdisp_get_device_info(
        &self,
        info_type: &TdispDeviceInfoType,
    ) -> impl Future<Output = anyhow::Result<Vec<u8>>> + Send;

    /// Request a TDI report from the TDI or physical device.
    fn tdisp_get_tdi_report(&self) -> impl Future<Output = anyhow::Result<TdiReportStruct>> + Send;

        /// Request the TDI support buffer from the vpci channel.
    fn tdisp_get_tdi_support(&self) -> impl Future<Output = anyhow::Result<Vec<u8>>> + Send;

    /// Request the TDI interface status from the vpci channel.
    fn tdisp_get_tdi_interface_status(&self) -> impl Future<Output = anyhow::Result<u64>> + Send;

    /// Request the TDI device id from the vpci channel.
    fn tdisp_get_tdi_device_id(&self) -> impl Future<Output = anyhow::Result<u64>> + Send;

    /// Request to unbind the device and return to the Unlocked state.
    fn tdisp_unbind(
        &self,
        reason: TdispGuestUnbindReason,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
}

/// Creates a [`GuestToHostCommand`] for the `GetDeviceInterfaceInfo` command.
pub fn new_get_device_interface_info_command(
    device_id: u64,
    guest_protocol_type: TdispGuestProtocolType,
) -> GuestToHostCommand {
    GuestToHostCommand {
        device_id,
        command: Some(Command::GetDeviceInterfaceInfo(
            TdispCommandRequestGetDeviceInterfaceInfo {
                guest_protocol_type: guest_protocol_type as i32,
            },
        )),
    }
}

/// Creates a [`GuestToHostCommand`] for the `Bind` command.
pub fn new_bind_command(device_id: u64) -> GuestToHostCommand {
    GuestToHostCommand {
        device_id,
        command: Some(Command::Bind(TdispCommandRequestBind {})),
    }
}

/// Creates a [`GuestToHostCommand`] for the `StartTdi` command.
pub fn new_start_tdi_command(device_id: u64) -> GuestToHostCommand {
    GuestToHostCommand {
        device_id,
        command: Some(Command::StartTdi(TdispCommandRequestStartTdi {})),
    }
}

/// Creates a [`GuestToHostCommand`] for the `GetTdiReport` command.
pub fn new_get_tdi_report_command(
    device_id: u64,
    report_type: TdispReportType,
) -> GuestToHostCommand {
    GuestToHostCommand {
        device_id,
        command: Some(Command::GetTdiReport(TdispCommandRequestGetTdiReport {
            report_type: report_type as i32,
        })),
    }
}

/// Creates a [`GuestToHostCommand`] for the `GetDeviceInfo` command.
pub fn new_get_device_info_command(
    device_id: u64,
    info_type: TdispDeviceInfoType,
) -> GuestToHostCommand {
    GuestToHostCommand {
        device_id,
        command: Some(Command::GetDeviceInfo(
            TdispCommandRequestGetDeviceInfo {
                info_type: info_type as i32,
            },
        )),
    }
}

/// Creates a [`GuestToHostCommand`] for the `Unbind` command.
pub fn new_unbind_command(device_id: u64, reason: TdispGuestUnbindReason) -> GuestToHostCommand {
    GuestToHostCommand {
        device_id,
        command: Some(Command::Unbind(TdispCommandRequestUnbind {
            unbind_reason: reason as i32,
        })),
    }
}
