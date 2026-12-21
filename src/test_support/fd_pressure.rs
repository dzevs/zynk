//! Actual descriptor pressure confined to an isolated test process.
use std::{fs::File, path::Path};

pub(crate) struct Pressure {
    files: Vec<File>,
    previous: libc::rlimit,
}

impl Pressure {
    pub(crate) fn new() -> Self {
        let mut previous = unsafe { std::mem::zeroed::<libc::rlimit>() };
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut previous) },
            0
        );
        let limit = libc::rlimit {
            rlim_cur: previous.rlim_cur.min(64),
            rlim_max: previous.rlim_max,
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        let mut guard = Self {
            files: Vec::new(),
            previous,
        };
        loop {
            match File::open("/dev/null") {
                Ok(file) => guard.files.push(file),
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EMFILE));
                    break;
                }
            }
        }
        guard
    }

    pub(crate) fn if_armed(socket: &Path) -> Option<Self> {
        let marker = socket.with_extension("native-emfile");
        if !marker.is_file() {
            return None;
        }
        std::fs::remove_file(marker).unwrap();
        std::fs::write(socket.with_extension("native-emfile-hit"), b"").unwrap();
        Some(Self::new())
    }
}

impl Drop for Pressure {
    fn drop(&mut self) {
        self.files.clear();
        assert_eq!(
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.previous) },
            0
        );
    }
}
