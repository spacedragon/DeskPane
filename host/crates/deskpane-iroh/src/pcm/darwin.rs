//! Read the kernel's route for this exact destination. A live, selected
//! QUIC peer must also have a cloned host route with link-layer information.
//! No ARP table dump, hardware address, shell process or route changes.
use libc::*;
use std::sync::atomic::{AtomicI32, Ordering};
use std::{
    mem::{size_of, zeroed},
    net::SocketAddr,
    os::fd::{FromRawFd, OwnedFd},
    ptr,
};

fn eligible(flags: i32, neighbor: bool) -> bool {
    let required = if neighbor {
        RTF_UP | RTF_HOST | RTF_LLINFO | RTF_WASCLONED
    } else {
        RTF_UP
    };
    flags & required == required && flags & (RTF_GATEWAY | RTF_REJECT | RTF_BLACKHOLE) == 0
}

pub(super) fn physical_route(peer: SocketAddr, index: u32, name: &str, neighbor: bool) -> bool {
    if name
        .strip_prefix("en")
        .is_none_or(|n| n.parse::<u32>().is_err())
    {
        return false;
    }
    static SEQUENCE: AtomicI32 = AtomicI32::new(1);
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut data = [0u8; 2048];
    let start = size_of::<rt_msghdr>();
    // Darwin route messages are packed on 4-byte boundaries. Unaligned
    // reads/writes avoid assuming the alignment of this byte buffer.
    unsafe {
        let fd = socket(PF_ROUTE, SOCK_RAW, 0);
        if fd < 0 {
            return false;
        }
        let _owned = OwnedFd::from_raw_fd(fd);
        let dest = data.as_mut_ptr().add(start);
        let size = match peer {
            SocketAddr::V4(sa) => {
                let mut addr: sockaddr_in = zeroed();
                addr.sin_len = size_of::<sockaddr_in>() as u8;
                addr.sin_family = AF_INET as u8;
                addr.sin_addr.s_addr = u32::from_ne_bytes(sa.ip().octets());
                ptr::write_unaligned(dest.cast(), addr);
                size_of::<sockaddr_in>()
            }
            SocketAddr::V6(sa) => {
                let mut addr: sockaddr_in6 = zeroed();
                addr.sin6_len = size_of::<sockaddr_in6>() as u8;
                addr.sin6_family = AF_INET6 as u8;
                addr.sin6_addr.s6_addr = sa.ip().octets();
                addr.sin6_scope_id = sa.scope_id();
                ptr::write_unaligned(dest.cast(), addr);
                size_of::<sockaddr_in6>()
            }
        };
        let mut msg: rt_msghdr = zeroed();
        msg.rtm_msglen = (start + size) as u16;
        msg.rtm_version = RTM_VERSION as u8;
        msg.rtm_type = RTM_GET as u8;
        msg.rtm_seq = seq;
        msg.rtm_addrs = RTA_DST;
        ptr::write_unaligned(data.as_mut_ptr().cast(), msg);
        let len = start + size;
        if write(fd, data.as_ptr().cast(), len) != len as isize {
            return false;
        }
        for _ in 0..8 {
            let mut p = pollfd {
                fd,
                events: POLLIN,
                revents: 0,
            };
            if poll(&mut p, 1, 15) != 1 {
                return false;
            }
            let n = recv(fd, data.as_mut_ptr().cast(), data.len(), MSG_DONTWAIT);
            if n < start as isize {
                return false;
            }
            let r: rt_msghdr = ptr::read_unaligned(data.as_ptr().cast());
            if r.rtm_pid != getpid() || r.rtm_seq != seq || r.rtm_type != RTM_GET as u8 {
                continue;
            }
            if r.rtm_errno != 0
                || r.rtm_version != RTM_VERSION as u8
                || u32::from(r.rtm_index) != index
                || r.rtm_msglen as isize != n
                || !eligible(r.rtm_flags, neighbor)
            {
                return false;
            }
            if !neighbor {
                return true;
            }
            if r.rtm_addrs & (RTA_DST | RTA_GATEWAY) != RTA_DST | RTA_GATEWAY || n as usize <= start
            {
                return false;
            }
            let gateway = start + usize::from(data[start]).next_multiple_of(4);
            return link(&data[..n as usize], gateway, index);
        }
    }
    false
}

// Check AF_LINK, interface and resolved address length only. macOS can
// redact the address bytes even for a resolved, live neighbor.
fn link(data: &[u8], offset: usize, index: u32) -> bool {
    let Some(s) = data.get(offset..).filter(|s| s.len() >= 8) else {
        return false;
    };
    let len = usize::from(s[0]);
    len <= s.len()
        && len >= 8 + usize::from(s[5]) + 6
        && s[1] == AF_LINK as u8
        && u32::from(u16::from_ne_bytes([s[2], s[3]])) == index
        && s[6] == 6
}

#[test]
fn requires_direct_resolved_neighbor() {
    let flags = RTF_UP | RTF_HOST | RTF_LLINFO | RTF_WASCLONED;
    assert!(eligible(flags, true));
    assert!(!eligible(flags | RTF_GATEWAY, true));
    assert!(!eligible(flags & !RTF_LLINFO, true));
    let mut bytes = [14, AF_LINK as u8, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0];
    assert!(link(&bytes, 0, 1));
    assert!(!link(&bytes, 0, 2));
    assert!(!link(&bytes[..8], 0, 1));
    bytes[6] = 0;
    assert!(!link(&bytes, 0, 1));
}
