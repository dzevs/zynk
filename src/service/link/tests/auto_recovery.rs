use super::*;
use crate::authority::native;

mod budget;
mod regressions;

fn receipt(f: &Fixture) -> PathBuf {
    f.temp.path().join("state/rex-link/holder-custody.json")
}

async fn forget_holder(f: &Fixture) -> Holder {
    let pid = f.pid();
    assert_eq!(native::snapshot(pid).unwrap().parent, std::process::id());
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    timeout(Duration::from_secs(2), async {
        loop {
            let mut holder = f.runtime.holder.lock().await;
            if let Holder::Held(held, _) = &mut *holder {
                if held.exited() {
                    break;
                }
            }
            drop(holder);
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    f.mark("lost");
    f.mark("auto-recovery");
    std::mem::replace(&mut *f.runtime.holder.lock().await, Holder::Away(None))
}

async fn refresh(f: &Fixture) -> bool {
    f.runtime
        .refresh_holder(&watch::channel(false).1)
        .await
        .is_ready()
}

async fn clean_after(f: &Fixture, old: Holder) {
    if f.temp.path().join("cold-forward").exists() {
        fs::remove_file(f.temp.path().join("lost")).unwrap();
        f.close().await;
    } else if let Holder::Held(held, _) = old {
        held.close(&f.runtime.rex, RexAdapter::deadline())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn auto_recovery_creation_saves_exact_private_receipt() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let saved = fs::read(receipt(&f)).ok();
    let mode = fs::metadata(receipt(&f))
        .ok()
        .map(|m| m.permissions().mode() & 0o777);
    f.close().await;
    let saved: serde_json::Value =
        serde_json::from_slice(&saved.expect("created carrier has no durable custody receipt"))
            .unwrap();
    assert_eq!(mode, Some(0o600));
    assert_eq!(saved["session_id"], SESSION);
    assert_eq!(saved["dial_block_id"], DIAL);
    assert_eq!(saved["listen_block_id"], LISTEN);
    assert_eq!(saved["registered_label"], LABEL);
}

#[tokio::test]
async fn auto_recovery_restart_without_memory_retires_only_recorded_orphan() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    let ready = refresh(&f).await;
    let state = f.runtime.status().await;
    let destroyed = fs::read_to_string(f.temp.path().join("destroy-params")).ok();
    clean_after(&f, old).await;
    assert!(
        ready,
        "restart did not recover its recorded orphan: {state}"
    );
    assert_eq!(state["session_id"], NEW_SESSION);
    let destroyed: serde_json::Value = serde_json::from_str(&destroyed.unwrap()).unwrap();
    assert_eq!(destroyed["session_id"], SESSION);
}

#[tokio::test]
async fn auto_recovery_unrecorded_occupied_tuple_names_missing_custody() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    if receipt(&f).exists() {
        fs::remove_file(receipt(&f)).unwrap();
    }
    let old = forget_holder(&f).await;
    assert!(!refresh(&f).await);
    let state = f.runtime.status().await;
    let mutated = f.temp.path().join("destroy-params").exists();
    clean_after(&f, old).await;
    assert!(!mutated);
    assert!(
        state["message"]
            .as_str()
            .unwrap()
            .contains("missing custody record"),
        "{state}"
    );
}

#[tokio::test]
async fn auto_recovery_receipt_save_failure_blocks_publication_and_names_resources() {
    let f = Fixture::new().await;
    f.boot().await;
    fs::create_dir_all(receipt(&f)).unwrap();
    let result = f.inspect().await;
    let cleanup = f.runtime.close(RexAdapter::deadline()).await;
    let error = result.expect_err("receipt save failure published a carrier");
    assert_eq!(error.context.as_ref().unwrap()["session_id"], SESSION);
    assert!(error.message.contains("custody"), "{error:?}");
    let cleanup = cleanup.expect_err("an insecure custody path must be reported on cleanup");
    let context = cleanup.context.unwrap();
    assert_eq!(context["session_id"], SESSION);
    assert_eq!(context["session_removed"], true);
    assert_eq!(context["child_stopped"], true);
    assert_eq!(context["custody_record_cleanup_unconfirmed"], true);
    assert!(
        receipt(&f).is_dir(),
        "the insecure local artifact must remain"
    );
}

#[tokio::test]
async fn auto_recovery_owned_cleanup_closes_peer_identity_before_destroy() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    f.mark("auto-cleanup-restart");
    let result = f.runtime.close(RexAdapter::deadline()).await;
    assert!(
        result.is_err(),
        "cleanup accepted a peer restart in its empty-session window"
    );
    assert!(
        !f.temp.path().join("destroy-params").exists(),
        "destroy ran after a proved peer change"
    );
}

#[tokio::test]
async fn auto_recovery_connected_owner_is_retryable_then_recovers() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    f.mark("connected-observed-owner");
    assert!(!refresh(&f).await);
    let pending = matches!(&*f.runtime.holder.lock().await, Holder::Away(Some(_)));
    let early_delete = f.temp.path().join("destroy-params").exists();
    fs::remove_file(f.temp.path().join("connected-observed-owner")).unwrap();
    let recovered = refresh(&f).await;
    let state = f.runtime.status().await;
    clean_after(&f, old).await;
    assert!(
        pending && !early_delete,
        "a live owner must remain retryable and untouched"
    );
    assert!(
        recovered,
        "orphaning after the reboot never recovered: {state}"
    );
}

