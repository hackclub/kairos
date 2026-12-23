//! The processes connected to the desktop's Wayland socket, asked of the kernel the way `ss -xp` does.

use std::collections::HashSet;
use std::fs;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const SOCK_DIAG_BY_FAMILY: u16 = 20;
const SHOW_NAME: u32 = 1;
const SHOW_PEER: u32 = 4;
const ATTR_NAME: u16 = 0;
const ATTR_PEER: u16 = 2;
const HEADER: usize = size_of::<libc::nlmsghdr>();
// `struct unix_diag_msg` in linux/unix_diag.h.
const MESSAGE: usize = 16;

/// None when the kernel can't be asked (no unix_diag, or a sandbox).
pub fn connected_to(socket: &Path) -> Option<HashSet<u32>> {
    let ends = peers(&dump().ok()?, socket.as_os_str().as_bytes());
    if ends.is_empty() {
        return None;
    }
    let holds = |pid: u32| {
        fs::read_dir(format!("/proc/{pid}/fd")).into_iter().flatten().flatten().any(|fd| {
            let link = fs::read_link(fd.path()).ok();
            let inode = link.as_deref().and_then(Path::to_str).and_then(|l| l.strip_prefix("socket:[")?.strip_suffix(']')?.parse::<u32>().ok());
            inode.is_some_and(|i| ends.contains(&i))
        })
    };
    let pids = fs::read_dir("/proc").ok()?.flatten().filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok());
    Some(pids.filter(|&pid| holds(pid)).collect())
}

fn dump() -> std::io::Result<Vec<u8>> {
    // SAFETY: a plain socket call, and the descriptor it returns is owned by nothing else.
    let sock = unsafe {
        let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_SOCK_DIAG);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    let wait = libc::timeval { tv_sec: 2, tv_usec: 0 };
    // SAFETY: the pointer and length describe `wait`.
    unsafe {
        libc::setsockopt(sock.as_raw_fd(), libc::SOL_SOCKET, libc::SO_RCVTIMEO, std::ptr::from_ref(&wait).cast(), size_of::<libc::timeval>() as u32);
    }
    let mut request = Vec::with_capacity(HEADER + 24);
    request.extend((HEADER as u32 + 24).to_ne_bytes());
    request.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request.extend(((libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16).to_ne_bytes());
    request.extend([0; 8]);
    request.extend([libc::AF_UNIX as u8, 0, 0, 0]);
    for field in [u32::MAX, 0, SHOW_NAME | SHOW_PEER, 0, 0] {
        request.extend(field.to_ne_bytes());
    }
    // SAFETY: the pointer and length describe `request`.
    if unsafe { libc::send(sock.as_raw_fd(), request.as_ptr().cast(), request.len(), 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (mut all, mut buf) = (Vec::new(), vec![0u8; 64 * 1024]);
    loop {
        // SAFETY: the pointer and length describe `buf`.
        let n = unsafe { libc::recv(sock.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        let Ok(n) = usize::try_from(n) else { return Err(std::io::Error::last_os_error()) };
        for (kind, _) in messages(&buf[..n]) {
            if kind == libc::NLMSG_ERROR as u16 {
                return Err(std::io::Error::other("the kernel refused"));
            }
            if kind == libc::NLMSG_DONE as u16 {
                return Ok(all);
            }
        }
        if n == 0 {
            return Ok(all);
        }
        all.extend_from_slice(&buf[..n]);
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn messages(mut bytes: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    while let (Some(len), Some(kind)) = (u32_at(bytes, 0).map(|n| n as usize), u16_at(bytes, 4)) {
        let Some(body) = bytes.get(HEADER..len) else { break };
        out.push((kind, body));
        bytes = bytes.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    out
}

/// The other end of every connection to `path`.
fn peers(dump: &[u8], path: &[u8]) -> HashSet<u32> {
    let mut out = HashSet::new();
    for (kind, body) in messages(dump) {
        if kind != SOCK_DIAG_BY_FAMILY {
            continue;
        }
        let (mut attrs, mut named, mut peer) = (body.get(MESSAGE..).unwrap_or_default(), false, None);
        while let (Some(len), Some(attr)) = (u16_at(attrs, 0).map(usize::from), u16_at(attrs, 2)) {
            let Some(value) = attrs.get(4..len) else { break };
            match attr {
                ATTR_NAME => named = value.strip_suffix(&[0]).unwrap_or(value) == path,
                ATTR_PEER => peer = u32_at(value, 0),
                _ => {}
            }
            attrs = attrs.get(len.next_multiple_of(4)..).unwrap_or_default();
        }
        if named {
            out.extend(peer.filter(|p| *p != 0));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::{UnixListener, UnixStream};

    use super::*;

    #[test]
    fn the_process_at_the_other_end_of_a_socket_is_found() {
        let dir = std::env::temp_dir().join(format!("kairos-clients-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (path, other) = (dir.join("wayland-9"), dir.join("wayland-8"));
        let _ = (fs::remove_file(&path), fs::remove_file(&other));
        let (listener, _nobody) = (UnixListener::bind(&path).unwrap(), UnixListener::bind(&other).unwrap());
        let _client = UnixStream::connect(&path).unwrap();
        let _server = listener.accept().unwrap();
        assert_eq!(connected_to(&path), Some(HashSet::from([std::process::id()])));
        assert_eq!(connected_to(&other), None, "a socket nobody is connected to says nothing");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cut_off_answer_is_not_read_past_its_end() {
        let mut b = Vec::new();
        b.extend(200u32.to_ne_bytes());
        b.extend(SOCK_DIAG_BY_FAMILY.to_ne_bytes());
        b.extend([0; 30]);
        assert!(peers(&b, b"/x").is_empty());
        assert!(peers(&[], b"/x").is_empty());
    }
}
