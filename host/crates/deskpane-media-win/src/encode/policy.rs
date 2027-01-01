//! Unified Windows encoder selection, capability probing, retry/cooldown policy,
//! sanitization, rate-limited diagnostics logging, and format-capability
//! extension points.
//!
//! This module is intentionally pure Rust (outside small `#[cfg(windows)]`
//! adapter-query helpers) so that vendor routing, capability failures, manual
//! overrides, cooldown backoff, switching recovery, and diagnostic redaction
//! can be unit tested without a GPU, desktop capture, or GUI.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use deskpane_protocol::{VideoCodec, VideoEncoderAttempt, VideoEncoderDiagnostics};

use super::{EncodeError, EncoderTier};

/// Environment variable selecting a preferred or forced encoder backend.
///
/// Supported values (case-insensitive): `auto` (default), `nvenc`, `amf`,
/// `intel` (`qsv`/`vpl`), `mft` (MFT-HW then MFT-SW), `mft-hw`, `mft-sw`.
pub const ENCODER_PREF_ENV: &str = "DESKPANE_ENCODER";

/// Legacy environment variable retained for AMD A/B testing (`1`/`true`/`yes`/`on`).
pub const FORCE_MFT_ENV: &str = "DESKPANE_FORCE_MFT";

pub const NVIDIA_VENDOR_ID: u32 = 0x10DE;
pub const AMD_VENDOR_ID: u32 = 0x1002;
pub const INTEL_VENDOR_ID: u32 = 0x8086;

/// Upper bound on recorded attempts in a single diagnostics snapshot.
pub const MAX_RECORDED_ATTEMPTS: usize = 16;

/// Upper bound on a sanitized local diagnostic detail string.
pub const MAX_DIAGNOSTIC_DETAIL_LEN: usize = 200;

/// Maximum tracked keys inside the log rate-limiter before evicting the oldest entry.
const MAX_LOG_LIMITER_ENTRIES: usize = 64;

/// Default window for suppressing repeated identical failure logs.
pub const LOG_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(30);

/// Initial cooldown after a backend init or runtime failure.
pub const INITIAL_COOLDOWN: Duration = Duration::from_secs(60);

/// Intermediate cooldown on a second consecutive failure.
pub const SECOND_COOLDOWN: Duration = Duration::from_secs(300);

/// Maximum cooldown cap.
pub const MAX_COOLDOWN: Duration = Duration::from_secs(600);

/// Shorter cooldown for session-limit rejections (another app may close).
pub const SESSION_LIMIT_INITIAL_COOLDOWN: Duration = Duration::from_secs(15);
pub const SESSION_LIMIT_MAX_COOLDOWN: Duration = Duration::from_secs(60);

/// PCI vendor classification of the active D3D11 DXGI adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other(u32),
}

impl GpuVendor {
    pub fn from_vendor_id(vendor_id: u32) -> Self {
        match vendor_id {
            NVIDIA_VENDOR_ID => Self::Nvidia,
            AMD_VENDOR_ID => Self::Amd,
            INTEL_VENDOR_ID => Self::Intel,
            other => Self::Other(other),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA",
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Other(_) => "Other",
        }
    }
}

/// Identifying metadata for the D3D11 adapter used by capture and encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    pub vendor: GpuVendor,
    pub vendor_id: u32,
    pub device_id: u32,
    pub description: String,
}

impl AdapterInfo {
    pub fn from_ids(vendor_id: u32, device_id: u32, description: impl Into<String>) -> Self {
        Self {
            vendor: GpuVendor::from_vendor_id(vendor_id),
            vendor_id,
            device_id,
            description: sanitize_diagnostic(&description.into()),
        }
    }

    pub fn unknown() -> Self {
        Self::from_ids(0, 0, "unknown")
    }
}

/// Input surface layout selected together with the GPU converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    #[default]
    Nv12,
    Ayuv,
}

impl PixelFormat {
    pub fn chroma(self) -> deskpane_protocol::VideoChroma {
        match self {
            Self::Nv12 => deskpane_protocol::VideoChroma::Yuv420,
            Self::Ayuv => deskpane_protocol::VideoChroma::Yuv444,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nv12 => "nv12",
            Self::Ayuv => "ayuv",
        }
    }
}

/// Format requirements presented to encoder capability probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatRequest {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pixel_format: PixelFormat,
    pub recovery: bool,
}

impl FormatRequest {
    pub fn nv12(codec: VideoCodec, width: u32, height: u32, fps: u32, recovery: bool) -> Self {
        Self {
            codec,
            width,
            height,
            fps,
            pixel_format: PixelFormat::Nv12,
            recovery,
        }
    }
}

/// Capability report produced by a backend probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub backend: EncoderTier,
    pub available: bool,
    pub supported_codecs: Vec<VideoCodec>,
    /// Supported pixel/chroma formats (extension point for future 4:4:4 / 10-bit work).
    pub supported_formats: Vec<PixelFormat>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_fps: Option<u32>,
    pub reason: Option<FailureReason>,
    pub detail: Option<String>,
}

impl BackendCapabilities {
    pub fn for_encoder(backend: EncoderTier, hevc_ayuv_probed: bool) -> Self {
        let mut supported_formats = vec![PixelFormat::Nv12];
        if backend == EncoderTier::Nvenc && hevc_ayuv_probed {
            supported_formats.push(PixelFormat::Ayuv);
        }
        Self {
            backend,
            available: true,
            supported_formats,
            supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
            max_width: None,
            max_height: None,
            max_fps: None,
            reason: None,
            detail: None,
        }
    }

    /// Checks whether this capability report satisfies `request`.
    pub fn check_request(
        &self,
        request: &FormatRequest,
    ) -> Result<(), (FailureStage, FailureReason)> {
        if !self.available {
            return Err((
                FailureStage::CapabilityProbe,
                self.reason.unwrap_or(FailureReason::RuntimeMissing),
            ));
        }
        if !self.supported_codecs.is_empty() && !self.supported_codecs.contains(&request.codec) {
            return Err((
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedCodec,
            ));
        }
        if !self.supported_formats.contains(&request.pixel_format)
            || (request.pixel_format == PixelFormat::Ayuv && request.codec != VideoCodec::Hevc)
        {
            return Err((
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedFormat,
            ));
        }
        if self.max_width.is_some_and(|w| request.width > w)
            || self.max_height.is_some_and(|h| request.height > h)
        {
            return Err((
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedResolution,
            ));
        }
        if self.max_fps.is_some_and(|fps| request.fps > fps) {
            return Err((
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedFrameRate,
            ));
        }
        Ok(())
    }
}

/// User- or policy-selected encoder preference.
///
/// Explicit backend selections (`Nvenc`, `Amf`, `IntelQsv`, `MftHw`, `MftSw`)
/// are strictly honored: the selector never silently falls back to a different
/// backend behind the user's back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderPreference {
    #[default]
    Auto,
    /// Legacy `DESKPANE_FORCE_MFT=1`: skip native vendor SDKs and use MFT-HW then MFT-SW.
    ForceMft,
    Nvenc,
    Amf,
    IntelQsv,
    /// Any Media Foundation backend (`MFT-HW` then `MFT-SW`).
    MftAny,
    MftHw,
    MftSw,
}

impl EncoderPreference {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ForceMft => "force-mft",
            Self::Nvenc => "nvenc",
            Self::Amf => "amf",
            Self::IntelQsv => "intel",
            Self::MftAny => "mft",
            Self::MftHw => "mft-hw",
            Self::MftSw => "mft-sw",
        }
    }

    pub fn is_manual(self) -> bool {
        !matches!(self, Self::Auto)
    }

    /// Parses `DESKPANE_ENCODER` and legacy `DESKPANE_FORCE_MFT`.
    ///
    /// Returns `Err(sanitized_value)` if `DESKPANE_ENCODER` is set to an
    /// unrecognized non-empty value so typos are surfaced rather than masked.
    pub fn parse(encoder_env: Option<&str>, force_mft_env: Option<&str>) -> Result<Self, String> {
        let enc = encoder_env.unwrap_or_default().trim().to_ascii_lowercase();
        if !enc.is_empty() {
            return match enc.as_str() {
                "auto" => Ok(Self::Auto),
                "nvenc" => Ok(Self::Nvenc),
                "amf" => Ok(Self::Amf),
                "intel" | "qsv" | "vpl" | "intel-qsv" => Ok(Self::IntelQsv),
                "mft" => Ok(Self::MftAny),
                "mft-hw" | "mfthw" => Ok(Self::MftHw),
                "mft-sw" | "mftsw" => Ok(Self::MftSw),
                _ => Err(sanitize_diagnostic(&enc)),
            };
        }
        let force = force_mft_env
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if matches!(force.as_str(), "1" | "true" | "yes" | "on") {
            return Ok(Self::ForceMft);
        }
        Ok(Self::Auto)
    }

    /// Reads preference from the process environment.
    pub fn from_env() -> Result<Self, String> {
        let enc = std::env::var(ENCODER_PREF_ENV).ok();
        let force = std::env::var(FORCE_MFT_ENV).ok();
        Self::parse(enc.as_deref(), force.as_deref())
    }
}

