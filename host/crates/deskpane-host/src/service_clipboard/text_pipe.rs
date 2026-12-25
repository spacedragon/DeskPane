//! The service's text offer and its one-byte reply. Also built for in-memory
//! tests on platforms without Windows named pipes.
use super::ServiceClipboard;
use std::{future::poll_fn, io, pin::Pin, task::Poll};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

impl ServiceClipboard {
    pub(crate) async fn exchange_text_write(
        &self,
        pipe: &mut (impl AsyncReadExt + AsyncWriteExt + Unpin),
    ) -> io::Result<u64> {
        // change() clears pending under this same lock. Never pair an old
        // poll's id with a new grant's request, or claim just for taking it.
        let (id, pending) = {
            let mut state = self.state.lock().unwrap();
            let id = self.active_generation(&state);
            let pending = state.pending.take()
                .filter(|p| id != 0 && !p.write.result.is_closed());
            (id, pending)
        };
        pipe.write_u64(id).await?;
        let Some(pending) = pending.filter(|p| id == self.generation() && !p.write.result.is_closed())
        else {
            pipe.write_u32(u32::MAX).await?;
            pipe.read_u8().await?;
            return Ok(id);
        };

        // write_at validated the text. A positive length alone cannot be
        // applied (the tray uses read_exact). Zero is itself a complete copy.
        let text = pending.write.text.as_bytes();
        let mut bytes: &[u8] = if text.is_empty() {
            &[0; 4]
        } else {
            pipe.write_u32(text.len() as u32).await?;
            text
        };
        let mut started = false;
        while !bytes.is_empty() {
            let n = poll_fn(|cx| {
                {
                    let state = self.state.lock().unwrap();
                    if id != self.active_generation(&state)
                        || pending.write.result.is_closed()
                        || (!started && !pending.claim.try_claim())
                    {
                        // Abort this single-use pipe. A sentinel after a
                        // length would be interpreted as part of the text.
                        return Poll::Ready(Err(io::ErrorKind::ConnectionAborted.into()));
                    }
                }
                let result = Pin::new(&mut *pipe).poll_write(cx, bytes);
                // Pending and Ok(0) guarantee no bytes accepted by this poll.
                // Never undo a partial write or infer refusal from an error.
                if !started && matches!(result, Poll::Pending | Poll::Ready(Ok(0))) {
                    pending.claim.release();
                }
                result
            })
            .await?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            started = true;
            bytes = &bytes[n..];
        }
        let applied = pipe.read_u8().await? == 1;
        let _ = pending.write.result.send(applied && id == self.generation());
        Ok(id)
    }
}
