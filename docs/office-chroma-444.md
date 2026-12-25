# Office High-Clarity 4:4:4 Mode

DeskPane supports an opt-in, per-device **Office High-Clarity (4:4:4)** streaming mode for crisp text and saturated UI edges over the existing low-latency zero-copy GPU pipeline.

## End-to-End Architecture

1. **Per-Device Persistence (`client-gpui/src/model/store.rs`)**
   - `DevicePreferences.office_chroma_444` defaults to `false` (off) per paired Host in `client_prefs.json`.
   - Legacy preference files without `officeChroma444` deserialize cleanly as `false`.

2. **Real Capability Probing**
   - **macOS Client (`NetworkVideoSource.probeHevc444HardwareDecodeSupport`)**:
     - Builds a minimal spec-compliant ISO/IEC 23008-2 HEVC Main 4:4:4 8-bit (`general_profile_idc = 4`, `chroma_format_idc = 3`, Full-Range BT.601 VUI) VPS/SPS/PPS.
     - Creates a `CMVideoFormatDescription` and probes `VTDecompressionSessionCreate` with `kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder = true`, `kCVPixelFormatType_444YpCbCr8BiPlanarFullRange` (`444f`), `kCVPixelBufferMetalCompatibilityKey = true`, and `IOSurface` backing, then confirms `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder == true`.
     - Cached once per process via `NativeBridge::supports_hevc_444_decode()`. Non-macOS clients currently return `false`.
   - **Windows Host (`nvenc::probe_default_adapter_hevc_444` / `probe_hevc_444_on_device`)**:
     - Verifies `nvEncodeAPI64.dll` (>= 11.1), `NV_ENC_CODEC_HEVC_GUID`, `NV_ENC_HEVC_PROFILE_FREXT_GUID`, `NV_ENC_CAPS_SUPPORT_YUV444_ENCODE` (`33`), `NV_ENC_BUFFER_FORMAT_AYUV` (`0x0400_0000`), and D3D11 `DXGI_FORMAT_AYUV` + `DXGI_FORMAT_R8G8B8A8_UNORM` UAV support.
     - Non-NVIDIA adapters (AMD, Intel, VMs) and non-Windows Hosts report `false`.

3. **Optional Backward-Compatible Protocol Extension (`deskpane-protocol`)**
   - `Capabilities.office_chroma_444`: optional `bool` (omitted when `false`). Advertised in `Welcome` only when both peers probed support and `video_policy` is negotiated.
   - `VideoPolicy.office_chroma_444`: optional `bool` (omitted when `false`). Carried in `StartStream.policy` and `SetVideoPolicy`, and echoed in `HostWindow.policy`.
   - `VideoStreamStatus.chroma`: optional `VideoChroma` (`yuv420` | `yuv444`) reporting the actual active stream chroma.
   - `VideoStreamStatus.chroma_reason`: optional `deskpane:chroma_*` diagnostic ID when 4:4:4 was requested but 4:2:0 is active.
   - Binary 16-byte `MediaDatagramHeader` is unchanged: the HEVC SPS carries `chroma_format_idc` (`1` vs `3`) inline on every IDR.

4. **Zero-Copy Windows GPU Pipeline (`deskpane-media-win`)**
   - **Capture & Color Conversion (`color/d3d11_ayuv.rs`)**: Single HLSL compute pass (`cs_5_0`) converts DXGI `BGRA8` + Plan 1 hardware cursor overlay directly into a GPU `DXGI_FORMAT_AYUV` texture (`R8G8B8A8_UNORM` UAV, byte layout `[V, U, Y, A]`) using the exact negotiated Full-Range BT.601 or BT.709 matrix. Zero per-frame CPU copies.
   - **Encoding (`encode/nvenc.rs`)**: Uses `NV_ENC_HEVC_PROFILE_FREXT_GUID`, `chromaFormatIDC = 3` (`3 << 9` in `hevcConfig.flags`), 8-bit depth, `repeatSPSPPS`, Full-Range VUI, `NV_ENC_BUFFER_FORMAT_AYUV`, and `inputPitch = width * 4`.
   - **Live Switching & Fallback (`pipeline.rs`, `video_stream.rs`)**:
     - Game mode (`policy.game == true`) automatically switches to 4:2:0 and reports `deskpane:chroma_game_mode`.
     - If AYUV UAV or NVENC 4:4:4 fails on the active display adapter, the Host falls back to the existing 4:2:0 (`D3d11Nv12Converter` + `create_encoder_with_diagnostics`) path, and reports `deskpane:chroma_converter_unsupported`, `deskpane:chroma_encoder_unsupported`, or `deskpane:chroma_init_failed`.
     - Live 4:4:4 <-> 4:2:0 switches re-convert the last captured BGRA GPU texture immediately so static desktops refresh without waiting for a dirty rect, and invalidate the old epoch so the client fences stale frames cleanly.

5. **Zero-Copy macOS Decode & Metal Presentation**
   - **`NetworkVideoSource.swift`**: Parses HEVC SPS `chroma_format_idc` (`1` vs `3`), configures `VTDecompressionSession` to output `444f` (`kCVPixelFormatType_444YpCbCr8BiPlanarFullRange`) IOSurface Metal buffers for 4:4:4 (requiring hardware acceleration, signaling `vt_444_unsupported` for instant 4:2:0 fallback on failure) or `420f` for 4:2:0.
   - **`vendor/gpui_platform_apple/src/metal_renderer.rs`**: Accepts both `420f` and `444f` bi-planar IOSurfaces (`R8Unorm` Y plane + `RG8Unorm` full-resolution CbCr plane) in the existing BT.601 Full-Range Metal surface shader with zero extra passes or CPU copies.
   - **`client-gpui/src/bridge/still.rs` & `macos.rs`**: Supports `444f`/`444v` in addition to `420f`/`420v` when capturing last-picture thumbnails.
   - **Anti-Mislabeling (`client-gpui/src/model/chroma.rs`)**: Cross-checks both `VideoStreamStatus.chroma` and the actual decoded `CVPixelBuffer` FourCC (`444f` vs `420f`). UI never displays `4:4:4` when decoded surfaces are `420f` or when connected to an older Host.

## Encoder selection and diagnostics

The Windows selector honors the client's codec list. On NVIDIA it tries NVENC and then hardware Media Foundation for each codec. On AMD it tries AMF then hardware Media Foundation for each codec. AMF accepts NV12 (4:2:0) only. Intel reports native QSV as unavailable and continues to Media Foundation. Software Media Foundation is the last automatic fallback.

Set `DESKPANE_ENCODER` to `auto`, `nvenc`, `amf`, `mft`, `mft-hw` or `mft-sw` to select a policy. Explicit backend choices restrict fallback to that backend. With `amf`, another allowed codec can be tried on AMF but Media Foundation is excluded even during cooldown. The legacy `DESKPANE_FORCE_MFT` switch applies when no encoder preference is set. The reserved Intel override reports that it is unimplemented.

AYUV selection requires a successful HEVC 4:4:4 probe on the active NVENC session. An unsuccessful attempt falls back to an NV12 converter and encoder. Separate cooldowns allow NV12 to keep working when AYUV fails. Connection details show the selected backend, encoder input format and localized fallback information. The display chroma label also checks the decoded surface.
