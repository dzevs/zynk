use super::*;
use crate::adapters::rex::read_tests::Fixture;
use serde_json::{json, Value};

mod join_order;

pub(in crate::adapters::rex::link::holder) fn reject_confirmation_if_requested(
    held: &mut HeldForward,
) {
    if held
        .paths
        .dial_listen
        .with_extension("reject-confirm")
        .is_file()
    {
        // Fail the actual final identity confirmation after its readback was
        // captured. This is per fixture, without process-wide FD pressure.
        held.native.principal.start_time = held.native.principal.start_time.wrapping_add(1);
    }
}

async fn fixture() -> (Fixture, Box<PendingCarrier>) {
    let fixture = Fixture::with_address_literals("host", &[], true).await;
    let deadline = RexAdapter::deadline();
    let cli = fixture.adapter.cli(deadline).await.unwrap().for_link(None);
    let registered = cli
        .registry(deadline)
        .await
        .unwrap()
        .exact("owned-peer")
        .unwrap();
    let remote: ServerStamp = cli
        .read_link(Some(&registered), LinkRead::Status, deadline)
        .await
        .unwrap();
    let inventory: serde_json::Value = cli
        .read_link(Some(&registered), LinkRead::Forwards, deadline)
        .await
        .unwrap();
    let rows = inventory["forwards"].as_array().unwrap();
    let dial = rows.iter().find(|row| row["direction"] == "local").unwrap();
    let listen = rows
        .iter()
        .find(|row| row["direction"] == "remote")
        .unwrap();
    let paths = PairPaths {
        dial_listen: dial["listen"].as_str().unwrap().into(),
        dial_target: dial["connect"].as_str().unwrap().into(),
        reverse_listen: listen["listen"].as_str().unwrap().into(),
        reverse_target: listen["connect"].as_str().unwrap().into(),
    };
    for path in [&paths.dial_listen, &paths.reverse_listen] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let local = fixture.adapter.observe_server(deadline).await.unwrap();
    let pending = Box::new(PendingCarrier {
        local,
        remote,
        registered,
        session: dial["session_id"].as_str().unwrap().into(),
        paths,
        cli,
        child: None,
        cleanup: None,
        display: "zynk-link-fixture-owned".into(),
        stale: None,
    });
    (fixture, pending)
}

fn root(pending: &PendingCarrier) -> std::path::PathBuf {
    pending
        .paths
        .dial_listen
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .into()
}

fn write_model(pending: &PendingCarrier, edit: impl FnOnce(&mut Value)) {
    let path = root(pending).join("model.json");
    let mut model = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut model);
    fs::write(path, serde_json::to_vec(&model).unwrap()).unwrap();
}

async fn close_empty(shape: Value) {
    let (fixture, pending) = fixture().await;
    let session = pending.session.clone();
    let root = root(&pending);
    write_model(&pending, |model| {
        model["pending_cleanup_blocks"] = json!([shape.clone(), shape.clone(), shape]);
        model["sessions"]["sessions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"session_id":session,"label":"owned-pending"}));
    });
    pending
        .close(&fixture.adapter, RexAdapter::deadline())
        .await
        .unwrap();
    let destroyed: Value =
        serde_json::from_slice(&fs::read(root.join("pending-destroy.json")).unwrap()).unwrap();
    assert_eq!(destroyed["session_id"], session);
    let calls = fs::read_to_string(root.join("cli-reads")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|s| *s == "linked:api:session.list_blocks")
            .count(),
        3
    );
    assert!(!calls.contains("session.create"));
    fixture.close().await;
}

