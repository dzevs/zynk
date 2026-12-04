use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::mach::{self, AuditToken, Port};
use crate::{
    api::schema::{PaneAuthorityStatus, Request},
    platform::PeerCredentials,
};

const RECORD_LIMIT: u64 = 64 * 1024;
use crate::api::authority::MAX_REPLY_BYTES;
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const LEASE_RETRY_INTERVAL: Duration = Duration::from_millis(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AuthorityProof {
    audit: AuditToken,
    principal: crate::platform::ProcessPrincipal,
    deadline: Instant,
}

impl AuthorityProof {
    fn capture(audit: AuditToken, deadline: Instant) -> io::Result<Self> {
        audit.live_path()?;
        if audit.uid() != unsafe { libc::geteuid() } || audit.pid() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "foreign Mach sender",
            ));
        }
        let (_, start_time) = super::process_parent_and_start_time(audit.pid())
            .ok_or_else(|| io::Error::other("Mach sender process facts unavailable"))?;
        let proof = Self {
            audit,
            principal: crate::platform::ProcessPrincipal {
                pid: audit.pid(),
                start_time,
            },
            deadline,
        };
        proof
            .validate()
            .ok_or_else(|| io::Error::other("Mach sender changed"))?;
        Ok(proof)
    }

    pub(crate) fn validate(self) -> Option<PeerCredentials> {
        if Instant::now() >= self.deadline
            || self.audit.uid() != unsafe { libc::geteuid() }
            || self.audit.live_path().is_err()
            || super::process_parent_and_start_time(self.principal.pid)?.1
                != self.principal.start_time
            || self.audit.live_path().is_err()
        {
            return None;
        }
        Some(PeerCredentials {
            pid: self.principal.pid,
            uid: self.audit.uid(),
            start_time: Some(self.principal.start_time),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerRecord {
    namespace: String,
    generation: String,
    label: String,
    domain: String,
    owner: AuditToken,
    executable: PathBuf,
    executable_device: u64,
    executable_inode: u64,
    executable_size: u64,
    executable_ctime: i64,
    executable_ctime_nsec: i64,
    plist: PathBuf,
}

struct NamespaceGuard {
    directory: PathBuf,
    directory_file: File,
    lock: File,
    namespace: String,
}

fn namespace_location(socket: &Path) -> io::Result<(PathBuf, String)> {
    use std::os::unix::ffi::OsStrExt as _;
    let parent = socket
        .parent()
        .ok_or_else(|| io::Error::other("socket has no parent"))?
        .canonicalize()?;
    let name = socket
        .file_name()
        .ok_or_else(|| io::Error::other("socket has no name"))?;
    let mut hash = Sha256::new();
    hash.update(unsafe { libc::geteuid() }.to_ne_bytes());
    hash.update(parent.join(name).as_os_str().as_bytes());
    let namespace = format!("{:x}", hash.finalize());
    Ok((
        parent.join(format!(".zynk-authority-{namespace}")),
        namespace,
    ))
}

fn owned_regular(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unowned authority file",
        ));
    }
    Ok(())
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    owned_regular(&file)?;
    let mut bytes = Vec::new();
    (&mut file).take(RECORD_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(io::Error::other("authority record exceeds bound"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn create_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    owned_regular(&file)?;
    file.write_all(bytes)?;
    file.sync_all()
}

impl NamespaceGuard {
    fn from_handoff(socket: &Path, lock: File) -> io::Result<Self> {
        let (directory, namespace) = namespace_location(socket)?;
        owned_regular(&lock)?;
        let directory_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&directory)?;
        let guard = Self {
            directory,
            directory_file,
            lock,
            namespace,
        };
        guard.validate()?;
        // Re-locking succeeds only for the inherited locked description.
        // A fresh open of this same inode must still conflict with the owner.
        if unsafe { libc::flock(guard.lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        guard.validate_lease()?;
        Ok(guard)
    }

    fn validate_lease(&self) -> io::Result<()> {
        self.validate()?;
        // A fresh OFD must contend; never re-lock here to repair a lost lease.
        let contender = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.directory.join("lock"))?;
        if unsafe { libc::flock(contender.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Err(io::Error::other("handoff namespace lock was not held"));
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn acquire(socket: &Path, deadline: Instant, waited: &mut Duration) -> io::Result<Self> {
        let (directory, namespace) = namespace_location(socket)?;
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let directory_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&directory)?;
        let metadata = directory_file.metadata()?;
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unowned authority directory",
            ));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join("lock"))?;
        owned_regular(&lock)?;
        loop {
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::WouldBlock {
                return Err(error);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(error);
            }
            // The socket is already owned; an orderly predecessor may still
            // hold its lease while tearing down. Never steal or unlink it.
            let started = Instant::now();
            std::thread::sleep(remaining.min(LEASE_RETRY_INTERVAL));
            *waited += started.elapsed();
            if Instant::now() >= deadline {
                return Err(error);
            }
        }
        let guard = Self {
            directory,
            directory_file,
            lock,
            namespace,
        };
        guard.validate()?;
        Ok(guard)
    }

    fn validate(&self) -> io::Result<()> {
        owned_regular(&self.lock)?;
        let directory = self.directory_file.metadata()?;
        if !directory.is_dir()
            || directory.uid() != unsafe { libc::geteuid() }
            || directory.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "authority directory ownership changed",
            ));
        }
        for (path, held) in [
            (self.directory.clone(), &self.directory_file),
            (self.directory.join("lock"), &self.lock),
        ] {
            let actual = fs::symlink_metadata(path)?;
            let pinned = held.metadata()?;
            if actual.file_type().is_symlink()
                || actual.dev() != pinned.dev()
                || actual.ino() != pinned.ino()
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "authority inode changed",
                ));
            }
        }
        Ok(())
    }
}

