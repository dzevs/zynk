// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::{
    io::{self, Read, Write},
    os::fd::{AsRawFd, RawFd},
    path::PathBuf,
    process::{Child, ChildStderr, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

use super::{
    reap_child_until, terminate_and_reap_child_until, BoundedChildOutput, BoundedChildOutputError,
    BoundedChildOutputOptions, ChildCleanupFailure, ClipboardCommand, LimitedRead,
    RemoteSshConfigPaths, Signal,
};

pub(crate) fn classify_child_exit(status: &portable_pty::ExitStatus) -> super::ChildExitReason {
    if status.signal().is_some() {
        super::ChildExitReason::Interrupted
    } else {
        super::ChildExitReason::Exited
    }
}

pub(crate) fn set_default_plugin_pane_pwd(env: &mut Vec<(String, String)>, cwd: &std::path::Path) {
    if !env.iter().any(|(key, _)| key == "PWD") {
        env.push(("PWD".to_string(), cwd.display().to_string()));
    }
}

pub(crate) fn sync_parent_directory(directory: &std::path::Path) -> io::Result<()> {
    let directory = if directory.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        directory
    };
    std::fs::File::open(directory)?.sync_all()
}

#[derive(Debug)]
struct ZeroTerminalGrid;

impl std::fmt::Display for ZeroTerminalGrid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("terminal reported a zero-sized grid")
    }
}
impl std::error::Error for ZeroTerminalGrid {}

pub(crate) fn checked_terminal_grid_size(size: (u16, u16)) -> io::Result<(u16, u16)> {
    if size.0 == 0 || size.1 == 0 {
        Err(io::Error::new(io::ErrorKind::InvalidData, ZeroTerminalGrid))
    } else {
        Ok(size)
    }
}

pub(crate) fn terminal_grid_size() -> io::Result<(u16, u16)> {
    let size = crossterm::terminal::window_size()?;
    checked_terminal_grid_size((size.columns, size.rows))
}

pub(crate) fn is_transient_terminal_grid_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<ZeroTerminalGrid>())
}

pub(crate) fn remote_ssh_config_paths() -> RemoteSshConfigPaths {
    RemoteSshConfigPaths {
        user_config: std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(".ssh").join("config")),
        system_config: Some(PathBuf::from("/etc/ssh/ssh_config")),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn query_held_executable_version(
    path: &std::path::Path,
    executable: &std::path::Path,
) -> io::Result<(String, std::process::Output)> {
    let sha256 = crate::checksum::file_sha256(executable)?;
    let output = Command::new(executable)
        .arg("--version")
        .output()
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("failed to run {} --version: {err}", path.display()),
            )
        })?;
    Ok((sha256, output))
}

pub(crate) fn create_remote_ssh_config_dir(control_socket_name: &str) -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    let short_tmp = PathBuf::from("/tmp");
    let mut bases = vec![std::env::temp_dir()];
    if bases.first() != Some(&short_tmp) {
        bases.push(short_tmp);
    }

    let mut last_error = None;
    let mut path_fits = false;
    for base in bases {
        for attempt in 0..100 {
            let dir = base.join(format!("zynk-ssh-{}-{attempt}", std::process::id()));
            if !remote_socket_path_fits(&dir.join(control_socket_name)) {
                continue;
            }
            path_fits = true;
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return Ok(dir),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    last_error = Some(err);
                    break;
                }
            }
        }
    }

    if let Some(err) = last_error {
        return Err(err);
    }
    Err(io::Error::new(
        if path_fits {
            io::ErrorKind::AlreadyExists
        } else {
            io::ErrorKind::InvalidInput
        },
        if path_fits {
            "failed to create private zynk SSH config directory"
        } else {
            "SSH control socket path exceeds the Unix socket length limit"
        },
    ))
}

pub(crate) fn create_remote_ssh_config_file(path: &std::path::Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

pub(crate) fn remote_bridge_endpoint_path(readable_name: &str, short_name: &str) -> PathBuf {
    let tmp = std::env::temp_dir();
    let readable = tmp.join(readable_name);
    if remote_socket_path_fits(&readable) {
        return readable;
    }
    let short = tmp.join(short_name);
    if remote_socket_path_fits(&short) {
        return short;
    }
    PathBuf::from("/tmp").join(short_name)
}

pub(crate) fn remote_reattach_program(program: &str) -> String {
    remote_shell_quote(if program.is_empty() { "zynk" } else { program })
}

pub(crate) fn remote_reattach_argument(value: &str) -> String {
    remote_shell_quote(value)
}

fn remote_shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '@' | '%' | '_' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
                )
        })
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn remote_socket_path_fits(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    path.as_os_str().as_bytes().len() <= 103
}

/// Raised by the SIGWINCH handler, consumed by the host resize watcher.
static TERMINAL_RESIZE_SIGNALLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

