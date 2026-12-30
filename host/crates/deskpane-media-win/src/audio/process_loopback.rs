//! Per-process isolated WASAPI Process Loopback capture backend (`AudioCaptureMode::ProcessLoopback`).
//!
//! Uses Windows 10 20348+ / Windows 11 `ActivateAudioInterfaceAsync` with
//! `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` and `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
//! Never falls back to `SystemAll` system mix when unavailable or when activation fails.

use super::AudioCaptureError;

pub fn validate_process_loopback_pid(pid: u32) -> Result<u32, AudioCaptureError> {
    if pid == 0 {
        return Err(AudioCaptureError::UnsupportedMode(
            "process loopback requires a nonzero target PID".into(),
        ));
    }
    Ok(pid)
}

#[cfg(windows)]
mod win_impl {
    use std::mem::{size_of, ManuallyDrop};
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    use windows::core::{implement, Interface, HRESULT, IUnknown, PROPVARIANT};
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
        IAudioCaptureClient, IAudioClient, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
        AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
    };
    use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
    use windows::Win32::System::Com::{IAgileObject, IAgileObject_Impl};
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    use super::validate_process_loopback_pid;
    use crate::audio::{AudioCaptureBackend, AudioCaptureError, CapturedAudioChunk};

    const TARGET_SAMPLE_RATE: u32 = 48_000;
    const TARGET_CHANNELS: u8 = 2;
    const BUFFER_DURATION_HNS: i64 = 200_000;
    const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(3);
    const VT_BLOB: u16 = 65;

    #[repr(C)]
    struct RawBlobPropVariant {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        cb_size: u32,
        #[cfg(target_pointer_width = "64")]
        _pad: u32,
        p_blob_data: *mut u8,
    }

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct ActivationHandler {
        state: Mutex<Option<Result<IAudioClient, String>>>,
        ready: Condvar,
    }

    impl ActivationHandler {
        fn new() -> Self {
            Self {
                state: Mutex::new(None),
                ready: Condvar::new(),
            }
        }

        fn wait(&self, timeout: Duration) -> Result<IAudioClient, AudioCaptureError> {
            let guard = self.state.lock().unwrap();
            let (mut guard, _) = self
                .ready
                .wait_timeout_while(guard, timeout, |slot| slot.is_none())
                .unwrap();
            match guard.take() {
                Some(Ok(client)) => Ok(client),
                Some(Err(msg)) => Err(AudioCaptureError::UnsupportedMode(msg)),
                None => Err(AudioCaptureError::UnsupportedMode(
                    "WASAPI process loopback activation timed out".into(),
                )),
            }
        }
    }

    impl IAgileObject_Impl for ActivationHandler_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
        fn ActivateCompleted(
            &self,
            activateoperation: Option<&IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let outcome = (|| -> Result<IAudioClient, String> {
                let op = activateoperation
                    .ok_or_else(|| "missing activation operation".to_string())?;
                let mut hr = HRESULT(0);
                let mut unknown: Option<IUnknown> = None;
                unsafe {
                    op.GetActivateResult(&mut hr, &mut unknown)
                        .map_err(|e| format!("GetActivateResult failed: {e}"))?;
                }
                if hr.is_err() {
                    return Err(format!("process loopback activation HRESULT 0x{:08x}", hr.0));
                }
                let unknown = unknown
                    .ok_or_else(|| "process loopback returned null audio interface".to_string())?;
                unknown
                    .cast::<IAudioClient>()
                    .map_err(|e| format!("cast IAudioClient failed: {e}"))
            })();
            *self.state.lock().unwrap() = Some(outcome);
            self.ready.notify_all();
            Ok(())
        }
    }

    pub struct WasapiProcessLoopbackBackend {
        pid: u32,
        device_name: String,
        capture_audio_client: IAudioClient,
        capture_client: IAudioCaptureClient,
        qpc_freq: i64,
    }

    unsafe impl Send for WasapiProcessLoopbackBackend {}

    impl WasapiProcessLoopbackBackend {
        pub fn open(pid: u32) -> Result<Self, AudioCaptureError> {
            let pid = validate_process_loopback_pid(pid)?;
            let qpc_freq = query_qpc_freq();

            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };

            let raw_pv = ManuallyDrop::new(RawBlobPropVariant {
                vt: VT_BLOB,
                reserved1: 0,
                reserved2: 0,
                reserved3: 0,
                cb_size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                #[cfg(target_pointer_width = "64")]
                _pad: 0,
                p_blob_data: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
            });

            let handler_impl = ActivationHandler::new();
            let handler: IActivateAudioInterfaceCompletionHandler = handler_impl.into();
            let raw_handler: &ActivationHandler =
                unsafe { windows::core::AsImpl::as_impl(&handler) };

            let _op = unsafe {
                ActivateAudioInterfaceAsync(
                    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                    &IAudioClient::IID,
                    Some((&*raw_pv as *const RawBlobPropVariant).cast::<PROPVARIANT>()),
                    &handler,
                )
            }
            .map_err(|e| {
                AudioCaptureError::UnsupportedMode(format!(
                    "ActivateAudioInterfaceAsync(ProcessLoopback) failed: {e}"
                ))
            })?;

            let capture_audio_client = raw_handler.wait(ACTIVATE_TIMEOUT)?;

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

            unsafe {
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
                            "process loopback IAudioClient::Initialize failed: {e}"
                        ))
                    })?;

                let capture_client: IAudioCaptureClient =
                    capture_audio_client.GetService().map_err(|e| {
                        AudioCaptureError::InitFailed(format!(
                            "process loopback GetService(IAudioCaptureClient) failed: {e}"
                        ))
                    })?;

                capture_audio_client.Start().map_err(|e| {
                    AudioCaptureError::InitFailed(format!(
                        "process loopback IAudioClient::Start failed: {e}"
                    ))
                })?;

                tracing::info!(
                    pid,
                    sample_rate = TARGET_SAMPLE_RATE,
                    channels = TARGET_CHANNELS,
                    "started WASAPI isolated ProcessLoopback capture"
                );

                Ok(Self {
                    pid,
                    device_name: format!("App Process Audio (PID {pid})"),
                    capture_audio_client,
                    capture_client,
                    qpc_freq,
                })
            }
        }
    }

    impl Drop for WasapiProcessLoopbackBackend {
        fn drop(&mut self) {
            unsafe {
                let _ = self.capture_audio_client.Stop();
            }
        }
    }

    impl AudioCaptureBackend for WasapiProcessLoopbackBackend {
        fn format_changed(&self) -> Result<bool, AudioCaptureError> {
            Ok(false)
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

            let _ = (self.pid, Instant::now());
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
}

#[cfg(windows)]
pub use win_impl::WasapiProcessLoopbackBackend;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_loopback_rejects_zero_pid() {
        assert!(matches!(
            validate_process_loopback_pid(0),
            Err(AudioCaptureError::UnsupportedMode(_))
        ));
        assert_eq!(validate_process_loopback_pid(4242).unwrap(), 4242);
    }
}
