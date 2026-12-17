use std::time::Duration;
use windows::core::{Interface, PCWSTR};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use super::{AudioCaptureBackend, AudioCaptureError, CapturedAudioChunk};

const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: u8 = 2;
/// 20 ms WASAPI shared buffer duration in 100-nanosecond units.
const BUFFER_DURATION_HNS: i64 = 200_000;

/// Silent render client keeping the Windows audio engine mixer continuously active during silence
/// so WASAPI Loopback never stalls when no Windows application is actively playing audio.
struct SilentRenderKeepAlive {
    client: IAudioClient,
    _render_client: IAudioRenderClient,
    format: Vec<u8>,
}

impl SilentRenderKeepAlive {
    fn start(device: &IMMDevice) -> Result<Self, String> {
        unsafe {
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("activate silent render IAudioClient failed: {e}"))?;

            let format = mix_format(&client).map_err(|e| e.to_string())?;
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                BUFFER_DURATION_HNS,
                0,
                format.as_ptr().cast(),
                None,
            );
            init_res.map_err(|e| format!("silent render Initialize failed: {e}"))?;

            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| format!("silent render GetBufferSize failed: {e}"))?;
            let render_client: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("silent render GetService(IAudioRenderClient) failed: {e}"))?;

            let data_ptr = render_client
                .GetBuffer(buffer_frames)
                .map_err(|e| format!("silent render GetBuffer failed: {e}"))?;
            let _ = data_ptr;
            render_client
                .ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                .map_err(|e| format!("silent render ReleaseBuffer failed: {e}"))?;

            client
                .Start()
                .map_err(|e| format!("silent render Start failed: {e}"))?;

            Ok(Self {
                client,
                _render_client: render_client,
                format,
            })
        }
    }
}

impl Drop for SilentRenderKeepAlive {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// System-wide Windows WASAPI Loopback capture backend (`AudioCaptureMode::SystemAll`).
///
/// Captures 48 kHz Stereo Float32 PCM directly from the Windows default render endpoint using
/// `AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`,
/// paired with a `SilentRenderKeepAlive` stream so silence never stalls capture.
pub struct WasapiSystemLoopbackBackend {
    device_name: String,
    capture_audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    silent_keepalive: SilentRenderKeepAlive,
    qpc_freq: i64,
}

// MTA COM interfaces created in COINIT_MULTITHREADED are safe to own on a dedicated worker thread.
unsafe impl Send for WasapiSystemLoopbackBackend {}

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn endpoint_id(device: &IMMDevice) -> Option<String> {
    unsafe {
        let id = device.GetId().ok()?;
        let value = id.to_string().ok();
        CoTaskMemFree(Some(id.0.cast()));
        value.filter(|s| !s.is_empty())
    }
}

/// Resolve in the logged-in user's process. The SYSTEM agent must never
/// substitute its own default when the user's device is unavailable.
pub fn default_render_id() -> Option<String> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().ok()?;
        let id = enumerator()
            .and_then(|e| e.GetDefaultAudioEndpoint(eRender, eConsole))
            .ok()
            .and_then(|device| endpoint_id(&device));
        CoUninitialize();
        id
    }
}

// Include the extension (valid bits, channel mask and subformat) so a
// same-ID format change also rebuilds the native-format render client.
fn mix_format(client: &IAudioClient) -> Result<Vec<u8>, AudioCaptureError> {
    unsafe {
        let fmt = map_wasapi_err(client.GetMixFormat())?;
        let len = size_of::<WAVEFORMATEX>() + usize::from((*fmt).cbSize);
        let bytes = std::slice::from_raw_parts(fmt.cast::<u8>(), len).to_vec();
        CoTaskMemFree(Some(fmt.cast()));
        Ok(bytes)
    }
}

impl WasapiSystemLoopbackBackend {
    pub fn open(id: &str) -> Result<Self, AudioCaptureError> {
        let qpc_freq = query_qpc_freq();
        unsafe {
            let wide: Vec<_> = id.encode_utf16().chain(Some(0)).collect();
            let device =
                map_wasapi_err(enumerator().and_then(|e| e.GetDevice(PCWSTR(wide.as_ptr()))))?;
            let endpoint: IMMEndpoint = map_wasapi_err(device.cast())?;
            if map_wasapi_err(endpoint.GetDataFlow())? != eRender
                || map_wasapi_err(device.GetState())? != DEVICE_STATE_ACTIVE
                || endpoint_id(&device).as_deref() != Some(id)
            {
                return Err(AudioCaptureError::DeviceNotFound(
                    "inactive or mismatched render endpoint".into(),
                ));
            }

            let device_name = query_device_friendly_name(&device)
                .unwrap_or_else(|| "Windows Default Audio Output".to_string());

            let silent_keepalive =
                SilentRenderKeepAlive::start(&device).map_err(AudioCaptureError::InitFailed)?;

            let capture_audio_client: IAudioClient =
                device.Activate(CLSCTX_ALL, None).map_err(|e| {
                    AudioCaptureError::InitFailed(format!(
                        "activate loopback IAudioClient failed: {e}"
                    ))
                })?;

            let wf = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
                nChannels: u16::from(TARGET_CHANNELS),
                nSamplesPerSec: TARGET_SAMPLE_RATE,
                nAvgBytesPerSec: TARGET_SAMPLE_RATE * u32::from(TARGET_CHANNELS) * 4,
                nBlockAlign: u16::from(TARGET_CHANNELS) * 4,
                wBitsPerSample: 32,
                cbSize: 0,
            };

            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

            capture_audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    BUFFER_DURATION_HNS,
                    0,
                    &wf as *const WAVEFORMATEX,
                    None,
                )
                .map_err(|e| {
                    AudioCaptureError::InitFailed(format!(
                        "loopback IAudioClient::Initialize(48kHz 2ch f32) failed: {e}"
                    ))
                })?;

