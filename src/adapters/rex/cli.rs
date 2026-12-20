use super::{
    capabilities::{unusable_help, Cache, HELP, HELP_BYTES},
    diagnostics::{StderrCapture, StderrClass, STDERR_EXIT_GRACE},
    wire::{cli_version, server_range, unavailable},
};
use crate::core::message::SendError;
use serde_json::{json, Value};
use std::{
    io,
    os::unix::{fs::MetadataExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};
#[cfg(test)]
use tokio::sync::OwnedSemaphorePermit;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::{watch, Semaphore},
    time::{timeout_at, Instant},
};

const MAX_RECORD_BYTES: usize = 1024 * 1024;
pub(super) const MAX_REQUESTS: usize = 16;
const MAX_LINK_REQUESTS: usize = MAX_REQUESTS / 2;

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use std::{
        future::{poll_fn, Future},
        os::unix::fs::PermissionsExt,
        task::Poll,
    };

    #[tokio::test]
    async fn rex_read_cost_spawn_error_retains_kind_and_errno() {
        let dir = crate::test_support::TestTempDir::new();
        let cli = Cli::fixture_at(dir.path().join("missing-rex"));
        let error = cli
            .read(Read::Status, super::super::RexAdapter::deadline())
            .await
            .unwrap_err();
        assert_eq!(error.code, "backend_unavailable");
        assert!(error.message.contains("could not start the pinned Rex CLI"));
        assert!(error.message.contains("kind=NotFound"), "{error:?}");
        assert!(error.message.contains("raw_os_error=Some(2)"), "{error:?}");
    }

    #[tokio::test]
    async fn m3_g2_l3_link_reads_cannot_consume_every_local_rex_permit() {
        let dir = crate::test_support::TestTempDir::new();
        let exe = dir.path().join("rex-fixture");
        std::fs::write(&exe, b"#!/bin/sh\nshift 5\nif [ \"$1\" = -S ]; then exec /bin/sleep 3; fi\n/bin/cat >/dev/null\nprintf '{}\\n'\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cli = Cli::fixture_at(exe);
        let registry: super::super::link::Registry = serde_json::from_value(
            json!({"hosts":[{"host":{"label":"owned"},"held":false}],"warnings":[]}),
        )
        .unwrap();
        let label = registry.exact("owned").unwrap();
        let deadline = Instant::now() + crate::core::TARGET_SLOT_LIMIT;
        let mut spawned: Vec<_> = (0..MAX_REQUESTS)
            .map(|_| Box::pin(cli.read_link::<Value>(Some(&label), LinkRead::Forwards, deadline)))
            .collect();
        // A single poll per read takes the subprocess permits before local work
        // runs. No wall-clock scheduling assumption is needed.
        poll_fn(|cx| {
            for call in &mut spawned {
                assert!(call.as_mut().poll(cx).is_pending());
            }
            Poll::Ready(())
        })
        .await;
        let local = cli.read(Read::Status, deadline).await;
        drop(spawned);
        assert!(
            local.is_ok(),
            "the link starved a local Rex read: {local:?}"
        );
    }

    #[tokio::test]
    async fn m3_g2_l7_probe_finishes_in_flight_but_does_not_start_another_read() {
        let dir = crate::test_support::TestTempDir::new();
        let exe = dir.path().join("rex-probe");
        std::fs::write(&exe, b"#!/bin/sh\nroot=${0%/*}\nprintf 'start\\n' >> \"$root/started\"\nwhile [ ! -f \"$root/release\" ]; do /bin/sleep 0.01; done\nprintf '{}\\n'\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (pending, watch) = watch::channel(0);
        let cli = Cli::fixture_at(exe).for_link(Some(watch));
        let deadline = Instant::now() + crate::core::TARGET_SLOT_LIMIT;
        let first = tokio::spawn({
            let cli = cli.clone();
            async move {
                cli.read_link::<Value>(None, LinkRead::Forwards, deadline)
                    .await
            }
        });
        let started = dir.path().join("started");
        timeout_at(deadline, async {
            while !started.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        pending.send(1).unwrap();
        let second = cli
            .read_link::<Value>(None, LinkRead::Forwards, deadline)
            .await
            .unwrap_err();
        assert!(second.message.contains("yielded"));
        std::fs::write(dir.path().join("release"), b"").unwrap();
        assert_eq!(first.await.unwrap().unwrap(), json!({}));
        assert_eq!(std::fs::read_to_string(started).unwrap(), "start\n");
    }
}

#[derive(Clone)]
pub(super) struct Cli {
    path: PathBuf,
    identity: Option<FileIdentity>,
    version_check: Result<(), SendError>,
    pub(super) capabilities: Arc<Cache>,
    requests: Arc<Semaphore>,
    link_requests: Arc<Semaphore>,
    link_scope: bool,
    #[cfg(test)]
    scan: Option<Arc<dyn Fn() -> Result<(), SendError> + Send + Sync>>,
    #[cfg(test)]
    read_wake: Option<watch::Sender<usize>>,
    probe: Option<watch::Receiver<usize>>,
    #[cfg(test)]
    timed_reads: Option<super::TimedRexRead>,
    #[cfg(test)]
    pub(super) legacy_fixture: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct FileIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl FileIdentity {
    fn read(path: &Path) -> io::Result<Self> {
        let file = std::fs::metadata(path)?;
        if !file.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(Self {
            dev: file.dev(),
            ino: file.ino(),
            size: file.size(),
            modified: (file.mtime(), file.mtime_nsec()),
            changed: (file.ctime(), file.ctime_nsec()),
        })
    }
}

pub(super) struct CaptureFailure {
    pub(super) error: SendError,
    pub(super) started: bool,
    // Keep optional observability data off the Result's error payload.
    diagnostic: Option<Box<SubprocessDiagnostic>>,
}

#[derive(Clone, Copy)]
struct SubprocessDiagnostic {
    exit_code: Option<i32>,
    signal: Option<i32>,
    stderr: StderrClass,
}

// Release the shared slot BEFORE the link slot. The link cap must cover
// the complete lifetime of its shared slot, including cancellation.
pub(super) struct ReadPermit {
    _request: tokio::sync::OwnedSemaphorePermit,
    _link: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl From<SendError> for CaptureFailure {
    fn from(error: SendError) -> Self {
        Self {
            error,
            started: false,
            diagnostic: None,
        }
    }
}

impl CaptureFailure {
    fn after_spawn(error: SendError) -> Self {
        Self {
            error,
            started: true,
            diagnostic: None,
        }
    }
}

// This enum is the full read-only Rex request surface for the local adapter.
pub(super) enum Read<'a> {
    Version,
    Status,
    Whoami,
    Sessions,
    Blocks(&'a str),
    Process(&'a super::catalog::Route),
    ProgramStatus(&'a super::catalog::Route),
    Modes(&'a super::catalog::Route),
}

pub(super) enum LinkRead<'a> {
    Status,
    Version,
    Help,
    Forwards,
    Sessions,
    Blocks(&'a str),
    Clients,
    Tunnel(&'a str, &'a str),
}

impl Read<'_> {
    pub(super) fn request(&self) -> (&'static str, Value) {
        match *self {
            Self::Version => ("server.version", json!({})),
            Self::Status => ("server.status", json!({})),
            Self::Whoami => ("server.whoami", json!({})),
            Self::Sessions => ("session.list", json!({})),
            Self::Blocks(session) => ("session.list_blocks", json!({"session_id": session})),
            Self::Process(route) => block_method(route, "process"),
            Self::ProgramStatus(route) => block_method(route, "program_status"),
            Self::Modes(route) => block_method(route, "modes"),
        }
    }
}

impl LinkRead<'_> {
    pub(super) fn request(&self) -> Option<(&'static str, Value)> {
        Some(match *self {
            Self::Status => Read::Status.request(),
            Self::Version => Read::Version.request(),
            Self::Help => (HELP, json!({})),
            Self::Sessions => Read::Sessions.request(),
            Self::Blocks(session) => Read::Blocks(session).request(),
            Self::Clients => ("client.list", json!({})),
            Self::Tunnel(session, block) => (
                "com.superlogical.tunnel.info",
                json!({"session_id":session,"block_id":block,"args":{}}),
            ),
            Self::Forwards => return None,
        })
    }
}

fn block_method(route: &super::catalog::Route, method: &'static str) -> (&'static str, Value) {
    (
        "block.method",
        json!({"session_id": route.session, "block_id": route.block, "method": method, "args": {}}),
    )
}

fn saturated() -> SendError {
    SendError {
        code: "overloaded".into(),
        message: "all Rex adapter workers are busy".into(),
        context: None,
    }
}

type LinkLabel<'a> = Option<&'a super::link::RegisteredLabel>;

pub(super) fn read_context(
    operation: &str,
    label: LinkLabel<'_>,
    mut error: SendError,
) -> SendError {
    let api_code = error
        .context
        .as_ref()
        .and_then(|context| context.get("rex_api_code"))
        .cloned();
    let help_cause = error
        .context
        .as_ref()
        .and_then(|context| context.get("rex_help_cause"))
        .cloned();
    let (scope, target) = match label {
        Some(label) => ("linked", format!("registered Rex host {}", label.as_str())),
        None => ("local", "the local Rex server".into()),
    };
    error.message = format!("{operation} on {target}: {}", error.message);
    error.context = Some(json!({
        "rex_operation":operation,
        "rex_scope":scope,
        "rex_label":label.map(super::link::RegisteredLabel::as_str),
    }));
    if let (Some(code), Some(Value::Object(context))) = (api_code, &mut error.context) {
        context.insert("rex_api_code".into(), code);
    }
    if let (Some(cause), Some(Value::Object(context))) = (help_cause, &mut error.context) {
        context.insert("rex_help_cause".into(), cause);
    }
    error
}

impl Cli {
    #[cfg(test)]
    pub(super) fn fixture_with_read_wakes(mut self, wake: watch::Sender<usize>) -> Self {
        self.read_wake = Some(wake);
        self
    }
    #[cfg(test)]
    pub(super) fn fixture_read_wakes(&self) -> Option<watch::Sender<usize>> {
        self.read_wake.clone()
    }
    pub(super) fn dial_guard(&self, permit: ReadPermit) -> super::control::DialGuard {
        super::control::DialGuard {
            _permit: permit,
            #[cfg(test)]
            scan: self.scan.clone(),
        }
    }
    #[cfg(test)]
    pub(super) fn fixture_scan(
        mut self,
        scan: Arc<dyn Fn() -> Result<(), SendError> + Send + Sync>,
    ) -> Self {
        self.scan = Some(scan);
        self
    }

    pub(super) async fn read_permit(&self, deadline: Instant) -> Result<ReadPermit, SendError> {
        self.permit_for(self.link_scope, deadline).await
    }

    async fn permit_for(&self, link: bool, deadline: Instant) -> Result<ReadPermit, SendError> {
        if Instant::now() >= deadline {
            return Err(unavailable("Rex read deadline elapsed"));
        }
        let linked = if link {
            Some(
                timeout_at(deadline, self.link_requests.clone().acquire_owned())
                    .await
                    .map_err(|_| unavailable("Rex link read capacity deadline elapsed"))?
                    .map_err(|_| saturated())?,
            )
        } else {
            None
        };
        let request = self
            .requests
            .clone()
            .try_acquire_owned()
            .map_err(|_| saturated())?;
        // A semaphore and its timeout can become ready in the same poll.
        // Admission never permits work after the original absolute deadline.
        if Instant::now() >= deadline {
            return Err(unavailable("Rex read deadline elapsed during admission"));
        }
        Ok(ReadPermit {
            _request: request,
            _link: linked,
        })
    }
    pub(super) fn probe_receiver(&self) -> Option<watch::Receiver<usize>> {
        self.probe.clone()
    }
    pub(super) fn probe_yield(&self) -> Result<(), SendError> {
        if self
            .probe
            .as_ref()
            .is_some_and(|probe| *probe.borrow() != 0)
        {
            return Err(unavailable(
                "background Rex link probe yielded to foreground reads",
            ));
        }
        Ok(())
    }

    pub(super) fn is_probe(&self) -> bool {
        self.probe.is_some()
    }
    pub(super) fn locate() -> Result<(PathBuf, FileIdentity), SendError> {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|value| {
                std::env::split_paths(&value)
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join("rex"))
                    .collect::<Vec<_>>()
            })
            .find_map(|path| {
                let path = std::fs::canonicalize(path).ok()?;
                let identity = FileIdentity::read(&path).ok()?;
                Some((path, identity))
            })
            .ok_or_else(|| {
                unavailable("the pinned Rex executable was not found in the service PATH")
            })
    }

    pub(super) fn matches_file(&self, path: &Path, identity: &FileIdentity) -> bool {
        self.path == path && self.identity.as_ref() == Some(identity)
    }

    pub(super) fn require_version(&self) -> Result<(), SendError> {
        self.version_check.clone()
    }

    pub(super) fn check_file(&self) -> Result<(), SendError> {
        if self
            .identity
            .as_ref()
            .is_some_and(|expected| FileIdentity::read(&self.path).as_ref().ok() != Some(expected))
        {
            return Err(unavailable(
                "Rex CLI executable changed during the operation",
            ));
        }
        Ok(())
    }

    pub(super) async fn discover(
        path: PathBuf,
        identity: FileIdentity,
        previous: Option<&Self>,
        deadline: Instant,
    ) -> Result<Self, SendError> {
        let mut cli = Self::at(path);
        cli.identity = Some(identity);
        if let Some(previous) = previous {
            cli.requests = previous.requests.clone();
            cli.link_requests = previous.link_requests.clone();
        }
        let raw = cli
            .capture(&["version", "--json"], None, deadline, "version", None)
            .await?;
        cli.version_check = cli_version(&raw).map_err(|error| read_context("version", None, error));
        cli.check_file()?;
        Ok(cli)
    }

    #[cfg(test)]
    pub(super) fn fixture_file(&self) -> bool {
        self.identity.is_none()
    }

    fn at(path: PathBuf) -> Self {
        Self {
            path,
            identity: None,
            version_check: Ok(()),
            capabilities: Arc::new(Cache::default()),
            requests: Arc::new(Semaphore::new(MAX_REQUESTS)),
            link_requests: Arc::new(Semaphore::new(MAX_LINK_REQUESTS)),
            link_scope: false,
            #[cfg(test)]
            scan: None,
            #[cfg(test)]
            read_wake: None,
            probe: None,
            #[cfg(test)]
            timed_reads: None,
            #[cfg(test)]
            legacy_fixture: false,
        }
    }

    pub(super) fn for_link(&self, probe: Option<watch::Receiver<usize>>) -> Self {
        let mut scoped = self.clone();
        scoped.link_scope = true;
        scoped.probe = probe;
        scoped
    }

    pub(super) fn without_probe(&self) -> Self {
        let mut checking = self.clone();
        checking.probe = None;
        checking
    }

    #[cfg(test)]
    pub(super) fn fixture_at(path: PathBuf) -> Self {
        Self::at(path)
    }

    #[cfg(test)]
    pub(super) fn fixture_timed_reads(read: super::TimedRexRead) -> Self {
        let mut cli = Self::at(PathBuf::new());
        cli.timed_reads = Some(read);
        cli
    }

    #[cfg(test)]
    pub(super) fn fixture_with_timed_reads(mut self, read: super::TimedRexRead) -> Self {
        self.timed_reads = Some(read);
        self
    }

    #[cfg(test)]
    pub(super) fn fixture_available_permits(&self) -> (usize, usize) {
        (
            self.requests.available_permits(),
            self.link_requests.available_permits(),
        )
    }

    #[cfg(test)]
    pub(super) fn fixture_full_requests(&self) -> OwnedSemaphorePermit {
        self.requests
            .clone()
            .try_acquire_many_owned(MAX_REQUESTS as u32)
            .unwrap()
    }

    #[cfg(test)]
    pub(super) fn fixture_full_links(&self) -> OwnedSemaphorePermit {
        self.link_requests
            .clone()
            .try_acquire_many_owned(MAX_LINK_REQUESTS as u32)
            .unwrap()
    }

    #[cfg(test)]
    pub(super) fn fixture_unconfirmed_kill(&self) -> bool {
        self.path.with_file_name("unconfirmed-kill").is_file()
    }

    fn command(&self, args: &[&str]) -> Command {
        Self::configure_command(Command::new(&self.path), args)
    }

    fn configure_command(mut command: Command, args: &[&str]) -> Command {
        command
            .args(["--autostart=false", "--timeout", "4s", "--color", "never"])
            .args(args)
            .env_remove("REX_SERVER")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("REX_CLIENT")
            .stdout(Stdio::piped())
            // Long-lived children must not acquire an unread stderr pipe.
            // Only capture_once drains and classifies bounded diagnostics.
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    pub(super) fn events(
        &self,
        label: LinkLabel<'_>,
    ) -> std::io::Result<super::link::events::Events> {
        self.check_file()
            .map_err(|_| io::Error::other("Rex CLI executable changed"))?;
        use super::link::events::{Events, GUARD};

        let mut command = Command::new("/bin/sh");
        command.args(["-c", GUARD, "zynk-rex-events"]);
        #[cfg(test)]
        if self.path.as_os_str().is_empty() && self.timed_reads.is_some() {
            // A timed in-memory Rex has no executable and emits no events.
            command
                .args(["/bin/sleep", "300"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            return Events::spawn(command);
        }
        command.arg(&self.path);
        let mut args = Vec::with_capacity(4);
        if let Some(label) = label {
            args.extend(["-S", label.as_str()]);
        }
        args.extend(["events", "--json"]);
        Events::spawn(Self::configure_command(command, &args))
    }

    pub(super) async fn read(&self, read: Read<'_>, deadline: Instant) -> Result<Value, SendError> {
        let (method, body) = read.request();
        let body = serde_json::to_vec(&body)
            .map_err(|_| unavailable("could not encode a local Rex request"))?;
        let response = self
            .capture(
                &["api", "call", method, "-"],
                Some(body),
                deadline,
                method,
                None,
            )
            .await?;
        serde_json::from_slice(&response)
            .map_err(|_| read_context(method, None, unavailable("invalid JSON response")))
    }

    pub(super) async fn registry(
        &self,
        deadline: Instant,
    ) -> Result<super::link::Registry, SendError> {
        let response = self
            .capture(
                &["hosts", "list", "--json"],
                None,
                deadline,
                "hosts list",
                None,
            )
            .await?;
        serde_json::from_slice(&response)
            .map_err(|_| read_context("hosts list", None, unavailable("invalid registry response")))
    }

    pub(super) async fn check_label(
        &self,
        label: &super::link::RegisteredLabel,
        deadline: Instant,
    ) -> Result<super::link::Reachability, SendError> {
        let response = self
            .capture(
                &["hosts", "check", label.as_str(), "--json"],
                None,
                deadline,
                "hosts check",
                Some(label),
            )
            .await?;
        serde_json::from_slice(&response).map_err(|_| {
            read_context(
                "hosts check",
                Some(label),
                unavailable("invalid reachability response"),
            )
        })
    }

    pub(super) async fn read_link<D: serde::de::DeserializeOwned>(
        &self,
        label: LinkLabel<'_>,
        read: LinkRead<'_>,
        deadline: Instant,
    ) -> Result<D, SendError> {
        let mut args = Vec::with_capacity(6);
        if let Some(label) = label {
            args.extend(["-S", label.as_str()]);
        }
        let (operation, body) = match read {
            LinkRead::Forwards => {
                args.extend(["forward", "ls", "-A", "--json"]);
                ("forward ls", None)
            }
            read => {
                let (method, params) = read
                    .request()
                    .ok_or_else(|| unavailable("invalid Rex link read"))?;
                args.extend(["api", "call", method, "-"]);
                (
                    method,
                    Some(serde_json::to_vec(&params).map_err(|_| {
                        read_context(method, label, unavailable("could not encode the request"))
                    })?),
                )
            }
        };
        let response = self
            .capture(&args, body, deadline, operation, label)
            .await?;
        let invalid = || read_context(operation, label, unavailable("invalid response"));
        if operation == "server.status" {
            let decoded: Value = serde_json::from_slice(&response).map_err(|_| invalid())?;
            server_range(&decoded, "server.status")
                .map_err(|error| read_context(operation, label, error))?;
            return serde_json::from_value(decoded).map_err(|_| invalid());
        }
        if operation == HELP {
            let parsed = super::capabilities::HelpJson::parse(&response)
                .map_err(|_| read_context(operation, label, unusable_help("malformed")))?;
            if parsed.ambiguous {
                return Err(read_context(operation, label, unusable_help("ambiguous")));
            }
            serde_json::from_value(parsed.value)
                .map_err(|_| read_context(operation, label, unusable_help("malformed")))
        } else {
            serde_json::from_slice(&response).map_err(|_| invalid())
        }
    }

    pub(super) async fn create_link_session(
        &self,
        label: &super::link::RegisteredLabel,
        display: &str,
        deadline: Instant,
    ) -> Result<Value, CaptureFailure> {
        self.link_session(label, "session.create", json!({"label":display}), deadline)
            .await
    }

    pub(super) async fn destroy_link_session(
        &self,
        label: &super::link::RegisteredLabel,
        session: &str,
        deadline: Instant,
    ) -> Result<(), SendError> {
        self.link_session(
            label,
            "session.destroy",
            json!({"session_id":session}),
            deadline,
        )
        .await
        .map(|_| ())
        .map_err(|failure| failure.error)
    }

    async fn link_session(
        &self,
        label: &super::link::RegisteredLabel,
        method: &'static str,
        input: Value,
        deadline: Instant,
    ) -> Result<Value, CaptureFailure> {
        let bytes = serde_json::to_vec(&input).map_err(|_| {
            read_context(
                method,
                Some(label),
                unavailable("could not encode the session operation"),
            )
        })?;
        let response = self
            .capture_classified(
                &["-S", label.as_str(), "api", "call", method, "-"],
                Some(bytes),
                deadline,
                method,
                Some(label),
            )
            .await?;
        serde_json::from_slice(&response).map_err(|_| {
            CaptureFailure::after_spawn(read_context(
                method,
                Some(label),
                unavailable("no valid receipt"),
            ))
        })
    }

    pub(super) fn spawn_link(
        &self,
        label: &super::link::RegisteredLabel,
        session: &str,
        paths: &super::link::PairPaths,
    ) -> Result<Child, SendError> {
        self.check_file()?;
        let forward = format!(
            "{}:{}",
            paths.dial_listen.display(),
            paths.dial_target.display()
        );
        let reverse = format!(
            "{}:{}",
            paths.reverse_listen.display(),
            paths.reverse_target.display()
        );
        self.command(&[
            "-S",
            label.as_str(),
            "forward",
            "new",
            "-s",
            session,
            "-L",
            &forward,
            "-R",
            &reverse,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .kill_on_drop(false)
        .spawn()
        .map_err(|_| {
            read_context(
                "forward new",
                Some(label),
                unavailable("could not start the owned Rex forward child"),
            )
        })
    }

    pub(super) async fn close_link_blocks(
        &self,
        label: &super::link::RegisteredLabel,
        session: &str,
        blocks: &[&str],
        deadline: Instant,
    ) -> Result<(), SendError> {
        if blocks.is_empty() {
            return Ok(());
        }
        let mut args = vec!["-S", label.as_str(), "forward", "close", "-s", session];
        args.extend_from_slice(blocks);
        self.capture(&args, None, deadline, "forward close", Some(label))
            .await
            .map(|_| ())
    }

    async fn capture(
        &self,
        args: &[&str],
        body: Option<Vec<u8>>,
        deadline: Instant,
        operation: &'static str,
        label: LinkLabel<'_>,
    ) -> Result<Vec<u8>, SendError> {
        self.capture_classified(args, body, deadline, operation, label)
            .await
            .map_err(|failure| failure.error)
    }

    async fn capture_classified(
        &self,
        args: &[&str],
        body: Option<Vec<u8>>,
        deadline: Instant,
        operation: &'static str,
        label: LinkLabel<'_>,
    ) -> Result<Vec<u8>, CaptureFailure> {
        let started = Instant::now();
        let outcome = self
            .capture_once(
                args,
                body,
                deadline,
                self.link_scope || label.is_some(),
                operation,
            )
            .await;
        let diagnostic = outcome
            .as_ref()
            .err()
            .and_then(|failure| failure.diagnostic.as_deref());
        let stderr = diagnostic.map(|diagnostic| diagnostic.stderr);
        tracing::debug!(target: "zynk::rex_cli", operation, scope = if label.is_some() {"linked"} else {"local"},
            elapsed_ms = started.elapsed().as_millis() as u64, ok = outcome.is_ok(),
            exit_code = diagnostic.and_then(|d| d.exit_code), signal = diagnostic.and_then(|d| d.signal),
            stderr_cause = stderr.map(|s| s.cause), api_status = stderr.and_then(|s| s.api.status),
            api_code = stderr.and_then(|s| s.api.code), stderr_bytes = stderr.map(|s| s.bytes),
            stderr_truncated = stderr.map(|s| s.truncated), "Rex subprocess");
        outcome.map_err(|mut failure| {
            if operation == HELP && failure.error.message == "Rex refused the operation" {
                match failure
                    .diagnostic
                    .as_ref()
                    .and_then(|row| row.stderr.api.code)
                {
                    Some("method_not_found" | "not_found") => {
                        failure.error = unusable_help("missing");
                    }
                    Some("too_large") => {
                        failure.error = unusable_help("too_large");
                    }
                    _ => {}
                }
            }
            failure.error = read_context(operation, label, failure.error);
            if let (Some(diagnostic), Some(Value::Object(context))) =
                (failure.diagnostic.as_deref(), &mut failure.error.context)
            {
                if let Some(code) = diagnostic.exit_code {
                    context.insert("rex_exit_code".into(), json!(code));
                }
                if let Some(signal) = diagnostic.signal {
                    context.insert("rex_signal".into(), json!(signal));
                }
            }
            failure
        })
    }

    async fn capture_once(
        &self,
        args: &[&str],
        body: Option<Vec<u8>>,
        deadline: Instant,
        link: bool,
        operation: &str,
    ) -> Result<Vec<u8>, CaptureFailure> {
        if Instant::now() >= deadline {
            return Err(unavailable("Rex read deadline elapsed").into());
        }
        let _permit = self.permit_for(link, deadline).await?;
        // Yield at the subprocess boundary. A read already issued on the
        // linked Rex route runs to its reply or existing deadline.
        if self
            .probe
            .as_ref()
            .is_some_and(|pending| *pending.borrow() != 0)
        {
            return Err(unavailable("Rex readiness probe yielded to foreground reads").into());
        }
        if Instant::now() >= deadline {
            return Err(unavailable("Rex read deadline elapsed while acquiring capacity").into());
        }
        self.check_file()?;
        let is_help = operation == HELP;
        let max = if is_help {
            HELP_BYTES
        } else {
            MAX_RECORD_BYTES
        };
        #[cfg(test)]
        if let Some(fixture) = &self.timed_reads {
            let (cost, reply) = fixture(args, body.as_deref());
            timeout_at(deadline, tokio::time::sleep(cost))
                .await
                .map_err(|_| unavailable("Rex read deadline elapsed"))?;
            let bytes = serde_json::to_vec(&reply)
                .map_err(|_| unavailable("invalid Rex fixture response"))?;
            if bytes.len() > max {
                return Err(response_budget(is_help).into());
            }
            return Ok(bytes);
        }
        let stdin_mode = if body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let mut child = self
            .command(args)
            .stdin(stdin_mode)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                tracing::debug!(target: "zynk::rex_cli", kind = ?error.kind(), raw_os_error = ?error.raw_os_error(),
                    "could not start the pinned Rex CLI");
                unavailable(&format!(
                    "could not start the pinned Rex CLI (kind={:?}, raw_os_error={:?})",
                    error.kind(),
                    error.raw_os_error()
                ))
            })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| {
            CaptureFailure::after_spawn(unavailable("Rex response pipe unavailable"))
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            CaptureFailure::after_spawn(unavailable("Rex diagnostic pipe unavailable"))
        })?;
        let mut diagnostics = StderrCapture::new();
        let result = {
            let operation = timeout_at(deadline, async {
                let request = async {
                    match (body, stdin) {
                        (Some(body), Some(mut pipe)) => pipe.write_all(&body).await,
                        (None, None) => Ok(()),
                        _ => Err(io::Error::other("missing Rex request pipe")),
                    }
                };
                // Keep a failed request write through waitpid. The original
                // deadline and kill_on_drop still bound a hung child.
                tokio::try_join!(
                    async { Ok::<_, io::Error>(request.await) },
                    read_bounded_to(stdout, max),
                    child.wait()
                )
            });
            let draining = diagnostics.drain(stderr);
            tokio::pin!(operation, draining);
            tokio::select! {
                result = &mut operation => {
                    let success = matches!(&result, Ok(Ok((delivered, _, status)))
                        if delivered.is_ok() && status.success());
                    if !success {
                        // Only refusals use the sample. A completed success
                        // drops the diagnostic pipe without any grace wait.
                        let until = deadline.min(Instant::now() + STDERR_EXIT_GRACE);
                        let _ = timeout_at(until, &mut draining).await;
                    }
                    result
                }
                _ = &mut draining => operation.await,
            }
        };
        let error = match result {
            Ok(Ok((delivered, output, status))) => {
                if delivered.is_ok() && status.success() {
                    return Ok(output);
                }
                unavailable(if status.success() {
                    "Rex read was interrupted"
                } else {
                    "Rex refused the operation"
                })
            }
            Ok(Err(error)) if error.kind() == io::ErrorKind::InvalidData => {
                response_budget(is_help)
            }
            Ok(Err(_)) => unavailable("Rex read was interrupted"),
            Err(_) => unavailable("Rex read deadline elapsed"),
        };
        // stdout can fail after waitpid already succeeded. try_wait preserves
        // that cached status, or observes an exit without waiting past the
        // deadline. A running child stays unobserved and is killed on drop.
        let diagnostic = child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| SubprocessDiagnostic {
                exit_code: status.code(),
                signal: status.signal(),
                stderr: diagnostics.classify(),
            });
        Err(CaptureFailure {
            error,
            started: true,
            diagnostic: diagnostic.map(Box::new),
        })
    }
}

fn response_budget(is_help: bool) -> SendError {
    if is_help {
        unusable_help("too_large")
    } else {
        unavailable("Rex read exceeded the response budget")
    }
}

#[cfg(test)]
pub(super) async fn read_bounded(input: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    read_bounded_to(input, MAX_RECORD_BYTES).await
}

async fn read_bounded_to(mut input: impl AsyncRead + Unpin, max: usize) -> io::Result<Vec<u8>> {
    // Keep the chunk off the nested read/inspection futures' debug stacks.
    let mut buffer = vec![0u8; 8192];
    let mut output = Vec::new();
    loop {
        let n = input.read(&mut buffer).await?;
        if n == 0 {
            return Ok(output);
        }
        if n > max - output.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Rex record too large",
            ));
        }
        output.extend_from_slice(&buffer[..n]);
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn m2_rex_child_output_stops_at_the_exact_read_budget() {
        let size = super::MAX_RECORD_BYTES;
        assert_eq!(
            super::read_bounded(tokio::io::repeat(b'a').take(size as u64))
                .await
                .unwrap()
                .len(),
            size
        );
        assert_eq!(
            super::read_bounded(tokio::io::repeat(b'a').take(size as u64 + 1))
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    use tokio::io::AsyncReadExt;
}
