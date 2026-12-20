use super::*;
use crate::{
    adapters::{
        rex::{fence, RexAdapter},
        InputResult,
    },
    test_support::TestTempDir,
};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    net::UnixListener,
    process::{Child, Command},
    time::timeout,
};
use tokio_tungstenite::accept_hdr_async;

mod deadline;
mod engine_contract;
mod gate2;
mod gate3;
mod peer_delivery;

#[tokio::test]
async fn rex_capability_control_refuses_a_server_range_without_api31_before_input() {
    let temp = TestTempDir::new();
    let path = temp.path().join("rex.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let native = native::snapshot(std::process::id()).unwrap();
    let live = LiveServer {
        record: wire::Server {
            epoch: wire::Epoch {
                host_id: "host".into(),
                instance_id: "rex-instance".into(),
            },
            pid: std::process::id(),
            socket: path,
            session_count: 0,
        },
        native,
    };
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(
            socket,
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
             mut reply: tokio_tungstenite::tungstenite::handshake::server::Response| {
                assert_eq!(req.uri().path(), "/api/control");
                assert_eq!(req.headers()[SEC_WEBSOCKET_PROTOCOL], PROTOCOL);
                assert!(!req.headers().contains_key(SEC_WEBSOCKET_EXTENSIONS));
                reply
                    .headers_mut()
                    .insert(SEC_WEBSOCKET_PROTOCOL, PROTOCOL.parse().unwrap());
                Ok(reply)
            },
        )
        .await
        .unwrap();
        let received = ws.next().await.unwrap().unwrap();
        let hello: Value = serde_json::from_str(received.to_text().unwrap()).unwrap();
        assert_eq!(hello["api_min_revision"], wire::API);
        assert!(hello.get("reconnect_token").is_none());
        ws.send(Message::Text(json!({"type":"welcome","protocol":PROTOCOL,"api_revision":wire::API,"limits":{"max_message_bytes":1048576}}).to_string().into())).await.unwrap();
        let received = ws.next().await.unwrap().unwrap();
        let request: Value = serde_json::from_str(received.to_text().unwrap()).unwrap();
        assert_eq!(request["method"], "server.version");
        ws.send(Message::Text(json!({"type":"response","id":request["id"],"payload":{"rex_version":"future","api_min_revision":32,"api_revision":57}}).to_string().into())).await.unwrap();
        let extra = timeout(Duration::from_secs(2), ws.next()).await.unwrap();
        assert!(!matches!(extra, Some(Ok(Message::Text(_)))));
    });
    let error = Control::open_fixture(live, Instant::now() + Duration::from_secs(3))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "backend_unsupported");
    assert!(error.message.ends_with(wire::SERVER_RANGE));
    server.await.unwrap();
}

struct OwnedRex {
    _temp: TestTempDir,
    socket: PathBuf,
    cli: PathBuf,
    child: Child,
}

impl OwnedRex {
    async fn run(bin: PathBuf, activate: bool) -> Self {
        let temp = TestTempDir::new();
        let socket = temp.path().join("rex.sock");
        std::fs::write(temp.path().join("empty.lua"), "").unwrap();
        let child = Self::spawn(&bin, &socket, temp.path(), activate);
        let fixture = Self {
            _temp: temp,
            socket,
            cli: bin,
            child,
        };
        fixture.wait_for_live().await;
        fixture
    }