/// Lifecycle stage where an encoder probe, init, or runtime operation failed or was skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureStage {
    VendorFilter,
    ManualOverride,
    Cooldown,
    RuntimeLoad,
    ApiVersion,
    CapabilityProbe,
    SessionOpen,
    Configure,
    Initialize,
    Allocate,
    Encode,
    Reconfigure,
    Restore,
}

impl FailureStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VendorFilter => "vendor_filter",
            Self::ManualOverride => "manual_override",
            Self::Cooldown => "cooldown",
            Self::RuntimeLoad => "runtime_load",
            Self::ApiVersion => "api_version",
            Self::CapabilityProbe => "capability_probe",
            Self::SessionOpen => "session_open",
            Self::Configure => "configure",
            Self::Initialize => "initialize",
            Self::Allocate => "allocate",
            Self::Encode => "encode",
            Self::Reconfigure => "reconfigure",
            Self::Restore => "restore",
        }
    }

    pub fn is_skip(self) -> bool {
        matches!(
            self,
            Self::VendorFilter | Self::ManualOverride | Self::Cooldown
        )
    }
}

/// Stable machine-readable reason for an encoder skip, init failure, or runtime failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureReason {
    WrongVendor,
    DisabledByPreference,
    InCooldown,
    NotImplemented,
    RuntimeMissing,
    ApiVersionUnsupported,
    UnsupportedCodec,
    UnsupportedFormat,
    UnsupportedResolution,
    UnsupportedFrameRate,
    SessionLimitReached,
    InvalidParam,
    UnsupportedParam,
    DeviceLost,
    Timeout,
    OutputMismatch,
    QpRestoreFailed,
    BackendError,
    InvalidConfig,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WrongVendor => "wrong_vendor",
            Self::DisabledByPreference => "disabled_by_preference",
            Self::InCooldown => "in_cooldown",
            Self::NotImplemented => "not_implemented",
            Self::RuntimeMissing => "runtime_missing",
            Self::ApiVersionUnsupported => "api_version_unsupported",
            Self::UnsupportedCodec => "unsupported_codec",
            Self::UnsupportedFormat => "unsupported_format",
            Self::UnsupportedResolution => "unsupported_resolution",
            Self::UnsupportedFrameRate => "unsupported_frame_rate",
            Self::SessionLimitReached => "session_limit_reached",
            Self::InvalidParam => "invalid_param",
            Self::UnsupportedParam => "unsupported_param",
            Self::DeviceLost => "device_lost",
            Self::Timeout => "timeout",
            Self::OutputMismatch => "output_mismatch",
            Self::QpRestoreFailed => "qp_restore_failed",
            Self::BackendError => "backend_error",
            Self::InvalidConfig => "invalid_config",
        }
    }

    /// Stable i18n diagnostic ID resolved by `deskpane-i18n`.
    pub fn diagnostic_id(self) -> &'static str {
        match self {
            Self::WrongVendor => "deskpane:encoder_wrong_vendor",
            Self::DisabledByPreference => "deskpane:encoder_disabled_by_preference",
            Self::InCooldown => "deskpane:encoder_in_cooldown",
            Self::NotImplemented => "deskpane:encoder_not_implemented",
            Self::RuntimeMissing => "deskpane:encoder_runtime_missing",
            Self::ApiVersionUnsupported => "deskpane:encoder_api_unsupported",
            Self::UnsupportedCodec => "deskpane:encoder_codec_unsupported",
            Self::UnsupportedFormat => "deskpane:encoder_format_unsupported",
            Self::UnsupportedResolution => "deskpane:encoder_resolution_unsupported",
            Self::UnsupportedFrameRate => "deskpane:encoder_fps_unsupported",
            Self::SessionLimitReached => "deskpane:encoder_session_limit",
            Self::InvalidParam => "deskpane:encoder_param_invalid",
            Self::UnsupportedParam => "deskpane:encoder_param_unsupported",
            Self::DeviceLost => "deskpane:encoder_device_lost",
            Self::Timeout => "deskpane:encoder_timeout",
            Self::OutputMismatch => "deskpane:encoder_output_mismatch",
            Self::QpRestoreFailed => "deskpane:encoder_qp_restore_failed",
            Self::BackendError => "deskpane:encoder_backend_failed",
            Self::InvalidConfig => "deskpane:encoder_config_invalid",
        }
    }

    /// Whether this failure is deterministic and should not trigger cooldown backoff.
    pub fn is_deterministic_skip(self) -> bool {
        matches!(
            self,
            Self::WrongVendor
                | Self::DisabledByPreference
                | Self::InCooldown
                | Self::NotImplemented
                | Self::UnsupportedCodec
                | Self::UnsupportedFormat
        )
    }
}

/// One recorded encoder probe, skip, init failure, or runtime failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderAttempt {
    pub backend: EncoderTier,
    pub codec: VideoCodec,
    pub stage: FailureStage,
    pub reason: FailureReason,
    /// Optional numeric driver status / HRESULT (safe integer, no raw pointers or strings).
    pub code: Option<i64>,
    /// Sanitized local-only detail string. Never sent over the network protocol.
    pub detail: Option<String>,
}

impl EncoderAttempt {
    pub fn new(
        backend: EncoderTier,
        codec: VideoCodec,
        stage: FailureStage,
        reason: FailureReason,
        code: Option<i64>,
        detail: Option<&str>,
    ) -> Self {
        Self {
            backend,
            codec,
            stage,
            reason,
            code,
            detail: detail.map(sanitize_diagnostic).filter(|s| !s.is_empty()),
        }
    }

    /// Converts to the wire-safe protocol representation, stripping local `detail`.
    pub fn to_wire(&self) -> VideoEncoderAttempt {
        VideoEncoderAttempt {
            backend: self.backend.name().to_string(),
            codec: Some(self.codec),
            stage: self.stage.as_str().to_string(),
            reason: self.reason.as_str().to_string(),
            code: self.code,
            diagnostic_id: self.reason.diagnostic_id().to_string(),
        }
    }
}

/// Structured error returned by backend initialization helpers.
#[derive(Debug)]
pub struct EncoderAttemptError {
    pub error: EncodeError,
    pub stage: FailureStage,
    pub reason: FailureReason,
    pub code: Option<i64>,
    pub detail: Option<String>,
}

impl EncoderAttemptError {
    pub fn new(
        error: EncodeError,
        stage: FailureStage,
        reason: FailureReason,
        code: Option<i64>,
        detail: impl Into<String>,
    ) -> Self {
        let d = sanitize_diagnostic(&detail.into());
        Self {
            error,
            stage,
            reason,
            code,
            detail: (!d.is_empty()).then_some(d),
        }
    }

    pub fn into_attempt(
        self,
        backend: EncoderTier,
        codec: VideoCodec,
    ) -> (EncodeError, EncoderAttempt) {
        let attempt = EncoderAttempt {
            backend,
            codec,
            stage: self.stage,
            reason: self.reason,
            code: self.code,
            detail: self.detail,
        };
        (self.error, attempt)
    }
}

/// Full diagnostics snapshot produced by encoder selection and runtime recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderDiagnostics {
    pub selected_backend: Option<EncoderTier>,
    pub selected_codec: Option<VideoCodec>,
    pub preference: String,
    pub pixel_format: PixelFormat,
    pub fallback_used: bool,
    pub recovery_retry_used: bool,
    pub last_failure: Option<EncoderAttempt>,
    pub attempts: Vec<EncoderAttempt>,
}

impl EncoderDiagnostics {
    pub fn new(preference: impl Into<String>, pixel_format: PixelFormat) -> Self {
        Self {
            selected_backend: None,
            selected_codec: None,
            preference: preference.into(),
            pixel_format,
            fallback_used: false,
            recovery_retry_used: false,
            last_failure: None,
            attempts: Vec::new(),
        }
    }

    pub fn push_attempt(&mut self, attempt: EncoderAttempt) {
        if self.attempts.len() < MAX_RECORDED_ATTEMPTS {
            self.attempts.push(attempt);
        }
    }

    /// Converts to the wire-safe optional protocol payload (no raw driver strings or paths).
    pub fn to_wire(&self) -> VideoEncoderDiagnostics {
        VideoEncoderDiagnostics {
            backend: self.selected_backend.map(|t| t.name().to_string()),
            preference: self.preference.clone(),
            pixel_format: self.pixel_format.as_str().to_string(),
            fallback_used: self.fallback_used,
            recovery_retry_used: self.recovery_retry_used,
            last_failure: self.last_failure.as_ref().map(EncoderAttempt::to_wire),
            attempts: self.attempts.iter().map(EncoderAttempt::to_wire).collect(),
        }
    }
}

