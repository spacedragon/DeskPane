use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{ClipboardUpdate, MessageBody, WireMessage, MAX_CLIPBOARD_TEXT_BYTES, MAX_FRAME_BYTES};

#[derive(Debug, Error)]
pub enum FrameError {
    #[error("frame payload too large: {size} bytes (max {max})")]
    PayloadTooLarge { size: usize, max: usize },
    #[error("empty frame payload")]
    EmptyFrame,
    #[error("incomplete frame header or payload")]
    Incomplete,
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Returns whether `text` fits both `MAX_CLIPBOARD_TEXT_BYTES` and the 128 KiB
/// JSON wire frame limit (`MAX_FRAME_BYTES`) even after JSON string escaping.
pub fn clipboard_text_fits_frame(text: &str) -> bool {
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return false;
    }
    // Worst-case JSON escaping expands each byte by at most 6x (`\u00XX`), plus
    // envelope metadata (< 512 bytes). Fast-path small payloads without allocating.
    const FAST_SAFE_BYTES: usize = (MAX_FRAME_BYTES - 1024) / 6;
    if text.len() <= FAST_SAFE_BYTES {
        return true;
    }
    serde_json::to_vec(text).is_ok_and(|encoded| encoded.len() + 1024 <= MAX_FRAME_BYTES)
}

/// Returns whether a concrete `ClipboardUpdate` encodes within `MAX_FRAME_BYTES`.
pub fn clipboard_update_fits_frame(update: &ClipboardUpdate) -> bool {
    if update.text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return false;
    }
    const FAST_SAFE_BYTES: usize = (MAX_FRAME_BYTES - 1024) / 6;
    if update.text.len() <= FAST_SAFE_BYTES && update.update_id.len() + update.source_device_id.len() <= 256 {
        return true;
    }
    encode_frame(&WireMessage::v1(MessageBody::ClipboardUpdate(
        update.clone(),
    )))
    .is_ok()
}

pub fn encode_frame(msg: &WireMessage) -> Result<Vec<u8>, FrameError> {
    msg.validate().map_err(FrameError::Validation)?;
    let payload = serde_json::to_vec(msg)?;
    if payload.is_empty() {
        return Err(FrameError::EmptyFrame);
    }
    if payload.len() > MAX_FRAME_BYTES {
        return Err(FrameError::PayloadTooLarge {
            size: payload.len(),
            max: MAX_FRAME_BYTES,
        });
    }

    let len = payload.len() as u32;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

pub fn decode_frame(frame: &[u8]) -> Result<WireMessage, FrameError> {
    if frame.len() < 4 {
        return Err(FrameError::Incomplete);
    }
    let len = u32::from_be_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    if len == 0 {
        return Err(FrameError::EmptyFrame);
    }
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::PayloadTooLarge {
            size: len,
            max: MAX_FRAME_BYTES,
        });
    }
    if frame.len() < 4 + len {
        return Err(FrameError::Incomplete);
    }
    let msg: WireMessage = serde_json::from_slice(&frame[4..4 + len])?;
    msg.validate().map_err(FrameError::Validation)?;
    Ok(msg)
}

pub async fn write_message<W>(writer: &mut W, msg: &WireMessage) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
{
    let frame = encode_frame(msg)?;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_message<R>(reader: &mut R) -> Result<Option<WireMessage>, FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(FrameError::Io(e)),
    }

    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 {
        return Err(FrameError::EmptyFrame);
    }
    if len > MAX_FRAME_BYTES {
        return Err(FrameError::PayloadTooLarge {
            size: len,
            max: MAX_FRAME_BYTES,
        });
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    let msg: WireMessage = serde_json::from_slice(&payload)?;
    msg.validate().map_err(FrameError::Validation)?;
    Ok(Some(msg))
}

/// Keep this future pinned across select! iterations. A heartbeat, control
/// command or outbound input can arrive midway through a stream frame.
pub async fn read_next<R: AsyncRead + Unpin>(
    mut reader: R,
) -> (R, Result<Option<WireMessage>, FrameError>) {
    let result = read_message(&mut reader).await;
    (reader, result)
}