extern "C" fn record_terminal_resize_signal(_signal: libc::c_int) {
    TERMINAL_RESIZE_SIGNALLED.store(true, std::sync::atomic::Ordering::Release);
}

/// Records SIGWINCH events that size polling can miss.
pub(crate) fn watch_terminal_resize_signal() {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction =
        record_terminal_resize_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // Keep blocking stdin and socket reads from failing with EINTR.
    action.sa_flags = libc::SA_RESTART;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
    }
}

/// Returns whether a terminal size change was signalled since the last call.
pub(crate) fn take_terminal_resize_signal() -> bool {
    TERMINAL_RESIZE_SIGNALLED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

fn set_sigpipe_disposition(handler: libc::sighandler_t) {
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = handler;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
        // Rust starts with SIGPIPE ignored. If this best-effort transition
        // fails, stdout retains the existing Rust behavior.
        libc::sigaction(libc::SIGPIPE, &action, std::ptr::null_mut());
    }
}

pub(crate) fn begin_cli_output() {
    set_sigpipe_disposition(libc::SIG_DFL);
}

pub(crate) fn end_cli_output() {
    set_sigpipe_disposition(libc::SIG_IGN);
}

fn raw_command_argv(command: &str, flag: &str) -> Vec<std::ffi::OsString> {
    vec!["/bin/sh".into(), flag.into(), command.into()]
}

pub(crate) fn detached_custom_command_process(command: &str) -> std::process::Command {
    let argv = raw_command_argv(command, "-lc");
    let mut process = std::process::Command::new(&argv[0]);
    process.args(&argv[1..]);
    process
}

pub(crate) fn local_datetime() -> Option<time::PrimitiveDateTime> {
    let mut timestamp: libc::time_t = 0;
    if unsafe { libc::time(&mut timestamp) } == -1 {
        return None;
    }
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&timestamp, &mut local) }.is_null() {
        return None;
    }
    datetime_from_tm(&local)
}

pub(crate) fn configure_status_command(process: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    process.process_group(0);
}

pub(crate) const fn status_commands_supported() -> bool {
    true
}