#[tokio::test]
async fn auto_recovery_pending_cleanup_closes_peer_identity_before_destroy() {
    let (fixture, pending) = fixture().await;
    let session = pending.session.clone();
    let dir = root(&pending);
    let executable = dir.join("read-rex");
    let script = fs::read_to_string(&executable).unwrap().replace(
        "replies=m['pending_cleanup_blocks'];r=replies.pop(0) if len(replies)>1 else replies[0]",
        "replies=m['pending_cleanup_blocks'];r=replies.pop(0) if len(replies)>1 else replies[0]\n  m['cleanup_count']=m.get('cleanup_count',0)+1\n  if m['cleanup_count']==3:m['peer']['instance_id']='restarted-in-cleanup';m['peer']['pid']=124",
    );
    fs::write(executable, script).unwrap();
    write_model(&pending, |m| {
        m["pending_cleanup_blocks"] = json!([{"blocks":[]},{"blocks":[]},{"blocks":[]}]);
        m["sessions"]["sessions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"session_id":session,"label":"owned"}));
    });
    let result = pending
        .close(&fixture.adapter, RexAdapter::deadline())
        .await;
    let destroyed = dir.join("pending-destroy.json").exists();
    fixture.close().await;
    let error = result.expect_err("empty-session cleanup ignored a same-ID peer restart");
    assert!(!destroyed, "destroy ran without a closing identity bracket");
    assert_eq!(error.context.unwrap()["session_id"], session);
}

#[tokio::test]
async fn rex_pending_wd2_01_close_normalizes_all_three_null_lists() {
    close_empty(json!({"blocks":null})).await;
}

#[tokio::test]
async fn rex_pending_wd2_01_close_keeps_empty_array_authority_exact() {
    close_empty(json!({"blocks":[]})).await;
}

#[tokio::test]
async fn rex_pending_wd2_01_completed_cleanup_keeps_the_exact_removed_receipt() {
    let (fixture, mut pending) = fixture().await;
    let session = pending.session.clone();
    pending.cleanup = Some(uncertain("owned fixture launch refused"));
    write_model(&pending, |model| {
        model["pending_cleanup_blocks"] = json!([{"blocks":[]},{"blocks":null},{"blocks":null}]);
        model["sessions"]["sessions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"session_id":session,"label":"owned-pending"}));
    });
    let stop = watch::channel(false).1;
    let error = pending
        .resume(&fixture.adapter, RexAdapter::deadline(), &stop)
        .await
        .err()
        .expect("the launch failure remains the primary cause");
    let context = error
        .context
        .expect("consumed custody must report its outcome");
    assert_eq!(context["session_id"], session);
    assert_eq!(context["child_stopped"], true);
    assert_eq!(context["possible_owned_child"], false);
    assert_eq!(context["session_removed"], true);
    assert!(context.get("possible_owned_session").is_none());
    fixture.close().await;
}

#[tokio::test]
async fn rex_pending_wd2_01_close_reports_missing_malformed_and_unavailable_lists() {
    for invalid in [json!({}), json!({"blocks":false}), json!("unavailable")] {
        for at in 0..3 {
            let (fixture, pending) = fixture().await;
            let session = pending.session.clone();
            let root = root(&pending);
            write_model(&pending, |model| {
                let mut responses = vec![json!({"blocks":[]}); 3];
                responses[at] = invalid.clone();
                model["pending_cleanup_blocks"] = responses.into();
                model["sessions"]["sessions"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"session_id":session,"label":"owned-pending"}));
            });
            let error = pending
                .close(&fixture.adapter, RexAdapter::deadline())
                .await
                .unwrap_err();
            let context = error.context.unwrap();
            assert_eq!(context["possible_owned_session"], session);
            assert_eq!(context["session_id"], session);
            assert_eq!(context["possible_owned_child"], false);
            assert_eq!(context["child_stopped"], true);
            assert_ne!(context["session_removed"], true);
            assert!(!root.join("pending-destroy.json").exists());
            fixture.close().await;
        }
    }
}

#[tokio::test]
async fn rex_pending_wd2_02_help_closing_change_is_terminal_after_route_returns() {
    let (fixture, pending) = fixture().await;
    let session = pending.session.clone();
    let root = root(&pending);
    let original: Value =
        serde_json::from_slice(&fs::read(root.join("model.json")).unwrap()).unwrap();
    write_model(&pending, |model| {
        model["link"]["blocks"] = json!({"blocks":[]});
        let mut changed = model["peer"].clone();
        changed["host_id"] = "changed-host".into();
        changed["instance_id"] = "changed-instance".into();
        model["peer_after_help"] = json!([changed, model["help"].clone()]);
    });
    let stop = watch::channel(false).1;
    let error = pending
        .resume(&fixture.adapter, RexAdapter::deadline(), &stop)
        .await
        .err()
        .expect("a proved change must consume pending as terminal preservation");
    assert_eq!(
        error.context.as_ref().unwrap()["carrier_scope_changed"],
        true
    );
    assert_eq!(
        error.context.as_ref().unwrap()["possible_owned_session"],
        session
    );
    fs::write(
        root.join("model.json"),
        serde_json::to_vec(&original).unwrap(),
    )
    .unwrap();
    let cli = fixture.adapter.cli(RexAdapter::deadline()).await.unwrap();
    let label = cli
        .registry(RexAdapter::deadline())
        .await
        .unwrap()
        .exact("owned-peer")
        .unwrap();
    let restored: ServerStamp = cli
        .read_link(Some(&label), LinkRead::Status, RexAdapter::deadline())
        .await
        .unwrap();
    assert_eq!(restored.host_id, original["peer"]["host_id"]);
    let calls = fs::read_to_string(root.join("cli-reads")).unwrap();
    assert!(!calls.contains("session.create"));
    assert!(!calls.contains("forward new"));
    fixture.close().await;
}

