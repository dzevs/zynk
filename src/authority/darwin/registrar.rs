//! Owned GUI Mach registrar, adapted from the approved M0 authority custody.
use super::{
    mach::{self, AuditToken, Port},
    registrar_command, MachInbox,
};
use crate::core::{frame::encode_json, protocol::Request, MAX_REPLY_BYTES, MAX_REQUEST_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const RECORD_LIMIT: u64 = 64 * 1024;
const SETUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerRecord {
    namespace: String,
    socket: PathBuf,
    lease_inode: (u64, u64),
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
    lease: PathBuf,
    lease_inode: (u64, u64),
    namespace: String,
}

fn namespace_location(socket: &Path) -> io::Result<(PathBuf, String)> {
    let parent = socket
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("authority requires an absolute socket path"))?;
    if parent.canonicalize()? != parent {
        return Err(io::Error::other("authority socket parent is not canonical"));
    }
    let metadata = fs::symlink_metadata(parent)?;
    if !metadata.is_dir() || metadata.uid() != uid() || metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::other(
            "authority socket parent is not owned and private",
        ));
    }
    let mut hash = Sha256::new();
    hash.update(uid().to_ne_bytes());
    hash.update(socket.as_os_str().as_bytes());
    let namespace = format!("{:x}", hash.finalize());
    Ok((
        parent.join(format!(".zynk-v4-authority-{namespace}")),
        namespace,
    ))
}

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments.
    unsafe { libc::geteuid() }
}

fn inode(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn observed_lease(path: &Path) -> io::Result<(u64, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    owned_regular(&file)?;
    let meta = file.metadata()?;
    if meta.len() != 0 || inode(&meta) != inode(&fs::symlink_metadata(path)?) {
        return Err(io::Error::other("authority lease inode changed"));
    }
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Ok(inode(&meta)),
        Err(TryLockError::Error(error)) => Err(error),
        Ok(()) => Err(io::Error::other("authority namespace lease is not held")),
    }
}

impl NamespaceGuard {
    fn acquire(socket: &Path, create: bool) -> io::Result<Self> {
        let (directory, namespace) = namespace_location(socket)?;
        let name = socket
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("invalid authority socket name"))?;
        let lease = socket.with_file_name(format!("{name}.namespace-lock"));
        let lease_inode = observed_lease(&lease)?;
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let directory_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&directory)?;
        let guard = Self {
            directory,
            directory_file,
            lease,
            lease_inode,
            namespace,
        };
        guard.validate()?;
        Ok(guard)
    }

    fn validate(&self) -> io::Result<()> {
        let held = self.directory_file.metadata()?;
        if !held.is_dir()
            || held.uid() != uid()
            || held.mode() & 0o777 != 0o700
            || inode(&held) != inode(&fs::symlink_metadata(&self.directory)?)
            || observed_lease(&self.lease)? != self.lease_inode
        {
            return Err(io::Error::other("authority directory or lease changed"));
        }
        Ok(())
    }

    fn validate_record(&self, record: &OwnerRecord) -> io::Result<()> {
        if record.namespace != self.namespace
            || record.lease_inode != self.lease_inode
            || record.owner.uid() != uid()
            || uid() == 0
            || record.domain != format!("gui/{}", uid())
            || record.generation.len() != 32
            || !record.generation.bytes().all(|b| b.is_ascii_hexdigit())
            || record.label != format!("gg.zynk.v4.authority.{}.{}", uid(), record.generation)
            || record.plist != self.directory.join(format!("{}.plist", record.generation))
        {
            return Err(io::Error::other("unrecognized authority owner record"));
        }
        self.validate()
    }
}

