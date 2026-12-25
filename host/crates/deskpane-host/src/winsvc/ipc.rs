use super::*;
use std::os::windows::io::AsRawHandle;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{NamedPipeServer, ServerOptions},
    time::timeout,
};
use windows_sys::Win32::System::Pipes::*;

pub(super) fn listen(id: u32, channel: Channel, first: bool) -> Result<NamedPipeServer> {
    // GR plus FILE_WRITE_DATA only. GENERIC_WRITE includes CREATE_PIPE_INSTANCE.
    let acl = Descriptor::new(if channel == Channel::Admin {
        "O:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;BA)"
    } else {
        "O:SYD:P(A;;GA;;;SY)(A;;0x12008b;;;IU)(A;;0x12008b;;;BA)"
    })?;
    // Images move in large blocks. Everything else is short.
    let (input, output) = if channel == Channel::ClipboardImage {
        (clipboard::IMAGE_PIPE_BUFFER, clipboard::IMAGE_PIPE_BUFFER)
    } else {
        (MAX_REQUEST, MAX_REPLY)
    };
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .in_buffer_size(input as _)
            .out_buffer_size(output as _)
            .create_with_security_attributes_raw(
                pipe_name(id, channel),
                std::ptr::from_mut(&mut acl.attributes()).cast(),
            )
    }
}

pub(super) fn logon(token: HANDLE) -> Result<(i32, u32)> {
    unsafe {
        let mut stats: TOKEN_STATISTICS = zeroed();
        let mut size = 0;
        checked(GetTokenInformation(
            token,
            TokenStatistics,
            std::ptr::from_mut(&mut stats).cast(),
            size_of_val(&stats) as _,
            &mut size,
        ))?;
        Ok((
            stats.AuthenticationId.HighPart,
            stats.AuthenticationId.LowPart,
        ))
    }
}

// No await, IPC or filesystem work while impersonating the pipe writer.
pub(super) fn caller(pipe: HANDLE, require_user: bool) -> Result<(u32, bool)> {
    unsafe {
        let mut peer = 0;
        checked(GetNamedPipeClientSessionId(pipe, &mut peer))?;
        checked(ImpersonateNamedPipeClient(pipe))?;
        let mut token = null_mut();
        let opened = checked(OpenThreadToken(
            GetCurrentThread(),
            TOKEN_QUERY,
            1,
            &mut token,
        ));
        if RevertToSelf() == 0 {
            std::process::abort();
        }
        opened?;
        // SECURITY_IDENTIFICATION permits querying the peer token, not
        // reopening it implicitly under that identity. Check only the captured
        // token after reverting. Never let a null handle select SYSTEM.
        let token = Handle::new(token)?;
        let elevated = administrator_member(token.0);
        if require_user || !elevated {
            let mut user = null_mut();
            checked(WTSQueryUserToken(peer, &mut user))?;
            let user = Handle(user);
            if logon(token.0)? != logon(user.0)? {
                return Err(denied());
            }
        }
        Ok((peer, elevated))
    }
}

async fn exchange(
    mut pipe: NamedPipeServer,
    id: u32,
    channel: Channel,
    host: &crate::local::LocalHost,
) -> Result<()> {
    let len = pipe.read_u16().await? as usize;
    if len > MAX_REQUEST {
        return Err(denied());
    }
    let mut bytes = vec![0; len];
    pipe.read_exact(&mut bytes).await?;
    let (peer, elevated) = caller(pipe.as_raw_handle(), false)?;
    let active = (unsafe { WTSGetActiveConsoleSessionId() } == id).then_some(id);
    let request = authorize(&bytes, channel, active, peer, elevated).ok_or_else(denied)?;
    if let Request::Clipboard {} = request {
        let relay = host.runtime.service_clipboard.as_ref().ok_or_else(denied)?;
        return clipboard::exchange(&mut pipe, relay).await;
    }
    if let Request::ClipboardImage {} = request {
        let relay = host.runtime.service_clipboard.as_ref().ok_or_else(denied)?;
        return clipboard::exchange_image(&mut pipe, relay).await;
    }
    let response = host.apply(request).await?;
    let bytes = serde_json::to_vec(&response)?;
    if bytes.len() > MAX_REPLY {
        return Err(denied());
    }
    pipe.write_u16(bytes.len() as _).await?;
    pipe.write_all(&bytes).await?;
    // Keep the pipe open until the overlapped response has been consumed.
    let _ = pipe.read_u8().await;
    Ok(())
}

pub async fn serve(
    id: u32,
    channel: Channel,
    host: &crate::local::LocalHost,
) -> Result<()> {
    let mut pipe = listen(id, channel, true)?;
    loop {
        pipe.connect().await?;
        let next = listen(id, channel, false)?;
        // Converting and passing on one image takes longer than anything else.
        let limit = if channel == Channel::ClipboardImage {
            clipboard::IMAGE_EXCHANGE_LIMIT
        } else {
            Duration::from_secs(1)
        };
        let _ = timeout(limit, exchange(pipe, id, channel, host)).await;
        pipe = next;
    }
}