fn bounded_command(
    program: &str,
    args: &[&std::ffi::OsStr],
    deadline: Instant,
) -> io::Result<std::process::Output> {
    use std::os::unix::process::CommandExt as _;
    let timeout = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "authority setup deadline"))?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let output =
        crate::platform::wait_for_plugin_startup(&mut child, timeout, RECORD_LIMIT as usize);
    if output.stdout.len() == RECORD_LIMIT as usize || output.stderr.len() == RECORD_LIMIT as usize
    {
        return Err(io::Error::other("authority command output exceeds bound"));
    }
    Ok(std::process::Output {
        status: output.status?,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

fn launchctl(args: &[&str], deadline: Instant) -> io::Result<std::process::Output> {
    bounded_command(
        "/bin/launchctl",
        &args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>(),
        deadline,
    )
}

fn successful(output: std::process::Output) -> io::Result<Vec<u8>> {
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "authority command failed: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout)
}

#[derive(Debug, PartialEq, Eq)]
struct JobState {
    pid: Option<u32>,
    running: bool,
}

fn parse_job(bytes: &[u8], record: &OwnerRecord) -> io::Result<JobState> {
    let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    let mut lines = text.lines();
    if lines.next() != Some(format!("{}/{} = {{", record.domain, record.label).as_str()) {
        return Err(io::Error::other("unrecognized launchd job identity"));
    }
    let mut path = None;
    let mut state = None;
    let mut pid = None;
    for line in lines.filter(|line| line.starts_with('\t') && !line.starts_with("\t\t")) {
        if let Some(value) = line.strip_prefix("\tpath = ") {
            if path.replace(value).is_some() {
                return Err(io::Error::other("duplicate launchd path"));
            }
        } else if let Some(value) = line.strip_prefix("\tstate = ") {
            if state.replace(value).is_some() {
                return Err(io::Error::other("duplicate launchd state"));
            }
        } else if let Some(value) = line.strip_prefix("\tpid = ") {
            if pid
                .replace(value.parse::<u32>().map_err(io::Error::other)?)
                .is_some()
            {
                return Err(io::Error::other("duplicate launchd pid"));
            }
        }
    }
    if path != record.plist.to_str() {
        return Err(io::Error::other(
            "launchd job is not bound to the owned plist",
        ));
    }
    match state {
        Some("running") if pid.is_some_and(|pid| pid > 0) => Ok(JobState { pid, running: true }),
        Some("not running") if pid.is_none() => Ok(JobState {
            pid,
            running: false,
        }),
        _ => Err(io::Error::other("unrecognized launchd ownership state")),
    }
}

fn query_job(record: &OwnerRecord, deadline: Instant) -> io::Result<Option<JobState>> {
    let output = launchctl(
        &["print", &format!("{}/{}", record.domain, record.label)],
        deadline,
    )?;
    if job_is_absent(&output, record) {
        return Ok(None);
    }
    parse_job(&successful(output)?, record).map(Some)
}

fn job_is_absent(output: &std::process::Output, record: &OwnerRecord) -> bool {
    let uid = record.owner.uid();
    if uid != unsafe { libc::geteuid() } {
        return false;
    }
    let domain = if record.domain == format!("gui/{uid}") {
        "user gui"
    } else if record.domain == format!("user/{uid}") {
        "uid"
    } else {
        return false;
    };
    if !output.stdout.is_empty() {
        return false;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(113) => {
            stderr
                == format!(
                    "Bad request.\nCould not find service \"{}\" in domain for {domain}: {}\n",
                    record.label,
                    record.owner.uid(),
                )
        }
        Some(112) => stderr == format!("Bad request.\nCould not find domain for {domain}: {uid}\n"),
        _ => false,
    }
}

fn pinned_executable(record: &OwnerRecord, token: AuditToken) -> io::Result<()> {
    if token.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "foreign registrar UID",
        ));
    }
    let path = token.live_path()?;
    let metadata = fs::metadata(&path)?;
    let expected = fs::metadata(&record.executable)?;
    if !metadata.is_file()
        || metadata.dev() != record.executable_device
        || metadata.ino() != record.executable_inode
        || expected.dev() != record.executable_device
        || expected.ino() != record.executable_inode
        || expected.len() != record.executable_size
        || expected.ctime() != record.executable_ctime
        || expected.ctime_nsec() != record.executable_ctime_nsec
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "authority executable changed",
        ));
    }
    token.live_path()?;
    Ok(())
}

struct Registration {
    guard: Arc<NamespaceGuard>,
    record: OwnerRecord,
    submitted: bool,
    cleanup_armed: bool,
    _executable_file: File,
}

fn recover_stale(guard: &NamespaceGuard, deadline: Instant) -> io::Result<()> {
    let descriptor = guard.directory.join("owner.json");
    let record: OwnerRecord = match read_record(&descriptor) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let uid = unsafe { libc::geteuid() };
    if record.namespace != guard.namespace
        || record.owner.uid() != uid
        || record.generation.is_empty()
        || !record
            .generation
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        || record.label
            != format!(
                "gg.zevs.zynk.{uid}.{}.{}",
                guard.namespace, record.generation
            )
        || record.plist != guard.directory.join(format!("{}.plist", record.generation))
        || ![format!("user/{uid}"), format!("gui/{uid}")].contains(&record.domain)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unknown authority owner record",
        ));
    }
    match record.owner.live_path() {
        Ok(_) => return Err(io::Error::other("authority owner generation is still live")),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
        Err(_) => return Err(io::Error::other("authority owner generation is unreadable")),
    }
    guard.validate()?;
    if let Some(job) = query_job(&record, deadline)? {
        if job.running || job.pid.is_some() {
            return Err(io::Error::other("refusing to recover a live registrar job"));
        }
        successful(launchctl(
            &["bootout", &format!("{}/{}", record.domain, record.label)],
            deadline,
        )?)?;
    }
    guard.validate()?;
    let current: OwnerRecord = read_record(&descriptor)?;
    if current != record {
        return Err(io::Error::other("authority record changed during recovery"));
    }
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&record.plist)
    {
        owned_regular(&file)?;
        fs::remove_file(&record.plist)?;
    }
    fs::remove_file(descriptor)
}

impl Registration {
    fn create(socket: &Path, deadline: Instant, waited: &mut Duration) -> io::Result<Self> {
        let guard = Arc::new(NamespaceGuard::acquire(socket, deadline, waited)?);
        recover_stale(&guard, deadline)?;
        Self::create_under_guard(guard, deadline)
    }