pub(crate) fn kill_process_group(process_group_id: u32) -> std::io::Result<()> {
    let process_group_id = i32::try_from(process_group_id)
        .map_err(|_| std::io::Error::other("process id exceeds native pid range"))?;
    let result = unsafe { libc::kill(-process_group_id, libc::SIGKILL) };
    if result == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

fn process_group_exists(process_group_id: u32) -> io::Result<bool> {
    let process_group_id = i32::try_from(process_group_id)
        .map_err(|_| io::Error::other("process id exceeds native pid range"))?;
    if unsafe { libc::kill(-process_group_id, 0) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH)
        || dormant_process_group(&err, process_group_id as u32)
    {
        Ok(false)
    } else {
        Err(err)
    }
}

pub(super) fn dormant_process_group(error: &io::Error, process_group_id: u32) -> bool {
    error.raw_os_error() == Some(libc::EPERM)
        && super::process_group_only_has_zombies(process_group_id)
}

struct NonblockingPipe<R> {
    reader: R,
    bytes: Vec<u8>,
    max_bytes: usize,
    eof: bool,
}

impl<R: AsRawFd + Read> NonblockingPipe<R> {
    fn new(reader: R, max_bytes: usize) -> io::Result<Self> {
        let fd = reader.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            reader,
            bytes: Vec::new(),
            max_bytes,
            eof: false,
        })
    }

    fn drain(&mut self, deadline: Instant) -> Result<(), BoundedChildOutputError> {
        let mut buffer = [0_u8; 8192];
        while !self.eof {
            if Instant::now() >= deadline {
                return Err(BoundedChildOutputError::Timeout);
            }
            let remaining = self
                .max_bytes
                .saturating_add(1)
                .saturating_sub(self.bytes.len());
            if remaining == 0 {
                return Err(BoundedChildOutputError::Output);
            }
            let read_len = remaining.min(buffer.len());
            match self.reader.read(&mut buffer[..read_len]) {
                Ok(0) => self.eof = true,
                Ok(bytes_read) => {
                    self.bytes.extend_from_slice(&buffer[..bytes_read]);
                    if self.bytes.len() > self.max_bytes {
                        return Err(BoundedChildOutputError::Output);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    if Instant::now() >= deadline {
                        return Err(BoundedChildOutputError::Timeout);
                    }
                    continue;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => return Err(BoundedChildOutputError::Output),
            }
        }
        Ok(())
    }

    fn complete(self) -> LimitedRead {
        debug_assert!(self.eof);
        if self.bytes.is_empty() {
            LimitedRead::Empty
        } else {
            LimitedRead::Complete(self.bytes)
        }
    }

    fn drain_startup(&mut self, deadline: Instant) -> io::Result<()> {
        let mut buffer = [0_u8; 8192];
        while !self.eof && Instant::now() < deadline {
            match self.reader.read(&mut buffer) {
                Ok(0) => self.eof = true,
                Ok(count) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    let remaining = self
                        .max_bytes
                        .saturating_add(1)
                        .saturating_sub(self.bytes.len());
                    self.bytes
                        .extend_from_slice(&buffer[..count.min(remaining)]);
                    // Keep one byte as the truncation marker, then discard at most
                    // one chunk per pass so noisy output cannot delay the exit check.
                    if count >= remaining {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    fn poll_fd(&self) -> libc::pollfd {
        libc::pollfd {
            fd: if self.eof {
                -1
            } else {
                self.reader.as_raw_fd()
            },
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChildExitObservation {
    Success,
    Failure,
}

fn observe_child_exit_without_reaping(child: &Child) -> io::Result<Option<ChildExitObservation>> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid writes into valid siginfo storage and P_PID scopes the
    // observation to this owned direct child without consuming its status.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }

    let info = unsafe { info.assume_init() };
    // SAFETY: these accessors read the SIGCHLD fields populated by waitid.
    let observed_pid = unsafe { info.si_pid() };
    if observed_pid == 0 {
        return Ok(None);
    }
    if u32::try_from(observed_pid).ok() != Some(child.id()) {
        return Err(io::Error::other(
            "waitid returned status for an unexpected child",
        ));
    }

    let status = unsafe { info.si_status() };
    match info.si_code {
        libc::CLD_EXITED if status == 0 => Ok(Some(ChildExitObservation::Success)),
        libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED => {
            Ok(Some(ChildExitObservation::Failure))
        }
        _ => Err(io::Error::other(
            "waitid returned an unexpected child state",
        )),
    }
}

fn cleanup_bounded_child<T>(
    child: &mut Child,
    cleanup_grace: Duration,
    error: BoundedChildOutputError,
) -> Result<T, BoundedChildOutputError> {
    let cleanup_deadline = Instant::now() + cleanup_grace;
    let process_group_id = child.id();
    if let Err(failure) = terminate_and_reap_child_until(child, true, Some(cleanup_deadline)) {
        return Err(bounded_cleanup_output_error(failure.stage));
    }
    loop {
        let probe = process_group_exists(process_group_id);
        let now = Instant::now();
        if let Some(outcome) = group_cleanup_outcome(probe, now < cleanup_deadline, error) {
            return Err(outcome);
        }
        std::thread::sleep(
            cleanup_deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(2)),
        );
    }
}

pub(super) fn bounded_cleanup_output_error(stage: ChildCleanupFailure) -> BoundedChildOutputError {
    if super::BOUNDED_CLEANUP_REPORT_STAGE {
        BoundedChildOutputError::Cleanup(stage)
    } else {
        BoundedChildOutputError::Wait
    }
}

pub(super) fn group_cleanup_outcome(
    probe: io::Result<bool>,
    grace_remaining: bool,
    original: BoundedChildOutputError,
) -> Option<BoundedChildOutputError> {
    match probe {
        Ok(true) if grace_remaining => None,
        Ok(_) => Some(original),
        Err(err) if grace_remaining && super::retry_bounded_cleanup_group_probe(&err) => None,
        Err(_) => Some(bounded_cleanup_output_error(
            ChildCleanupFailure::GroupProbe,
        )),
    }
}

fn poll_timeout(remaining: Duration) -> libc::c_int {
    remaining.as_millis().clamp(1, 10) as libc::c_int
}

pub(crate) struct PluginStartupOutput {
    pub status: io::Result<std::process::ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub(crate) fn wait_for_plugin_startup(
    child: &mut Child,
    timeout: Duration,
    output_limit: usize,
) -> PluginStartupOutput {
    let deadline = Instant::now() + timeout;
    let pipes = child
        .stdout
        .take()
        .zip(child.stderr.take())
        .ok_or_else(|| io::Error::other("plugin startup output pipes missing"))
        .and_then(|(stdout, stderr)| {
            Ok((
                NonblockingPipe::new(stdout, output_limit)?,
                NonblockingPipe::new(stderr, output_limit)?,
            ))
        });
    let (observation, stdout, stderr) = match pipes {
        Ok((mut stdout, mut stderr)) => {
            let result = collect_startup_output(child, &mut stdout, &mut stderr, deadline);
            (result, stdout.bytes, stderr.bytes)
        }
        Err(err) => (Err(err), Vec::new(), Vec::new()),
    };
    // The pipe ends are closed before either reap path. A zero exit observed
    // before the bound remains success even when a daemon keeps a pipe open.
    let status = finish_plugin_startup(child, observation).map_err(|err| {
        if err.kind() == io::ErrorKind::TimedOut {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "plugin startup command timed out after {} ms",
                    timeout.as_millis()
                ),
            )
        } else {
            err
        }
    });
    PluginStartupOutput {
        status,
        stdout,
        stderr,
    }
}

fn collect_startup_output(
    child: &Child,
    stdout: &mut NonblockingPipe<ChildStdout>,
    stderr: &mut NonblockingPipe<ChildStderr>,
    deadline: Instant,
) -> io::Result<ChildExitObservation> {
    let mut observation = None;
    loop {
        if Instant::now() >= deadline {
            if observation.is_none() {
                // One nonblocking check closes the last-poll race without
                // extending capture or retrying EINTR past the deadline.
                observation = observe_child_exit_without_reaping(child)?;
            }
            return observation.ok_or_else(|| io::ErrorKind::TimedOut.into());
        }
        if observation.is_none() {
            match observe_child_exit_without_reaping(child) {
                Ok(exit) => observation = exit,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        stdout.drain_startup(deadline)?;
        stderr.drain_startup(deadline)?;
        if let Some(exit) = observation {
            if exit == ChildExitObservation::Failure || (stdout.eof && stderr.eof) {
                return Ok(exit);
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            continue;
        }
        let mut fds = [stdout.poll_fd(), stderr.poll_fd()];
        // SAFETY: fds contains the live pipe descriptors and is writable by poll.
        if unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                fds.len() as libc::nfds_t,
                poll_timeout(remaining),
            )
        } < 0
        {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        } else if fds.iter().any(|fd| fd.revents & libc::POLLNVAL != 0) {
            return Err(io::Error::other("invalid plugin startup output descriptor"));
        }
    }
}

fn finish_plugin_startup(
    child: &mut Child,
    observation: io::Result<ChildExitObservation>,
) -> io::Result<std::process::ExitStatus> {
    let cleanup_deadline = Instant::now() + Duration::from_millis(250);
    let original_error = match observation {
        Ok(ChildExitObservation::Success) => {
            match reap_child_until(child, Some(cleanup_deadline)) {
                Ok(status) => return Ok(status),
                Err(err) => Some(err),
            }
        }
        Ok(ChildExitObservation::Failure) => None,
        Err(err) => Some(err),
    };
    if original_error
        .as_ref()
        .is_some_and(|err| err.raw_os_error() == Some(libc::ECHILD))
    {
        // Without the waitable leader there is no longer custody of its PGID.
        return Err(io::Error::from_raw_os_error(libc::ECHILD));
    }
    let status =
        terminate_and_reap_child_until(child, true, Some(cleanup_deadline)).map_err(|err| {
            io::Error::other(format!(
                "plugin startup cleanup {:?}: {}",
                err.stage, err.source
            ))
        })?;
    original_error.map_or(Ok(status), Err)
}

pub(crate) fn wait_for_bounded_child_output<T>(
    child: &mut Child,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    options: BoundedChildOutputOptions,
    validate: impl FnOnce(BoundedChildOutput) -> Result<T, BoundedChildOutputError>,
) -> Result<T, BoundedChildOutputError> {
    let stdout = match stdout {
        Some(stdout) => stdout,
        None => {
            drop(stderr);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Output,
            );
        }
    };
    let stderr = match stderr {
        Some(stderr) => stderr,
        None => {
            drop(stdout);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Output,
            );
        }
    };

    if Instant::now() >= options.deadline {
        drop(stdout);
        drop(stderr);
        return cleanup_bounded_child(
            child,
            options.cleanup_grace,
            BoundedChildOutputError::Timeout,
        );
    }

    let mut stdout = match NonblockingPipe::new(stdout, options.stdout_max_bytes) {
        Ok(stdout) => stdout,
        Err(_) => {
            drop(stderr);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Output,
            );
        }
    };
    let mut stderr = match NonblockingPipe::new(stderr, options.stderr_max_bytes) {
        Ok(stderr) => stderr,
        Err(_) => {
            drop(stdout);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Output,
            );
        }
    };
    let mut exit_observation = None;

    loop {
        if Instant::now() >= options.deadline {
            drop(stdout);
            drop(stderr);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Timeout,
            );
        }

        if let Err(error) = stdout
            .drain(options.deadline)
            .and_then(|()| stderr.drain(options.deadline))
        {
            drop(stdout);
            drop(stderr);
            return cleanup_bounded_child(child, options.cleanup_grace, error);
        }

        if exit_observation.is_none() {
            match observe_child_exit_without_reaping(child) {
                Ok(observation) => exit_observation = observation,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    if Instant::now() >= options.deadline {
                        drop(stdout);
                        drop(stderr);
                        return cleanup_bounded_child(
                            child,
                            options.cleanup_grace,
                            BoundedChildOutputError::Timeout,
                        );
                    }
                    continue;
                }
                Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {
                    drop(stdout);
                    drop(stderr);
                    return Err(BoundedChildOutputError::Wait);
                }
                Err(_) => {
                    drop(stdout);
                    drop(stderr);
                    return cleanup_bounded_child(
                        child,
                        options.cleanup_grace,
                        BoundedChildOutputError::Wait,
                    );
                }
            }
        }

        if exit_observation == Some(ChildExitObservation::Failure) {
            drop(stdout);
            drop(stderr);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Exit,
            );
        }

        let now = Instant::now();
        if stdout.eof
            && stderr.eof
            && now <= options.deadline
            && exit_observation == Some(ChildExitObservation::Success)
        {
            let validated = match validate(BoundedChildOutput {
                stdout: stdout.complete(),
                stderr: stderr.complete(),
            }) {
                Ok(validated) => validated,
                Err(error) => {
                    return cleanup_bounded_child(child, options.cleanup_grace, error);
                }
            };
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return Ok(validated),
                    Ok(Some(_)) => {
                        return cleanup_bounded_child(
                            child,
                            options.cleanup_grace,
                            BoundedChildOutputError::Exit,
                        );
                    }
                    Ok(None) => {}
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                        if Instant::now() >= options.deadline {
                            return cleanup_bounded_child(
                                child,
                                options.cleanup_grace,
                                BoundedChildOutputError::Timeout,
                            );
                        }
                        continue;
                    }
                    Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {
                        return Err(BoundedChildOutputError::Wait);
                    }
                    Err(_) => {
                        return cleanup_bounded_child(
                            child,
                            options.cleanup_grace,
                            BoundedChildOutputError::Wait,
                        );
                    }
                }
                let now = Instant::now();
                if now >= options.deadline {
                    return cleanup_bounded_child(
                        child,
                        options.cleanup_grace,
                        BoundedChildOutputError::Timeout,
                    );
                }
                std::thread::sleep(
                    options
                        .deadline
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(2)),
                );
            }
        }
        if now >= options.deadline {
            drop(stdout);
            drop(stderr);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Timeout,
            );
        }

        let mut poll_fds = [stdout.poll_fd(), stderr.poll_fd()];
        let timeout = poll_timeout(options.deadline.saturating_duration_since(now));
        let result = unsafe {
            libc::poll(
                poll_fds.as_mut_ptr(),
                poll_fds.len() as libc::nfds_t,
                timeout,
            )
        };
        if result < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                if Instant::now() >= options.deadline {
                    drop(stdout);
                    drop(stderr);
                    return cleanup_bounded_child(
                        child,
                        options.cleanup_grace,
                        BoundedChildOutputError::Timeout,
                    );
                }
                continue;
            }
            drop(stdout);
            drop(stderr);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Output,
            );
        }
        if poll_fds
            .iter()
            .any(|descriptor| descriptor.revents & libc::POLLNVAL != 0)
        {
            drop(stdout);
            drop(stderr);
            return cleanup_bounded_child(
                child,
                options.cleanup_grace,
                BoundedChildOutputError::Output,
            );
        }
    }
}