/// Strips control characters and ANSI escapes, redacts user home paths and
/// common credential assignments, and truncates safely to `MAX_DIAGNOSTIC_DETAIL_LEN` chars.
pub fn sanitize_diagnostic(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_DIAGNOSTIC_DETAIL_LEN));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        // Strip ANSI CSI escape sequences (ESC [ ... final_byte).
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for esc in chars.by_ref() {
                    if ('@'..='~').contains(&esc) {
                        break;
                    }
                }
            }
            continue;
        }
        if c.is_control() {
            if !cleaned.ends_with(' ') {
                cleaned.push(' ');
            }
        } else {
            cleaned.push(c);
        }
    }
    let redacted = redact_secrets(&redact_user_paths(cleaned.trim()));
    truncate_chars(&redacted, MAX_DIAGNOSTIC_DETAIL_LEN)
}

fn redact_user_paths(input: &str) -> String {
    let mut out = input.to_string();
    for marker in ["\\Users\\", "\\users\\", "/Users/", "/users/", "/home/"] {
        let sep = if marker.contains('\\') { '\\' } else { '/' };
        let mut search_from = 0;
        while let Some(rel) = out[search_from..].find(marker) {
            let start = search_from + rel + marker.len();
            let rest = &out[start..];
            let end_offset = rest
                .find([sep, ' ', '"', '\'', ')', ',', ';'])
                .unwrap_or(rest.len());
            if end_offset > 0 && &rest[..end_offset] != "<redacted>" {
                out.replace_range(start..start + end_offset, "<redacted>");
                search_from = start + "<redacted>".len();
            } else {
                search_from = start + end_offset;
            }
        }
    }
    out
}

fn redact_secrets(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let keys = [
        "token=",
        "auth=",
        "secret=",
        "password=",
        "api_key=",
        "apikey=",
    ];
    while i < input.len() {
        let matched = keys.iter().find(|k| lower[i..].starts_with(*k));
        if let Some(key) = matched {
            out.push_str(&input[i..i + key.len()]);
            i += key.len();
            // Only redact if key is at start or preceded by a delimiter.
            let prev_is_delim = i - key.len() == 0
                || matches!(
                    input.as_bytes()[i - key.len() - 1],
                    b' ' | b'?' | b'&' | b';' | b',' | b'(' | b'[' | b'\'' | b'"'
                );
            if prev_is_delim {
                let rest = &input[i..];
                let end = rest
                    .find([' ', '&', ';', ',', ')', ']', '\'', '"'])
                    .unwrap_or(rest.len());
                out.push_str("<redacted>");
                i += end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut end = 0usize;
    for (idx, (pos, _)) in s.char_indices().enumerate() {
        if idx == max_chars {
            end = pos;
            break;
        }
    }
    let mut truncated = s[..end].to_string();
    truncated.push_str("...");
    truncated
}

#[derive(Debug, Clone)]
struct FailureEntry {
    consecutive_failures: u32,
    cooldown_until: Instant,
    last_failure_at: Instant,
    last_stage: FailureStage,
    last_reason: FailureReason,
}

/// Per-(backend, codec) failure and exponential-backoff cooldown registry.
///
/// Prevents hot restart loops on drivers that fail immediately after opening
/// or during initialization, while allowing automatic recovery probes once
/// cooldown expires.
#[derive(Debug, Default)]
pub struct FailureTracker {
    entries: HashMap<(EncoderTier, VideoCodec), FailureEntry>,
}

impl FailureTracker {
    pub fn remaining_cooldown(
        &self,
        backend: EncoderTier,
        codec: VideoCodec,
        now: Instant,
    ) -> Option<(Duration, FailureStage, FailureReason)> {
        let entry = self.entries.get(&(backend, codec))?;
        let remaining = entry.cooldown_until.checked_duration_since(now)?;
        (!remaining.is_zero()).then_some((remaining, entry.last_stage, entry.last_reason))
    }

    pub fn record_failure(
        &mut self,
        backend: EncoderTier,
        codec: VideoCodec,
        stage: FailureStage,
        reason: FailureReason,
        now: Instant,
    ) -> Duration {
        if reason.is_deterministic_skip() {
            return Duration::ZERO;
        }
        let count = self
            .entries
            .get(&(backend, codec))
            .map_or(1, |e| e.consecutive_failures.saturating_add(1));
        let cooldown = backoff_duration(reason, count);
        self.entries.insert(
            (backend, codec),
            FailureEntry {
                consecutive_failures: count,
                cooldown_until: now + cooldown,
                last_failure_at: now,
                last_stage: stage,
                last_reason: reason,
            },
        );
        cooldown
    }

    pub fn record_success(&mut self, backend: EncoderTier, codec: VideoCodec) {
        self.entries.remove(&(backend, codec));
    }

    pub fn consecutive_failures(&self, backend: EncoderTier, codec: VideoCodec) -> u32 {
        self.entries
            .get(&(backend, codec))
            .map_or(0, |e| e.consecutive_failures)
    }

    pub fn last_failure_at(&self, backend: EncoderTier, codec: VideoCodec) -> Option<Instant> {
        self.entries
            .get(&(backend, codec))
            .map(|e| e.last_failure_at)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

fn backoff_duration(reason: FailureReason, consecutive_failures: u32) -> Duration {
    if reason == FailureReason::SessionLimitReached {
        return match consecutive_failures {
            0 | 1 => SESSION_LIMIT_INITIAL_COOLDOWN,
            2 => Duration::from_secs(30),
            _ => SESSION_LIMIT_MAX_COOLDOWN,
        };
    }
    match consecutive_failures {
        0 | 1 => INITIAL_COOLDOWN,
        2 => SECOND_COOLDOWN,
        _ => MAX_COOLDOWN,
    }
}

/// Bounded, per-key rate limiter for encoder diagnostic logs.
#[derive(Debug)]
pub struct LogLimiter {
    window: Duration,
    entries: HashMap<(EncoderTier, VideoCodec, FailureStage, FailureReason), LogState>,
}

#[derive(Debug, Clone, Copy)]
struct LogState {
    last_emitted: Instant,
    suppressed: u32,
}

impl Default for LogLimiter {
    fn default() -> Self {
        Self::new(LOG_RATE_LIMIT_WINDOW)
    }
}

impl LogLimiter {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            entries: HashMap::new(),
        }
    }

    /// Returns `Some(suppressed_count)` if this event should be logged now, or
    /// `None` if it is suppressed within the active window.
    pub fn allow(
        &mut self,
        backend: EncoderTier,
        codec: VideoCodec,
        stage: FailureStage,
        reason: FailureReason,
        now: Instant,
    ) -> Option<u32> {
        let key = (backend, codec, stage, reason);
        if let Some(state) = self.entries.get_mut(&key) {
            if now.saturating_duration_since(state.last_emitted) < self.window {
                state.suppressed = state.suppressed.saturating_add(1);
                return None;
            }
            let suppressed = state.suppressed;
            state.last_emitted = now;
            state.suppressed = 0;
            return Some(suppressed);
        }
        if self.entries.len() >= MAX_LOG_LIMITER_ENTRIES {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, st)| st.last_emitted)
                .map(|(k, _)| *k)
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.entries.insert(
            key,
            LogState {
                last_emitted: now,
                suppressed: 0,
            },
        );
        Some(0)
    }
}

/// Ordered candidate plan derived from GPU vendor, client codec preference, and manual override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatePlan {
    pub candidates: Vec<(EncoderTier, VideoCodec)>,
    pub skipped: Vec<EncoderAttempt>,
}

/// Computes the ordered list of `(EncoderTier, VideoCodec)` attempts.
///
/// In `Auto` mode, hardware backends are grouped inside the preferred-codec loop
/// so that e.g. HEVC via MFT-HW still beats H.264 via a native vendor backend.
/// Software MFT is always tried last, after all hardware options for all codecs.
pub fn build_candidate_plan(
    vendor: GpuVendor,
    codec_prefs: &[VideoCodec],
    preference: EncoderPreference,
) -> CandidatePlan {
    let prefs: Vec<VideoCodec> = if codec_prefs.is_empty() {
        vec![VideoCodec::Hevc, VideoCodec::H264]
    } else {
        codec_prefs.to_vec()
    };

    let mut candidates = Vec::new();
    let mut skipped = Vec::new();

    let native_for_vendor = match vendor {
        GpuVendor::Nvidia => Some(EncoderTier::Nvenc),
        GpuVendor::Amd => Some(EncoderTier::Amf),
        GpuVendor::Intel => Some(EncoderTier::IntelQsv),
        GpuVendor::Other(_) => None,
    };

    // Record codec skips once.
    let usable_codecs: Vec<VideoCodec> = prefs
        .into_iter()
        .filter(|&codec| {
            if codec == VideoCodec::Av1 {
                let backend = native_for_vendor.unwrap_or(EncoderTier::MediaFoundationHw);
                skipped.push(EncoderAttempt::new(
                    backend,
                    codec,
                    FailureStage::CapabilityProbe,
                    FailureReason::UnsupportedCodec,
                    None,
                    Some("AV1 encoding is not supported by current Windows backends"),
                ));
                false
            } else {
                true
            }
        })
        .collect();

    match preference {
        EncoderPreference::Auto => {
            for &codec in &usable_codecs {
                if let Some(native) = native_for_vendor {
                    candidates.push((native, codec));
                }
                candidates.push((EncoderTier::MediaFoundationHw, codec));
            }
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::MediaFoundationSw, codec));
            }
        }
        EncoderPreference::ForceMft | EncoderPreference::MftAny => {
            if let Some(native) = native_for_vendor {
                if let Some(&first_codec) = usable_codecs.first() {
                    skipped.push(EncoderAttempt::new(
                        native,
                        first_codec,
                        FailureStage::ManualOverride,
                        FailureReason::DisabledByPreference,
                        None,
                        Some(preference.as_str()),
                    ));
                }
            }
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::MediaFoundationHw, codec));
            }
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::MediaFoundationSw, codec));
            }
        }
        EncoderPreference::Nvenc => {
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::Nvenc, codec));
            }
        }
        EncoderPreference::Amf => {
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::Amf, codec));
            }
        }
        EncoderPreference::IntelQsv => {
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::IntelQsv, codec));
            }
        }
        EncoderPreference::MftHw => {
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::MediaFoundationHw, codec));
            }
        }
        EncoderPreference::MftSw => {
            for &codec in &usable_codecs {
                candidates.push((EncoderTier::MediaFoundationSw, codec));
            }
        }
    }

    CandidatePlan {
        candidates,
        skipped,
    }
}