    fn create_under_guard(guard: Arc<NamespaceGuard>, deadline: Instant) -> io::Result<Self> {
        let owner = AuditToken::current()?;
        let executable = std::env::current_exe()?.canonicalize()?;
        let executable_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&executable)?;
        let metadata = executable_file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("zynk executable is not a regular file"));
        }
        let manager = String::from_utf8(successful(launchctl(&["managername"], deadline)?)?)
            .map_err(io::Error::other)?;
        let domain = match manager.trim() {
            "Aqua" => format!("gui/{}", owner.uid()),
            "Background" | "StandardIO" => format!("user/{}", owner.uid()),
            _ => return Err(io::Error::other("unrecognized launchd user domain")),
        };
        let generation = format!(
            "{:x}-{:x}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_nanos()
        );
        let label = format!(
            "gg.zevs.zynk.{}.{}.{}",
            owner.uid(),
            guard.namespace,
            generation
        );
        if label.len() >= 128 {
            return Err(io::Error::other("authority service label too long"));
        }
        let plist = guard.directory.join(format!("{generation}.plist"));
        let record = OwnerRecord {
            namespace: guard.namespace.clone(),
            generation,
            label,
            domain,
            owner,
            executable,
            executable_device: metadata.dev(),
            executable_inode: metadata.ino(),
            executable_size: metadata.len(),
            executable_ctime: metadata.ctime(),
            executable_ctime_nsec: metadata.ctime_nsec(),
            plist,
        };
        pinned_executable(&record, owner)?;
        let descriptor = guard.directory.join("owner.json");
        create_private(
            &descriptor,
            &serde_json::to_vec(&record).map_err(io::Error::other)?,
        )?;
        let registration = Self {
            guard,
            record,
            submitted: false,
            cleanup_armed: true,
            _executable_file: executable_file,
        };
        registration.write_plist(&descriptor, deadline)?;
        Ok(registration)
    }

    fn write_plist(&self, descriptor: &Path, deadline: Instant) -> io::Result<()> {
        let json = self
            .guard
            .directory
            .join(format!("{}.json", self.record.generation));
        let session = if self.record.domain.starts_with("gui/") {
            "Aqua"
        } else {
            "Background"
        };
        let value = serde_json::json!({
            "Label": self.record.label, "RunAtLoad": true, "KeepAlive": false,
            "LaunchOnlyOnce": true, "LimitLoadToSessionType": session,
            "ProgramArguments": [self.record.executable, "__authority-registrar", descriptor],
            "MachServices": {self.record.label.clone(): true},
            "StandardOutPath": "/dev/null", "StandardErrorPath": "/dev/null"
        });
        create_private(
            &json,
            &serde_json::to_vec(&value).map_err(io::Error::other)?,
        )?;
        let output = bounded_command(
            "/usr/bin/plutil",
            &[
                "-convert".as_ref(),
                "xml1".as_ref(),
                "-o".as_ref(),
                self.record.plist.as_os_str(),
                json.as_os_str(),
            ],
            deadline,
        );
        let _ = fs::remove_file(json);
        successful(output?)?;
        fs::set_permissions(&self.record.plist, fs::Permissions::from_mode(0o600))?;
        self.guard.validate()
    }

    fn register(&mut self, deadline: Instant) -> io::Result<Port> {
        self.guard.validate()?;
        pinned_executable(&self.record, self.record.owner)?;
        let plist = self
            .record
            .plist
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 plist"))?;
        self.submitted = true;
        successful(launchctl(
            &["bootstrap", &self.record.domain, plist],
            deadline,
        )?)?;
        let destination = loop {
            match Port::lookup(&self.record.label) {
                Ok(port) => break port,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Err(error) => return Err(error),
            }
        };
        let reply = Port::receive()?;
        mach::send(
            &destination,
            Some(&reply),
            None,
            self.record.generation.as_bytes(),
            deadline.saturating_duration_since(Instant::now()),
        )?;
        let response = mach::receive(
            &reply,
            RECORD_LIMIT as usize,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        if response.bytes != self.record.generation.as_bytes()
            || query_job(&self.record, deadline)?.and_then(|job| job.pid)
                != Some(response.audit.pid())
        {
            return Err(io::Error::other(
                "registrar is not the submitted launchd job",
            ));
        }
        pinned_executable(&self.record, response.audit)?;
        let receiver = response
            .right
            .ok_or_else(|| io::Error::other("registrar did not transfer authority"))?;
        let ack = response
            .reply
            .ok_or_else(|| io::Error::other("registrar acknowledgment right missing"))?;
        mach::send(
            &ack,
            None,
            None,
            b"owned",
            deadline.saturating_duration_since(Instant::now()),
        )?;
        self.guard.validate()?;
        Ok(receiver)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if !self.cleanup_armed || self.guard.validate().is_err() {
            return;
        }
        let descriptor = self.guard.directory.join("owner.json");
        if !read_record::<OwnerRecord>(&descriptor).is_ok_and(|record| record == self.record) {
            tracing::warn!("authority cleanup refused changed ownership record");
            return;
        }
        if self.submitted {
            let deadline = Instant::now() + Duration::from_secs(2);
            match query_job(&self.record, deadline) {
                Ok(Some(_)) => {
                    if !launchctl(
                        &[
                            "bootout",
                            &format!("{}/{}", self.record.domain, self.record.label),
                        ],
                        deadline,
                    )
                    .is_ok_and(|output| output.status.success())
                    {
                        return;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "authority cleanup refused unknown job state");
                    return;
                }
            }
        }
        if read_record::<OwnerRecord>(&descriptor).is_ok_and(|record| record == self.record) {
            let _ = fs::remove_file(descriptor);
            let _ = fs::remove_file(&self.record.plist);
        }
    }
}

fn receive_registrar_offer(
    service: &Port,
    record: &OwnerRecord,
    deadline: Instant,
) -> io::Result<mach::Received> {
    loop {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "authority registrar owner deadline",
            ));
        }
        let offer = match mach::receive(
            service,
            RECORD_LIMIT as usize,
            deadline.saturating_duration_since(Instant::now()),
        ) {
            Ok(offer) => offer,
            Err(error) if mach::custody_is_unknown(&error) => return Err(error),
            Err(_) => continue,
        };
        if offer.audit == record.owner
            && offer.bytes == record.generation.as_bytes()
            && offer.right.is_none()
            && offer.reply.is_some()
        {
            return Ok(offer);
        }
    }
}

pub(crate) fn run_authority_mode(args: &[String]) -> Option<io::Result<()>> {
    if args.get(1).map(String::as_str) == Some("__authority-call") {
        return Some((|| {
            if args.len() != 2 {
                return Err(io::Error::other(
                    "authority helper takes one stdin request only",
                ));
            }
            // This early helper mode is a fresh process, never a server/TUI.
            // Leave the watchdog armed through stdout flushing and main's exit.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = libc::SIG_DFL;
                if libc::sigemptyset(&mut action.sa_mask) != 0
                    || libc::sigaction(libc::SIGALRM, &action, std::ptr::null_mut()) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                let mut mask: libc::sigset_t = std::mem::zeroed();
                if libc::sigemptyset(&mut mask) != 0
                    || libc::sigaddset(&mut mask, libc::SIGALRM) != 0
                {
                    return Err(io::Error::last_os_error());
                }
                let result = libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
                if result != 0 {
                    return Err(io::Error::from_raw_os_error(result));
                }
                libc::alarm(5);
            }
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            let mut bytes = Vec::new();
            io::stdin()
                .take(MAX_REQUEST_BYTES as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_REQUEST_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "authority helper request exceeds 1 MiB",
                ));
            }
            let request: Request = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
            let response = request_authority(
                &crate::api::socket_path(),
                &request,
                deadline.saturating_duration_since(Instant::now()),
            )
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "authority helper permits only the five caller-bound methods",
                )
            })??;
            let refused = response.get("error").is_some();
            let mut stdout = io::stdout().lock();
            serde_json::to_writer(&mut stdout, &response).map_err(io::Error::other)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            if refused {
                return Err(io::Error::other("authority request refused"));
            }
            Ok(())
        })());
    }
    if args.get(1).map(String::as_str) != Some("__authority-registrar") {
        return None;
    }
    Some((|| {
        if args.len() != 3 {
            return Err(io::Error::other("invalid authority registrar arguments"));
        }
        let record: OwnerRecord = read_record(Path::new(&args[2]))?;
        pinned_executable(&record, record.owner)?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let service = Port::check_in(&record.label)?;
        let offer = receive_registrar_offer(&service, &record, deadline)?;
        pinned_executable(&record, offer.audit)?;
        let reply = offer
            .reply
            .ok_or_else(|| io::Error::other("authority registrar reply missing"))?;
        let ack = Port::receive()?;
        mach::send(
            &reply,
            Some(&ack),
            Some(service),
            record.generation.as_bytes(),
            deadline.saturating_duration_since(Instant::now()),
        )?;
        let accepted = mach::receive(
            &ack,
            1024,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        if accepted.audit != record.owner || accepted.bytes != b"owned" {
            return Err(io::Error::other(
                "authority registrar ownership not acknowledged",
            ));
        }
        pinned_executable(&record, accepted.audit)
    })())
}

