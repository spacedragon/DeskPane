//! Extension point for a future native Intel hardware encoder (oneVPL / QSV).
//!
//! No external SDK, Intel runtime, or FFmpeg dependency is linked here. On Intel
//! graphics adapters (`VendorId == 0x8086`), `Auto` selection probes this stub,
//! records `NotImplemented` cleanly without cooldown, and continues to Windows
//! Media Foundation (`MFT-HW` then `MFT-SW`). Manual selection
//! (`DESKPANE_ENCODER=intel` / `qsv` / `vpl`) reports this state explicitly
//! instead of silently switching backends.

use deskpane_protocol::VideoCodec;

use super::policy::{
    AdapterInfo, BackendCapabilities, EncoderAttemptError, FailureReason, FailureStage,
    FormatRequest, GpuVendor, PixelFormat,
};
use super::{EncodeError, EncoderTier};
#[cfg(windows)]
use super::{EncoderConfig, HardwareVideoEncoder};

/// Contract for vendor-specific native hardware encoder backends.
///
/// A future Intel oneVPL/QSV implementation can implement this trait and wire
/// into `encode/mod.rs` without changing the selection state machine or
/// diagnostic reporting.
pub trait NativeEncoderBackend {
    fn tier(&self) -> EncoderTier;
    fn vendor(&self) -> GpuVendor;
    fn probe(&self, adapter: &AdapterInfo, request: &FormatRequest) -> BackendCapabilities;
    #[cfg(windows)]
    fn open(
        &self,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        config: EncoderConfig,
    ) -> Result<Box<dyn HardwareVideoEncoder>, EncoderAttemptError>;
}

/// Placeholder Intel Quick Sync / oneVPL backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct IntelQsvBackend;

impl IntelQsvBackend {
    pub const fn new() -> Self {
        Self
    }

    pub fn unavailable_error(codec: VideoCodec) -> EncoderAttemptError {
        let msg = format!(
            "Intel QSV native backend is not yet implemented for {}",
            codec.label()
        );
        EncoderAttemptError::new(
            EncodeError::Unavailable(msg.clone()),
            FailureStage::CapabilityProbe,
            FailureReason::NotImplemented,
            None,
            msg,
        )
    }
}

impl NativeEncoderBackend for IntelQsvBackend {
    fn tier(&self) -> EncoderTier {
        EncoderTier::IntelQsv
    }

    fn vendor(&self) -> GpuVendor {
        GpuVendor::Intel
    }

    fn probe(&self, adapter: &AdapterInfo, _request: &FormatRequest) -> BackendCapabilities {
        let (reason, detail) = if adapter.vendor != GpuVendor::Intel {
            (FailureReason::WrongVendor, "adapter is not an Intel GPU")
        } else {
            (
                FailureReason::NotImplemented,
                "native Intel oneVPL/QSV backend is not yet implemented; using MFT fallback in auto mode",
            )
        };
        BackendCapabilities {
            backend: EncoderTier::IntelQsv,
            available: false,
            supported_codecs: vec![],
            supported_formats: vec![PixelFormat::Nv12],
            max_width: None,
            max_height: None,
            max_fps: None,
            reason: Some(reason),
            detail: Some(detail.to_string()),
        }
    }

    #[cfg(windows)]
    fn open(
        &self,
        _device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        config: EncoderConfig,
    ) -> Result<Box<dyn HardwareVideoEncoder>, EncoderAttemptError> {
        Err(Self::unavailable_error(config.codec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::policy::INTEL_VENDOR_ID;

    #[test]
    fn intel_stub_reports_not_implemented_on_intel_and_wrong_vendor_otherwise() {
        let backend = IntelQsvBackend::new();
        let req = FormatRequest::nv12(VideoCodec::Hevc, 1920, 1080, 60, false);

        let intel_adapter = AdapterInfo::from_ids(INTEL_VENDOR_ID, 0x56A0, "Intel Arc A770");
        let caps = backend.probe(&intel_adapter, &req);
        assert!(!caps.available);
        assert_eq!(caps.reason, Some(FailureReason::NotImplemented));
        assert_eq!(caps.supported_formats, vec![PixelFormat::Nv12]);

        let amd_adapter = AdapterInfo::from_ids(0x1002, 0x744C, "AMD Radeon RX 7900 GRE");
        let caps_amd = backend.probe(&amd_adapter, &req);
        assert!(!caps_amd.available);
        assert_eq!(caps_amd.reason, Some(FailureReason::WrongVendor));
    }
}
