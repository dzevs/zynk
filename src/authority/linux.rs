use super::native::{self, Snapshot};
use std::{io, os::fd::AsRawFd};

pub(super) fn kernel_peer(stream: &tokio::net::UnixStream) -> io::Result<Snapshot> {
    let mut value = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            value.as_mut_ptr().cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != std::mem::size_of::<libc::ucred>() {
        return Err(io::Error::other("short kernel peer record"));
    }
    let peer = unsafe { value.assume_init() };
    let pid = u32::try_from(peer.pid).map_err(io::Error::other)?;
    native::snapshot(pid)
        .filter(|fact| {
            fact.uid == peer.uid && peer.uid != 0 && peer.uid == unsafe { libc::geteuid() }
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "kernel peer is foreign or no longer provable",
            )
        })
}