pub(crate) struct StatusCommandGuard {
    process_group_id: Option<i32>,
}

impl StatusCommandGuard {
    pub(crate) fn new(child: &tokio::process::Child) -> std::io::Result<Self> {
        let process_id = child
            .id()
            .ok_or_else(|| std::io::Error::other("status command has no process id"))?;
        let process_group_id = i32::try_from(process_id)
            .map_err(|_| std::io::Error::other("status command process id exceeds i32"))?;
        Ok(Self {
            process_group_id: Some(process_group_id),
        })
    }

    pub(crate) fn terminate(&mut self) {
        if let Some(process_group_id) = self.process_group_id.take() {
            // The command is the process-group leader, so this also terminates
            // descendants before the Tokio task can observe cancellation.
            let _ = kill_process_group(process_group_id as u32);
        }
    }
}

impl Drop for StatusCommandGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn datetime_from_tm(value: &libc::tm) -> Option<time::PrimitiveDateTime> {
    let month = time::Month::try_from(u8::try_from(value.tm_mon + 1).ok()?).ok()?;
    let date = time::Date::from_calendar_date(
        value.tm_year + 1900,
        month,
        u8::try_from(value.tm_mday).ok()?,
    )
    .ok()?;
    let time = time::Time::from_hms(
        u8::try_from(value.tm_hour).ok()?,
        u8::try_from(value.tm_min).ok()?,
        u8::try_from(value.tm_sec).ok()?,
    )
    .ok()?;
    Some(time::PrimitiveDateTime::new(date, time))
}

