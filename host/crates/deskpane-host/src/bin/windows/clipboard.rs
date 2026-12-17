use super::*;
use deskpane_host::service_clipboard::ServiceClipboard;
use deskpane_protocol::MAX_CLIPBOARD_TEXT_BYTES;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::NamedPipeServer;
use windows_sys::Win32::System::{DataExchange::*, Memory::*};

// One short transaction per poll on its own authenticated pipe. The sentinel
// distinguishes "no change" from copying empty text.
async fn send(pipe: &mut (impl AsyncWriteExt + Unpin), text: Option<&str>) -> Result<()> {
    match text {
        None => pipe.write_u32(u32::MAX).await,
        Some(s) if s.len() <= MAX_CLIPBOARD_TEXT_BYTES && !s.contains('\0') => {
            pipe.write_u32(s.len() as _).await?;
            pipe.write_all(s.as_bytes()).await
        }
        _ => Err(denied()),
    }
}

async fn receive(pipe: &mut (impl AsyncReadExt + Unpin)) -> Result<Option<String>> {
    let size = pipe.read_u32().await?;
    if size == u32::MAX {
        return Ok(None);
    }
    if size as usize > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(denied());
    }
    let mut bytes = vec![0; size as usize];
    pipe.read_exact(&mut bytes).await?;
    if bytes.contains(&0) {
        return Err(denied());
    }
    Ok(Some(String::from_utf8(bytes).map_err(|_| denied())?))
}

pub async fn exchange(pipe: &mut NamedPipeServer, relay: &ServiceClipboard) -> Result<()> {
    let id = relay.generation();
    let write = relay.take_write();
    pipe.write_u64(id).await?;
    let valid = id != 0 && relay.generation() == id;
    let write = write.filter(|w| valid && !w.result.is_closed());
    send(pipe, write.as_ref().map(|w| w.text.as_str())).await?;
    let applied = pipe.read_u8().await? == 1;
    if let Some(write) = write {
        let _ = write.result.send(applied && id == relay.generation());
    }
    if let Some(text) = receive(pipe).await? {
        relay.publish(id, text);
    }
    pipe.write_u8(1).await
}

unsafe fn read_text(hwnd: HWND) -> Result<Option<String>> {
    checked(OpenClipboard(hwnd))?;
    let text = (|| {
        if !ordinary() || GetClipboardOwner() == hwnd {
            return None;
        }
        let mem = GetClipboardData(13); // CF_UNICODETEXT
        if mem.is_null() {
            return None;
        }
        let units = (GlobalSize(mem) / 2).min(MAX_CLIPBOARD_TEXT_BYTES + 1);
        if units == 0 {
            return None;
        }
        let ptr = GlobalLock(mem);
        if ptr.is_null() {
            return None;
        }
        let words = std::slice::from_raw_parts(ptr.cast::<u16>(), units);
        let text = words
            .iter()
            .position(|&c| c == 0)
            .and_then(|n| String::from_utf16(&words[..n]).ok());
        GlobalUnlock(mem);
        text.filter(|s| s.len() <= MAX_CLIPBOARD_TEXT_BYTES && ordinary())
    })();
    CloseClipboard();
    Ok(text)
}

async fn poll(hwnd: HWND, baseline: &mut (u64, u32)) -> Result<()> {
    let mut pipe = connect(Channel::Clipboard)?;
    let command = serde_json::to_vec(&Request::Clipboard {})?;
    pipe.write_u16(command.len() as _).await?;
    pipe.write_all(&command).await?;
    let id = pipe.read_u64().await?;
    let remote = receive(&mut pipe).await?;
    let mut applied = false;
    let mut local = None;
    if id == 0 || !ordinary() {
        *baseline = (0, 0);
    } else {
        unsafe {
            let seq = GetClipboardSequenceNumber();
            if let Some(text) = remote {
                applied = ui::copy(hwnd, text).is_ok();
                *baseline = (id, GetClipboardSequenceNumber());
            } else if baseline.0 != id || baseline.1 == 0 {
                *baseline = (id, seq);
            } else if seq != baseline.1 {
                local = read_text(hwnd)?;
                *baseline = (id, seq);
            }
        }
    }
    pipe.write_u8(u8::from(applied)).await?;
    if !ordinary() {
        local = None;
        *baseline = (0, 0);
    }
    send(&mut pipe, local.as_deref()).await?;
    pipe.read_u8().await.map(|_| ())
}

/// This thread belongs to the interactive user process. In particular the
/// SYSTEM agent never renders or parses Win32 clipboard handles.
pub fn start(hwnd: HWND) {
    let window = hwnd as usize;
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async {
            let hwnd = window as HWND;
            let mut baseline = (0, 0);
            while unsafe { IsWindow(hwnd) != 0 } {
                let result =
                    tokio::time::timeout(Duration::from_millis(400), poll(hwnd, &mut baseline))
                        .await;
                let ms = if matches!(result, Ok(Ok(()))) {
                    120
                } else {
                    baseline = (0, 0);
                    350
                };
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        });
    });
}