/// Outcome of trying a single `(EncoderTier, VideoCodec)` candidate.
pub struct CandidateOpenSuccess<T> {
    pub encoder: T,
    pub recovery_retry_used: bool,
}

/// Pure, testable selection loop that applies cooldown filtering, invokes
/// `try_open` for each eligible candidate, records failures/retries, prevents
/// retry loops, and produces complete sanitized diagnostics.
#[allow(clippy::too_many_arguments)]
pub fn select_encoder_with<T, F>(
    adapter: &AdapterInfo,
    codec_prefs: &[VideoCodec],
    preference: EncoderPreference,
    pixel_format: PixelFormat,
    last_runtime_failure: Option<EncoderAttempt>,
    tracker: &mut FailureTracker,
    limiter: &mut LogLimiter,
    now: Instant,
    mut try_open: F,
) -> Result<(T, EncoderDiagnostics), (EncodeError, Box<EncoderDiagnostics>)>
where
    F: FnMut(EncoderTier, VideoCodec) -> Result<CandidateOpenSuccess<T>, EncoderAttemptError>,
{
    let mut plan = build_candidate_plan(adapter.vendor, codec_prefs, preference);
    if pixel_format == PixelFormat::Ayuv {
        plan.candidates
            .retain(|&(tier, codec)| tier == EncoderTier::Nvenc && codec == VideoCodec::Hevc);
    }
    let mut diag = EncoderDiagnostics::new(preference.as_str(), pixel_format);
    diag.last_failure = last_runtime_failure;
    for skip in plan.skipped {
        diag.push_attempt(skip);
    }

    let primary = plan.candidates.first().copied();
    let mut last_err: Option<EncodeError> = None;
    let mut last_attempt: Option<EncoderAttempt> = None;
    let mut only_cooldown_remaining = false;
    let mut saw_attempt = false;

    for &(backend, codec) in &plan.candidates {
        // Explicit wrong-vendor check when a user manually forces a vendor backend.
        let required_vendor = match backend {
            EncoderTier::Nvenc => Some(GpuVendor::Nvidia),
            EncoderTier::Amf => Some(GpuVendor::Amd),
            EncoderTier::IntelQsv => Some(GpuVendor::Intel),
            EncoderTier::MediaFoundationHw | EncoderTier::MediaFoundationSw => None,
            #[cfg(target_os = "linux")]
            EncoderTier::X264 | EncoderTier::Vaapi | EncoderTier::OpenH264 => None,
            #[cfg(target_os = "macos")]
            EncoderTier::VideoToolbox => None,
        };
        if let Some(req) = required_vendor {
            if adapter.vendor != req {
                let attempt = EncoderAttempt::new(
                    backend,
                    codec,
                    FailureStage::VendorFilter,
                    FailureReason::WrongVendor,
                    None,
                    Some(&format!(
                        "adapter vendor {} (0x{:04x}) != {} ",
                        adapter.vendor.name(),
                        adapter.vendor_id,
                        req.name()
                    )),
                );
                log_attempt_limited(limiter, &attempt, now);
                last_attempt = Some(attempt.clone());
                last_err = Some(EncodeError::Unavailable(format!(
                    "{} requires {} adapter (found {})",
                    backend.name(),
                    req.name(),
                    adapter.vendor.name()
                )));
                diag.push_attempt(attempt);
                saw_attempt = true;
                continue;
            }
        }

        // Skip backends currently in exponential-backoff cooldown.
        if let Some((remaining, prev_stage, prev_reason)) =
            tracker.remaining_cooldown(backend, codec, now)
        {
            let secs = remaining.as_secs().max(1);
            let attempt = EncoderAttempt::new(
                backend,
                codec,
                FailureStage::Cooldown,
                FailureReason::InCooldown,
                Some(secs as i64),
                Some(&format!(
                    "cooling down for {secs}s after {}/{}",
                    prev_stage.as_str(),
                    prev_reason.as_str()
                )),
            );
            log_attempt_limited(limiter, &attempt, now);
            only_cooldown_remaining |= !saw_attempt;
            last_attempt = Some(attempt.clone());
            last_err = Some(EncodeError::Unavailable(format!(
                "{} {:?} in cooldown ({secs}s remaining)",
                backend.name(),
                codec
            )));
            diag.push_attempt(attempt);
            continue;
        }

        saw_attempt = true;
        only_cooldown_remaining = false;
        match try_open(backend, codec) {
            Ok(opened) => {
                diag.selected_backend = Some(backend);
                diag.selected_codec = Some(codec);
                diag.fallback_used = primary.is_some_and(|p| p != (backend, codec));
                diag.recovery_retry_used = opened.recovery_retry_used;
                if diag.last_failure.is_none() {
                    diag.last_failure = last_attempt;
                }
                return Ok((opened.encoder, diag));
            }
            Err(err) => {
                let (encode_err, attempt) = err.into_attempt(backend, codec);
                let cooldown =
                    tracker.record_failure(backend, codec, attempt.stage, attempt.reason, now);
                log_failure_limited(limiter, &attempt, cooldown, now);
                last_attempt = Some(attempt.clone());
                last_err = Some(encode_err);
                diag.push_attempt(attempt);
            }
        }
    }

    if diag.last_failure.is_none() {
        diag.last_failure = last_attempt;
    }
    let final_err = last_err.unwrap_or_else(|| {
        if only_cooldown_remaining {
            EncodeError::Unavailable("all matching encoders are in cooldown".into())
        } else {
            EncodeError::Unavailable("no supported video encoder found".into())
        }
    });
    Err((final_err, Box::new(diag)))
}

fn log_attempt_limited(limiter: &mut LogLimiter, attempt: &EncoderAttempt, now: Instant) {
    let Some(suppressed) = limiter.allow(
        attempt.backend,
        attempt.codec,
        attempt.stage,
        attempt.reason,
        now,
    ) else {
        return;
    };
    tracing::debug!(
        backend = attempt.backend.name(),
        codec = attempt.codec.label(),
        stage = attempt.stage.as_str(),
        reason = attempt.reason.as_str(),
        code = attempt.code,
        detail = attempt.detail.as_deref().unwrap_or(""),
        suppressed,
        "encoder candidate skipped"
    );
}

fn log_failure_limited(
    limiter: &mut LogLimiter,
    attempt: &EncoderAttempt,
    cooldown: Duration,
    now: Instant,
) {
    let Some(suppressed) = limiter.allow(
        attempt.backend,
        attempt.codec,
        attempt.stage,
        attempt.reason,
        now,
    ) else {
        return;
    };
    if attempt.reason.is_deterministic_skip() {
        tracing::info!(
            backend = attempt.backend.name(),
            codec = attempt.codec.label(),
            stage = attempt.stage.as_str(),
            reason = attempt.reason.as_str(),
            code = attempt.code,
            detail = attempt.detail.as_deref().unwrap_or(""),
            suppressed,
            "encoder candidate unavailable"
        );
    } else {
        tracing::warn!(
            backend = attempt.backend.name(),
            codec = attempt.codec.label(),
            stage = attempt.stage.as_str(),
            reason = attempt.reason.as_str(),
            code = attempt.code,
            cooldown_secs = cooldown.as_secs(),
            detail = attempt.detail.as_deref().unwrap_or(""),
            suppressed,
            "encoder failed, trying fallback if permitted"
        );
    }
}

