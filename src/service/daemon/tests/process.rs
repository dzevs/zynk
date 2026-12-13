use super::*;
use std::{
    io::{BufRead, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant as Clock},
};

const CHILD_ROOT: &str = "ZYNK_V4_TEST_DAEMON_PROCESS";
const CHILD_HOLD: &str = "ZYNK_V4_TEST_DAEMON_HOLD";
const TEST: &str = "service::daemon::tests::process::daemon_process_kill_reopen_keeps_unknown_requests_without_retyping";
const READY: &str = "ZYNK_TEST_DAEMON_READY";

struct OwnedChild {
    child: Child,
    reader: Option<thread::JoinHandle<()>>,
}

impl OwnedChild {
    fn start(root: &Path, hold: bool) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD_ROOT, root)
            .env(CHILD_HOLD, if hold { "1" } else { "0" })
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut owned = Self {
            child,
            reader: None,
        };
        let output = owned.child.stdout.take().unwrap();
        let (ready, receive) = mpsc::sync_channel(1);
        owned.reader = Some(thread::spawn(move || {
            for line in std::io::BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                if line == READY {
                    let _ = ready.try_send(());
                }
            }
        }));
        receive
            .recv_timeout(TARGET_SLOT_LIMIT)
            .expect("owned compiled daemon did not report ready");
        eprintln!("owned daemon ready: pid={} hold={hold}", owned.child.id());
        owned
    }

    fn kill_and_reap(&mut self) {
        self.child.kill().unwrap();
        assert!(!self.child.wait().unwrap().success());
        eprintln!("owned daemon killed and reaped: pid={}", self.child.id());
    }

    fn wait_cleanly(&mut self) {
        let deadline = Clock::now() + TARGET_SLOT_LIMIT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(Clock::now() < deadline, "owned daemon failed to stop");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[test]
fn daemon_process_kill_reopen_keeps_unknown_requests_without_retyping() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        let (options, _locations, backend, ingress) = fixture_at(&root);
        *backend.effect_log.lock().unwrap() = Some(root.join("effects"));
        backend
            .hold_after_effect
            .store(std::env::var(CHILD_HOLD).unwrap() == "1", Ordering::SeqCst);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(async {
            let daemon = Daemon::open(options, backend, ingress).await?;
            println!("{READY}");
            std::io::stdout().flush().unwrap();
            daemon.run().await
        });
        runtime.shutdown_timeout(TARGET_SLOT_LIMIT);
        result.unwrap();
        return;
    }
    crate::store::db::block_on(async {
        let (temp, options, locations, _backend, _ingress) = fixture();
        let effects = temp.path().join("effects");
        let mut first = OwnedChild::start(temp.path(), true);
        let issued = cli(&locations, &["request-id", "--json"]).await;
        assert_eq!(issued.code, 0);
        let id = value(&issued)["request_id"].as_str().unwrap().to_owned();
        let unused = cli(&locations, &["request-id", "--json"]).await;
        let unused = value(&unused)["request_id"].as_str().unwrap().to_owned();
        let client_locations = locations.clone();
        let sent_id = id.clone();
        let sending = tokio::task::spawn_blocking(move || run_with(
            &["send".into(), "host/rex/b".into(), "--request-id".into(), sent_id, "--".into(), "committed body".into()], &client_locations));
        let deadline = Clock::now() + TARGET_SLOT_LIMIT;
        loop {
            match std::fs::read(&effects) {
                Ok(bytes) if bytes == b"effect\n" => break,
                Ok(bytes) => assert!(b"effect\n".starts_with(&bytes), "unexpected effect bytes: {bytes:?}"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => panic!("read fake input effect: {error}"),
            }
            assert!(Clock::now() < deadline, "fake input did not reach its committed effect");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read(&effects).unwrap(), b"effect\n");
        first.kill_and_reap();
        let interrupted = tokio::time::timeout(TARGET_SLOT_LIMIT, sending).await.unwrap().unwrap();
        assert_eq!(interrupted.code, 1);
        assert_eq!(value(&interrupted)["error"]["code"], "delivery_unknown");
        assert_eq!(value(&interrupted)["request_id"], id);
        drop(first);

        let mut second = OwnedChild::start(temp.path(), false);
        for args in [
            vec!["send", "--retry-request", id.as_str()],
            vec!["send", "host/rex/b", "--request-id", id.as_str(), "--", "committed body"],
            vec!["send", "host/rex/b", "--request-id", unused.as_str(), "--", "absent old epoch"],
        ] {
            let output = cli(&locations, &args).await;
            assert_eq!(output.code, 1, "{args:?}: {}", output.stdout);
            assert_eq!(value(&output)["error"]["code"], "delivery_unknown");
            assert_eq!(std::fs::read(&effects).unwrap(), b"effect\n");
        }
        let fresh = cli(&locations, &["send", "host/rex/b", "--", "explicit new request"]).await;
        assert_eq!(fresh.code, 0, "{}", fresh.stdout);
        assert_eq!(std::fs::read(&effects).unwrap(), b"effect\neffect\n");
        assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
        second.wait_cleanly();
        drop(second);
        let mut reader = crate::store::db::open_query_readonly_at(&options.db).await?;
        let states: Vec<String> = sqlx::query_scalar("SELECT state FROM v4_attempts ORDER BY local_order").fetch_all(&mut reader).await?;
        assert_eq!(states, ["unknown", "submitted"]);
        let failures: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events WHERE event_type='failed'").fetch_one(&mut reader).await?;
        assert_eq!(failures, 0);
        reader.close().await?;
        assert!(!options.socket.exists());
        eprintln!("kill/reopen: two effects for two distinct requests, unknown never replayed, both children reaped");
        Ok(())
    }).unwrap();
}