pub(crate) fn pane_custom_command_pty_builder(command: &str) -> portable_pty::CommandBuilder {
    portable_pty::CommandBuilder::from_argv(raw_command_argv(command, "-c"))
}

pub(crate) fn scrollback_editor_argv(path: &std::path::Path) -> std::io::Result<Vec<String>> {
    let quoted_path = shell_quote(&path.display().to_string());
    let command = format!(
        r#"scrollback_file={quoted_path}; eval "${{EDITOR:-vi}} \"\$scrollback_file\""; status=$?; rm -f "$scrollback_file"; exit $status"#
    );
    Ok(vec!["/bin/sh".to_string(), "-c".to_string(), command])
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '@' | '%' | '_' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
                )
        })
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn detach_server_daemon_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // SAFETY: the post-fork callback only calls setsid and captures errno.
    // It does not allocate, acquire locks, or access the environment.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub fn current_process_is_detached_server_daemon() -> bool {
    // SAFETY: both calls inspect the current process without touching memory.
    unsafe { libc::getsid(0) == libc::getpid() }
}

pub(crate) fn hostname() -> io::Result<String> {
    let mut buffer = [0_u8; 256];
    let status =
        unsafe { libc::gethostname(buffer.as_mut_ptr().cast::<libc::c_char>(), buffer.len()) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    Ok(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

pub fn foreground_process_group_id_for_tty_fd(fd: RawFd) -> Option<u32> {
    let pgid = unsafe { libc::tcgetpgrp(fd) };
    (pgid > 0).then_some(pgid as u32)
}

pub fn signal_processes(pids: &[u32], signal: Signal) {
    let sig = match signal {
        Signal::Hangup => libc::SIGHUP,
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };

    for &pid in pids {
        if pid == 0 {
            continue;
        }
        unsafe {
            libc::kill(pid as i32, sig);
        }
    }
}

pub fn process_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid as i32, 0) };
    if result == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

pub(super) fn bytes_match_image_signature(extension: &str, bytes: &[u8]) -> bool {
    match extension {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && bytes[8..12] == *b"WEBP",
        "bmp" => {
            if bytes.len() < 26 || !bytes.starts_with(b"BM") {
                return false;
            }
            let offset = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
            (26..=bytes.len()).contains(&offset)
        }
        _ => false,
    }
}

pub(super) fn run_notification_command(mut command: Command) -> std::io::Result<bool> {
    let status = match command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => status,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };

    Ok(status.success())
}

