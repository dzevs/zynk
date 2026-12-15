//! Deadline and output custody for the registrar's fixed launchctl/plutil calls.
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read, Seek},
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

pub(super) fn capture(
    dir: &Path,
    program: &str,
    args: &[&OsStr],
    deadline: Instant,
) -> io::Result<Output> {
    const CAP: u64 = 64 * 1024;
    if Instant::now() >= deadline {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "registrar command deadline",
        ));
    }
    let out = tempfile::tempfile_in(dir)?;
    let err = tempfile::tempfile_in(dir)?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(err.try_clone()?)
        .spawn()?;
    let result = (|| loop {
        if let Some(status) = child.try_wait()? {
            break Ok(status);
        }
        if out.metadata()?.len() > CAP || err.metadata()?.len() > CAP {
            break Err(io::Error::other("registrar command output exceeds bound"));
        }
        if Instant::now() >= deadline {
            break Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "registrar command deadline",
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let status = result?;
    let read = |mut file: File| -> io::Result<Vec<u8>> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(CAP + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > CAP {
            return Err(io::Error::other("registrar command output exceeds bound"));
        }
        Ok(bytes)
    };
    Ok(Output {
        status,
        stdout: read(out)?,
        stderr: read(err)?,
    })
}
