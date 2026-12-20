use super::*;

fn assert_attributed(error: SendError, code: &str, reason: &str) {
    assert_eq!(error.code, code, "{error:?}");
    assert!(error.message.contains(reason), "{error:?}");
    let context = error
        .context
        .expect("cold discovery lost its local error context");
    assert_eq!(context["rex_scope"], "local");
    assert!(matches!(
        context["rex_operation"].as_str(),
        Some("control.open" | "version")
    ));
}

#[tokio::test]
async fn rrc3_cold_cli_discovery_attributes_missing_and_wrong_binaries() {
    const CASE: &str = "ZYNK_RRC3_DISCOVERY_CASE";
    if let Some(case) = std::env::var_os(CASE) {
        let adapter = RexAdapter::new();
        assert!(adapter.cli.try_lock().unwrap().is_none());
        let error = adapter
            .read_scope(RexAdapter::deadline())
            .await
            .err()
            .unwrap();
        if case == "missing" {
            assert!(adapter.cli.try_lock().unwrap().is_none());
            assert_attributed(error, "backend_unavailable", "not found");
        } else {
            assert_eq!(case, "wrong");
            assert!(adapter.cli.try_lock().unwrap().is_some());
            assert_attributed(
                error,
                "backend_unsupported",
                "Rex CLI API revision is below required revision 31",
            );
        }
        return;
    }
    // Keep the production PATH discovery path, with each PATH change
    // confined to its own owned child process.
    let path = TestTempDir::new();
    // libtest reports the module path without the crate name.
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::rrc3_cold_cli_discovery_attributes_missing_and_wrong_binaries");
    let mut failed = Vec::new();
    for case in ["missing", "wrong"] {
        if case == "wrong" {
            let executable = path.path().join("rex");
            fs::write(
                &executable,
                "#!/bin/sh\nprintf '{\"api_revision\":30}\\n'\n",
            )
            .unwrap();
            fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .env("PATH", path.path())
            .env(CASE, case)
            .kill_on_drop(true)
            .args(["--exact", &test, "--nocapture"]);
        let result = timeout_at(Instant::now() + Duration::from_secs(10), child.output())
            .await
            .unwrap()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        if !result.status.success() || !stdout.contains("1 passed") {
            failed.push(format!(
                "{case}: {stdout}\n{}",
                String::from_utf8_lossy(&result.stderr)
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test(start_paused = true)]
async fn rrc3_cold_cli_discovery_wait_timeout_keeps_open_context() {
    let adapter = RexAdapter::new();
    let discovering = adapter.cli.lock().await;
    // Hold initial discovery ownership while the cell is still empty.
    assert!(discovering.is_none());
    let error = adapter
        .read_scope(RexAdapter::deadline())
        .await
        .err()
        .unwrap();
    assert_attributed(error, "backend_unavailable", "discovery deadline elapsed");
    assert!(discovering.is_none());
}