#[tokio::test]
async fn auto_recovery_failed_stop_keeps_receipt_for_next_start() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let before = fs::read(receipt(&f)).ok();
    f.mark("auto-cleanup-unreachable");
    let stop = f.runtime.close(RexAdapter::deadline()).await;
    let retained = fs::read(receipt(&f)).ok();
    assert!(stop.is_err());
    f.mark("lost");
    f.mark("auto-recovery");
    fs::remove_file(f.temp.path().join("auto-cleanup-unreachable")).unwrap();
    let recovered = refresh(&f).await;
    let state = f.runtime.status().await;
    if recovered {
        fs::remove_file(f.temp.path().join("lost")).unwrap();
        f.close().await;
    }
    assert!(
        before.is_some() && retained == before,
        "failed stop lost its creation receipt"
    );
    assert!(
        recovered,
        "restart after failed cleanup did not recover: {state}"
    );
}

#[tokio::test]
async fn auto_recovery_upgrade_without_receipt_cleans_then_saves_new_pair() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    if receipt(&f).exists() {
        fs::remove_file(receipt(&f)).unwrap();
    }
    f.mark("auto-recovery");
    f.close().await;
    let recovered = refresh(&f).await;
    assert!(f.wait_file("cold-forward", Duration::from_secs(2)).await);
    let state = f.runtime.status().await;
    let saved = fs::read(receipt(&f)).ok();
    if recovered {
        f.close().await;
    }
    assert!(recovered, "clean bootstrap transition failed: {state}");
    let saved: serde_json::Value =
        serde_json::from_slice(&saved.expect("new carrier has no receipt")).unwrap();
    assert_eq!(saved["session_id"], NEW_SESSION);
}