type Dispatch = Arc<dyn Fn(Request, AuthorityProof, Arc<AtomicBool>) -> String + Send + Sync>;

pub(crate) struct AuthorityServer {
    registration: Option<Registration>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<Option<Port>>>,
    status: Arc<Mutex<PaneAuthorityStatus>>,
    dispatch: Option<Dispatch>,
    parked: Option<Port>,
    custody_witness: Option<Port>,
    import_principal: Option<AuditToken>,
    import_image: Option<(File, fs::Metadata)>,
}

pub(crate) const fn authority_handoff_version() -> u32 {
    3
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffAuthority {
    version: u32,
    record: Option<OwnerRecord>,
}

pub(crate) fn validate_authority_handoff(value: Option<&serde_json::Value>) -> io::Result<()> {
    let value =
        value.ok_or_else(|| io::Error::other("Darwin authority handoff extension missing"))?;
    let extension: HandoffAuthority =
        serde_json::from_value(value.clone()).map_err(io::Error::other)?;
    if extension.version != 1 {
        return Err(io::Error::other(
            "unsupported Darwin authority handoff extension",
        ));
    }
    Ok(())
}

impl AuthorityServer {
    pub(crate) fn install_dispatch(
        &mut self,
        dispatch: impl Fn(Request, AuthorityProof, Arc<AtomicBool>) -> String + Send + Sync + 'static,
    ) {
        self.dispatch = Some(Arc::new(dispatch));
    }

    pub(crate) fn prepare_handoff(
        &mut self,
        import_exe: Option<&Path>,
    ) -> io::Result<Option<serde_json::Value>> {
        if let Some(registration) = &self.registration {
            registration.guard.validate()?;
            let path = import_exe
                .map(Path::to_path_buf)
                .map(Ok)
                .unwrap_or_else(std::env::current_exe)?
                .canonicalize()?;
            let image = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
                .open(path)?;
            let metadata = image.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::other("handoff image is not a regular file"));
            }
            self.import_image = Some((image, metadata));
            let witness = Port::lookup(&registration.record.label)?;
            self.custody_witness = Some(witness);
            self.stop.store(true, Ordering::Release);
            #[cfg(debug_assertions)]
            let checkpoint =
                std::env::var_os("ZYNK_TEST_AUTHORITY_HANDOFF_BARRIER").map(PathBuf::from);
            #[cfg(debug_assertions)]
            let join_started = Instant::now();
            #[cfg(debug_assertions)]
            if let Some(root) = &checkpoint {
                fs::write(root.join("quiescing"), b"")?;
            }
            if let Some(worker) = self.worker.take() {
                self.parked = worker
                    .join()
                    .map_err(|_| io::Error::other("authority worker panicked"))?;
            }
            #[cfg(debug_assertions)]
            if let Some(root) = &checkpoint {
                fs::write(
                    root.join("joined-ms"),
                    join_started.elapsed().as_millis().to_string(),
                )?;
            }
            if self.parked.is_none() {
                return Err(io::Error::other("authority receiver custody unavailable"));
            }
            set_status(
                &self.status,
                "initializing",
                Some("live handoff in progress".into()),
            );
        }
        Ok(Some(
            serde_json::to_value(HandoffAuthority {
                version: 1,
                record: self
                    .registration
                    .as_ref()
                    .map(|registration| registration.record.clone()),
            })
            .map_err(io::Error::other)?,
        ))
    }

    pub(crate) fn transfer_handoff(
        &mut self,
        stream: &std::os::unix::net::UnixStream,
        child: &std::process::Child,
    ) -> io::Result<()> {
        let Some(registration) = &self.registration else {
            return Ok(());
        };
        registration.guard.validate()?;
        let receiver = self
            .parked
            .as_ref()
            .ok_or_else(|| io::Error::other("authority not quiesced"))?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "authority handoff offer deadline",
                ));
            }
            let request = match mach::receive(
                receiver,
                MAX_REQUEST_BYTES,
                deadline.saturating_duration_since(Instant::now()),
            ) {
                Ok(request) => request,
                Err(error) if mach::custody_is_unknown(&error) => return Err(error),
                Err(_) => continue,
            };
            if request.audit.pid() != child.id()
                || request.audit.uid() != registration.record.owner.uid()
                || request.bytes != registration.record.generation.as_bytes()
                || request.right.is_some()
            {
                if let Some(reply) = request.reply {
                    let id = serde_json::from_slice::<Request>(&request.bytes)
                        .map(|request| request.id)
                        .unwrap_or_default();
                    let response = serde_json::json!({"id":id, "error":{"code":"authority_initializing", "message":"Darwin authority handoff in progress; request not submitted"}}).to_string();
                    if let Err(error) = mach::send(
                        &reply,
                        None,
                        None,
                        response.as_bytes(),
                        deadline.saturating_duration_since(Instant::now()),
                    ) {
                        if mach::custody_is_unknown(&error) {
                            return Err(error);
                        }
                    }
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "authority handoff offer deadline",
                    ));
                }
                continue;
            }
            // The owned child remains unreaped. Pin its audit generation before
            // moving custody; the record file is discovery, never this proof.
            let (image, pinned) = self
                .import_image
                .as_ref()
                .ok_or_else(|| io::Error::other("handoff image not pinned"))?;
            let observed = fs::metadata(request.audit.live_path()?)?;
            if image_identity(&observed) != image_identity(pinned)
                || image_identity(&image.metadata()?) != image_identity(pinned)
            {
                return Err(io::Error::other(
                    "import executable must be the zynk binary itself on macOS",
                ));
            }
            request.audit.live_path()?;
            let reply = request
                .reply
                .ok_or_else(|| io::Error::other("handoff offer reply absent"))?;
            // The unreaped child's stream and audited offer must name the same
            // generation before either descriptor or receive-right custody moves.
            if AuditToken::socket_peer(stream)? != request.audit {
                return Err(io::Error::other(
                    "handoff stream is not the audited importer",
                ));
            }
            crate::server::handoff::send_fds(stream, &[registration.guard.lock.as_raw_fd()])?;
            self.import_principal = Some(request.audit);
            let receiver = self
                .parked
                .take()
                .ok_or_else(|| io::Error::other("authority receiver absent"))?;
            return mach::send(
                &reply,
                None,
                Some(receiver),
                registration.record.generation.as_bytes(),
                deadline.saturating_duration_since(Instant::now()),
            );
        }
    }

    pub(crate) fn import_handoff(
        value: Option<&serde_json::Value>,
        stream: &std::os::unix::net::UnixStream,
    ) -> io::Result<Option<Self>> {
        validate_authority_handoff(value)?;
        let extension: HandoffAuthority = serde_json::from_value(
            value
                .cloned()
                .ok_or_else(|| io::Error::other("authority extension absent"))?,
        )
        .map_err(io::Error::other)?;
        let mut server = Self {
            registration: None,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            status: Arc::new(Mutex::new(PaneAuthorityStatus {
                state: "initializing".into(),
                cause: Some("waiting for handoff commit".into()),
            })),
            dispatch: None,
            parked: None,
            custody_witness: None,
            import_principal: None,
            import_image: None,
        };
        let Some(record) = extension.record else {
            set_status(
                &server.status,
                "unavailable",
                Some("source authority unavailable".into()),
            );
            return Ok(Some(server));
        };
        record.owner.live_path()?;
        let executable_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(std::env::current_exe()?.canonicalize()?)?;
        let destination = Port::lookup(&record.label)?;
        let reply = Port::receive()?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        mach::send(
            &destination,
            Some(&reply),
            None,
            record.generation.as_bytes(),
            SETUP_TIMEOUT,
        )?;
        let fds = crate::server::handoff::recv_fds(stream, 1)?;
        let lock = unsafe { File::from_raw_fd(fds[0]) };
        if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let guard = Arc::new(NamespaceGuard::from_handoff(
            &crate::api::socket_path(),
            lock,
        )?);
        let actual: OwnerRecord = read_record(&guard.directory.join("owner.json"))?;
        if record.namespace != guard.namespace || actual != record {
            return Err(io::Error::other("authority handoff owner changed"));
        }
        let response = mach::receive(
            &reply,
            RECORD_LIMIT as usize,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        if response.audit != record.owner
            || response.bytes != record.generation.as_bytes()
            || response.reply.is_some()
        {
            return Err(io::Error::other("authority handoff sender mismatch"));
        }
        response.audit.live_path()?;
        server.parked = Some(
            response
                .right
                .ok_or_else(|| io::Error::other("authority handoff receiver absent"))?,
        );
        server.registration = Some(Registration {
            guard,
            record,
            submitted: true,
            cleanup_armed: false,
            _executable_file: executable_file,
        });
        Ok(Some(server))
    }

    pub(crate) fn rollback_handoff(&mut self) -> io::Result<()> {
        let result = self.restore_handoff();
        if let Err(error) = &result {
            set_status(&self.status, "unavailable", Some(error.to_string()));
        }
        result
    }

    fn restore_handoff(&mut self) -> io::Result<()> {
        if self.custody_witness.is_none() {
            return Ok(());
        }
        self.registration
            .as_ref()
            .ok_or_else(|| io::Error::other("authority registration absent"))?
            .guard
            .validate_lease()?;
        if self.parked.is_none() {
            let witness = self
                .custody_witness
                .as_ref()
                .ok_or_else(|| io::Error::other("custody witness absent"))?;
            if !witness.is_dead_name()? {
                return Err(io::Error::other("handoff receiver remains live or unknown"));
            }
            if let Some(principal) = self.import_principal {
                if principal
                    .live_path()
                    .err()
                    .and_then(|error| error.raw_os_error())
                    != Some(libc::ESRCH)
                {
                    return Err(io::Error::other("import generation death is not proven"));
                }
            }
            let registration = self
                .registration
                .as_ref()
                .ok_or_else(|| io::Error::other("authority registration absent"))?;
            // Re-registration must not silently repin a new on-disk image.
            // Existing receiver use needs only the live owner generation;
            // creating a new registrar still obeys the owner-start image pin.
            pinned_executable(&registration.record, registration.record.owner)?;
            let original_image = (
                registration.record.executable_device,
                registration.record.executable_inode,
                registration.record.executable_size,
                registration.record.executable_ctime,
                registration.record.executable_ctime_nsec,
            );
            let guard = registration.guard.clone();
            self.registration.take();
            let deadline = Instant::now() + SETUP_TIMEOUT;
            let mut replacement = Registration::create_under_guard(guard, deadline)?;
            if image_identity(&replacement._executable_file.metadata()?) != original_image {
                return Err(io::Error::other(
                    "owner-start image changed before re-registration",
                ));
            }
            self.parked = Some(replacement.register(deadline)?);
            self.registration = Some(replacement);
        }
        self.custody_witness.take();
        self.import_principal.take();
        self.import_image.take();
        self.resume()
    }

    pub(crate) fn commit_handoff_source(&mut self) {
        if let Some(registration) = &mut self.registration {
            registration.cleanup_armed = false;
        }
        self.custody_witness.take();
        set_status(
            &self.status,
            "unavailable",
            Some("authority transferred to successor".into()),
        );
    }

    pub(crate) fn commit_handoff_import(&mut self) {
        let result = (|| {
            let Some(registration) = &mut self.registration else {
                return Ok(());
            };
            registration.guard.validate()?;
            if read_record::<OwnerRecord>(&registration.guard.directory.join("owner.json"))?
                != registration.record
            {
                return Err(io::Error::other("authority owner changed before commit"));
            }
            let metadata = registration._executable_file.metadata()?;
            let mut successor = registration.record.clone();
            successor.owner = AuditToken::current()?;
            successor.executable = std::env::current_exe()?;
            successor.executable_device = metadata.dev();
            successor.executable_inode = metadata.ino();
            successor.executable_size = metadata.len();
            successor.executable_ctime = metadata.ctime();
            successor.executable_ctime_nsec = metadata.ctime_nsec();
            pinned_executable(&successor, successor.owner)?;
            let path = registration
                .guard
                .directory
                .join(format!("{}.successor.json", successor.generation));
            create_private(
                &path,
                &serde_json::to_vec(&successor).map_err(io::Error::other)?,
            )?;
            fs::rename(path, registration.guard.directory.join("owner.json"))?;
            registration.record = successor;
            registration.cleanup_armed = true;
            self.resume()
        })();
        if let Err(error) = result {
            self.parked.take();
            set_status(&self.status, "unavailable", Some(error.to_string()));
            tracing::warn!(%error, "committed Darwin authority unavailable; terminal continues");
        }
    }

    pub(crate) fn start(
        socket: &Path,
        dispatch: impl Fn(Request, AuthorityProof, Arc<AtomicBool>) -> String + Send + Sync + 'static,
    ) -> Self {
        let started = Instant::now();
        let mut lease_wait = Duration::ZERO;
        let mut server = Self {
            registration: None,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            status: Arc::new(Mutex::new(PaneAuthorityStatus {
                state: "unavailable".into(),
                cause: None,
            })),
            dispatch: Some(Arc::new(dispatch)),
            parked: None,
            custody_witness: None,
            import_principal: None,
            import_image: None,
        };
        let result = (|| {
            let mut registration =
                Registration::create(socket, started + SETUP_TIMEOUT, &mut lease_wait)?;
            let receiver = registration.register(started + SETUP_TIMEOUT)?;
            server.registration = Some(registration);
            server.parked = Some(receiver);
            server.resume()
        })();
        if let Err(error) = result {
            set_status(&server.status, "unavailable", Some(error.to_string()));
            server.registration.take();
            tracing::warn!(%error, elapsed_ms = started.elapsed().as_millis() as u64,
                lease_wait_ms = lease_wait.as_millis() as u64, "Darwin pane authority unavailable");
        } else {
            tracing::info!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                lease_wait_ms = lease_wait.as_millis() as u64,
                "Darwin authority setup completed"
            );
        }
        server
    }

    fn resume(&mut self) -> io::Result<()> {
        let dispatch = self
            .dispatch
            .clone()
            .ok_or_else(|| io::Error::other("authority dispatcher absent"))?;
        let receiver = self
            .parked
            .take()
            .ok_or_else(|| io::Error::other("authority receiver absent"))?;
        self.stop.store(false, Ordering::Release);
        let stopping = self.stop.clone();
        let status = self.status.clone();
        set_status(&self.status, "ready", None);
        self.worker = Some(std::thread::Builder::new().name("pane-authority".into()).spawn(move || {
                while !stopping.load(Ordering::Acquire) {
                    let request = match mach::receive(
                        &receiver,
                        MAX_REQUEST_BYTES,
                        Duration::from_millis(25),
                    ) {
                        Ok(request) => request,
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue
                        }
                        Err(error) => {
                            tracing::warn!(%error, "refused Mach authority envelope");
                            continue;
                        }
                    };
                    let Some(reply) = request.reply else {
                        continue;
                    };
                    if request.right.is_some() {
                        continue;
                    }
                    let decoded = serde_json::from_slice::<Request>(&request.bytes).map_err(io::Error::other);
                    let id = decoded.as_ref().map(|request| request.id.clone()).unwrap_or_default();
                    let response = (|| {
                        let value = decoded?;
                        if crate::api::pane_bound_target(&value.method).is_none() {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "method is not caller-bound",
                            ));
                        }
                        let proof = AuthorityProof::capture(
                            request.audit,
                            Instant::now() + REQUEST_TIMEOUT,
                        )?;
                        #[cfg(debug_assertions)]
                        if let Some(root) = std::env::var_os("ZYNK_TEST_AUTHORITY_HANDOFF_BARRIER") {
                            let root = PathBuf::from(root);
                            fs::write(root.join("admitted"), b"")?;
                            let deadline = Instant::now() + REQUEST_TIMEOUT;
                            while !root.join("release").exists() {
                                if Instant::now() >= deadline {
                                    return Err(io::Error::new(io::ErrorKind::TimedOut, "test authority barrier"));
                                }
                                std::thread::sleep(Duration::from_millis(1));
                            }
                        }
                        Ok(dispatch(value, proof, stopping.clone()))
                    })();
                    let response = response.unwrap_or_else(|error| serde_json::json!({
                        "id": id, "error": {"code":"caller_outside_pane", "message": error.to_string()}
                    }).to_string());
                    if let Err(error) = mach::send(&reply, None, None, response.as_bytes(), REQUEST_TIMEOUT) {
                        if mach::custody_is_unknown(&error) {
                            set_status(&status, "unavailable", Some(error.to_string()));
                            // No retry and no further authority after indeterminate custody.
                            return None;
                        }
                    }
                }
                Some(receiver)
        })?);
        Ok(())
    }

    pub(crate) fn status_source(&self) -> Option<Arc<Mutex<PaneAuthorityStatus>>> {
        Some(self.status.clone())
    }
}

