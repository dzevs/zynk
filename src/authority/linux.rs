use super::native::{self, Snapshot};
use std::{
    fs,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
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
    require_listener_fd_in(
        fs::read_dir(format!("/proc/{pid}/fd"))?.map(|entry| entry.map(|entry| entry.path())),
        inode,
        |path| fs::read_link(path),
    )
}

fn require_listener_fd_in(
    entries: impl IntoIterator<Item = io::Result<PathBuf>>,
    inode: u64,
    mut read_link: impl FnMut(&Path) -> io::Result<PathBuf>,
) -> io::Result<()> {
    let expected = format!("socket:[{inode}]");
    for (index, entry) in entries.into_iter().enumerate() {
        if index == MAX_FDS {
            return Err(custody_error(
                "Rex descriptor scan exceeds the custody budget",
            ));
        }
        let path = match entry {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let target = match read_link(&path) {
            Ok(target) => target,
            // A client may close an unrelated descriptor after readdir.
            // Only a live matching listener can satisfy this proof.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if target.as_os_str() == expected.as_str() {
            return Ok(());
        }
    }
    Err(custody_error(
        "authenticated Rex process does not hold its primary listener inode",
    ))
}

pub(super) fn kernel_peer(stream: &tokio::net::UnixStream) -> io::Result<Snapshot> {
    kernel_peer_with(stream, native::snapshot)
}

pub(super) struct PinnedPeer {
    snapshot: Snapshot,
    pidfd: OwnedFd,
}

impl PinnedPeer {
    pub(super) fn capture(stream: &UnixStream) -> io::Result<Self> {
        let mut fd: libc::c_int = -1;
        let mut size = std::mem::size_of_val(&fd) as libc::socklen_t;
        // Unlike pidfd_open on a numeric PID, the socket supplies the
        // original connector's process, even if it exited before accept.
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&mut fd as *mut libc::c_int).cast(),
                &mut size,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if fd < 0 {
            return Err(custody_error("kernel returned no peer process descriptor"));
        }
        // getsockopt returned ownership of this descriptor.
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd) };
        if size as usize != std::mem::size_of_val(&fd) || !Self::live_fd(&pidfd) {
            return Err(custody_error("Unix peer process exited before capture"));
        }
        let snapshot = kernel_peer(stream)?;
        let peer = Self { snapshot, pidfd };
        peer.current()
            .ok_or_else(|| custody_error("Unix peer changed during capture"))?;
        Ok(peer)
    }

    fn live_fd(fd: &OwnedFd) -> bool {
        let mut poll = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut poll, 1, 0) == 0 }
    }

    pub(super) fn current(&self) -> Option<Snapshot> {
        self.current_with(native::snapshot)
    }

    fn current_with(&self, inspect: impl FnOnce(u32) -> Option<Snapshot>) -> Option<Snapshot> {
        (Self::live_fd(&self.pidfd)
            && inspect(self.snapshot.principal.pid) == Some(self.snapshot)
            && Self::live_fd(&self.pidfd))
        .then_some(self.snapshot)
    }
}

fn kernel_peer_with(
    stream: &UnixStream,
    inspect: impl FnOnce(u32) -> Option<Snapshot>,
) -> io::Result<Snapshot> {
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
    inspect(pid)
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

#[cfg(test)]
#[tokio::test]
async fn g2_b1_accepted_connection_never_adopts_a_different_process_birth() {
    let (_peer, accepted) = UnixStream::pair().unwrap();
    let peer = PinnedPeer::capture(&accepted).unwrap();
    let initial = peer.current().unwrap();
    let mut changed = initial;
    changed.principal.start_time += 1;
    let later = peer.current_with(|_| Some(changed));
    assert!(
        later.is_none(),
        "the old connection adopted a different process birth"
    );
    assert!(peer.current_with(|_| None).is_none());
    assert_eq!(peer.current(), Some(initial));
}

#[cfg(test)]
#[tokio::test]
async fn g2_delta_t1_pidfd_refuses_exited_connector_even_while_socket_survives() {
    use std::{
        mem::{offset_of, zeroed},
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };
    let temp = crate::test_support::TestTempDir::new();
    let path = temp.path().join("peer.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    let client = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut address: libc::sockaddr_un = unsafe { zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let path = path.as_os_str().as_bytes();
    assert!(path.len() < address.sun_path.len());
    for (to, &from) in address.sun_path.iter_mut().zip(path) {
        *to = from as libc::c_char;
    }
    let size = (offset_of!(libc::sockaddr_un, sun_path) + path.len() + 1) as libc::socklen_t;
    let mut child = unsafe {
        // Only the child connects; the parent retains the same open socket.
        Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .pre_exec(move || {
                if libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), size) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            })
            .spawn()
    }
    .unwrap();
    let captured = async {
        let (accepted, _) = listener.accept().await?;
        Ok::<_, io::Error>((PinnedPeer::capture(&accepted)?, accepted))
    };
    let pinned = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        captured
            .await
            .map(|(peer, stream)| (peer.current(), peer, stream))
    })
    .await;
    let pid = child.id();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let (initial, peer, accepted) = pinned.unwrap().unwrap();
    let initial = initial.expect("owned live connector pinned at accept");
    assert_eq!(initial.principal.pid, pid);
    let mut client = std::os::unix::net::UnixStream::from(client);
    std::io::Write::write_all(&mut client, b"x").unwrap();
    let mut byte = [0];
    use tokio::io::AsyncReadExt;
    let mut accepted = accepted;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        accepted.read_exact(&mut byte),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(byte, *b"x");
    assert!(
        peer.current_with(|_| Some(initial)).is_none(),
        "dead connector's pidfd must veto a matching numeric observation"
    );
}
