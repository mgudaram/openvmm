// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The crate includes the abstraction layer of Linux TDX Guest APIs.
#![cfg(target_os = "linux")]
// UNSAFETY: unsafe needed to make ioctl calls.
#![expect(unsafe_code)]

use std::fs::File;
use std::os::fd::AsRawFd;
use thiserror::Error;
use x86defs::tdx::TDX_KEY_REQUEST_SIZE;
use x86defs::tdx::TDX_KEY_SIZE;
use x86defs::tdx::TDX_REPORT_DATA_SIZE;
use x86defs::tdx::TDX_REPORT_MAC_SIZE;
use x86defs::tdx::TdReport;
use zerocopy::FromZeros;

/// Ioctl type defined by Linux.
pub const TDX_CMD_GET_REPORT0_IOC_TYPE: u8 = b'T';

/// Ioctl type defined by Linux.
pub const TDX_CMD_GET_KEY0_IOC_TYPE: u8 = b'T';

/// Ioctl type proposed for report verification.
pub const TDX_CMD_VERIFY_REPORT0_IOC_TYPE: u8 = b'V';

#[expect(missing_docs)] // self-explanatory fields
#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to open /dev/tdx_guest")]
    OpenDevTdxGuest(#[source] std::io::Error),
    #[error("TDX_CMD_GET_REPORT0 ioctl failed")]
    TdxGetReportIoctl(#[source] nix::Error),
    #[error("TDX_CMD_VERIFY_REPORT0 ioctl failed")]
    TdxVerifyReportIoctl(#[source] nix::Error),
    #[error("TDX_CMD_GET_KEY0 ioctl failed")]
    TdxGetKeyIoctl(#[source] nix::Error),
    #[error("TDX_CMD_GET_KEY0 returned error code {0:#x}")]
    TdxGetKeyStatus(u64),
}

/// Ioctl struct defined by Linux.
#[repr(C)]
struct TdxReportReq {
    /// Report data to be included in the report.
    report_data: [u8; TDX_REPORT_DATA_SIZE],
    /// The output report.
    td_report: TdReport,
}

nix::ioctl_readwrite!(
    /// `TDX_CMD_GET_REPORT0` ioctl defined by Linux.
    tdx_get_report0,
    TDX_CMD_GET_REPORT0_IOC_TYPE,
    0x1,
    TdxReportReq
);

#[repr(C)]
struct TdxVerifyReportReq {
    report_mac: [u8; TDX_REPORT_MAC_SIZE],
}

nix::ioctl_readwrite!(
    /// Proposed `TDX_CMD_VERIFY_REPORT0` ioctl.
    tdx_verify_report0,
    TDX_CMD_VERIFY_REPORT0_IOC_TYPE,
    0x1,
    TdxVerifyReportReq
);

/// Ioctl struct defined by Linux.
#[repr(C)]
struct TdxKeyReq {
    /// Input key request.
    key_request: [u8; TDX_KEY_REQUEST_SIZE],
    /// The output key.
    key: [u8; TDX_KEY_SIZE],
    /// Kernel-returned error code; zero indicates success.
    error_code: u64,
}

const _: () = {
    assert!(size_of::<TdxKeyReq>() == 168);
    assert!(std::mem::offset_of!(TdxKeyReq, key) == 128);
    assert!(std::mem::offset_of!(TdxKeyReq, error_code) == 160);
};

nix::ioctl_readwrite!(
    /// `TDX_CMD_GET_KEY0` ioctl defined by Linux.
    tdx_get_key0,
    TDX_CMD_GET_KEY0_IOC_TYPE,
    0x5,
    TdxKeyReq
);

/// Abstraction of the /dev/tdx_guest device.
pub struct TdxGuestDevice {
    file: File,
}

impl TdxGuestDevice {
    /// Open an /dev/tdx_guest device
    pub fn open() -> Result<Self, Error> {
        let tdx_guest = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tdx_guest")
            .map_err(Error::OpenDevTdxGuest)?;

        Ok(Self { file: tdx_guest })
    }

    /// Invoke the `TDX_CMD_GET_REPORT0` ioctl via the device.
    pub fn get_report(&self, report_data: [u8; 64], _vmpl: u32) -> Result<TdReport, Error> {
        let mut tdx_report_request = TdxReportReq {
            report_data,
            td_report: TdReport::new_zeroed(),
        };

        tracing::info!(
            ioctl_name = "GET_REPORT0",
            ioctl = format_args!(
                "{:#x}",
                nix::request_code_readwrite!(
                    TDX_CMD_GET_REPORT0_IOC_TYPE,
                    0x1,
                    size_of::<TdxReportReq>()
                )
            ),
            encoding = "_IOWR('T', 1, TdxReportReq)",
            request_size = size_of::<TdxReportReq>(),
            "issuing TDX guest ioctl"
        );

        // SAFETY: Make TDX_CMD_GET_REPORT0 ioctl call to the device with correct types.
        unsafe {
            tdx_get_report0(self.file.as_raw_fd(), &mut tdx_report_request)
                .map_err(Error::TdxGetReportIoctl)?;
        }

        Ok(tdx_report_request.td_report)
    }

    /// Verify a report MAC using the proposed `TDX_CMD_VERIFY_REPORT0` ioctl.
    ///
    /// The proposed kernel ABI is `_IOWR('V', 1, struct tdx_verify_report_req)`, where
    /// the request consists of the 256-byte REPORTMACSTRUCT. The kernel must
    /// pass it to TDG.MR.VERIFYREPORT and return zero on
    /// success or an error if verification fails. This does not check the
    /// report's TEE_TCB_INFO or TDINFO against the hashes in REPORTMACSTRUCT.
    pub fn verify_report(&self, report_mac: [u8; TDX_REPORT_MAC_SIZE]) -> Result<(), Error> {
        let mut request = TdxVerifyReportReq { report_mac };

        tracing::info!(
            ioctl_name = "VERIFY_REPORT",
            ioctl = format_args!(
                "{:#x}",
                nix::request_code_readwrite!(
                    TDX_CMD_VERIFY_REPORT0_IOC_TYPE,
                    0x1,
                    size_of::<TdxVerifyReportReq>()
                )
            ),
            encoding = "_IOWR('V', 1, TdxVerifyReportReq)",
            request_size = size_of::<TdxVerifyReportReq>(),
            "issuing TDX guest ioctl"
        );

        // SAFETY: The request has the layout required by the ioctl.
        unsafe {
            tdx_verify_report0(self.file.as_raw_fd(), &mut request)
                .map_err(Error::TdxVerifyReportIoctl)?;
        }

        Ok(())
    }

    /// Invoke the `TDX_CMD_GET_KEY0` ioctl via the device.
    ///
    /// The 168-byte request contains the 128-byte key request, 32-byte output
    /// key, and trailing 8-byte error code. A nonzero error code is a failure.
    pub fn get_key(&self, key_request: [u8; TDX_KEY_REQUEST_SIZE]) -> Result<[u8; TDX_KEY_SIZE], Error> {
        let mut tdx_key_request = TdxKeyReq {
            key_request,
            key: [0u8; TDX_KEY_SIZE],
            error_code: 0,
        };

        tracing::info!(
            ioctl_name = "KEY_GET",
            ioctl = format_args!(
                "{:#x}",
                nix::request_code_readwrite!(
                    TDX_CMD_GET_KEY0_IOC_TYPE,
                    0x5,
                    size_of::<TdxKeyReq>()
                )
            ),
            encoding = "_IOWR('T', 5, TdxKeyReq)",
            request_size = size_of::<TdxKeyReq>(),
            "issuing TDX guest ioctl"
        );

        // SAFETY: Make TDX_CMD_GET_KEY0 ioctl call to the device with correct types.
        unsafe {
            tdx_get_key0(self.file.as_raw_fd(), &mut tdx_key_request)
                .map_err(Error::TdxGetKeyIoctl)?;
        }

        if tdx_key_request.error_code != 0 {
            return Err(Error::TdxGetKeyStatus(tdx_key_request.error_code));
        }

        Ok(tdx_key_request.key)
    }
}