            let capture_client: IAudioCaptureClient =
                capture_audio_client.GetService().map_err(|e| {
                    AudioCaptureError::InitFailed(format!(
                        "loopback GetService(IAudioCaptureClient) failed: {e}"
                    ))
                })?;

            capture_audio_client.Start().map_err(|e| {
                AudioCaptureError::InitFailed(format!("loopback IAudioClient::Start failed: {e}"))
            })?;

            tracing::info!(
                device = %device_name,
                sample_rate = TARGET_SAMPLE_RATE,
                channels = TARGET_CHANNELS,
                keepalive = true,
                "started WASAPI SystemAll loopback capture"
            );

            Ok(Self {
                device_name,
                capture_audio_client,
                capture_client,
                silent_keepalive,
                qpc_freq,
            })
        }
    }
}

impl Drop for WasapiSystemLoopbackBackend {
    fn drop(&mut self) {
        unsafe {
            let _ = self.capture_audio_client.Stop();
        }
    }
}

impl AudioCaptureBackend for WasapiSystemLoopbackBackend {
    fn format_changed(&self) -> Result<bool, AudioCaptureError> {
        Ok(mix_format(&self.capture_audio_client)? != self.silent_keepalive.format)
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn sample_rate(&self) -> u32 {
        TARGET_SAMPLE_RATE
    }

    fn channels(&self) -> u8 {
        TARGET_CHANNELS
    }

    fn now_qpc_us(&self) -> u64 {
        query_qpc_us(self.qpc_freq)
    }

    fn capture_chunk(
        &mut self,
        timeout_ms: u32,
    ) -> Result<Option<CapturedAudioChunk>, AudioCaptureError> {
        let mut samples = Vec::new();
        let mut total_frames = 0usize;
        let mut all_silent = true;

        unsafe {
            let mut next_packet = map_wasapi_err(self.capture_client.GetNextPacketSize())?;
            if next_packet == 0 && timeout_ms > 0 {
                // Poll briefly in 2 ms increments up to timeout_ms (reliable across all WASAPI loopback drivers).
                let sleep_ms = timeout_ms.min(2) as u64;
                std::thread::sleep(Duration::from_millis(sleep_ms));
                next_packet = map_wasapi_err(self.capture_client.GetNextPacketSize())?;
            }

            while next_packet > 0 {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                map_wasapi_err(self.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                ))?;

                let n = num_frames as usize;
                let float_count = n * usize::from(TARGET_CHANNELS);
                let is_silent =
                    (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();

                if is_silent {
                    samples.resize(samples.len() + float_count, 0.0f32);
                } else {
                    all_silent = false;
                    let src = std::slice::from_raw_parts(data_ptr as *const f32, float_count);
                    samples.extend_from_slice(src);
                }
                total_frames += n;

                map_wasapi_err(self.capture_client.ReleaseBuffer(num_frames))?;
                next_packet = map_wasapi_err(self.capture_client.GetNextPacketSize())?;
            }
        }

        if total_frames == 0 {
            return Ok(None);
        }

        Ok(Some(CapturedAudioChunk {
            samples_interleaved: samples,
            frame_count: total_frames,
            capture_ts_us: self.now_qpc_us(),
            is_silent: all_silent,
        }))
    }
}

fn map_wasapi_err<T>(res: windows::core::Result<T>) -> Result<T, AudioCaptureError> {
    match res {
        Ok(v) => Ok(v),
        Err(e) => {
            let hr = e.code();
            if hr == AUDCLNT_E_DEVICE_INVALIDATED || hr == AUDCLNT_E_SERVICE_NOT_RUNNING {
                Err(AudioCaptureError::DeviceInvalidated(e.to_string()))
            } else {
                Err(AudioCaptureError::CaptureFailed(e.to_string()))
            }
        }
    }
}

unsafe fn query_device_friendly_name(device: &IMMDevice) -> Option<String> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let mut prop = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
    let text = prop.to_string();
    let _ = PropVariantClear(&mut prop);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn query_qpc_freq() -> i64 {
    let mut freq = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    freq.max(1)
}

fn query_qpc_us(freq: i64) -> u64 {
    let mut counter = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    ((counter as u128 * 1_000_000) / (freq as u128)) as u64
}
