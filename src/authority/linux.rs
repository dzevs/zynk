use super::native::{self, Snapshot};
use std::{
    fs,
    io::{self, Read},
    os::{fd::AsRawFd, unix::ffi::OsStrExt},
    path::Path,
};
use tokio::net::UnixStream;

#[cfg(test)]
mod listener_tests;

const MAX_UNIX_TABLE: u64 = 4 * 1024 * 1024;
const MAX_FDS: usize = 4096;

fn custody_error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

fn listening_inode(table: &[u8], path: &Path) -> io::Result<u64> {
    let malformed = || custody_error("invalid kernel Unix socket table");
    let mut rows = table.split(|b| *b == b'\n');
    let header = rows.next().ok_or_else(malformed)?;
    if header
        .split(|b| b.is_ascii_whitespace())
        .filter(|field| !field.is_empty())
        .ne([
            b"Num".as_slice(),
            b"RefCount",
            b"Protocol",
            b"Flags",
            b"Type",
            b"St",
            b"Inode",
            b"Path",
        ])
    {
        return Err(malformed());
    }
    let mut inode = None;
    for line in rows.filter(|line| !line.is_empty()) {
        let mut rest = line;
        let mut columns = [&[][..]; 7];
        // Split the fixed columns only: the last field is the original Unix
        // path, including embedded spaces and without Unicode conversion.
        for column in &mut columns {
            rest = rest.trim_ascii_start();
            let end = rest
                .iter()
                .position(u8::is_ascii_whitespace)
                .unwrap_or(rest.len());
            if end == 0 {
                return Err(malformed());
            }
            (*column, rest) = rest.split_at(end);
        }
        if rest.trim_ascii_start() != path.as_os_str().as_bytes() || columns[4] != b"0001" {
            continue;
        }
        // AF_UNIX reports __SO_ACCEPTCON in Flags for listening streams.
        let flags = std::str::from_utf8(columns[3])
            .ok()
            .and_then(|f| u32::from_str_radix(f, 16).ok())
            .ok_or_else(malformed)?;
        if flags & 0x0001_0000 == 0 {
            continue;
        }
        if columns[5] != b"01" {
            return Err(malformed());
        }
        let found = std::str::from_utf8(columns[6])
            .ok()
            .and_then(|i| i.parse::<u64>().ok())
            .filter(|i| *i != 0)
            .ok_or_else(malformed)?;
        if inode.replace(found).is_some() {
            return Err(custody_error("ambiguous listening Unix socket inode"));
        }
    }
    inode.ok_or_else(|| custody_error("primary Unix listener is absent from the kernel table"))
}

fn listener_peer_is_valid(peer: Snapshot, server: Snapshot, uid: u32) -> bool {
    uid != 0
        && peer.uid == uid
        && server.uid == uid
        && (peer == server
            || (peer.principal.pid == server.parent
                && peer.principal.start_time < server.principal.start_time))
}

pub(crate) fn rex_listener_peer(
    stream: &UnixStream,
    path: &Path,
    server: Snapshot,
) -> io::Result<Snapshot> {
    if !path.is_absolute() || stream.peer_addr()?.as_pathname() != Some(path) {
        return Err(custody_error(
            "connected path is not Rex's primary Unix listener",
        ));
    }
    let peer = kernel_peer(stream)?;
    if !listener_peer_is_valid(peer, server, unsafe { libc::geteuid() }) {
        return Err(custody_error(
            "Rex kernel peer is neither its server nor its older native parent",
        ));
    }
    let inode = kernel_listener_inode(path)?;
    require_listener_fd(server.principal.pid, inode)?;
    if native::snapshot(server.principal.pid) != Some(server)
        || native::snapshot(peer.principal.pid) != Some(peer)
    {
        return Err(custody_error(
            "Rex or its listener peer changed during custody inspection",
        ));
    }
    Ok(peer)
}

fn kernel_listener_inode(path: &Path) -> io::Result<u64> {
    let mut table = Vec::new();
    fs::File::open("/proc/net/unix")?
        .take(MAX_UNIX_TABLE + 1)
        .read_to_end(&mut table)?;
    if table.len() as u64 > MAX_UNIX_TABLE {
        return Err(custody_error(
            "kernel Unix socket table exceeds the custody budget",
        ));
    }
    listening_inode(&table, path)
}

fn require_listener_fd(pid: u32, inode: u64) -> io::Result<()> {
    let expected = format!("socket:[{inode}]");
    for (index, entry) in fs::read_dir(format!("/proc/{pid}/fd"))?.enumerate() {
        if index == MAX_FDS {
            return Err(custody_error(
                "Rex descriptor scan exceeds the custody budget",
            ));
        }
        if fs::read_link(entry?.path())?.as_os_str() == expected.as_str() {
            return Ok(());
        }
    }
    Err(custody_error(
        "authenticated Rex process does not hold its primary listener inode",
    ))
}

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
