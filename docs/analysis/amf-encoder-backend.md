# Native AMF encoder backend

`host/crates/deskpane-media-win/src/encode/amf.rs` drives the AMD encoder through
`amfrt64.dll`, the runtime that the graphics driver installs. DeskPane links and
ships no AMD library and does not use FFmpeg.

In automatic mode on AMD, each requested codec tries AMF then hardware
Media Foundation (MFT). HEVC through hardware MFT precedes H.264 through AMF
when HEVC is preferred. Software MFT comes last. The selector skips AMF in these cases.

- the adapter is not from AMD (PCI vendor `0x1002`),
- `DESKPANE_FORCE_MFT=1` is set without an explicit encoder preference,
- the runtime is missing or a required property is rejected, or
- a running AMF session failed in the last 10 minutes. The pipeline rebuilds the
  encoder after every error and would otherwise repeat the same failure.

An explicit `DESKPANE_ENCODER=amf` allows another requested codec on AMF
but excludes MFT, including during cooldown. AMF accepts NV12 only. An Office
4:4:4 request must negotiate 4:2:0 before AMF can open. AYUV and NV12 have
separate failure histories. A lost rate session is reported at the reconfigure
stage. Any replacement uses the active path and frame rate targets, including
when the encoder runs at 60 programmed fps for 120 delivered fps.

## What was adopted from Sunshine

Sunshine is GPL-3.0 and DeskPane is source-available, so only the behaviour was
taken over: which AMF property gets which value. All code is our own, and the
interface declarations come from the MIT licensed AMF headers.

Read at these revisions:

- Sunshine `93cf1bca8637a174084aaa37c15d9f86b8722a66` (`src/video.cpp`, `src/config.cpp`)
- FFmpeg `e33b59575e3da3b128f48198b67694e168a951d1` (`libavcodec/amfenc*.c`), which
  Sunshine drives and which translates its options to AMF properties
- AMF `57ee0cfb0e1a08d9041f77435653794c1b012be0` (`amf/public/include`)

| Behaviour | Sunshine | FFmpeg, HEVC / H.264 | Our HEVC / H.264 property and value |
|---|---|---|---|
| Usage ultra low latency | config.cpp:743-744, video.cpp:1180, 1218 | hevc:197 / h264:226 | `HevcUsage` / `Usage` = 1 |
| H.264 falls back to low latency | video.cpp:1230 | h264:226 | `Usage` = 2 on the second attempt |
| Latency constrained VBR | config.cpp:746-747, video.cpp:1179, 1217 | hevc:370 / h264:342 | `HevcRateControlMethod` = 1 / `RateControlMethod` = 3 |
| Target = peak = stream bitrate | video.cpp:2525-2526 | hevc:410, 420 / h264:386, 396 | `HevcTargetBitrate`, `HevcPeakBitrate` / `TargetBitrate`, `PeakBitrate` |
| Initial buffer | video.cpp:2549 | hevc:373 / h264:346 | `HevcVBVBufferSize` / `VBVBufferSize` = max(64,000 bits, bitrate / fps) |
| Quality preset balanced | config.cpp:750-751 | hevc:238 / h264:338 | `HevcQualityPreset` = 5 / `QualityPreset` = 0 |
| Low latency mode | video.cpp:1169, 1209 | hevc:426 / h264:402 | `LowLatencyInternal` = true |
| No pre-analysis | config.cpp:753, video.cpp:1177, 1215 | hevc:347, 356, 430 / h264:314, 323, 422 | `HevcRateControlPreAnalysisEnable`, `HevcEnablePreAnalysis` / `RateControlPreanalysisEnable`, `EnablePreAnalysis` = off |
| VBAQ on | config.cpp:754, video.cpp:1181, 1219 | hevc:389 / h264:545 | `HevcEnableVBAQ` / `EnableVBAQ` = true |
| No filler data | video.cpp:1167, 1207 | hevc:406 / h264:566 | `HevcFillerDataEnable` / `FillerDataEnable` = false |
| Never skip pictures | video.cpp:1171, 1211 | hevc:529 / h264:570 | `HevcRateControlSkipFrameEnable` / `RateControlSkipFrameEnable` = false |
| No picture size cap | config.cpp:755 | hevc:494 / h264:356 | `HevcMaxAUSize`, `MaxAUSize` left alone |
| No B pictures | video.cpp:2358 | h264:495-512 | `MaxConsecutiveBPictures`, `BPicturesPattern` = 0 (AMF HEVC here has none) |
| IDR on demand with inline headers | video.cpp:1168, 1176, 1208 | amfenc.c:549-551, 572-573; hevc:309 | `HevcForcePictureType`, `HevcInsertHeader`, `HevcHeaderInsertionMode` = 2 / `ForcePictureType`, `InsertSPS`, `InsertPPS` |
| Colour description in the stream | video.cpp:2389-2394 | hevc:275-294 / h264:279-297 | `Hevc{In,Out}Color*` / `{In,Out}Color*` from `ColorMatrix` |