async fn socket_case(kind: &str, delayed_owner: bool) {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    let path = PairPaths::from(&f.runtime.config).dial_listen;
    if kind == "stale" {
        f.mark("budget-latency");
    }
    let mut live = None;
    match kind {
        "stale" | "live" | "parent-mode" => {
            let listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            if kind == "live" {
                live = Some(listener);
            } else {
                drop(listener);
            }
            if kind == "parent-mode" {
                fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
        }
        "file" => fs::write(&path, b"do not remove").unwrap(),
        "symlink" => symlink(f.temp.path().join("elsewhere"), &path).unwrap(),
        _ => unreachable!(),
    }
    if delayed_owner {
        f.mark("connected-observed-owner");
        assert!(!refresh(&f).await);
        fs::remove_file(f.temp.path().join("connected-observed-owner")).unwrap();
    }
    let recovered = refresh(&f).await;
    let state = f.runtime.status().await;
    let deleted = f.temp.path().join("destroy-params").exists();
    if kind == "stale" {
        fs::remove_file(f.temp.path().join("budget-latency")).unwrap();
    }
    // The fake Rex command has no Unix listener; fixture teardown removes
    // only its own node after recording the product decision. Native Rex
    // replacement itself is covered by backend-reclaim and the native lane.
    drop(live);
    fs::remove_file(&path).unwrap();
    fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    clean_after(&f, old).await;
    assert_eq!(recovered, kind == "stale", "{kind}: {state}");
    assert_eq!(deleted, kind == "stale", "{kind}: unexpected mutation");
}

#[tokio::test]
async fn auto_recovery_stale_socket_is_left_for_native_rex_reclaim() {
    let _trace = trace_reads();
    socket_case("stale", false).await;
}

#[tokio::test]
async fn auto_recovery_stale_socket_waits_for_orphaning_owner() {
    let _trace = trace_reads();
    socket_case("stale", true).await;
}

#[tokio::test]
async fn auto_recovery_live_or_unsafe_socket_is_preserved() {
    for kind in ["live", "file", "symlink", "parent-mode"] {
        socket_case(kind, false).await;
    }
}

async fn receipt_mismatch(case: &str) {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    let mut value: serde_json::Value =
        serde_json::from_slice(&fs::read(receipt(&f)).unwrap()).unwrap();
    match case {
        "session" => value["session_id"] = NEW_SESSION.into(),
        "block" => value["dial_block_id"] = OTHER_DIAL.into(),
        "path" => {
            value["paths"]["dial_listen"] = f
                .temp
                .path()
                .join("wrong.sock")
                .display()
                .to_string()
                .into()
        }
        "scope" => value["peer_stamp"]["instance_id"] = "foreign-scope".into(),
        "format" => value["format_version"] = 99.into(),
        "corrupt" | "mode" => {}
        _ => unreachable!(),
    }
    fs::write(
        receipt(&f),
        if case == "corrupt" {
            b"{broken".to_vec()
        } else {
            serde_json::to_vec(&value).unwrap()
        },
    )
    .unwrap();
    if case == "mode" {
        fs::set_permissions(receipt(&f), fs::Permissions::from_mode(0o644)).unwrap();
    }
    let ready = refresh(&f).await;
    let terminal = matches!(&*f.runtime.holder.lock().await, Holder::Preserved(_));
    let deleted = f.temp.path().join("destroy-params").exists();
    clean_after(&f, old).await;
    assert!(
        !ready && terminal && !deleted,
        "{case}: mismatch did not preserve terminally"
    );
    assert_eq!(
        fs::read_to_string(f.temp.path().join("create-history"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn auto_recovery_recorded_ids_paths_and_scope_mismatch_preserve() {
    for case in ["session", "block", "path", "scope"] {
        receipt_mismatch(case).await;
    }
}

#[tokio::test]
async fn auto_recovery_corrupt_unsupported_or_insecure_receipt_preserves() {
    for case in ["corrupt", "format", "mode"] {
        receipt_mismatch(case).await;
    }
}

async fn unavailable_or_mismatch(marker: &str, terminal: bool) {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    f.mark(marker);
    let ready = refresh(&f).await;
    let preserved = matches!(&*f.runtime.holder.lock().await, Holder::Preserved(_));
    let deleted = f.temp.path().join("destroy-params").exists();
    fs::remove_file(f.temp.path().join(marker)).unwrap();
    if terminal {
        assert!(
            !refresh(&f).await,
            "a mismatch was retried after restoration"
        );
    }
    clean_after(&f, old).await;
    assert!(
        !ready && preserved == terminal && !deleted,
        "{marker}: incorrect preservation"
    );
}

#[tokio::test]
async fn auto_recovery_extra_and_empty_pair_preserve_without_deleting() {
    for marker in ["auto-extra-block", "auto-blocks-null", "auto-blocks-empty"] {
        unavailable_or_mismatch(marker, true).await;
    }
}

#[tokio::test]
async fn auto_recovery_unavailable_pair_or_owner_evidence_stays_retryable() {
    for marker in [
        "auto-blocks-missing",
        "auto-connections",
        "auto-unknown-client",
        "orphan-no-last-owner",
    ] {
        unavailable_or_mismatch(marker, false).await;
    }
}

#[tokio::test]
async fn auto_recovery_closing_scope_change_beats_a_failed_registry() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    f.mark("change-absence-scope");
    f.mark("auto-registry-after-catalog");
    let ready = refresh(&f).await;
    let terminal = matches!(&*f.runtime.holder.lock().await, Holder::Preserved(_));
    let destroyed = f.temp.path().join("destroy-params").exists();
    fs::remove_file(f.temp.path().join("change-absence-scope")).unwrap();
    fs::remove_file(f.temp.path().join("auto-registry-after-catalog")).unwrap();
    assert!(!refresh(&f).await);
    clean_after(&f, old).await;
    assert!(!ready && terminal && !destroyed);
}

#[tokio::test]
async fn auto_recovery_maintenance_recovers_after_owner_remains_connected() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    f.mark("connected-observed-owner");
    let (stop, maintenance, actor) = f.maintain_job().await;
    assert!(
        f.wait_file("auto-owner-checked", Duration::from_secs(5))
            .await
    );
    sleep(Duration::from_secs(1)).await;
    let early = f.temp.path().join("destroy-params").exists();
    fs::remove_file(f.temp.path().join("connected-observed-owner")).unwrap();
    let recovered = f.wait_file("cold-forward", Duration::from_secs(14)).await;
    if recovered {
        timeout(Duration::from_secs(3), async {
            loop {
                if matches!(&*f.runtime.holder.lock().await, Holder::Held(_, None)) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        f.inspect().await.unwrap();
    }
    stop.send(true).unwrap();
    maintenance.await.unwrap();
    clean_after(&f, old).await;
    actor.join_until(RexAdapter::deadline()).await.unwrap();
    assert!(
        !early && recovered,
        "connected-owner recovery stopped retrying"
    );
    assert_eq!(
        fs::read_to_string(f.temp.path().join("create-history"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}

#[tokio::test]
async fn auto_recovery_durability_failure_never_publishes_or_recreates() {
    for stage in [1, 2] {
        let f = Fixture::new().await;
        f.boot().await;
        let file = f.runtime.custody.as_ref().unwrap();
        file.fixture_fail_stage(stage);
        let result = f.inspect().await;
        let status = f.runtime.status().await;
        file.fixture_fail_stage(0);
        let resumed = f.inspect().await;
        f.close().await;
        let error = result.expect_err("failed durability published a carrier");
        assert_eq!(error.context.unwrap()["session_id"], SESSION);
        assert_eq!(status["available"], false);
        resumed.unwrap();
        assert_eq!(
            fs::read_to_string(f.temp.path().join("create-history"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}