/// Classifies a runtime `EncodeError` from a running encoder session.
pub fn classify_runtime_error(
    backend: EncoderTier,
    codec: VideoCodec,
    error: &EncodeError,
) -> EncoderAttempt {
    let raw = error.to_string();
    let lower = raw.to_ascii_lowercase();
    let (stage, reason) =
        if lower.contains("qp restore") || lower.contains("instead of") && lower.contains("qp") {
            (FailureStage::Restore, FailureReason::QpRestoreFailed)
        } else if lower.contains("stalled")
            || lower.contains("timeout")
            || lower.contains("no encoded output")
        {
            (FailureStage::Encode, FailureReason::Timeout)
        } else if lower.contains("returned picture") {
            (FailureStage::Encode, FailureReason::OutputMismatch)
        } else if lower.contains("device_removed")
            || lower.contains("device_reset")
            || lower.contains("device lost")
            || lower.contains("0x887a0005")
            || lower.contains("0x887a0007")
        {
            (FailureStage::Encode, FailureReason::DeviceLost)
        } else if lower.contains("out_of_memory")
            || lower.contains("session limit")
            || matches!(error, EncodeError::SessionLimit(_))
        {
            (FailureStage::Encode, FailureReason::SessionLimitReached)
        } else if matches!(error, EncodeError::UnsupportedCodec(_)) {
            (
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedCodec,
            )
        } else if matches!(error, EncodeError::InvalidConfig(_)) {
            (FailureStage::Configure, FailureReason::InvalidConfig)
        } else {
            (FailureStage::Encode, FailureReason::BackendError)
        };
    // AMF can discover a rejected rate change just before the next frame.
    let stage = if matches!(error, EncodeError::SessionLost(_)) {
        FailureStage::Reconfigure
    } else {
        stage
    };
    let code = extract_numeric_status(&lower);
    EncoderAttempt::new(backend, codec, stage, reason, code, Some(&raw))
}

/// Classifies an initialization `EncodeError` when a backend does not provide a more specific stage.
pub fn classify_init_error(
    _backend: EncoderTier,
    _codec: VideoCodec,
    error: EncodeError,
) -> EncoderAttemptError {
    let raw = error.to_string();
    let lower = raw.to_ascii_lowercase();
    let (stage, reason) = match &error {
        EncodeError::UnsupportedCodec(_) => (
            FailureStage::CapabilityProbe,
            FailureReason::UnsupportedCodec,
        ),
        EncodeError::SessionLimit(_) => (
            FailureStage::SessionOpen,
            FailureReason::SessionLimitReached,
        ),
        EncodeError::InvalidConfig(_) => (FailureStage::Configure, FailureReason::InvalidConfig),
        EncodeError::Unavailable(_)
            if lower.contains("not yet implemented") || lower.contains("not implemented") =>
        {
            (FailureStage::CapabilityProbe, FailureReason::NotImplemented)
        }
        EncodeError::Unavailable(_) if lower.contains("api ") && lower.contains("required") => (
            FailureStage::ApiVersion,
            FailureReason::ApiVersionUnsupported,
        ),
        EncodeError::Unavailable(_)
            if lower.contains("not found")
                || lower.contains("missing")
                || lower.contains("mfstartup")
                || lower.contains("loadlibrary") =>
        {
            (FailureStage::RuntimeLoad, FailureReason::RuntimeMissing)
        }
        EncodeError::Unavailable(_) => (FailureStage::CapabilityProbe, FailureReason::BackendError),
        EncodeError::Backend(_) if lower.contains("invalid_param") => {
            (FailureStage::Initialize, FailureReason::InvalidParam)
        }
        EncodeError::Backend(_) if lower.contains("unsupported_param") => {
            (FailureStage::Configure, FailureReason::UnsupportedParam)
        }
        EncodeError::Backend(_)
            if lower.contains("setoutputtype") || lower.contains("setinputtype") =>
        {
            (FailureStage::Configure, FailureReason::UnsupportedParam)
        }
        EncodeError::Backend(_) if lower.contains("createbitstreambuffer") => {
            (FailureStage::Allocate, FailureReason::BackendError)
        }
        EncodeError::SessionLost(_) => (FailureStage::SessionOpen, FailureReason::BackendError),
        EncodeError::Backend(_) => (FailureStage::Initialize, FailureReason::BackendError),
    };
    let code = extract_numeric_status(&lower);
    EncoderAttemptError::new(error, stage, reason, code, raw)
}

fn extract_numeric_status(lower: &str) -> Option<i64> {
    if let Some(pos) = lower.find("status ") {
        let rest = &lower[pos + "status ".len()..];
        let digits: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if let Ok(v) = digits.parse::<i64>() {
            return Some(v);
        }
    }
    if let Some(pos) = lower.find("0x") {
        let rest = &lower[pos + 2..];
        let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if !hex.is_empty() && hex.len() <= 8 {
            if let Ok(v) = u32::from_str_radix(&hex, 16) {
                return Some(i64::from(v as i32));
            }
        }
    }
    None
}

/// Computes bounded retry sleep for persistent pipeline startup/encoder failures.
///
/// Transient capture errors start at 180 ms; repeated persistent encoder errors
/// back off up to 10 s so the host never busy-loops.
pub fn pipeline_retry_delay(consecutive_encoder_failures: u32) -> Duration {
    match consecutive_encoder_failures {
        0 => Duration::from_millis(180),
        1 => Duration::from_secs(1),
        2 => Duration::from_secs(3),
        3 => Duration::from_secs(5),
        _ => Duration::from_secs(10),
    }
}

struct GlobalState {
    tracker: FailureTracker,
    limiter: LogLimiter,
}

static GLOBAL_STATE: Mutex<Option<GlobalState>> = Mutex::new(None);

static AYUV_STATE: Mutex<Option<GlobalState>> = Mutex::new(None);

pub(crate) fn with_global_state<R>(
    format: PixelFormat,
    f: impl FnOnce(&mut FailureTracker, &mut LogLimiter) -> R,
) -> R {
    let state = match format {
        PixelFormat::Nv12 => &GLOBAL_STATE,
        PixelFormat::Ayuv => &AYUV_STATE,
    };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(|| GlobalState {
        tracker: FailureTracker::default(),
        limiter: LogLimiter::default(),
    });
    f(&mut state.tracker, &mut state.limiter)
}

/// Records a runtime encoder failure in the global cooldown tracker and logs it
/// sanitized and rate-limited.
pub fn record_runtime_failure(format: PixelFormat, attempt: &EncoderAttempt) -> Duration {
    let now = Instant::now();
    with_global_state(format, |tracker, limiter| {
        let cooldown = tracker.record_failure(
            attempt.backend,
            attempt.codec,
            attempt.stage,
            attempt.reason,
            now,
        );
        log_failure_limited(limiter, attempt, cooldown, now);
        cooldown
    })
}

/// Clears cooldown/backoff after a backend has been streaming healthily.
pub fn record_backend_healthy(format: PixelFormat, backend: EncoderTier, codec: VideoCodec) {
    with_global_state(format, |tracker, _| tracker.record_success(backend, codec));
}

/// Checks whether a backend/codec is currently in global cooldown.
pub fn is_in_cooldown(format: PixelFormat, backend: EncoderTier, codec: VideoCodec) -> bool {
    let now = Instant::now();
    with_global_state(format, |tracker, _| {
        tracker.remaining_cooldown(backend, codec, now).is_some()
    })
}

