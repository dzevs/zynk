// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Admission preflight for Darwin's canonical line discipline.

use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Weak};

#[derive(Clone, Default)]
pub(crate) struct PtyInputGuard(Weak<std::fs::File>);

impl PtyInputGuard {
    pub(crate) fn new(master: &Arc<std::fs::File>) -> Self {
        Self(Arc::downgrade(master))
    }

    pub(crate) fn validate(&self, bytes: &[u8], suffix: &[u8]) -> std::io::Result<()> {
        let master = self.0.upgrade().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed")
        })?;
        validate_pty_submission(master.as_raw_fd(), bytes, suffix)
    }
}

/// This checks the complete submission against the mode sampled at admission,
/// not earlier incomplete input or a later mode change while the queue drains.
pub(super) fn validate_pty_submission(
    fd: RawFd,
    bytes: &[u8],
    suffix: &[u8],
) -> std::io::Result<()> {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    if unsafe { libc::tcgetattr(fd, settings.as_mut_ptr()) } != 0 {
        let error = std::io::Error::last_os_error();
        return if matches!(error.raw_os_error(), Some(libc::ENOTTY | libc::EOPNOTSUPP)) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let settings = unsafe { settings.assume_init() };
    if settings.c_lflag & libc::ICANON == 0 {
        return Ok(());
    }
    let limit = unsafe { libc::fpathconf(fd, libc::_PC_MAX_CANON) };
    if limit <= 0 {
        return Err(std::io::Error::other(
            "could not determine canonical input capacity",
        ));
    }
    let length = longest_canonical_line(&settings, bytes.iter().chain(suffix).copied());
    if length > limit as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("input contains a {length}-byte line but the terminal is in canonical mode with a {limit}-byte limit; wait for the shell prompt and retry"),
        ));
    }
    Ok(())
}

fn longest_canonical_line(settings: &libc::termios, input: impl Iterator<Item = u8>) -> usize {
    let iflag = settings.c_iflag;
    let lflag = settings.c_lflag;
    let extproc = lflag & libc::EXTPROC != 0;
    let extended = lflag & libc::IEXTEN != 0;
    let control =
        |byte: u8, index: usize| byte != libc::_POSIX_VDISABLE && byte == settings.c_cc[index];
    let mut quoted = false;
    let mut line = 0usize;
    let mut longest = 0;
    for mut byte in input {
        if iflag & libc::ISTRIP != 0 {
            byte &= 0x7f;
        }
        let was_quoted = std::mem::take(&mut quoted);
        if !extproc && !was_quoted {
            if extended && control(byte, libc::VLNEXT) {
                quoted = true;
                continue;
            }
            let consumed = (extended && control(byte, libc::VDISCARD))
                || (lflag & libc::ISIG != 0
                    && [libc::VINTR, libc::VQUIT, libc::VSUSP]
                        .into_iter()
                        .any(|index| control(byte, index)))
                || (iflag & libc::IXON != 0
                    && [libc::VSTART, libc::VSTOP]
                        .into_iter()
                        .any(|index| control(byte, index)));
            if consumed {
                continue;
            }
            if byte == b'\r' {
                if iflag & libc::IGNCR != 0 {
                    continue;
                }
                if iflag & libc::ICRNL != 0 {
                    byte = b'\n';
                }
            } else if byte == b'\n' && iflag & libc::INLCR != 0 {
                byte = b'\r';
            }
        }
        let mut delimiter = false;
        if !was_quoted {
            let editing = !extproc
                && ([libc::VERASE, libc::VKILL]
                    .into_iter()
                    .any(|index| control(byte, index))
                    || (extended
                        && [libc::VWERASE, libc::VREPRINT, libc::VSTATUS]
                            .into_iter()
                            .any(|index| control(byte, index))));
            if editing {
                continue;
            }
            delimiter = byte == b'\n'
                || control(byte, libc::VEOF)
                || control(byte, libc::VEOL)
                || (extended && control(byte, libc::VEOL2));
        }
        // PARMRK can expand an unstripped 0xff in the canonical queue.
        let width = if !was_quoted
            && byte == 0xff
            && iflag & libc::PARMRK != 0
            && iflag & libc::ISTRIP == 0
            && iflag & (libc::IGNBRK | libc::IGNPAR) != (libc::IGNBRK | libc::IGNPAR)
        {
            2
        } else {
            1
        };
        line = line.saturating_add(width);
        longest = longest.max(line);
        if delimiter {
            line = 0;
        }
    }
    longest
}