fn owned_regular(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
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

fn launchctl(
    directory: &Path,
    args: &[&str],
    deadline: Instant,
) -> io::Result<std::process::Output> {
    registrar_command::capture(
        directory,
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

fn query_job(
    directory: &Path,
    record: &OwnerRecord,
    deadline: Instant,
) -> io::Result<Option<JobState>> {
    let output = launchctl(
        directory,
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

pub(crate) struct Registration {
    guard: NamespaceGuard,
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
    guard.validate_record(&record)?;
    match record.owner.live_path() {
        Ok(_) => return Err(io::Error::other("authority owner generation is still live")),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => {}
        Err(_) => return Err(io::Error::other("authority owner generation is unreadable")),
    }
    unlink_owned(guard, &record, true, deadline)
}

fn unlink_owned(
    guard: &NamespaceGuard,
    record: &OwnerRecord,
    stale: bool,
    deadline: Instant,
) -> io::Result<()> {
    guard.validate_record(record)?;
    let descriptor = guard.directory.join("owner.json");
    if read_record::<OwnerRecord>(&descriptor)? != *record {
        return Err(io::Error::other(
            "authority ownership record changed during cleanup",
        ));
    }
    if let Some(job) = query_job(&guard.directory, record, deadline)? {
        if stale && job.running {
            return Err(io::Error::other("refusing to recover a live registrar job"));
        }
        successful(launchctl(
            &guard.directory,
            &["bootout", &format!("{}/{}", record.domain, record.label)],
            deadline,
        )?)?;
        if query_job(&guard.directory, record, deadline)?.is_some() {
            return Err(io::Error::other(
                "authority job still registered after bootout",
            ));
        }
    }
    guard.validate_record(record)?;
    if read_record::<OwnerRecord>(&descriptor)? != *record {
        return Err(io::Error::other(
            "authority ownership record changed after bootout",
        ));
    }
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&record.plist)
    {
        Ok(file) => {
            owned_regular(&file)?;
            fs::remove_file(&record.plist)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::remove_file(descriptor)
}

impl Registration {
    pub(crate) fn start(socket: &Path) -> io::Result<(Self, MachInbox)> {
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let guard = NamespaceGuard::acquire(socket, true)?;
        recover_stale(&guard, deadline)?;
        let mut registration = Self::create_under_guard(socket, guard, deadline)?;
        let receiver = registration.register(deadline)?;
        Ok((registration, MachInbox(receiver)))
    }

    fn create_under_guard(
        socket: &Path,
        guard: NamespaceGuard,
        deadline: Instant,
    ) -> io::Result<Self> {
        if uid() == 0 {
            return Err(io::Error::other("Mach authority cannot run as root"));
        }
        let owner = AuditToken::current()?;
        let executable = std::env::current_exe()?.canonicalize()?;
        let executable_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&executable)?;
        let metadata = executable_file.metadata()?;
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| io::Error::other("authority nonce unavailable"))?;
        use std::fmt::Write as _;
        let generation = nonce
            .iter()
            .try_fold(String::new(), |mut hex, byte| {
                write!(hex, "{byte:02x}").map(|()| hex)
            })
            .map_err(io::Error::other)?;
        let record = OwnerRecord {
            namespace: guard.namespace.clone(),
            socket: socket.to_owned(),
            lease_inode: guard.lease_inode,
            label: format!("gg.zynk.v4.authority.{}.{generation}", owner.uid()),
            domain: format!("gui/{}", owner.uid()),
            owner,
            executable,
            executable_device: metadata.dev(),
            executable_inode: metadata.ino(),
            executable_size: metadata.len(),
            executable_ctime: metadata.ctime(),
            executable_ctime_nsec: metadata.ctime_nsec(),
            plist: guard.directory.join(format!("{generation}.plist")),
            generation,
        };
        guard.validate_record(&record)?;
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
        let value = serde_json::json!({
            "Label": self.record.label, "RunAtLoad": true, "KeepAlive": false,
            "LaunchOnlyOnce": true, "LimitLoadToSessionType": "Aqua",
            "ProgramArguments": [self.record.executable, "__internal", "authority-registrar", descriptor],
            "MachServices": {self.record.label.clone(): true},
            "StandardOutPath": "/dev/null", "StandardErrorPath": "/dev/null"
        });
        create_private(
            &json,
            &serde_json::to_vec(&value).map_err(io::Error::other)?,
        )?;
        let output = registrar_command::capture(
            &self.guard.directory,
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
            &self.guard.directory,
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
            || query_job(&self.guard.directory, &self.record, deadline)?.and_then(|job| job.pid)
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

impl Registration {
    pub(crate) fn close(&mut self) -> io::Result<()> {
        if !self.cleanup_armed {
            return Ok(());
        }
        self.cleanup_armed = false;
        if !self.submitted {
            // No launchd effect was attempted; still apply exact record custody.
            self.guard.validate_record(&self.record)?;
        }
        unlink_owned(
            &self.guard,
            &self.record,
            false,
            Instant::now() + Duration::from_secs(3),
        )
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            tracing::warn!(%error, "authority cleanup refused; retained its owner record");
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

pub fn run_registrar(descriptor: &Path) -> io::Result<()> {
    let record: OwnerRecord = read_record(descriptor)?;
    let guard = NamespaceGuard::acquire(&record.socket, false)?;
    guard.validate_record(&record)?;
    if descriptor != guard.directory.join("owner.json") {
        return Err(io::Error::other(
            "registrar descriptor is outside its namespace",
        ));
    }
    pinned_executable(&record, AuditToken::current()?)?;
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
    if accepted.audit != record.owner
        || accepted.bytes != b"owned"
        || accepted.right.is_some()
        || accepted.reply.is_some()
    {
        return Err(io::Error::other(
            "authority registrar ownership not acknowledged",
        ));
    }
    pinned_executable(&record, accepted.audit)
}

pub(crate) struct Client {
    record: OwnerRecord,
    destination: Port,
}

pub(crate) struct ExchangeError {
    pub(crate) uncertain: bool,
    pub(crate) error: io::Error,
}

impl From<io::Error> for ExchangeError {
    fn from(error: io::Error) -> Self {
        Self {
            uncertain: false,
            error,
        }
    }
}

impl Client {
    pub(crate) fn connect(socket: &Path) -> io::Result<Self> {
        let guard = NamespaceGuard::acquire(socket, false)?;
        let record: OwnerRecord = read_record(&guard.directory.join("owner.json"))?;
        guard.validate_record(&record)?;
        if record.socket != socket {
            return Err(io::Error::other(
                "authority framed socket does not match its namespace",
            ));
        }
        pinned_executable(&record, record.owner)?;
        let destination = Port::lookup(&record.label)?;
        guard.validate()?;
        Ok(Self {
            record,
            destination,
        })
    }

    pub(crate) fn request_authority(
        &self,
        request: &Request,
        deadline: Instant,
    ) -> Result<Vec<u8>, ExchangeError> {
        if !request.method.caller_bound() || Instant::now() >= deadline {
            return Err(
                io::Error::other("method or deadline is outside Mach authority scope").into(),
            );
        }
        let bytes = encode_json(request, MAX_REQUEST_BYTES).map_err(io::Error::other)?;
        let reply = Port::receive()?;
        mach::send(
            &self.destination,
            Some(&reply),
            None,
            &bytes,
            deadline.saturating_duration_since(Instant::now()),
        )
        .map_err(|error| ExchangeError {
            uncertain: !mach::not_submitted(&error),
            error,
        })?;
        let received = (|| {
            let received = mach::receive(
                &reply,
                MAX_REPLY_BYTES,
                deadline.saturating_duration_since(Instant::now()),
            )?;
            if received.audit != self.record.owner
                || received.right.is_some()
                || received.reply.is_some()
            {
                return Err(io::Error::other("Mach reply owner or rights changed"));
            }
            pinned_executable(&self.record, received.audit)?;
            Ok(received.bytes)
        })();
        received.map_err(|error| ExchangeError {
            uncertain: true,
            error,
        })
    }
}