    fn spawn(bin: &Path, socket: &Path, scratch: &Path, activate: bool) -> Child {
        let log = std::fs::File::options()
            .append(true)
            .create(true)
            .open(scratch.join("rex.log"))
            .unwrap();
        let mut command = if activate {
            let mut launch = Command::new("/usr/bin/systemd-socket-activate");
            launch.arg("--listen").arg(socket).arg("--").arg(bin);
            launch
        } else {
            Command::new(bin)
        };
        command
            .args([
                "server",
                "run",
                "--listen",
                &format!("unix://{}", socket.display()),
            ])
            .arg("--state-dir")
            .arg(scratch.join("state"))
            .arg("--config")
            .arg(scratch.join("empty.lua"))
            .args(["--socket-mode", "0600", "--no-fs"])
            .env_remove("REX_SERVER")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("REX_CLIENT")
            .env_remove("LISTEN_FDS")
            .env_remove("LISTEN_PID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    async fn cli(&self, args: &[&str]) -> std::process::Output {
        timeout(
            Duration::from_secs(4),
            Command::new(&self.cli)
                .args([
                    "--autostart=false",
                    "--timeout",
                    "2s",
                    "-S",
                    &format!("unix://{}", self.socket.display()),
                ])
                .args(args)
                .env_remove("REX_SERVER")
                .env_remove("REX_SESSION")
                .env_remove("REX_BLOCK")
                .env_remove("REX_CLIENT")
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap()
        .unwrap()
    }

    async fn read(&self, args: &[&str]) -> Value {
        let output = self.cli(args).await;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    async fn wait_for_live(&self) -> LiveServer {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let response = self.cli(&["api", "call", "server.status"]).await;
            if response.status.success() {
                let status: Value = serde_json::from_slice(&response.stdout).unwrap();
                let principal = self.read(&["api", "call", "server.whoami"]).await;
                let record = wire::server(&status, &principal, unsafe { libc::geteuid() }).unwrap();
                assert_eq!(Some(record.pid), self.child.id());
                assert_eq!(record.socket, self.socket);
                let native = native::snapshot(record.pid).unwrap();
                return LiveServer { record, native };
            }
            assert!(
                Instant::now() < deadline,
                "owned Rex never served: {}",
                std::fs::read_to_string(self._temp.path().join("rex.log")).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn stop(&mut self) {
        assert!(self.child.try_wait().unwrap().is_none());
        let pid = i32::try_from(self.child.id().unwrap()).unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        timeout(Duration::from_secs(6), self.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(native::snapshot(pid as u32).is_none());
    }

    async fn restart(&mut self) {
        self.stop().await;
        self.child = Self::spawn(&self.cli, &self.socket, self._temp.path(), false);
        self.wait_for_live().await;
    }

    async fn new_terminal(&self, label: &str, program: &[&str]) -> Route {
        let cwd = self._temp.path().to_str().unwrap();
        let mut args = vec![
            "new",
            label,
            "--cwd",
            cwd,
            "--shell=none",
            "--keep-open",
            "--json",
            "--",
        ];
        args.extend(program);
        let made = self.read(&args).await;
        Route {
            session: made["session_id"].as_str().unwrap().into(),
            block: made["initial_windows"][0]["block_ids"][0]
                .as_str()
                .unwrap()
                .into(),
            label: label.into(),
        }
    }

    async fn destroy(&self, terminal: &Route) {
        self.read(&[
            "api",
            "call",
            "session.destroy",
            &json!({"session_id":terminal.session,"undoable":false}).to_string(),
        ])
        .await;
        let sessions = self.read(&["ls", "--json"]).await;
        assert!(!sessions["sessions"]
            .as_array()
            .is_some_and(|sessions| sessions
                .iter()
                .any(|value| value["session_id"] == terminal.session)));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BreakAt {
    Never,
    BeforePaste,
    AfterPaste,
    RootBeforeEnter,
    OwnerBeforeEnter,
    DeadAck,
}

struct Disturbed<'a> {
    attempt: Attempt<'a>,
    fixture: &'a mut OwnedRex,
    at: BreakAt,
    keys: usize,
}

async fn kill_root(root: native::Snapshot) {
    let pid = root.principal.pid;
    assert_eq!(native::snapshot(pid), Some(root));
    assert_eq!(root.uid, unsafe { libc::geteuid() });
    assert_eq!(
        unsafe { libc::kill(i32::try_from(pid).unwrap(), libc::SIGTERM) },
        0
    );
    timeout(Duration::from_secs(3), async {
        while native::snapshot(pid).is_some() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

impl FencedInput for Disturbed<'_> {
    async fn paste(&mut self, text: String, effect: &InputEffect) -> Result<(), fence::PasteError> {
        if self.at == BreakAt::BeforePaste {
            self.fixture.restart().await;
        }
        self.attempt.paste(text, effect).await?;
        match self.at {
            BreakAt::AfterPaste => self.fixture.restart().await,
            BreakAt::RootBeforeEnter => kill_root(self.attempt.target.root).await,
            BreakAt::OwnerBeforeEnter => {
                let Classification::Agent(owner) = &self.attempt.target.owner else {
                    panic!("expected a pinned Pi owner");
                };
                kill_root(owner.native).await;
                assert_eq!(
                    native::snapshot(self.attempt.target.root.principal.pid),
                    Some(self.attempt.target.root)
                );
            }
            _ => {}
        }
        Ok(())
    }

    async fn enter(&mut self) -> Result<(), SendError> {
        self.keys += 1;
        if self.at == BreakAt::DeadAck {
            kill_root(self.attempt.target.root).await;
        }
        self.attempt
            .enter()
            .await
            .expect("Rex ACKs a key event on a kept-open dead block");
        Ok(())
    }

    async fn recheck(&mut self) -> Result<(), SendError> {
        self.attempt.recheck().await
    }
}

// This opt-in fixture runs the exact native control client against the pinned
// real backend with a private socket, config, logs and restart/restore state.
#[tokio::test]
#[ignore = "requires the pinned Rex CLI and an explicitly owned native fixture"]
async fn m2_rex_real_control_native_generation_fence() {
    let bin = PathBuf::from(std::env::var_os("ZYNK_M2_TEST_REX").expect("path to pinned Rex CLI"));
    assert!(bin.is_absolute());
    let mut fixture = OwnedRex::run(bin, false).await;
    let scenarios = std::panic::AssertUnwindSafe(async {
        native_cases(&mut fixture).await;
        engine_contract::check(&fixture).await;
    });
    let result = futures_util::FutureExt::catch_unwind(scenarios).await;
    fixture.stop().await;
    if let Err(error) = result {
        std::panic::resume_unwind(error);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires the pinned Rex CLI and local socket activation tool"]
async fn m2_rex_real_control_native_socket_activated() {
    let bin = PathBuf::from(std::env::var_os("ZYNK_M2_TEST_REX").expect("path to pinned Rex CLI"));
    assert!(bin.is_absolute());
    let mut fixture = OwnedRex::run(bin, true).await;
    let live = fixture.wait_for_live().await;
    let opened = Control::open_fixture(live.clone(), RexAdapter::deadline()).await;
    fixture.stop().await;
    let controlled = opened.unwrap();
    assert_eq!(controlled.live.record.pid, live.record.pid);
    println!(
        "socket-activated Rex: peer={:?} server={:?}",
        controlled.peer, live.native
    );
}

async fn native_cases(fixture: &mut OwnedRex) {
    for at in [
        BreakAt::Never,
        BreakAt::BeforePaste,
        BreakAt::AfterPaste,
        BreakAt::RootBeforeEnter,
        BreakAt::OwnerBeforeEnter,
        BreakAt::DeadAck,
    ] {
        let marker = fixture._temp.path().join("unexpected-shell-execution");
        let route = if at == BreakAt::OwnerBeforeEnter {
            let pi = std::env::var("ZYNK_M2_TEST_PI").expect("path to pinned Pi");
            let script =
                "\"$1\" --no-session --offline --no-tools --no-mcp --no-approve; exec /bin/zsh -fi";
            fixture
                .new_terminal(
                    "m2-native-owner",
                    &["/bin/zsh", "-fic", script, "owned", &pi],
                )
                .await
        } else {
            fixture.new_terminal("m2-native-fence", &["/bin/cat"]).await
        };
        let before = fixture.wait_for_live().await;
        let control_deadline = Instant::now() + Duration::from_secs(12);
        let mut control = Control::open_fixture(before.clone(), control_deadline)
            .await
            .unwrap();
        let process = control.block(&route, "process").await.unwrap();
        let root = pin_root(&process, &before).unwrap().unwrap();
        let owner = if at == BreakAt::OwnerBeforeEnter {
            timeout(Duration::from_secs(6), async {
                loop {
                    let status = control.block(&route, "program_status").await.unwrap();
                    let owner =
                        classify(None, root, before.native.uid, &status, native::snapshot).unwrap();
                    if let Classification::Agent(ref agent) = owner {
                        assert_eq!(agent.agent.label(), "pi");
                        break owner;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap()
        } else {
            Classification::Plain
        };
        let target = PinnedTerminal {
            route: route.clone(),
            root,
            owner,
        };
        control.check_instance().await.unwrap();
        control.validate(&target, None, None).await.unwrap();
        let text = if at == BreakAt::OwnerBeforeEnter {
            format!("/usr/bin/touch '{}'", marker.display())
        } else {
            format!("zynk-fence-{at:?}")
        };
        let effect = InputEffect::default();
        let mut input = Disturbed {
            attempt: Attempt::fixture(control, &target),
            fixture,
            at,
            keys: 0,
        };
        let result = fence::complete(control_deadline, &mut input, text.clone(), &effect).await;
        match (at, result) {
            (BreakAt::Never, InputResult::Accepted(proof)) => {
                assert_eq!(proof.operation(), "rex.block.event+send-key")
            }
            (BreakAt::BeforePaste, InputResult::Refused(_)) => assert!(!effect.has_written()),
            (
                BreakAt::AfterPaste | BreakAt::RootBeforeEnter | BreakAt::OwnerBeforeEnter,
                InputResult::UnsubmittedText,
            ) => assert!(effect.has_written()),
            (BreakAt::DeadAck, InputResult::Unknown) => assert!(effect.has_written()),
            _ => panic!("unexpected input classification at {at:?}"),
        }
        assert_eq!(
            input.keys,
            usize::from(matches!(at, BreakAt::Never | BreakAt::DeadAck))
        );
        assert!(!marker.exists());
        drop(input);
        if matches!(at, BreakAt::BeforePaste | BreakAt::AfterPaste) {
            let after = fixture.wait_for_live().await;
            assert_ne!(
                before.record.epoch.instance_id,
                after.record.epoch.instance_id
            );
            let mut control = Control::open_fixture(after.clone(), RexAdapter::deadline())
                .await
                .unwrap();
            let process = control.block(&route, "process").await.unwrap();
            let new_root = pin_root(&process, &after).unwrap().unwrap();
            assert_ne!(root, new_root);
        }
        fixture.destroy(&route).await;
        assert!(native::snapshot(root.principal.pid).is_none());
        println!(
            "native {at:?}: effect_started={} pin={:?} root={root:?}",
            effect.has_written(),
            before.record.epoch
        );
    }
}