Every property that is needed for a bounded, low latency stream is required:
the usage, size, frame rate, rate control, both rates and the buffer. The rest is
optional, because older hardware lacks some of them.

## Where DeskPane differs

- **Bitrate.** Raise the peak first on increases and lower the target first on
  decreases. On failure, use the live target to order the rollback and check
  all three properties against the last verified settings. If the rollback
  fails, retire the session and restart selection immediately under the active policy.
  A restored session can accept another rate while reopening is deferred.
  If its rate still exceeds the request at the next picture, fall back before
  submitting that picture.
- **Buffer size.** The [HEVC header](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/57ee0cfb0e1a08d9041f77435653794c1b012be0/amf/public/include/components/VideoEncoderHEVC.h#L152-L231)
  marks the VBV size static. [HEVC API section 2.2](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/57ee0cfb0e1a08d9041f77435653794c1b012be0/amf/doc/AMF_Video_Encode_HEVC_API.md#L138-L144)
  limits static settings to initialization. Retain the verified size in bits
  until the component reopens, even when it no longer represents one frame.
  The [AVC header](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/blob/57ee0cfb0e1a08d9041f77435653794c1b012be0/amf/public/include/components/VideoEncoderVCE.h#L235-L258)
  permits changing VBV at runtime, so H.264 updates it with both rates.
- **HRD.** Sunshine leaves `enforce_hrd` off (config.cpp:749). We turn it on, as
  the MFT path relies on a strict one-picture buffer. On the tested driver both
  settings produce the same stream.
- **Long-term reference.** Sunshine has no reference invalidation for AMF: the
  encoder's flags (video.cpp:1237) contain only parallel encoding. DeskPane
  keeps the contract of `mft.rs`: one slot (`HevcMaxOfLTRFrames` = 1,
  `HevcMaxNumRefFrames` = 2), which is only announced after both the driver
  (`HevcMarkedLTRIndex`, `HevcReferencedLTRIndexBitfield`) and the parsed slice
  header confirm it. AMF excludes intra refresh together with it.
- **GOP.** Sunshine uses an endless GOP (video.cpp:2368-2373). We keep the length
  of `mft.rs`: 10 minutes for a client that can ask for keys, otherwise 10 s.
- **Deblocking.** Sunshine never sets FFmpeg's loop filter flag (video.cpp:2385-2386),
  which turns the filter off (hevc:180, 306). We keep it on, like MFT.
- **Slices.** Sunshine uses as many as the client asks for (video.cpp:2454). Our
  clients do not, and one slice keeps the check of the reference simple.
- **Level.** Sunshine asks for 5.1 or 5.2 (video.cpp:1184-1194). We take the lowest
  High tier level that fits, which `EncoderConfig::max_bitrate_bps` already uses
  as the bitrate ceiling.
- **HDR.** DeskPane converts to 8 bit SDR. There is nothing to map yet.

## Scene changes

Single-pass rate control can enter a hard cut with the quantizer of the old
scene and produce several megabytes. A one-picture quantizer floor reduced
these peaks in the tests below.

`scene_cut.rs` reduces the luma plane of each picture to 64 x 36 tiles in a small
compute shader. Each tile stores its mean and its contrast from 64 bilinear
samples. The grid is compared on the CPU with the grid of the reference picture:

- the best match within two tiles in each direction removes camera motion,
- the common brightness offset removes flashes and fades,
- the rest must reach 80 % of the contrast of the pictures and cover half of
  them, and
- it must be at least twice the change that the recent pictures had. Panning over
  fine noise changes the grid as much as some cuts, but does so all the time.

A cut sets `HevcMinQP_P` (H.264: `MinQP`) to 40 for exactly one picture. The old
value is written back and verified before the picture leaves the encoder. A driver
that does not restore it ends the session, so the quality never stays low. Two
pictures in a row are never limited. The picture stays a P picture, so the
long-term reference survives. A repair from the long-term reference is compared
with that picture instead of the previous one.

`Budget::stream_event` keeps its oversize preflight as the safety net.

## Prior Windows measurements

These measurements predate the integration of encoder selection, Office
4:4:4 recovery, preview protections and transfer pacing. The integrated
host still needs AMD and NVIDIA hardware checks.

Radeon RX 7900 GRE, AMF runtime 1.5.3.0, HEVC 4K60, 600 pictures of the synthetic
clip with four cuts. The machine ran no host, stream or other build. MFT is the
probe's copy of the current `mft.rs` settings.

| | 100 Mbps MFT | 100 AMF | 136 Mbps MFT | 136 AMF | 160 Mbps MFT | 160 AMF |
|---|---|---|---|---|---|---|
| Budget of one picture | 208 KB | 208 KB | 283 KB | 283 KB | 333 KB | 333 KB |
| Cut at 120 | 4417 KB | 265 KB | 4221 KB | 265 KB | 5263 KB | 265 KB |
| Cut at 240 | 5447 KB | 346 KB | 4986 KB | 347 KB | 6360 KB | 347 KB |
| Cut at 360 | 3055 KB | 255 KB | 3946 KB | 254 KB | 4129 KB | 255 KB |
| Cut at 480 | 4811 KB | 349 KB | 5930 KB | 349 KB | 6959 KB | 349 KB |
| Largest cut / budget | 26.1x | 1.68x | 20.9x | 1.23x | 20.9x | 1.05x |
| Largest P picture | 5447 KB | 349 KB | 5930 KB | 349 KB | 6959 KB | 434 KB |
| P pictures above 2x | 4 | 0 | 4 | 0 | 4 | 0 |
| Encode time, mean | 13.0 ms | 10.6 ms | 12.9 ms | 10.5 ms | 12.3 ms | 10.2 ms |
| Average rate | 100 Mbps | 62 Mbps | 136 Mbps | 64 Mbps | 160 Mbps | 64 Mbps |

The detector limited exactly the four cuts. The residual of a cut was 2.9 to 7.8
times the usual one. The average rate is lower because AMF adds no filler data.

Luma PSNR of the AMF stream, decoded in software by FFmpeg (test tool only):

| Picture after the cut | 0 | 1 | 2 | 5 | 10 | 30 | 119 |
|---|---|---|---|---|---|---|---|
| 100 Mbps, dB | 28-30 | 29-33 | 31-36 | 34-41 | 39-46 | 46-49 | 48-50 |
| 136 Mbps, dB | 28-30 | 30-33 | 32-36 | 36-43 | 41-49 | 46-49 | 48-50 |
| 160 Mbps, dB | 28-30 | 30-33 | 32-35 | 37-43 | 41-49 | 46-49 | 48-50 |

MFT reaches 50 to 58 dB on the cut itself, but only by sending those megabytes.

Functional checks on the same hardware:

- HEVC and H.264 open through AMF. With `DESKPANE_FORCE_MFT=1` both open
  through MFT.
- A running session moved through 20, 136, 60, 136 and 20 Mbps without a key. The
  mean picture size stayed within its budget after each step, except 1 % above for
  H.264 in the last step. That driver accepted a live `HevcVBVBufferSize`
  change. Repeat the test with the fixed HEVC buffer before merging.
- After three lost pictures the repair from the long-term reference took 91 KB
  without an IDR. FFmpeg decoded all 77 received pictures, the repair at 49.4 dB.
- H.264 limited its cut to 291 KB.

AMD's own `AMFVideoDecoder` loses the references as soon as pictures are marked as
long-term, and returns about 13 dB for the same stream that FFmpeg decodes
correctly. The PSNR that the probe prints for the AMF backend is therefore wrong.
The MFT path marks pictures in the same way.

## Still open

These need a real stream:

- the picture quality of a limited cut and how it recovers in a game,
- wrong or missed detections in games, video and fast desktop work,
- the largest pictures and the gap at the client compared with
  `DESKPANE_FORCE_MFT=1`,
- decoding of the marked references on every client, first of all a Windows client
  with an AMD decoder,
- repair after real packet loss and the bitrate changes of a real network, and
- other AMD generations. Only one card and driver were tested.
