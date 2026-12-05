// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::mpsc;
use std::time::Duration;

use crate::api::schema::{Method, PaneSendInputParams, Request};
use crate::app::App;
use crate::pty::actor::{PtyIoActor, PtyIoActorConfig, PtyReadResult};
use crate::terminal::TerminalRuntime;

fn pty_pair() -> (OwnedFd, std::fs::File) {
    let mut master = -1;
    let mut slave = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    (
        unsafe { OwnedFd::from_raw_fd(master) },
        std::fs::File::from(unsafe { OwnedFd::from_raw_fd(slave) }),
    )
}

fn set_canonical(slave: &std::fs::File, canonical: bool) {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(slave.as_raw_fd(), settings.as_mut_ptr()) },
        0
    );
    let mut settings = unsafe { settings.assume_init() };
    settings.c_lflag &= !(libc::ICANON | libc::ECHO);
    if canonical {
        settings.c_lflag |= libc::ICANON;
    }
    settings.c_iflag |= libc::ICRNL;
    settings.c_iflag &= !(libc::IGNCR | libc::INLCR);
    settings.c_cc[libc::VMIN] = 0;
    settings.c_cc[libc::VTIME] = 20;
    assert_eq!(
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) },
        0
    );
}

fn read_line(slave: &mut std::fs::File) -> Vec<u8> {
    let mut poll = libc::pollfd {
        fd: slave.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(unsafe { libc::poll(&mut poll, 1, 2000) }, 1);
    let mut bytes = vec![0; 8192];
    let count = slave.read(&mut bytes).unwrap();
    bytes.truncate(count);
    bytes
}

fn app_with_actor(
    handle: crate::pty::actor::PtyIoActorHandle,
) -> (App, String, crate::terminal::TerminalId) {
    let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut app = App::new(
        &crate::config::Config::default(),
        true,
        None,
        rx,
        crate::api::EventHub::default(),
    );
    app.state.workspaces = vec![crate::workspace::Workspace::test_new("canonical")];
    app.state.ensure_test_terminals();
    let pane = app.state.workspaces[0].tabs[0].root_pane;
    let terminal = app.state.workspaces[0].tabs[0]
        .terminal_id(pane)
        .unwrap()
        .clone();
    app.terminal_runtimes
        .insert(terminal.clone(), TerminalRuntime::test_with_actor(handle));
    let workspace = &app.state.workspaces[0];
    let pane = crate::workspace::public_pane_id_for_number(
        &workspace.id,
        workspace.public_pane_number(pane).unwrap(),
    );
    (app, pane, terminal)
}

fn send_input(app: &mut App, pane: &str, text: String) -> serde_json::Value {
    serde_json::from_str(&app.handle_api_request(Request {
        id: "canonical-input".into(),
        method: Method::PaneSendInput(PaneSendInputParams {
            pane_id: pane.into(),
            text,
            keys: vec!["Enter".into()],
        }),
    }))
    .unwrap()
}

#[tokio::test]
async fn a2_canonical_api_rejection_is_atomic_and_preserves_retry() {
    let (master, mut slave) = pty_pair();
    set_canonical(&slave, true);
    let limit = unsafe { libc::fpathconf(slave.as_raw_fd(), libc::_PC_MAX_CANON) };
    assert!(limit > 0 && limit < 8192, "native canonical bound: {limit}");
    let limit = limit as usize;
    let handle = PtyIoActor::spawn(PtyIoActorConfig {
        pane_id: 1,
        master_fd: master,
        initially_quiesced: false,
        on_read: Box::new(|_| PtyReadResult::empty()),
        on_reader_exit: None,
    })
    .unwrap();
    let (mut app, pane, terminal) = app_with_actor(handle);
    for text in [
        "x".repeat(limit),
        "é".repeat(limit / 2),
        format!("first line\n{}", "x".repeat(limit)),
    ] {
        let response = send_input(&mut app, &pane, text);
        assert_eq!(response["error"]["code"], "pane_send_failed", "{response}");
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("canonical mode"));
        assert!(app.state.terminals[&terminal].agent_name.is_none());
        assert!(app.state.terminals[&terminal]
            .persisted_agent_session
            .is_none());
    }
    let response = send_input(&mut app, &pane, "retry".into());
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(
        read_line(&mut slave),
        b"retry\n",
        "rejected prefixes must not reach the PTY"
    );
    let boundary = "x".repeat(limit - 1);
    let response = send_input(&mut app, &pane, boundary.clone());
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(read_line(&mut slave), format!("{boundary}\n").as_bytes());
    app.terminal_runtimes.remove(&terminal).unwrap().shutdown();
}

