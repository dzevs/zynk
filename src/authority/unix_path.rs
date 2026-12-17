//! Race-resistant ownership and inode checks shared by local Unix clients and Rex carriers.
use std::{
    ffi::CString,
    fs::{File, Metadata},
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path},
};

pub(crate) struct CheckedPath {
    directories: Vec<(File, (u64, u64))>,
    socket: (libc::dev_t, libc::ino_t),
    #[cfg(test)]
    verify_cost: Option<std::time::Duration>,
}

impl CheckedPath {
    #[cfg(test)]
    pub(crate) fn fixture_verify_cost(&mut self, cost: std::time::Duration) {
        self.verify_cost = Some(cost);
    }

    #[cfg(test)]
    pub(crate) fn contains_directory(&self, expected: (u64, u64)) -> bool {
        self.directories.iter().any(|(_, inode)| *inode == expected)
    }

    pub(crate) fn verify(&self, path: &Path, uid: u32) -> io::Result<()> {
        let current = inspect(path, uid)?;
        if !self.same_path(&current) {
            return Err(invalid(
                "v4 socket or its directory changed while connecting",
            ));
        }
        #[cfg(test)]
        if let Some(cost) = self.verify_cost {
            use futures_util::FutureExt;
            // The clock advances on the first poll. Drop the scheduler yield
            // to model synchronous verification finishing at the later time.
            let _ = tokio::time::advance(cost).now_or_never();
        }
        Ok(())
    }

    pub(crate) fn same_path(&self, other: &Self) -> bool {
        self.socket == other.socket
            && self
                .directories
                .iter()
                .map(|(_, id)| id)
                .eq(other.directories.iter().map(|(_, id)| id))
    }
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

pub(crate) fn inspect(path: &Path, uid: u32) -> io::Result<CheckedPath> {
    inspect_with_owner(path, uid, MetadataExt::uid)
}

pub(crate) fn inspect_with_owner(
    path: &Path,
    uid: u32,
    directory_owner: impl Fn(&Metadata) -> u32,
) -> io::Result<CheckedPath> {
    let (directories, name) = private_directory_chain(path, uid, directory_owner)?;
    let (parent, _) = directories
        .last()
        .ok_or_else(|| invalid("missing v4 socket parent"))?;
    let leaf = stat_at(parent, &name)?;
    if leaf.st_mode & libc::S_IFMT != libc::S_IFSOCK
        || leaf.st_uid != uid
        || leaf.st_mode & 0o7777 != 0o600
    {
        return Err(invalid(
            "v4 socket must be owned by this user, non-symlink and mode 0600",
        ));
    }
    Ok(CheckedPath {
        directories,
        socket: (leaf.st_dev, leaf.st_ino),
        #[cfg(test)]
        verify_cost: None,
    })
}

pub(crate) fn require_absent_leaf(path: &Path, uid: u32) -> io::Result<()> {
    let (directories, name) = private_directory_chain(path, uid, MetadataExt::uid)?;
    let (parent, _) = directories
        .last()
        .ok_or_else(|| invalid("missing v4 socket parent"))?;
    match stat_at(parent, &name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
        Ok(_) => Err(invalid("Rex carrier path is already occupied")),
    }
}

type DirectoryChain = Vec<(File, (u64, u64))>;

fn private_directory_chain(
    path: &Path,
    uid: u32,
    directory_owner: impl Fn(&Metadata) -> u32,
) -> io::Result<(DirectoryChain, CString)> {
    let parent = path
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid("v4 socket requires an absolute path"))?;
    let name = path
        .file_name()
        .ok_or_else(|| invalid("v4 socket requires a filename"))?;
    let root = File::open("/")?;
    let root_id = directory(&root, uid, parent == Path::new("/"), &directory_owner)?;
    let mut directories = vec![(root, root_id)];
    let mut components = parent.components();
    if components.next() != Some(Component::RootDir) {
        return Err(invalid("expected an absolute v4 directory"));
    }
    let mut components = components.peekable();
    while let Some(component) = components.next() {
        let Component::Normal(part) = component else {
            return Err(invalid("v4 socket cannot traverse '..'"));
        };
        if directories.len() == 64 {
            return Err(invalid("v4 socket directory traversal exceeds its bound"));
        }
        let (current, _) = directories
            .last()
            .ok_or_else(|| invalid("missing directory custody"))?;
        let part = CString::new(part.as_bytes())?;
        // Check the final directory's mode even when it cannot be opened for
        // reading. openat(O_NOFOLLOW) then pins the actual directory.
        let last = components.peek().is_none();
        if last {
            let entry = stat_at(current, &part)?;
            if entry.st_mode & libc::S_IFMT == libc::S_IFLNK {
                return Err(invalid("v4 socket path contains a symlinked directory"));
            }
            if entry.st_mode & libc::S_IFMT != libc::S_IFDIR
                || entry.st_uid != uid
                || entry.st_mode & 0o7777 != 0o700
            {
                return Err(invalid("v4 socket parent must be an owned 0700 directory"));
            }
        }
        #[cfg(target_os = "linux")]
        let access = libc::O_PATH;
        #[cfg(target_os = "macos")]
        let access = libc::O_RDONLY;
        let fd = unsafe {
            libc::openat(
                current.as_raw_fd(),
                part.as_ptr(),
                access | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
                return Err(invalid(
                    "v4 socket path has a symlink or non-directory component",
                ));
            }
            return Err(error);
        }
        let opened = unsafe { File::from_raw_fd(fd) };
        let id = directory(&opened, uid, last, &directory_owner)?;
        directories.push((opened, id));
    }
    Ok((directories, CString::new(name.as_bytes())?))
}

fn directory(
    file: &File,
    uid: u32,
    private: bool,
    owner: &impl Fn(&Metadata) -> u32,
) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    if !meta.is_dir() || !directory_mode(owner(&meta), meta.mode(), uid, private) {
        return Err(invalid("v4 socket parent must be an owned 0700 directory"));
    }
    Ok((meta.dev(), meta.ino()))
}

pub(crate) fn directory_mode(owner: u32, mode: u32, uid: u32, private: bool) -> bool {
    // Only the immediate parent has an owner/mode contract. Ancestors
    // still need a no-follow walk and matching inode on both sides of connect.
    !private || owner == uid && mode & 0o7777 == 0o700
}

fn stat_at(dir: &File, name: &CString) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(unsafe { stat.assume_init() })
    } else {
        Err(io::Error::last_os_error())
    }
}
