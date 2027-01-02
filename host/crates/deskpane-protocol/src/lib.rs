pub mod bitrate;
pub mod clipboard_image;
pub mod code;
pub mod file_transfer;
pub mod framing;
pub mod input;
pub mod media;
pub mod messages;
pub mod priority;
mod preview;
pub mod remote_app;
pub mod session_key;
pub use preview::{
    FrostedPreview, PreviewImage, PREVIEW_IMAGE_MAX_HEIGHT, PREVIEW_IMAGE_MAX_PNG_BYTES,
    PREVIEW_IMAGE_MAX_WIDTH, PREVIEW_IMAGE_MIN_HEIGHT, PREVIEW_IMAGE_MIN_WIDTH,
};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_FRAME_BYTES: usize = 131_072; // 128 KiB
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 65_536; // 64 KiB
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: u32 = 2_000;
pub const DEFAULT_HEARTBEAT_TIMEOUT_MS: u32 = 6_000;
pub const MAX_OUTBOUND_QUEUE_LEN: usize = 256;
pub const TERMINAL_MAX_INPUT_BYTES: usize = 32 * 1024;
pub const TERMINAL_MAX_OUTPUT_CHUNK_BYTES: usize = 32 * 1024;
pub const TERMINAL_REPLAY_BUFFER_BYTES: usize = 256 * 1024;
pub const TERMINAL_RETENTION_MS: u64 = 30_000;
pub const TERMINAL_MAX_COLS: u16 = 500;
pub const TERMINAL_MAX_ROWS: u16 = 200;

pub use bitrate::{recommended_bitrate_bps, recommended_bitrate_mbps, RecommendedBitrateInput};
pub use clipboard_image::{
    validate_clipboard_image_size, ClipboardImageAck, ClipboardImageDirection, ClipboardImageOffer,
    ClipboardImageStage, CLIPBOARD_IMAGE_MAX_BYTES, CLIPBOARD_IMAGE_MAX_PIXELS,
    CLIPBOARD_IMAGE_MAX_SIDE,
};
pub use file_transfer::{
    decode_file_chunk_bytes, encode_file_chunk_bytes, validate_relative_transfer_path,
    validate_sha256_hex, ConflictDecision, ConflictPolicy, ConflictResolution, FileClipboardAck,
    FileClipboardFetch, FileClipboardItem, FileClipboardUpdate, FileEntryInfo, FileTransferAccept,
    FileTransferAck, FileTransferCancel, FileTransferChunk, FileTransferComplete,
    FileTransferConflictResolve, FileTransferDirListing, FileTransferDirection,
    FileTransferEntryPlan, FileTransferListDirRequest, FileTransferManifest,
    FileTransferManifestEntry, FileTransferMkdirRequest, FileTransferMkdirResult,
    FileTransferStart, FileTransferWelcome, FILE_CLIPBOARD_MAX_ITEMS,
    FILE_TRANSFER_MAX_CHUNK_BYTES, FILE_TRANSFER_MAX_CONCURRENT, FILE_TRANSFER_MAX_ENTRIES,
    FILE_TRANSFER_MAX_PATH_BYTES,
};
pub use framing::{decode_frame, encode_frame, read_message, write_message, FrameError};
pub use input::{map_normalized_to_virtual_desktop, DisplayInfo, KeyCode, MouseButton, VirtualPoint};
pub use media::{
    MediaDatagramHeader, MediaHeaderError, MediaKind, BROADCAST_STREAM_ID,
    DEFAULT_DISPLAY_STREAM_ID, MAX_AUDIO_DATAGRAM_PAYLOAD_BYTES, MAX_UNI_VIDEO_FRAME_BYTES,
    MEDIA_FLAG_BT601_FULL_RANGE, MEDIA_FLAG_END_OF_FRAME, MEDIA_FLAG_HAS_REDUNDANT_PREV_AUDIO,
    MEDIA_FLAG_IS_FEC_PARITY, MEDIA_FLAG_IS_IDR, MEDIA_HEADER_LEN,
};
pub use messages::{
    HostUpdate, HostUpdateStatus, UpdateFailure,
    AppScene, Scene, HostWindow, VideoPolicy, VideoHealth, VideoPresented, VideoStartup,
    AudioCaptureMode, AudioCodec, AudioStreamState, AudioStreamStatus, Capabilities, CaptureTarget,
    ClipboardAck, ClipboardToggle, ClipboardUpdate, ControlState, DesktopSnapshot, DisplayState, ErrorCode,
    ErrorMessage, Hello, InputEvent, InputEventMessage, InputTarget, MessageBody, PairRequest,
    PairResponse, Ping, Pong, PowerAction, PowerResult, PhysicalInterface, PhysicalInterfaceKind,
    ReleaseAllInput, RequestIdr, SelectDisplay, SessionRequest,
    StartAudioStream, StartStream, StopAudioStream, StopStream, StreamCursorMode, TerminalClose,
    TerminalExit, TerminalInput, TerminalOutput, TerminalResize, TerminalResume, TerminalWelcome,
    VideoChroma, VideoCodec, VideoEncoderAttempt, VideoEncoderDiagnostics, VideoStreamState, VideoStreamStatus,
    Welcome, WireMessage, ActualDisplayMode,
    DisplayMode, VirtualDisplayLayout, VirtualDisplayRequest, VirtualDisplayState, VirtualDisplayStatus, AUDIO_CHANNELS,
    AUDIO_DEFAULT_BITRATE_BPS, AUDIO_FRAME_DURATION_MS, AUDIO_FRAME_SAMPLES_PER_CHANNEL,
    AUDIO_SAMPLE_RATE_HZ,
};
pub use messages::{decode_terminal_bytes, encode_terminal_bytes, GamepadMessage, GamepadState};
pub use priority::{MessagePriority, PrioritizedOutboundQueue};
pub use remote_app::{
    map_normalized_to_window_virtual_desktop, validate_opaque_remote_id,
    validate_remote_app_resize, validate_remote_app_stream_id, AppCatalogWelcome,
    RemoteAppAudioIsolation, RemoteAppEntry, RemoteAppFocus, RemoteAppLifecycleState,
    RemoteAppMove, RemoteAppQuit, RemoteAppQuitResult, RemoteAppResize, RemoteAppSnapshot,
    RemoteAppSnapshotRequest, RemoteAppStateUpdate, RemoteAppTarget, RemoteAppWelcome,
    RemoteAppsList, RemoteWindowInfo, RemoteWindowRect, REMOTE_APP_MAX_CATALOG_ENTRIES,
    REMOTE_APP_MAX_HEIGHT, REMOTE_APP_MAX_ID_BYTES, REMOTE_APP_MAX_SNAPSHOT_WINDOWS,
    REMOTE_APP_MAX_STREAM_ID, REMOTE_APP_MAX_TEXT_BYTES, REMOTE_APP_MAX_WIDTH,
    REMOTE_APP_MAX_WINDOWS, REMOTE_APP_MIN_HEIGHT, REMOTE_APP_MIN_STREAM_ID,
    REMOTE_APP_MIN_WIDTH, REMOTE_APP_SNAPSHOT_MAX_HEIGHT, REMOTE_APP_SNAPSHOT_MAX_PNG_BYTES,
    REMOTE_APP_SNAPSHOT_MAX_WIDTH,
};