#[tokio::test]
async fn a2_canonical_preflight_does_not_wait_for_actor_and_raw_input_is_intact() {
    struct ReleaseActor(Option<mpsc::Sender<()>>);
    impl Drop for ReleaseActor {
        fn drop(&mut self) {
            if let Some(release) = self.0.take() {
                let _ = release.send(());
            }
        }
    }

    let (master, mut slave) = pty_pair();
    set_canonical(&slave, true);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (resume_tx, resume_rx) = mpsc::channel();
    let release = ReleaseActor(Some(resume_tx));
    let mut barrier = Some((entered_tx, resume_rx));
    let handle = PtyIoActor::spawn(PtyIoActorConfig {
        pane_id: 1,
        master_fd: master,
        initially_quiesced: false,
        on_read: Box::new(move |_| {
            if let Some((entered, resume)) = barrier.take() {
                let _ = entered.send(());
                let _ = resume.recv();
            }
            PtyReadResult::empty()
        }),
        on_reader_exit: None,
    })
    .unwrap();
    let (mut app, pane, terminal) = app_with_actor(handle);
    slave.write_all(b"barrier").unwrap();
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let text = "x".repeat(3017);
    let response = send_input(&mut app, &pane, text.clone());
    assert_eq!(response["error"]["code"], "pane_send_failed", "{response}");
    set_canonical(&slave, false);
    let response = send_input(&mut app, &pane, text.clone());
    assert!(response.get("error").is_none(), "{response}");
    // Both admission results are available while the actor is still held.
    drop(release);
    let mut received = vec![0; text.len() + 1];
    slave.read_exact(&mut received).unwrap();
    assert_eq!(received, format!("{text}\n").as_bytes());
    app.terminal_runtimes.remove(&terminal).unwrap().shutdown();
}

#[test]
fn a2_canonical_input_guard_does_not_keep_the_master_open() {
    let (master, slave) = pty_pair();
    set_canonical(&slave, true);
    let owner = std::sync::Arc::new(std::fs::File::from(master));
    let guard = super::PtyInputGuard::new(&owner);
    assert_eq!(std::sync::Arc::strong_count(&owner), 1);
    guard.validate(b"valid", b"\n").unwrap();
    drop(owner);
    for guard in [guard.clone(), guard] {
        assert_eq!(
            guard.validate(b"valid", b"\n").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
    }
}

#[test]
fn a2_canonical_multiline_submission_preserves_each_line() {
    for delimiter in [b'\n', b'\r', b'|', 4] {
        let (master, mut slave) = pty_pair();
        set_canonical(&slave, true);
        let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(
            unsafe { libc::tcgetattr(slave.as_raw_fd(), settings.as_mut_ptr()) },
            0
        );
        let mut settings = unsafe { settings.assume_init() };
        settings.c_cc[libc::VEOL] = b'|';
        settings.c_cc[libc::VEOF] = 4;
        assert_eq!(
            unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) },
            0
        );
        let limit = unsafe { libc::fpathconf(slave.as_raw_fd(), libc::_PC_MAX_CANON) };
        assert!(limit > 0 && limit < 8192);
        let handle = PtyIoActor::spawn(PtyIoActorConfig {
            pane_id: 1,
            master_fd: master,
            initially_quiesced: false,
            on_read: Box::new(|_| PtyReadResult::empty()),
            on_reader_exit: None,
        })
        .unwrap();
        let line = [vec![b'x'; limit as usize / 2 + 80], vec![delimiter]].concat();
        let bytes = line.repeat(2);
        let expected = bytes
            .iter()
            .copied()
            .filter(|byte| *byte != 4)
            .map(|byte| if byte == b'\r' { b'\n' } else { byte })
            .collect::<Vec<_>>();
        handle.validate_input_submission(&bytes, &[]).unwrap();
        handle
            .try_write_user_input(bytes::Bytes::from(bytes))
            .unwrap();
        let mut received = Vec::new();
        while received.len() < expected.len() {
            received.extend(read_line(&mut slave));
        }
        assert_eq!(received, expected);
        handle.shutdown();
    }
}

