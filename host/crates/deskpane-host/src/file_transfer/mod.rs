//! Bidirectional file transfer, file clipboard coordination, path safety,
//! and video-aware dynamic traffic pacing.

pub mod clipboard;
pub mod pacer;
pub mod path_safety;
pub mod session;
pub mod transfer;

pub use clipboard::{FileClipboardCoordinator, FileClipboardOfferStore};
pub use pacer::{FileTrafficPacer, PacingDecision, VideoPressureSnapshot, VideoQueuePressure};
pub use session::{handle_file_transfer_session, FileTransferRegistry, Rejection};
pub use transfer::{
    sha256_bytes, sha256_file_full, sha256_file_prefix, StreamingEntryReader, TransferReceiver,
};