pub(super) const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn read_clipboard_image_with_command(
    program: &str,
    args: &[&str],
    deadline: Instant,
) -> Option<Vec<u8>> {
    let mut command = Command::new(program);
    command.args(args);
    read_clipboard_image_until(
        command,
        crate::protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD,
        deadline,
    )
}

#[cfg(test)]
pub(super) fn read_clipboard_image_with_spawned_command_max(
    command: Command,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    read_clipboard_image_until(command, max_bytes, Instant::now() + CLIPBOARD_TIMEOUT)
}

fn read_clipboard_image_until(
    command: Command,
    max_bytes: usize,
    deadline: Instant,
) -> Option<Vec<u8>> {
    let bytes = run_clipboard_until(command, None, max_bytes, deadline).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

#[cfg(test)]
pub(super) fn run_clipboard_command(command: &ClipboardCommand, bytes: &[u8]) -> bool {
    run_clipboard_command_until(command, bytes, Instant::now() + CLIPBOARD_TIMEOUT)
}

pub(super) fn run_clipboard_command_until(
    command: &ClipboardCommand,
    bytes: &[u8],
    deadline: Instant,
) -> bool {
    let mut process = Command::new(command.program);
    process.args(command.args);
    run_clipboard_until(process, Some(bytes), 0, deadline).is_ok()
}

#[cfg(test)]
pub(super) fn read_clipboard_text_with_command(command: &ClipboardCommand) -> Option<String> {
    read_clipboard_text_with_command_until(command, Instant::now() + CLIPBOARD_TIMEOUT)
}

pub(super) fn read_clipboard_text_with_command_until(
    command: &ClipboardCommand,
    deadline: Instant,
) -> Option<String> {
    let mut process = Command::new(command.program);
    process.args(command.args);
    let bytes = run_clipboard_until(process, None, 1024 * 1024, deadline).ok()?;
    if bytes.is_empty() {
        None
    } else {
        String::from_utf8(bytes).ok()
    }
}

fn run_clipboard_until(
    mut command: Command,
    input: Option<&[u8]>,
    max_bytes: usize,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    use std::os::unix::process::CommandExt as _;

    if Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let mut child = command
        .process_group(0)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(if max_bytes > 0 {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .spawn()?;
    let result = (|| {
        let mut stdin = child.stdin.take();
        if let Some(pipe) = &stdin {
            let fd = pipe.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        let mut stdout = child
            .stdout
            .take()
            .map(|pipe| NonblockingPipe::new(pipe, max_bytes))
            .transpose()?;
        let input = input.unwrap_or_default();
        let mut written = 0;
        loop {
            // WNOWAIT retains the group leader until success or group cleanup.
            let exit = match observe_child_exit_without_reaping(&child) {
                Err(err)
                    if err.kind() == io::ErrorKind::Interrupted && Instant::now() < deadline =>
                {
                    continue
                }
                result => result?,
            };
            if exit == Some(ChildExitObservation::Failure) {
                return Err(io::Error::other("clipboard helper failed"));
            }
            if exit == Some(ChildExitObservation::Success)
                && written == input.len()
                && stdout.as_ref().is_none_or(|pipe| pipe.eof)
            {
                return Ok(stdout.map_or_else(Vec::new, |pipe| pipe.bytes));
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let mut progress = false;
            if written == input.len() {
                stdin = None;
            }
            if let Some(pipe) = &mut stdin {
                match pipe.write(&input[written..]) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(count) => {
                        written += count;
                        progress = true;
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(err) => return Err(err),
                }
            }
            if let Some(pipe) = &mut stdout {
                let before = (pipe.bytes.len(), pipe.eof);
                pipe.drain(deadline)
                    .map_err(|err| io::Error::other(format!("clipboard output: {err:?}")))?;
                progress |= before != (pipe.bytes.len(), pipe.eof);
            }
            if !progress {
                let mut fds = [
                    libc::pollfd {
                        fd: stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                        events: libc::POLLOUT | libc::POLLERR,
                        revents: 0,
                    },
                    stdout.as_ref().map_or(
                        libc::pollfd {
                            fd: -1,
                            events: 0,
                            revents: 0,
                        },
                        NonblockingPipe::poll_fd,
                    ),
                ];
                let timeout = poll_timeout(deadline.saturating_duration_since(Instant::now()));
                if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                } else if fds.iter().any(|fd| fd.revents & libc::POLLNVAL != 0) {
                    return Err(io::Error::other("invalid clipboard pipe descriptor"));
                }
            }
        }
    })();
    // Pipe I/O has ended. Failed leaders are never reaped
    // before signalling; successful daemonizing clipboard owners survive.
    let cleanup_deadline =
        (Instant::now() + Duration::from_millis(250)).min(deadline + Duration::from_millis(250));
    match result {
        Ok(bytes) => reap_child_until(&mut child, Some(cleanup_deadline)).map(|_| bytes),
        Err(err) => {
            if err.raw_os_error() != Some(libc::ECHILD) {
                let _ = terminate_and_reap_child_until(&mut child, true, Some(cleanup_deadline));
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_exit_reason_distinguishes_signals_from_exit_codes() {
        for code in [0, 1, 128, 137] {
            assert_eq!(
                classify_child_exit(&portable_pty::ExitStatus::with_exit_code(code)),
                super::super::ChildExitReason::Exited
            );
        }
        assert_eq!(
            classify_child_exit(&portable_pty::ExitStatus::with_signal("SIGHUP")),
            super::super::ChildExitReason::Interrupted
        );
        assert!(super::super::ChildExitReason::Interrupted.requires_session_checkpoint());
        assert!(super::super::ChildExitReason::Handoff.requires_session_checkpoint());
        assert!(!super::super::ChildExitReason::Exited.requires_session_checkpoint());
        assert!(!super::super::ChildExitReason::WaitFailed.requires_session_checkpoint());
    }

    #[test]
    fn terminal_grid_errors_distinguish_zero_samples_from_io_failure() {
        assert_eq!(checked_terminal_grid_size((80, 24)).unwrap(), (80, 24));
        for size in [(0, 24), (80, 0), (0, 0)] {
            assert!(is_transient_terminal_grid_error(
                &checked_terminal_grid_size(size).unwrap_err()
            ));
        }
        assert!(!is_transient_terminal_grid_error(&io::Error::new(
            io::ErrorKind::InvalidData,
            "other error"
        )));
        assert!(!is_transient_terminal_grid_error(
            &io::Error::from_raw_os_error(libc::ENOTTY)
        ));
    }

    #[test]
    fn clipboard_read_stops_at_the_operation_deadline() {
        let command = ClipboardCommand {
            program: "/bin/sh",
            args: &["-c", "sleep 6; printf late"],
        };
        let started = Instant::now();
        assert_eq!(read_clipboard_text_with_command(&command), None);
        assert!(started.elapsed() < Duration::from_millis(5750));
    }

    #[test]
    fn clipboard_exit_wait_stops_at_the_operation_deadline() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf image; exec 1>&-; sleep 6"]);
        let started = Instant::now();
        assert_eq!(
            read_clipboard_image_with_spawned_command_max(command, 16),
            None
        );
        assert!(started.elapsed() < Duration::from_millis(5750));
    }

    #[test]
    fn clipboard_write_stops_when_the_helper_never_reads() {
        let command = ClipboardCommand {
            program: "/bin/sh",
            args: &["-c", "sleep 6"],
        };
        let started = Instant::now();
        assert!(!run_clipboard_command(&command, &vec![b'x'; 1024 * 1024]));
        assert!(started.elapsed() < Duration::from_millis(5750));
    }

    #[test]
    fn clipboard_caps_are_exact_and_do_not_truncate() {
        for cap in [1024 * 1024, crate::protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD] {
            for extra in [0, 1] {
                let mut command = Command::new("/bin/sh");
                command.args([
                    "-c",
                    "head -c \"$1\" /dev/zero",
                    "clipboard",
                    &(cap + extra).to_string(),
                ]);
                let result =
                    run_clipboard_until(command, None, cap, Instant::now() + CLIPBOARD_TIMEOUT);
                if extra == 0 {
                    assert_eq!(result.unwrap(), vec![0; cap]);
                } else {
                    assert!(
                        result.is_err(),
                        "oversize must not return a truncated success"
                    );
                }
            }
        }
        let command = ClipboardCommand {
            program: "/bin/sh",
            args: &["-c", "printf '\\377'"],
        };
        assert_eq!(read_clipboard_text_with_command(&command), None);
    }

    #[test]
    fn clipboard_expired_budget_does_not_start_another_backend() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "touch started"])
            .current_dir(dir.path());
        assert!(run_clipboard_until(command, None, 16, Instant::now()).is_err());
        assert!(!dir.path().join("started").exists());
    }

    fn clipboard_owner_fixture(dir: &std::path::Path, success: bool) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"
cat >/dev/null
(
    : > holding
    remaining=400
    while [ -d "$PWD" ] && [ ! -e release ] && [ "$remaining" -gt 0 ]; do
        sleep 0.01
        remaining=$((remaining - 1))
    done
    [ ! -e release ] || : > survived
) &
printf '%s' "$!" > owner.pid
while [ ! -e holding ]; do sleep 0.01; done
exit "$EXIT_STATUS"
"#,
            ])
            .current_dir(dir)
            .env("EXIT_STATUS", if success { "0" } else { "1" });
        command
    }

    #[test]
    fn clipboard_success_preserves_the_wayland_selection_owner() {
        let dir = tempfile::tempdir().unwrap();
        let result = run_clipboard_until(
            clipboard_owner_fixture(dir.path(), true),
            Some(b"selection"),
            0,
            Instant::now() + CLIPBOARD_TIMEOUT,
        );
        assert_eq!(result.unwrap(), b"");
        assert!(dir.path().join("holding").exists());
        std::fs::write(dir.path().join("release"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dir.path().join("survived").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            dir.path().join("survived").exists(),
            "selection owner must survive successful parent exit"
        );
    }

    #[test]
    fn clipboard_failed_leader_cleans_its_owned_group() {
        let dir = tempfile::tempdir().unwrap();
        assert!(run_clipboard_until(
            clipboard_owner_fixture(dir.path(), false),
            Some(b"selection"),
            0,
            Instant::now() + CLIPBOARD_TIMEOUT
        )
        .is_err());
        let pid = std::fs::read_to_string(dir.path().join("owner.pid")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            // Native ps is the independent oracle; a zombie no longer owns a selection.
            let output = Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid])
                .output()
                .unwrap();
            let state = String::from_utf8(output.stdout).unwrap();
            if state.trim().is_empty() || state.trim().starts_with('Z') {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "failed helper left a live owner: {state}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn plugin_startup_preserves_success_at_capture_deadline() {
        use std::os::unix::process::CommandExt as _;
        use std::time::{SystemTime, UNIX_EPOCH};

        struct ReleaseDir(PathBuf);
        impl Drop for ReleaseDir {
            fn drop(&mut self) {
                let _ = std::fs::write(self.0.join("release"), "");
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "zynk-startup-deadline-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let fixture = ReleaseDir(dir);
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                r#"(
    : > holding
    remaining=400
    while [ ! -e release ] && [ -d "$PWD" ] && [ "$remaining" -gt 0 ]; do
        /bin/sleep 0.02
        remaining=$((remaining - 1))
    done
    [ ! -e release ] || : > survived
) &
exit 0"#,
            ])
            .current_dir(&fixture.0)
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if fixture.0.join("holding").is_file()
                && observe_child_exit_without_reaping(&child).unwrap()
                    == Some(ChildExitObservation::Success)
            {
                break;
            }
            if Instant::now() >= ready_deadline {
                let _ = wait_for_plugin_startup(&mut child, Duration::ZERO, 64);
                panic!("fixture did not reach a waitable success with the pipes held open");
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let output = wait_for_plugin_startup(&mut child, Duration::ZERO, 64);
        assert!(output.status.unwrap().success());
        assert!(output.stdout.is_empty() && output.stderr.is_empty());

        std::fs::write(fixture.0.join("release"), "").unwrap();
        let release_deadline = Instant::now() + Duration::from_secs(2);
        while !fixture.0.join("survived").is_file() {
            assert!(
                Instant::now() < release_deadline,
                "the holder did not survive successful startup"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn nonblocking_pipe_checks_deadline_before_reading() {
        let (reader, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut pipe = NonblockingPipe::new(reader, 16).unwrap();

        assert_eq!(
            pipe.drain(std::time::Instant::now()),
            Err(BoundedChildOutputError::Timeout)
        );
    }
}