#[test]
fn a2_canonical_preflight_respects_quoted_and_translated_delimiters() {
    let (master, slave) = pty_pair();
    set_canonical(&slave, true);
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    assert_eq!(
        unsafe { libc::tcgetattr(slave.as_raw_fd(), settings.as_mut_ptr()) },
        0
    );
    let original = unsafe { settings.assume_init() };
    let limit = unsafe { libc::fpathconf(slave.as_raw_fd(), libc::_PC_MAX_CANON) };
    assert!(limit > 0 && limit < 8192);
    let prefix = vec![b'x'; limit as usize / 2 + 80];
    let suffix = vec![b'y'; prefix.len()];
    for (middle, setting) in [
        (vec![b'\n'], 0),
        (vec![b'\r'], 1),
        (vec![22, b'\n'], 2),
        (vec![b'\n'], 3),
        (vec![b'\n'], 4),
        (vec![150, b'\n'], 5),
        (vec![b'|'], 6),
    ] {
        let mut settings = original;
        settings.c_lflag |= libc::IEXTEN | libc::ISIG;
        settings.c_cc[libc::VLNEXT] = 22;
        match setting {
            0 => settings.c_iflag |= libc::INLCR,
            1 => settings.c_iflag |= libc::IGNCR,
            2 => {}
            3 => settings.c_cc[libc::VINTR] = b'\n',
            4 => settings.c_cc[libc::VERASE] = b'\n',
            5 => settings.c_iflag |= libc::ISTRIP,
            6 => {
                settings.c_cc[libc::VEOL] = libc::_POSIX_VDISABLE;
                settings.c_cc[libc::VEOL2] = b'|';
                settings.c_lflag &= !libc::IEXTEN;
            }
            _ => unreachable!(),
        }
        assert_eq!(
            unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) },
            0
        );
        let input = [prefix.clone(), middle, suffix.clone()].concat();
        let result = super::input::validate_pty_submission(master.as_raw_fd(), &input, b"\n");
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    }

    let mut settings = original;
    settings.c_lflag |= libc::IEXTEN;
    settings.c_cc[libc::VLNEXT] = 22;
    assert_eq!(
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) },
        0
    );
    let text = [prefix, vec![22]].concat();
    let enter = [vec![b'\n'], suffix, vec![b'\n']].concat();
    assert!(super::input::validate_pty_submission(master.as_raw_fd(), &text, &enter).is_err());
    let external_processing: libc::c_int = 1;
    assert_eq!(
        unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCEXT, &external_processing) },
        0
    );
    settings.c_iflag |= libc::INLCR;
    assert_eq!(
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) },
        0
    );
    assert!(super::input::validate_pty_submission(master.as_raw_fd(), &text, &enter).is_ok());
    let external_processing: libc::c_int = 0;
    assert_eq!(
        unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCEXT, &external_processing) },
        0
    );

    let mut settings = original;
    settings.c_iflag |= libc::PARMRK;
    settings.c_iflag &= !(libc::ISTRIP | libc::IGNPAR);
    assert_eq!(
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) },
        0
    );
    let count = (limit as usize - 1) / 2;
    assert!(
        super::input::validate_pty_submission(master.as_raw_fd(), &vec![0xff; count], b"\n")
            .is_ok()
    );
    assert!(super::input::validate_pty_submission(
        master.as_raw_fd(),
        &vec![0xff; count + 1],
        b"\n"
    )
    .is_err());
}
