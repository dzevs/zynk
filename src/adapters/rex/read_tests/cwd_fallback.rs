use super::*;
use tokio::io::AsyncBufReadExt;

pub(super) struct OwnedProcess(pub(super) Snapshot);
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        if native::snapshot(self.0.principal.pid) == Some(self.0) {
            unsafe {
                libc::kill(self.0.principal.pid as i32, libc::SIGKILL);
            }
        }
    }
}

#[tokio::test]
async fn header_f1_codex_missing_foreground_cwd_uses_the_pane_shell_for_both_parties() {
    let mut fixture = Fixture::new(1).await;
    let shell_cwd = fixture.temp.path().join("shell");
    fs::create_dir(&shell_cwd).unwrap();
    let mut shell = tokio::process::Command::new("/bin/sh")
        .args(["-c", "/bin/sleep 60 & printf '%s\n' \"$!\"; wait"])
        .current_dir(&shell_cwd)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let root = native::snapshot(shell.id().unwrap()).unwrap();
    let mut line = String::new();
    timeout_at(
        Instant::now() + Duration::from_secs(2),
        tokio::io::BufReader::new(shell.stdout.take().unwrap()).read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    let owner = OwnedProcess(native::snapshot(line.trim().parse().unwrap()).unwrap());
    assert_eq!(owner.0.parent, root.principal.pid);
    fixture.children.push(shell);
    fixture.roots[0] = root;
    {
        let mut model = fixture.model.lock().unwrap();
        model["processes"]["block:b0"]["child"] =
            json!({"pid":root.principal.pid,"user_id":root.uid,"cwd":shell_cwd});
        model["processes"]["block:b0"]["foreground"] =
            json!({"pid":owner.0.principal.pid,"user_id":owner.0.uid,"cwd":null});
        model["statuses"]["block:b0"]["records"][0]["app"] = json!("codex");
        model["statuses"]["block:b0"]["records"][0]["owner"]["pid"] = owner.0.principal.pid.into();
    }
    let source = fixture_read_sender(fixture.adapter.clone(), owner.0)
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    let cli = fixture.cli_reads();
    drop(owner);
    fixture.close().await;
    assert_eq!(source.party().agent.as_deref(), Some("codex"));
    assert_eq!(target.party().agent.as_deref(), Some("codex"));
    assert_eq!(
        (source.party().cwd.as_deref(), target.party().cwd.as_deref()),
        (shell_cwd.to_str(), shell_cwd.to_str())
    );
    assert!(cli.is_empty(), "{cli:?}");
}

#[tokio::test]
async fn header_f1_foreground_cwd_wins_as_metadata_without_owner_matching() {
    let fixture = Fixture::new(2).await;
    {
        let mut model = fixture.model.lock().unwrap();
        for block in ["block:b0", "block:b1"] {
            model["processes"][block]["child"]["cwd"] = json!("/owned/shell");
            model["processes"][block]["foreground"] = json!({"pid":fixture.roots[usize::from(block=="block:b0")].principal.pid,"user_id":fixture.roots[0].uid,"cwd":"/owned/foreground"});
        }
    }
    let source = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b1").await.unwrap();
    fixture.close().await;
    assert_eq!(
        (source.party().cwd.as_deref(), target.party().cwd.as_deref()),
        (Some("/owned/foreground"), Some("/owned/foreground"))
    );
}