fn set_status(status: &Mutex<PaneAuthorityStatus>, state: &str, cause: Option<String>) {
    let mut status = status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    status.state = state.into();
    status.cause = cause;
}

fn image_identity(metadata: &fs::Metadata) -> (u64, u64, u64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

impl Drop for AuthorityServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.registration.take();
    }
}

pub(crate) fn request_authority(
    socket: &Path,
    request: &Request,
    timeout: Duration,
) -> Option<io::Result<serde_json::Value>> {
    crate::api::pane_bound_target(&request.method)?;
    Some((|| {
        let bytes = serde_json::to_vec(request).map_err(io::Error::other)?;
        if bytes.len() > MAX_REQUEST_BYTES {
            return Ok(
                serde_json::json!({"id":request.id,"error":{"code":"request_too_large","message":"Mach request exceeds 1 MiB"}}),
            );
        }
        let prepared = (|| {
            let (directory, namespace) = namespace_location(socket)?;
            let record: OwnerRecord = read_record(&directory.join("owner.json"))?;
            if record.namespace != namespace || record.owner.uid() != unsafe { libc::geteuid() } {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "authority namespace mismatch",
                ));
            }
            record.owner.live_path()?;
            let destination = Port::lookup(&record.label)?;
            let reply = Port::receive()?;
            Ok::<_, io::Error>((record, destination, reply))
        })();
        let (record, destination, reply) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(serde_json::json!({"id":request.id,"error":{
                    "code":"caller_outside_pane","message":format!("Darwin Mach authority unavailable: {error}")
                }}))
            }
        };
        let deadline = Instant::now() + timeout;
        if let Err(error) = mach::send(&destination, Some(&reply), None, &bytes, timeout) {
            if mach::not_submitted(&error) {
                return Ok(serde_json::json!({"id":request.id,"error":{
                    "code":"caller_outside_pane","message":format!("Darwin Mach authority unavailable; request not submitted: {error}")
                }}));
            }
            return Err(error);
        }
        let received = mach::receive(
            &reply,
            MAX_REPLY_BYTES,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        if received.audit != record.owner || received.right.is_some() || received.reply.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Mach reply owner changed; outcome unknown",
            ));
        }
        received.audit.live_path()?;
        let value: serde_json::Value =
            serde_json::from_slice(&received.bytes).map_err(io::Error::other)?;
        if value.get("id").and_then(serde_json::Value::as_str) != Some(request.id.as_str()) {
            return Err(io::Error::other(
                "Mach response request ID mismatch; outcome unknown",
            ));
        }
        Ok(value)
    })())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_proof_rejects_changed_generation_uid_start_time_and_deadline() {
        let proof = AuthorityProof::capture(
            AuditToken::current().unwrap(),
            Instant::now() + REQUEST_TIMEOUT,
        )
        .unwrap();
        assert!(proof.validate().is_some());
        let mut generation = proof;
        let mut value = serde_json::to_value(generation.audit).unwrap();
        value[7] = serde_json::json!(value[7].as_u64().unwrap() ^ 1);
        generation.audit = serde_json::from_value(value).unwrap();
        assert!(generation.validate().is_none());
        let mut foreign = proof;
        let mut value = serde_json::to_value(foreign.audit).unwrap();
        value[1] = serde_json::json!(value[1].as_u64().unwrap() + 1);
        foreign.audit = serde_json::from_value(value).unwrap();
        assert!(foreign.validate().is_none());
        let mut changed_start = proof;
        changed_start.principal.start_time ^= 1;
        assert!(changed_start.validate().is_none());
        let mut expired = proof;
        expired.deadline = Instant::now();
        assert!(expired.validate().is_none());
    }

    #[test]
    fn handoff_does_not_loan_a_guard_to_an_unproven_importer() {
        let root = tempfile::tempdir().unwrap();
        let mut server = quiesced_test_authority(&root.path().join("api.sock"));
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let (owner, importer) = std::os::unix::net::UnixStream::pair().unwrap();
        importer
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let (loan, result) = std::thread::scope(|scope| {
            let transfer = scope.spawn(|| server.transfer_handoff(&owner, &child));
            let loan = crate::server::handoff::recv_fds(&importer, 1)
                .ok()
                .map(|fds| unsafe { File::from_raw_fd(fds[0]) });
            (loan, transfer.join().unwrap())
        });
        let _ = child.kill();
        let _ = child.wait();
        assert!(result.is_err(), "an importer without an offer was accepted");
        server.rollback_handoff().unwrap();
        assert!(
            loan.is_none(),
            "an unproven importer received the namespace guard"
        );
    }

    #[test]
    fn rollback_reports_unavailable_when_the_namespace_lease_was_lost() {
        let root = tempfile::tempdir().unwrap();
        let mut server = quiesced_test_authority(&root.path().join("api.sock"));
        let lock = &server.registration.as_ref().unwrap().guard.lock;
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) }, 0);
        let result = server.rollback_handoff();
        let state = server.status.lock().unwrap().clone();
        assert!(
            result.is_err(),
            "rollback resumed without the lease: {state:?}"
        );
        assert_eq!(state.state, "unavailable");
        assert!(state.cause.unwrap().contains("lock was not held"));
    }

    fn quiesced_test_authority(socket: &Path) -> AuthorityServer {
        let registration = Registration::create(
            socket,
            Instant::now() + SETUP_TIMEOUT,
            &mut Duration::default(),
        )
        .unwrap();
        let receiver = Port::receive().unwrap();
        let witness = receiver.make_send().unwrap();
        AuthorityServer {
            registration: Some(registration),
            stop: Arc::new(AtomicBool::new(true)),
            worker: None,
            status: Arc::new(Mutex::new(PaneAuthorityStatus {
                state: "initializing".into(),
                cause: None,
            })),
            dispatch: Some(Arc::new(|_, _, _| "{}".into())),
            parked: Some(receiver),
            custody_witness: Some(witness),
            import_principal: None,
            import_image: None,
        }
    }

    #[test]
    fn mach_only_request_and_reply_budgets_match_adr_0017() {
        assert_eq!(MAX_REQUEST_BYTES, 1024 * 1024);
        assert_eq!(MAX_REPLY_BYTES, 8 * 1024 * 1024);
    }

    #[test]
    fn fresh_registration_waits_for_a_predecessor_namespace_lease() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("api.sock");
        let predecessor =
            NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default()).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(predecessor);
        });
        let started = Instant::now();
        let mut waited = Duration::ZERO;
        let result = Registration::create(&socket, started + SETUP_TIMEOUT, &mut waited);
        let elapsed = started.elapsed();
        release.join().unwrap();
        assert!(
            result.is_ok(),
            "fresh registration refused after {elapsed:?}: {:?}",
            result.err()
        );
        assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
        assert!(waited >= Duration::from_millis(250), "{waited:?}");
        assert!(elapsed < SETUP_TIMEOUT, "{elapsed:?}");
    }

    #[test]
    fn fresh_registration_refuses_a_predecessor_lease_at_the_setup_deadline() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("api.sock");
        let predecessor =
            NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default()).unwrap();
        let inode = predecessor.lock.metadata().unwrap().ino();
        let budget = Duration::from_millis(150);
        let started = Instant::now();
        let mut waited = Duration::ZERO;
        let error = Registration::create(&socket, started + budget, &mut waited)
            .err()
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert!(elapsed >= budget, "lease refused prematurely: {elapsed:?}");
        assert!(
            elapsed < budget + LEASE_RETRY_INTERVAL + Duration::from_millis(100),
            "{elapsed:?}"
        );
        assert!(waited >= budget - LEASE_RETRY_INTERVAL, "{waited:?}");
        assert_eq!(predecessor.lock.metadata().unwrap().ino(), inode);
        predecessor.validate().unwrap();
        assert!(!predecessor.directory.join("owner.json").exists());
    }

    #[test]
    fn namespace_lock_is_exclusive_and_its_inode_survives_reopen() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("api.sock");
        let guard =
            NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default()).unwrap();
        let inode = guard.lock.metadata().unwrap().ino();
        assert_ne!(
            unsafe { libc::fcntl(guard.lock.as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let competing = NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default())
            .err()
            .unwrap();
        assert_eq!(competing.kind(), io::ErrorKind::WouldBlock);
        let other = NamespaceGuard::acquire(
            &root.path().join("other.sock"),
            Instant::now(),
            &mut Duration::default(),
        )
        .unwrap();
        assert_ne!(guard.namespace, other.namespace);
        drop(guard);
        // An aggregate cargo-test process can fork concurrently. Its child
        // inherits the held OFD until exec closes this CLOEXEC descriptor.
        let started = Instant::now();
        let reopened = loop {
            match NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default()) {
                Ok(guard) => break guard,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && started.elapsed() < Duration::from_secs(2) =>
                {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(error) => panic!("namespace reopen failed: {error}"),
            }
        };
        eprintln!("namespace release observed after {:?}", started.elapsed());
        assert_eq!(reopened.lock.metadata().unwrap().ino(), inode);
    }

    #[test]
    fn namespace_guard_refuses_a_replaced_directory_without_following_it() {
        let root = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let guard = NamespaceGuard::acquire(
            &root.path().join("api.sock"),
            Instant::now(),
            &mut Duration::default(),
        )
        .unwrap();
        fs::rename(&guard.directory, root.path().join("held")).unwrap();
        std::os::unix::fs::symlink(foreign.path(), &guard.directory).unwrap();
        assert_eq!(
            guard.validate().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(fs::read_dir(foreign.path()).unwrap().count(), 0);
    }

    #[test]
    fn handoff_guard_requires_the_locked_description_not_merely_the_same_inode() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("api.sock");
        let guard =
            NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default()).unwrap();
        let separate = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(guard.directory.join("lock"))
            .unwrap();
        let error = NamespaceGuard::from_handoff(&socket, separate)
            .err()
            .expect("an unlocked lookalike descriptor must not inherit ownership");
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        let inherited =
            NamespaceGuard::from_handoff(&socket, guard.lock.try_clone().unwrap()).unwrap();
        drop(guard);
        assert_eq!(
            NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default())
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        inherited.validate().unwrap();
        drop(inherited);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match NamespaceGuard::acquire(&socket, Instant::now(), &mut Duration::default()) {
                Ok(_) => break,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(error) => panic!("inherited namespace lock did not release: {error}"),
            }
        }
    }

    #[test]
    fn stale_recovery_refuses_live_or_foreign_records_without_touching_them() {
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("api.sock");
        let registration = Registration::create(
            &socket,
            Instant::now() + SETUP_TIMEOUT,
            &mut Duration::default(),
        )
        .unwrap();
        let descriptor = registration.guard.directory.join("owner.json");
        let original = fs::read(&descriptor).unwrap();
        let error = recover_stale(&registration.guard, Instant::now() + SETUP_TIMEOUT).unwrap_err();
        assert!(error.to_string().contains("still live"));
        assert_eq!(fs::read(&descriptor).unwrap(), original);
        let mut foreign = registration.record.clone();
        foreign.namespace = "another-namespace".into();
        let foreign_bytes = serde_json::to_vec(&foreign).unwrap();
        fs::write(&descriptor, &foreign_bytes).unwrap();
        let error = recover_stale(&registration.guard, Instant::now() + SETUP_TIMEOUT).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&descriptor).unwrap(), foreign_bytes);
        fs::write(descriptor, original).unwrap();
    }

    #[test]
    fn stale_recovery_uses_the_dead_generation_not_a_reused_live_pid() {
        let root = tempfile::tempdir().unwrap();
        let registration = Registration::create(
            &root.path().join("api.sock"),
            Instant::now() + SETUP_TIMEOUT,
            &mut Duration::default(),
        )
        .unwrap();
        let mut stale = registration.record.clone();
        let mut token = serde_json::to_value(stale.owner).unwrap();
        token[7] = serde_json::json!(token[7].as_u64().unwrap() ^ 1);
        stale.owner = serde_json::from_value(token).unwrap();
        assert_eq!(stale.owner.pid(), std::process::id());
        assert_eq!(
            stale.owner.live_path().unwrap_err().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(unsafe { libc::kill(std::process::id() as i32, 0) }, 0);
        let descriptor = registration.guard.directory.join("owner.json");
        fs::write(&descriptor, serde_json::to_vec(&stale).unwrap()).unwrap();
        let result = recover_stale(&registration.guard, Instant::now() + SETUP_TIMEOUT);
        assert!(
            result.is_ok(),
            "dead generation with reused PID was refused: {result:?}"
        );
        assert!(!descriptor.exists());
    }

    #[test]
    fn absent_domain_diagnostic_requires_the_record_owners_own_uid() {
        use std::os::unix::process::ExitStatusExt as _;
        let root = tempfile::tempdir().unwrap();
        let registration = Registration::create(
            &root.path().join("api.sock"),
            Instant::now() + SETUP_TIMEOUT,
            &mut Duration::default(),
        )
        .unwrap();
        let mut record = registration.record.clone();
        record.domain = format!("gui/{}", record.owner.uid());
        let mut output = std::process::Output {
            status: std::process::ExitStatus::from_raw(112 << 8),
            stdout: Vec::new(),
            stderr: format!(
                "Bad request.\nCould not find domain for user gui: {}\n",
                record.owner.uid()
            )
            .into_bytes(),
        };
        assert!(
            job_is_absent(&output, &record),
            "recorded absent domain not recognized"
        );
        output.stderr.push(b'?');
        assert!(!job_is_absent(&output, &record));
        output.stderr.pop();
        record.domain = format!("gui/{}", record.owner.uid() + 1);
        assert!(!job_is_absent(&output, &record));
        record.domain = format!("gui/{}", record.owner.uid());
        output.status = std::process::ExitStatus::from_raw(125 << 8);
        output.stderr =
            b"Could not print domain: 125: Domain does not support specified action\n".to_vec();
        assert!(
            !job_is_absent(&output, &record),
            "unsupported action is not proof of absence"
        );
    }

    #[test]
    fn registrar_ignores_a_stray_generation_before_the_real_owner_offer() {
        let root = tempfile::tempdir().unwrap();
        let registration = Registration::create(
            &root.path().join("api.sock"),
            Instant::now() + SETUP_TIMEOUT,
            &mut Duration::default(),
        )
        .unwrap();
        let service = Port::receive().unwrap();
        let sender = service.make_send().unwrap();
        mach::send(
            &sender,
            None,
            None,
            b"stray generation",
            Duration::from_secs(1),
        )
        .unwrap();
        let reply = Port::receive().unwrap();
        mach::send(
            &sender,
            Some(&reply),
            None,
            registration.record.generation.as_bytes(),
            Duration::from_secs(1),
        )
        .unwrap();
        let result = receive_registrar_offer(
            &service,
            &registration.record,
            Instant::now() + SETUP_TIMEOUT,
        );
        assert!(
            result.is_ok(),
            "stray message aborted the registrar: {:?}",
            result.err()
        );
    }

    #[test]
    fn launchd_job_parser_refuses_duplicate_or_foreign_ownership_fields() {
        let root = tempfile::tempdir().unwrap();
        let registration = Registration::create(
            &root.path().join("api.sock"),
            Instant::now() + SETUP_TIMEOUT,
            &mut Duration::default(),
        )
        .unwrap();
        let record = &registration.record;
        let text = format!(
            "{}/{} = {{\n\tpath = {}\n\tstate = running\n\tpid = 42\n}}\n",
            record.domain,
            record.label,
            record.plist.display()
        );
        assert_eq!(
            parse_job(text.as_bytes(), record).unwrap(),
            JobState {
                pid: Some(42),
                running: true
            }
        );
        assert!(parse_job(
            text.replace("\tpid = 42", "\tpid = 42\n\tpid = 99")
                .as_bytes(),
            record
        )
        .is_err());
        assert!(parse_job(
            text.replace("\tstate = running", "\tstate = unfamiliar")
                .as_bytes(),
            record
        )
        .is_err());
        assert!(parse_job(
            text.replace(
                &record.plist.display().to_string(),
                "/unknown/foreign.plist"
            )
            .as_bytes(),
            record
        )
        .is_err());
    }

    #[test]
    fn absent_job_diagnostic_is_pinned_to_the_exact_uid_domain_and_label() {
        use std::os::unix::process::ExitStatusExt as _;
        let root = tempfile::tempdir().unwrap();
        let registration = Registration::create(
            &root.path().join("api.sock"),
            Instant::now() + SETUP_TIMEOUT,
            &mut Duration::default(),
        )
        .unwrap();
        for (prefix, description) in [("user", "uid"), ("gui", "user gui")] {
            let mut record = registration.record.clone();
            record.domain = format!("{prefix}/{}", record.owner.uid());
            let mut output = std::process::Output {
                status: std::process::ExitStatus::from_raw(113 << 8),
                stdout: Vec::new(),
                stderr: format!(
                    "Bad request.\nCould not find service \"{}\" in domain for {description}: {}\n",
                    record.label,
                    record.owner.uid()
                )
                .into_bytes(),
            };
            assert!(job_is_absent(&output, &record));
            output.stdout.push(b'?');
            assert!(!job_is_absent(&output, &record));
            output.stdout.clear();
            record.label.push_str("-foreign");
            assert!(!job_is_absent(&output, &record));
        }
    }
}