/// Queries DXGI adapter metadata from a D3D11 device.
#[cfg(windows)]
pub fn adapter_info_for(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
) -> AdapterInfo {
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;

    let Ok(dxgi) = device.cast::<IDXGIDevice>() else {
        return AdapterInfo::unknown();
    };
    let Ok(desc) = (unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }) else {
        return AdapterInfo::unknown();
    };
    let end = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    let name = String::from_utf16_lossy(&desc.Description[..end]);
    AdapterInfo::from_ids(desc.VendorId, desc.DeviceId, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn amd() -> AdapterInfo {
        AdapterInfo::from_ids(AMD_VENDOR_ID, 0x744C, "AMD Radeon RX 7900 GRE")
    }

    fn nvidia() -> AdapterInfo {
        AdapterInfo::from_ids(NVIDIA_VENDOR_ID, 0x2684, "NVIDIA GeForce RTX 4090")
    }

    fn intel() -> AdapterInfo {
        AdapterInfo::from_ids(INTEL_VENDOR_ID, 0x56A0, "Intel Arc A770")
    }

    fn other() -> AdapterInfo {
        AdapterInfo::from_ids(0x1414, 0x008C, "Microsoft Basic Render Driver")
    }

    #[test]
    fn vendor_routing_prefers_native_then_mft_hw_per_codec_then_mft_sw() {
        let prefs = [VideoCodec::Hevc, VideoCodec::H264];

        let amd_plan = build_candidate_plan(amd().vendor, &prefs, EncoderPreference::Auto);
        assert_eq!(
            amd_plan.candidates,
            vec![
                (EncoderTier::Amf, VideoCodec::Hevc),
                (EncoderTier::MediaFoundationHw, VideoCodec::Hevc),
                (EncoderTier::Amf, VideoCodec::H264),
                (EncoderTier::MediaFoundationHw, VideoCodec::H264),
                (EncoderTier::MediaFoundationSw, VideoCodec::Hevc),
                (EncoderTier::MediaFoundationSw, VideoCodec::H264),
            ]
        );

        let nv_plan = build_candidate_plan(nvidia().vendor, &prefs, EncoderPreference::Auto);
        assert_eq!(
            nv_plan.candidates[0],
            (EncoderTier::Nvenc, VideoCodec::Hevc)
        );
        assert_eq!(
            nv_plan.candidates[1],
            (EncoderTier::MediaFoundationHw, VideoCodec::Hevc)
        );
        assert_eq!(
            nv_plan.candidates[2],
            (EncoderTier::Nvenc, VideoCodec::H264)
        );

        let intel_plan = build_candidate_plan(intel().vendor, &prefs, EncoderPreference::Auto);
        assert_eq!(
            intel_plan.candidates[0],
            (EncoderTier::IntelQsv, VideoCodec::Hevc)
        );
        assert_eq!(
            intel_plan.candidates[1],
            (EncoderTier::MediaFoundationHw, VideoCodec::Hevc)
        );

        let other_plan = build_candidate_plan(other().vendor, &prefs, EncoderPreference::Auto);
        assert_eq!(
            other_plan.candidates,
            vec![
                (EncoderTier::MediaFoundationHw, VideoCodec::Hevc),
                (EncoderTier::MediaFoundationHw, VideoCodec::H264),
                (EncoderTier::MediaFoundationSw, VideoCodec::Hevc),
                (EncoderTier::MediaFoundationSw, VideoCodec::H264),
            ]
        );
    }

    #[test]
    fn av1_is_skipped_and_recorded_in_diagnostics() {
        let plan = build_candidate_plan(
            nvidia().vendor,
            &[VideoCodec::Av1, VideoCodec::Hevc],
            EncoderPreference::Auto,
        );
        assert!(plan.candidates.iter().all(|(_, c)| *c != VideoCodec::Av1));
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!(plan.skipped[0].codec, VideoCodec::Av1);
        assert_eq!(plan.skipped[0].reason, FailureReason::UnsupportedCodec);
    }

    #[test]
    fn manual_preferences_and_legacy_force_mft_are_parsed_and_respected() {
        assert_eq!(
            EncoderPreference::parse(None, None).unwrap(),
            EncoderPreference::Auto
        );
        assert_eq!(
            EncoderPreference::parse(Some(" "), Some("1")).unwrap(),
            EncoderPreference::ForceMft
        );
        assert_eq!(
            EncoderPreference::parse(Some("nvenc"), Some("1")).unwrap(),
            EncoderPreference::Nvenc
        );
        assert_eq!(
            EncoderPreference::parse(Some("qsv"), None).unwrap(),
            EncoderPreference::IntelQsv
        );
        assert_eq!(
            EncoderPreference::parse(Some("mft-hw"), None).unwrap(),
            EncoderPreference::MftHw
        );
        assert_eq!(
            EncoderPreference::parse(Some("mft-sw"), None).unwrap(),
            EncoderPreference::MftSw
        );
        assert!(EncoderPreference::parse(Some("bogus"), None).is_err());

        let preference = EncoderPreference::parse(Some("amf"), Some("1")).unwrap();
        assert_eq!(preference, EncoderPreference::Amf);
        assert_eq!(
            build_candidate_plan(amd().vendor, &[VideoCodec::Hevc], preference).candidates,
            [(EncoderTier::Amf, VideoCodec::Hevc)]
        );

        // Forcing NVENC on an AMD card MUST fail with WrongVendor instead of falling back.
        let mut tracker = FailureTracker::default();
        let mut limiter = LogLimiter::default();
        let err = select_encoder_with::<(), _>(
            &amd(),
            &[VideoCodec::Hevc, VideoCodec::H264],
            EncoderPreference::Nvenc,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            Instant::now(),
            |_, _| panic!("must not open NVENC on AMD"),
        )
        .unwrap_err();
        let (_, diag) = err;
        assert!(diag.selected_backend.is_none());
        assert_eq!(diag.attempts[0].stage, FailureStage::VendorFilter);
        assert_eq!(diag.attempts[0].reason, FailureReason::WrongVendor);
        assert!(!diag.fallback_used);
    }

    #[test]
    fn ayuv_requires_probed_nvenc_hevc_and_cannot_select_an_nv12_fallback() {
        let request = FormatRequest {
            pixel_format: PixelFormat::Ayuv,
            ..FormatRequest::nv12(VideoCodec::Hevc, 1920, 1080, 60, false)
        };
        let caps = BackendCapabilities::for_encoder(EncoderTier::Nvenc, true);
        assert_eq!(
            caps.supported_formats,
            [PixelFormat::Nv12, PixelFormat::Ayuv]
        );
        assert!(caps.check_request(&request).is_ok());
        assert!(caps
            .check_request(&FormatRequest {
                codec: VideoCodec::H264,
                ..request
            })
            .is_err());
        assert!(BackendCapabilities::for_encoder(EncoderTier::Amf, true)
            .check_request(&request)
            .is_err());
        assert!(BackendCapabilities::for_encoder(EncoderTier::Nvenc, false)
            .check_request(&request)
            .is_err());
        assert!(
            BackendCapabilities::for_encoder(EncoderTier::MediaFoundationHw, true)
                .check_request(&request)
                .is_err()
        );
        for pref in [EncoderPreference::Auto, EncoderPreference::ForceMft] {
            let opened = select_encoder_with(
                &nvidia(),
                &[VideoCodec::H264, VideoCodec::Hevc],
                pref,
                PixelFormat::Ayuv,
                None,
                &mut FailureTracker::default(),
                &mut LogLimiter::default(),
                Instant::now(),
                |backend, codec| {
                    assert_eq!((backend, codec), (EncoderTier::Nvenc, VideoCodec::Hevc));
                    Ok(CandidateOpenSuccess {
                        encoder: (),
                        recovery_retry_used: false,
                    })
                },
            );
            if pref == EncoderPreference::ForceMft {
                assert!(opened.is_err());
            } else {
                let wire = opened.unwrap().1.to_wire();
                assert_eq!(wire.pixel_format, "ayuv");
                assert_eq!(wire.backend.as_deref(), Some("NVENC"));
            }
        }
    }

    #[test]
    fn capability_check_rejects_unsupported_codec_format_size_and_fps() {
        let caps = BackendCapabilities {
            backend: EncoderTier::Nvenc,
            available: true,
            supported_codecs: vec![VideoCodec::H264],
            supported_formats: vec![PixelFormat::Nv12],
            max_width: Some(3840),
            max_height: Some(2160),
            max_fps: Some(60),
            reason: None,
            detail: None,
        };
        assert!(caps
            .check_request(&FormatRequest::nv12(
                VideoCodec::H264,
                3840,
                2160,
                60,
                false
            ))
            .is_ok());
        assert_eq!(
            caps.check_request(&FormatRequest::nv12(
                VideoCodec::Hevc,
                1920,
                1080,
                60,
                false
            )),
            Err((
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedCodec
            ))
        );
        assert_eq!(
            caps.check_request(&FormatRequest::nv12(
                VideoCodec::H264,
                7680,
                4320,
                60,
                false
            )),
            Err((
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedResolution
            ))
        );
        assert_eq!(
            caps.check_request(&FormatRequest::nv12(
                VideoCodec::H264,
                1920,
                1080,
                120,
                false
            )),
            Err((
                FailureStage::CapabilityProbe,
                FailureReason::UnsupportedFrameRate
            ))
        );
    }

    #[test]
    fn forced_amf_can_change_codec_but_never_backend_or_surface() {
        let now = Instant::now();
        let mut tracker = FailureTracker::default();
        let mut limiter = LogLimiter::default();
        let preference = EncoderPreference::parse(Some("amf"), Some("1")).unwrap();
        let caps = BackendCapabilities::for_encoder(EncoderTier::Amf, true);
        assert_eq!(caps.supported_formats, [PixelFormat::Nv12]);
        let codecs = [VideoCodec::Hevc, VideoCodec::H264];
        let rejected = select_encoder_with::<(), _>(
            &amd(),
            &codecs,
            preference,
            PixelFormat::Ayuv,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |_, _| panic!("AMF cannot accept AYUV"),
        )
        .unwrap_err();
        assert!(rejected.1.selected_backend.is_none());
        let (codec, diag) = select_encoder_with(
            &amd(),
            &codecs,
            preference,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |backend, codec| {
                assert_eq!(backend, EncoderTier::Amf);
                if codec == VideoCodec::Hevc {
                    return Err(classify_init_error(
                        backend,
                        codec,
                        EncodeError::Unavailable("rejected".into()),
                    ));
                }
                Ok(CandidateOpenSuccess {
                    encoder: codec,
                    recovery_retry_used: true,
                })
            },
        )
        .unwrap();
        assert_eq!(codec, VideoCodec::H264);
        assert!(diag.fallback_used && diag.recovery_retry_used);
        assert_eq!(diag.to_wire().backend.as_deref(), Some("AMF"));
        assert_eq!(
            diag.pixel_format.chroma(),
            deskpane_protocol::VideoChroma::Yuv420
        );
        let (_, blocked) = select_encoder_with::<(), _>(
            &amd(),
            &[VideoCodec::Hevc],
            preference,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |_, _| panic!("forced AMF must respect cooldown"),
        )
        .unwrap_err();
        assert_eq!(
            blocked.last_failure.unwrap().reason,
            FailureReason::InCooldown
        );
        let (_, wrong_vendor) = select_encoder_with::<(), _>(
            &nvidia(),
            &[VideoCodec::Hevc],
            preference,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |_, _| panic!("wrong vendor"),
        )
        .unwrap_err();
        assert_eq!(
            wrong_vendor.last_failure.unwrap().reason,
            FailureReason::WrongVendor
        );
    }

    #[test]
    fn missing_amf_runtime_only_allows_mft_in_auto_mode() {
        for preference in [EncoderPreference::Amf, EncoderPreference::Auto] {
            let result = select_encoder_with(
                &amd(),
                &[VideoCodec::Hevc],
                preference,
                PixelFormat::Nv12,
                None,
                &mut FailureTracker::default(),
                &mut LogLimiter::default(),
                Instant::now(),
                |backend, _| match backend {
                    EncoderTier::Amf => Err(EncoderAttemptError::new(
                        EncodeError::Unavailable("amfrt64.dll missing".into()),
                        FailureStage::RuntimeLoad,
                        FailureReason::RuntimeMissing,
                        None,
                        "missing runtime",
                    )),
                    EncoderTier::MediaFoundationHw => Ok(CandidateOpenSuccess {
                        encoder: backend,
                        recovery_retry_used: false,
                    }),
                    other => panic!("unexpected backend {other:?}"),
                },
            );
            let diag = if preference == EncoderPreference::Amf {
                let (_, diag) = result.unwrap_err();
                assert!(diag.selected_backend.is_none());
                assert!(!diag.fallback_used);
                *diag
            } else {
                let (backend, diag) = result.unwrap();
                assert_eq!(backend, EncoderTier::MediaFoundationHw);
                assert!(diag.fallback_used);
                diag
            };
            assert_eq!(diag.attempts.len(), 1);
            assert_eq!(diag.attempts[0].backend, EncoderTier::Amf);
            assert_eq!(
                diag.last_failure.unwrap().reason,
                FailureReason::RuntimeMissing
            );
        }
    }

    #[test]
    fn lost_amf_rate_session_falls_back_to_same_codec_mft_in_auto() {
        let now = Instant::now();
        let mut tracker = FailureTracker::default();
        let mut limiter = LogLimiter::default();
        let failure = classify_runtime_error(
            EncoderTier::Amf,
            VideoCodec::Hevc,
            &EncodeError::SessionLost("rollback failed".into()),
        );
        assert_eq!(failure.stage, FailureStage::Reconfigure);
        let delay = tracker.record_failure(
            failure.backend,
            failure.codec,
            failure.stage,
            failure.reason,
            now,
        );
        let (selected, diag) = select_encoder_with(
            &amd(),
            &[VideoCodec::Hevc, VideoCodec::H264],
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            Some(failure),
            &mut tracker,
            &mut limiter,
            now,
            |backend, codec| {
                Ok(CandidateOpenSuccess {
                    encoder: (backend, codec),
                    recovery_retry_used: false,
                })
            },
        )
        .unwrap();
        assert_eq!(selected, (EncoderTier::MediaFoundationHw, VideoCodec::Hevc));
        assert!(diag.fallback_used);
        assert_eq!(diag.attempts[0].reason, FailureReason::InCooldown);
        assert_eq!(diag.last_failure.unwrap().stage, FailureStage::Reconfigure);
        // AMF has a longer session guard. Its skip must not restart generic backoff.
        let (_, diag) = select_encoder_with(
            &amd(),
            &[VideoCodec::Hevc],
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now + delay,
            |backend, _| {
                if backend == EncoderTier::Amf {
                    return Err(super::super::amf::cooldown_error());
                }
                Ok(CandidateOpenSuccess {
                    encoder: (),
                    recovery_retry_used: false,
                })
            },
        )
        .unwrap();
        assert_eq!(diag.selected_backend, Some(EncoderTier::MediaFoundationHw));
        assert_eq!(diag.attempts[0].stage, FailureStage::Cooldown);
        assert_eq!(
            tracker.consecutive_failures(EncoderTier::Amf, VideoCodec::Hevc),
            1
        );
        let (_, diag) = select_encoder_with(
            &amd(),
            &[VideoCodec::Hevc],
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now + MAX_COOLDOWN,
            |_, _| {
                Ok(CandidateOpenSuccess {
                    encoder: (),
                    recovery_retry_used: false,
                })
            },
        )
        .unwrap();
        assert_eq!(diag.selected_backend, Some(EncoderTier::Amf));
        assert!(!diag.fallback_used);
    }

    #[test]
    fn init_failure_falls_back_to_same_codec_mft_hw_then_sw_and_records_diagnostics() {
        let now = Instant::now();
        let mut tracker = FailureTracker::default();
        let mut limiter = LogLimiter::default();
        let (chosen, diag) = select_encoder_with(
            &nvidia(),
            &[VideoCodec::Hevc, VideoCodec::H264],
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |backend, codec| match (backend, codec) {
                (EncoderTier::Nvenc, VideoCodec::Hevc) => Err(EncoderAttemptError::new(
                    EncodeError::Unavailable("nvEncodeAPI64.dll not found".into()),
                    FailureStage::RuntimeLoad,
                    FailureReason::RuntimeMissing,
                    None,
                    "C:\\Users\\Alice\\nvEncodeAPI64.dll token=secret123",
                )),
                (EncoderTier::MediaFoundationHw, VideoCodec::Hevc) => Ok(CandidateOpenSuccess {
                    encoder: (backend, codec),
                    recovery_retry_used: true,
                }),
                other => panic!("unexpected attempt: {other:?}"),
            },
        )
        .unwrap();

        assert_eq!(chosen, (EncoderTier::MediaFoundationHw, VideoCodec::Hevc));
        assert!(diag.fallback_used);
        assert!(diag.recovery_retry_used);
        assert_eq!(
            diag.last_failure.as_ref().unwrap().backend,
            EncoderTier::Nvenc
        );
        assert_eq!(diag.selected_backend, Some(EncoderTier::MediaFoundationHw));
        assert_eq!(diag.attempts.len(), 1);
        assert_eq!(diag.attempts[0].stage, FailureStage::RuntimeLoad);
        assert_eq!(diag.attempts[0].reason, FailureReason::RuntimeMissing);
        let detail = diag.attempts[0].detail.as_deref().unwrap();
        assert!(!detail.contains("Alice"));
        assert!(!detail.contains("secret123"));
        // Wire diagnostics must never carry local detail strings.
        let wire = diag.to_wire();
        assert_eq!(wire.backend.as_deref(), Some("MFT-HW"));
        assert_eq!(
            wire.attempts[0].diagnostic_id,
            "deskpane:encoder_runtime_missing"
        );
    }

    #[test]
    fn runtime_failure_cools_down_primary_prevents_loop_and_recovers_after_expiry() {
        let start = Instant::now();
        let mut tracker = FailureTracker::default();
        let mut limiter = LogLimiter::default();
        let prefs = [VideoCodec::Hevc, VideoCodec::H264];

        // Simulate runtime failure on NVENC HEVC.
        let rt_fail = classify_runtime_error(
            EncoderTier::Nvenc,
            VideoCodec::Hevc,
            &EncodeError::Backend("NVENC output stalled".into()),
        );
        assert_eq!(rt_fail.stage, FailureStage::Encode);
        assert_eq!(rt_fail.reason, FailureReason::Timeout);
        let cd1 = tracker.record_failure(
            rt_fail.backend,
            rt_fail.codec,
            rt_fail.stage,
            rt_fail.reason,
            start,
        );
        assert_eq!(cd1, INITIAL_COOLDOWN);

        // Immediately after failure, NVENC HEVC is skipped without calling try_open!
        let mut tried = Vec::new();
        let (chosen, diag) = select_encoder_with(
            &nvidia(),
            &prefs,
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            Some(rt_fail.clone()),
            &mut tracker,
            &mut limiter,
            start + Duration::from_secs(10),
            |backend, codec| {
                tried.push((backend, codec));
                Ok(CandidateOpenSuccess {
                    encoder: (backend, codec),
                    recovery_retry_used: false,
                })
            },
        )
        .unwrap();
        assert_eq!(chosen, (EncoderTier::MediaFoundationHw, VideoCodec::Hevc));
        assert_eq!(
            tried,
            vec![(EncoderTier::MediaFoundationHw, VideoCodec::Hevc)]
        );
        assert!(diag.fallback_used);
        assert_eq!(diag.attempts[0].reason, FailureReason::InCooldown);
        assert_eq!(
            diag.last_failure.as_ref().unwrap().reason,
            FailureReason::Timeout
        );

        // After cooldown expires, NVENC HEVC is retried and recovers!
        let (recovered, diag2) = select_encoder_with(
            &nvidia(),
            &prefs,
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            start + INITIAL_COOLDOWN,
            |backend, codec| {
                Ok(CandidateOpenSuccess {
                    encoder: (backend, codec),
                    recovery_retry_used: false,
                })
            },
        )
        .unwrap();
        assert_eq!(recovered, (EncoderTier::Nvenc, VideoCodec::Hevc));
        assert!(!diag2.fallback_used);
        tracker.record_success(EncoderTier::Nvenc, VideoCodec::Hevc);
        assert_eq!(
            tracker.consecutive_failures(EncoderTier::Nvenc, VideoCodec::Hevc),
            0
        );

        // Exponential backoff increases on repeated failures and caps at MAX_COOLDOWN.
        assert_eq!(
            tracker.record_failure(
                EncoderTier::Nvenc,
                VideoCodec::Hevc,
                FailureStage::Initialize,
                FailureReason::InvalidParam,
                start,
            ),
            INITIAL_COOLDOWN
        );
        assert_eq!(
            tracker.record_failure(
                EncoderTier::Nvenc,
                VideoCodec::Hevc,
                FailureStage::Initialize,
                FailureReason::InvalidParam,
                start,
            ),
            SECOND_COOLDOWN
        );
        assert_eq!(
            tracker.record_failure(
                EncoderTier::Nvenc,
                VideoCodec::Hevc,
                FailureStage::Initialize,
                FailureReason::InvalidParam,
                start,
            ),
            MAX_COOLDOWN
        );
        assert_eq!(
            tracker.record_failure(
                EncoderTier::Nvenc,
                VideoCodec::Hevc,
                FailureStage::Initialize,
                FailureReason::InvalidParam,
                start,
            ),
            MAX_COOLDOWN
        );
    }

    #[test]
    fn intel_stub_falls_through_cleanly_in_auto_and_reports_not_implemented_in_manual() {
        let now = Instant::now();
        let mut tracker = FailureTracker::default();
        let mut limiter = LogLimiter::default();

        // Auto mode on Intel: stub returns NotImplemented, falls through to MFT-HW without cooldown.
        let (chosen, diag) = select_encoder_with(
            &intel(),
            &[VideoCodec::Hevc],
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |backend, codec| match backend {
                EncoderTier::IntelQsv => Err(EncoderAttemptError::new(
                    EncodeError::Unavailable("Intel QSV native backend not yet implemented".into()),
                    FailureStage::CapabilityProbe,
                    FailureReason::NotImplemented,
                    None,
                    "oneVPL extension point",
                )),
                EncoderTier::MediaFoundationHw => Ok(CandidateOpenSuccess {
                    encoder: (backend, codec),
                    recovery_retry_used: false,
                }),
                _ => panic!("unexpected backend {backend:?}"),
            },
        )
        .unwrap();
        assert_eq!(chosen, (EncoderTier::MediaFoundationHw, VideoCodec::Hevc));
        assert!(diag.fallback_used);
        assert_eq!(
            tracker.consecutive_failures(EncoderTier::IntelQsv, VideoCodec::Hevc),
            0
        );

        // Manual Intel mode: does NOT fall back to MFT-HW.
        let (_, manual_diag) = select_encoder_with::<(), _>(
            &intel(),
            &[VideoCodec::Hevc],
            EncoderPreference::IntelQsv,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |backend, _| {
                assert_eq!(backend, EncoderTier::IntelQsv);
                Err(EncoderAttemptError::new(
                    EncodeError::Unavailable("Intel QSV native backend not yet implemented".into()),
                    FailureStage::CapabilityProbe,
                    FailureReason::NotImplemented,
                    None,
                    "oneVPL extension point",
                ))
            },
        )
        .unwrap_err();
        assert!(manual_diag.selected_backend.is_none());
        assert_eq!(
            manual_diag.last_failure.unwrap().reason,
            FailureReason::NotImplemented
        );
    }

    #[test]
    fn sanitize_and_rate_limit_work_as_specified() {
        let dirty = "err\x1b[31m\n\tC:\\Users\\Bob\\file.dll /home/carol/app token=abc123 auth=xyz";
        let clean = sanitize_diagnostic(dirty);
        assert!(!clean.contains('\n'));
        assert!(!clean.contains('\t'));
        assert!(!clean.contains("\x1b"));
        assert!(!clean.contains("Bob"));
        assert!(!clean.contains("carol"));
        assert!(!clean.contains("abc123"));
        assert!(!clean.contains("xyz"));
        assert!(clean.contains("<redacted>"));

        let long = "x".repeat(300);
        let trunc = sanitize_diagnostic(&long);
        assert!(trunc.ends_with("..."));
        assert!(trunc.chars().count() <= MAX_DIAGNOSTIC_DETAIL_LEN + 3);

        let now = Instant::now();
        let mut limiter = LogLimiter::new(Duration::from_secs(30));
        assert_eq!(
            limiter.allow(
                EncoderTier::Nvenc,
                VideoCodec::Hevc,
                FailureStage::Initialize,
                FailureReason::InvalidParam,
                now,
            ),
            Some(0)
        );
        for s in 1..30 {
            assert_eq!(
                limiter.allow(
                    EncoderTier::Nvenc,
                    VideoCodec::Hevc,
                    FailureStage::Initialize,
                    FailureReason::InvalidParam,
                    now + Duration::from_secs(s),
                ),
                None
            );
        }
        assert_eq!(
            limiter.allow(
                EncoderTier::Nvenc,
                VideoCodec::Hevc,
                FailureStage::Initialize,
                FailureReason::InvalidParam,
                now + Duration::from_secs(30),
            ),
            Some(29)
        );
    }

    #[test]
    fn pipeline_retry_delay_backs_off_and_caps() {
        assert_eq!(pipeline_retry_delay(0), Duration::from_millis(180));
        assert_eq!(pipeline_retry_delay(1), Duration::from_secs(1));
        assert_eq!(pipeline_retry_delay(2), Duration::from_secs(3));
        assert_eq!(pipeline_retry_delay(3), Duration::from_secs(5));
        assert_eq!(pipeline_retry_delay(10), Duration::from_secs(10));
    }

    #[test]
    fn all_backends_failed_includes_software_fallback_attempt() {
        let now = Instant::now();
        let mut tracker = FailureTracker::default();
        let mut limiter = LogLimiter::default();
        let (_, diag) = select_encoder_with::<(), _>(
            &nvidia(),
            &[VideoCodec::Hevc],
            EncoderPreference::Auto,
            PixelFormat::Nv12,
            None,
            &mut tracker,
            &mut limiter,
            now,
            |backend, _| {
                Err(EncoderAttemptError::new(
                    EncodeError::Unavailable(format!("{} failed", backend.name())),
                    FailureStage::Initialize,
                    FailureReason::BackendError,
                    Some(-1),
                    "init error",
                ))
            },
        )
        .unwrap_err();
        assert_eq!(
            diag.attempts.iter().map(|a| a.backend).collect::<Vec<_>>(),
            vec![
                EncoderTier::Nvenc,
                EncoderTier::MediaFoundationHw,
                EncoderTier::MediaFoundationSw,
            ]
        );
        assert!(diag.selected_backend.is_none());
        assert_eq!(
            diag.last_failure.unwrap().backend,
            EncoderTier::MediaFoundationSw
        );
    }
}