#[tokio::test]
async fn rex_pending_wd2_02_changed_identity_wins_over_failing_sibling() {
    for local_changed in [false, true] {
        let (fixture, pending) = fixture().await;
        let session = pending.session.clone();
        fixture.update_pending_model(|model| {
            model["link"]["blocks"] = json!({"blocks":[]});
            if local_changed {
                model["status"]["instance_id"] = "changed-local".into();
                model["pending_status_error"] = true.into();
            } else {
                model["peer"]["instance_id"] = "changed-peer".into();
                model["pending_reach_error"] = true.into();
            }
        });
        let stop = watch::channel(false).1;
        let error = pending
            .resume(&fixture.adapter, RexAdapter::deadline(), &stop)
            .await
            .err()
            .expect("positive identity evidence must survive a sibling availability error");
        assert_eq!(
            error.context.as_ref().unwrap()["carrier_scope_changed"],
            true
        );
        assert_eq!(
            error.context.as_ref().unwrap()["possible_owned_session"],
            session
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_pending_wd2_02_transient_failure_remains_retryable() {
    let (fixture, pending) = fixture().await;
    write_model(&pending, |model| {
        model["link"]["blocks"] = json!({"blocks":[]});
        model["pending_reach_error"] = true.into();
    });
    let stop = watch::channel(false).1;
    let (pending, error) = match pending
        .resume(&fixture.adapter, RexAdapter::deadline(), &stop)
        .await
        .unwrap()
    {
        HolderStart::Pending(pending, error) => (pending, error),
        HolderStart::Held(_) => panic!("a failed read cannot publish a carrier"),
    };
    assert_ne!(
        error.context.as_ref().unwrap()["carrier_scope_changed"],
        true
    );
    write_model(&pending, |model| {
        model.as_object_mut().unwrap().remove("pending_reach_error");
    });
    pending
        .proof()
        .reprove(&fixture.adapter, false, RexAdapter::deadline())
        .await
        .unwrap();
    drop(pending);
    fixture.close().await;
}

#[tokio::test]
async fn rex_pending_wd2_02_deadline_and_invalid_identity_are_not_change_proofs() {
    for expired in [false, true] {
        let (fixture, pending) = fixture().await;
        let root = root(&pending);
        let original = fs::read(root.join("model.json")).unwrap();
        if !expired {
            write_model(&pending, |model| {
                model["link"]["blocks"] = json!({"blocks":[]});
                let mut invalid = model["peer"].clone();
                invalid["pid"] = 0.into();
                model["peer_after_help"] = json!([invalid, model["help"].clone()]);
            });
        }
        let deadline = if expired {
            Instant::now()
        } else {
            RexAdapter::deadline()
        };
        let stop = watch::channel(false).1;
        let (pending, error) = match pending
            .resume(&fixture.adapter, deadline, &stop)
            .await
            .unwrap()
        {
            HolderStart::Pending(pending, error) => (pending, error),
            HolderStart::Held(_) => panic!("an expired or invalid proof cannot publish"),
        };
        assert_ne!(
            error.context.as_ref().unwrap()["carrier_scope_changed"],
            true
        );
        fs::write(root.join("model.json"), original).unwrap();
        drop(pending);
        fixture.close().await;
    }
}

struct ChildCleanup(Snapshot);
impl Drop for ChildCleanup {
    fn drop(&mut self) {
        if native::snapshot(self.0.principal.pid) == Some(self.0) {
            // SAFETY: exact still-live owned fixture child, with its birth pin.
            unsafe {
                libc::kill(self.0.principal.pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

#[tokio::test]
async fn rex_pending_wd2_03_confirmation_failure_reaps_or_reports_owned_child() {
    let (fixture, mut pending) = fixture().await;
    let child = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()
        .unwrap();
    let pin = native::snapshot(child.id().unwrap()).unwrap();
    let guard = ChildCleanup(pin);
    let session = pending.session.clone();
    fs::write(
        pending.paths.dial_listen.with_extension("reject-confirm"),
        b"",
    )
    .unwrap();
    pending.child = Some((child, pin));
    let error = pending
        .close(&fixture.adapter, RexAdapter::deadline())
        .await
        .unwrap_err();
    let reaped = native::snapshot(pin.principal.pid).is_none();
    let context = error
        .context
        .as_ref()
        .expect("a consumed pending child must be reported");
    assert_eq!(context["possible_owned_session"], session);
    assert_eq!(context["session_id"], session);
    assert_ne!(context["session_removed"], true);
    assert!(
        reaped || context["possible_owned_child"] == true,
        "{error:?}"
    );
    if reaped {
        assert_eq!(context["child_stopped"], true);
    }
    drop(guard);
    timeout(Duration::from_secs(2), async {
        while native::snapshot(pin.principal.pid).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    fixture.close().await;
}
