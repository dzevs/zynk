use super::*;
use crate::authority::{native, unix_path};
use std::os::unix::{fs::MetadataExt, net::UnixListener};

impl Fixture {
    fn outbound(&self) -> PathBuf {
        PairPaths::from(&self.runtime.config).dial_listen
    }

    fn stale_outbound(&self) {
        let path = self.outbound();
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        drop(listener);
    }

    async fn remember_fixture_hello(&self) {
        let (_, custody) = self
            .runtime
            .context(RexAdapter::deadline(), Inspection::Status)
            .await
            .unwrap();
        let pin = unix_path::inspect(&self.outbound(), unsafe { libc::geteuid() }).unwrap();
        let mut holder = self.runtime.holder.lock().await;
        let Holder::Held(forward, _) = &mut *holder else {
            panic!("no fixture forward")
        };
        forward.remember_outbound(&custody, pin).unwrap();
    }

    pub(super) async fn pin_then_remove_fixture_outbound(&self) {
        self.stale_outbound();
        self.remember_fixture_hello().await;
        fs::remove_file(self.outbound()).unwrap();
    }

    async fn kill_and_reap(&self) -> u32 {
        assert!(self.wait_file("forward-pid", Duration::from_secs(2)).await);
        let pid = self.pid();
        assert_eq!(native::snapshot(pid).unwrap().parent, std::process::id());
        assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
        self.mark("lost");
        timeout(Duration::from_secs(2), async {
            loop {
                let exited = {
                    let mut holder = self.runtime.holder.lock().await;
                    let Holder::Held(forward, _) = &mut *holder else {
                        panic!("no fixture forward")
                    };
                    forward.exited()
                };
                if exited {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        pid
    }

    async fn refresh(&self) -> bool {
        let (_stop, receive) = watch::channel(false);
        self.runtime.refresh_holder(&receive).await.is_ready()
    }

    fn destroyed_session(&self) -> Option<String> {
        let bytes = fs::read(self.temp.path().join("destroy-params")).ok()?;
        let params: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        params["session_id"].as_str().map(str::to_owned)
    }

    async fn lose_owned_session(&self) -> u32 {
        self.boot().await;
        self.pin_then_remove_fixture_outbound().await;
        fs::remove_file(self.temp.path().join("created")).unwrap();
        self.mark("destroyed-outside");
        self.kill_and_reap().await
    }
}

impl Runtime {
    pub(in crate::service) async fn fixture_hold_holder(&self) -> impl Drop + '_ {
        self.holder.lock().await
    }

    pub(in crate::service) async fn fixture_destroyed_holder() -> (Arc<Self>, TestTempDir) {
        let f = Fixture::new().await;
        Box::pin(f.lose_owned_session()).await;
        f.mark("hold-absence");
        (f.runtime, f.temp)
    }
}

#[tokio::test]
async fn carrier_loss_recreates_after_unrelated_session_count_changes() {
    let f = Fixture::new().await;
    let old = Box::pin(f.lose_owned_session()).await;
    f.mark("change-absence-count");
    let ready = Box::pin(f.refresh()).await;
    assert!(ready, "the gone carrier never entered cold creation");
    assert!(f.wait_file("cold-forward", Duration::from_secs(2)).await);
    assert_ne!(f.pid(), old);
    let status = Box::pin(f.runtime.status()).await;
    assert_eq!(status["session_id"], NEW_SESSION);
    assert_eq!(
        status["available"], false,
        "the new carrier needs its own Hello"
    );
    let refusal = Box::pin(f.runtime.prepare_outbound(
        Qualifier::Name(LABEL),
        "owned".into(),
        Instant::now() + Duration::from_secs(10),
    ))
    .await
    .err()
    .unwrap();
    assert_eq!(refusal.code, "backend_host_unreachable");
    assert!(f.destroyed_session().is_none());
    Box::pin(f.close()).await;
    assert_eq!(f.destroyed_session().as_deref(), Some(NEW_SESSION));
}

async fn remapped_creation_is_preserved(remap: &str, recovering: bool) {
    let f = Fixture::new().await;
    if recovering {
        Box::pin(f.lose_owned_session()).await;
    }
    let session = if recovering { NEW_SESSION } else { SESSION };
    f.mark(remap);
    let ready = Box::pin(f.refresh()).await;
    // A fresh phase re-proves the confirmed receipt before launch, so this
    // changed route must now be caught before any forward process starts.
    assert!(!f.temp.path().join("remapped-forward").exists());
    assert_eq!(
        f.temp.path().join("remapped-create").exists(),
        remap == "remap-before-create"
    );
    let previous_pid = fs::read_to_string(f.temp.path().join("forward-pid"))
        .ok()
        .map(|pid| pid.trim().parse::<u32>().unwrap());
    if ready {
        // The red path published a child. Reap only that fixture process.
        Box::pin(f.kill_and_reap()).await;
    }
    assert!(
        !ready,
        "{remap}: a forward on the remapped route was published"
    );

    let status = Box::pin(f.runtime.status()).await;
    assert_eq!(status["available"], false);
    assert_eq!(status["session_id"], session);
    assert_eq!(status["outbound_path"], json!(f.outbound()));
    let refusal = Box::pin(f.runtime.prepare_outbound(
        Qualifier::Name(LABEL),
        "owned".into(),
        RexAdapter::deadline(),
    ))
    .await
    .err()
    .expect("the unconfirmed scope must refuse the route");
    assert_eq!(refusal.code, "backend_host_unreachable");
    assert!(refusal.message.contains("scope changed"), "{refusal:?}");
    let context = refusal.context.unwrap();
    assert_eq!(context["possible_owned_session"], session);
    assert_eq!(context["outbound_path"], json!(f.outbound()));
    assert_eq!(context["possible_owned_child"], false);
    if let Some(pid) = previous_pid {
        assert!(
            native::snapshot(pid).is_none(),
            "the pinned local child still runs"
        );
    }
    {
        let holder = f.runtime.holder.lock().await;
        assert!(matches!(*holder, Holder::Preserved(_)));
    }

    // Even a restored label cannot cause an automatic retry of uncertain creation.
    for marker in [remap, "wrong-host-now", "created"] {
        fs::remove_file(f.temp.path().join(marker)).unwrap();
    }
    assert!(!Box::pin(f.refresh()).await);
    assert!(!f.temp.path().join("created").exists());
    assert!(f.runtime.close(RexAdapter::deadline()).await.is_err());
    assert!(f.destroyed_session().is_none());
    assert!(!f.temp.path().join("closed").exists());
}

#[tokio::test]
async fn carrier_loss_remap_before_create_never_publishes_holder() {
    for recovering in [true, false] {
        Box::pin(remapped_creation_is_preserved(
            "remap-before-create",
            recovering,
        ))
        .await;
    }
}

#[tokio::test]
async fn carrier_loss_remap_before_forward_never_publishes_holder() {
    for recovering in [true, false] {
        Box::pin(remapped_creation_is_preserved(
            "remap-before-forward",
            recovering,
        ))
        .await;
    }
}

#[tokio::test]
async fn carrier_loss_keeps_ambiguous_or_occupied_routes_until_they_clear() {
    for fault in [
        "still-listed",
        "incomplete-catalog",
        "change-absence-scope",
        "occupied-tuple",
        "cold-wrong-host",
        "outbound-left",
    ] {
        let f = Fixture::new().await;
        Box::pin(f.lose_owned_session()).await;
        f.mark(fault);
        let inode = if fault == "outbound-left" {
            f.stale_outbound();
            Some(fs::symlink_metadata(f.outbound()).unwrap().ino())
        } else {
            None
        };
        assert!(!Box::pin(f.refresh()).await, "{fault}");
        assert!(!f.temp.path().join("created").exists(), "{fault}");
        assert!(f.destroyed_session().is_none(), "{fault}");
        if let Some(inode) = inode {
            assert_eq!(fs::symlink_metadata(f.outbound()).unwrap().ino(), inode);
            fs::remove_file(f.outbound()).unwrap();
        }
        fs::remove_file(f.temp.path().join(fault)).unwrap();
        if fault == "cold-wrong-host" && f.temp.path().join("wrong-host-now").exists() {
            fs::remove_file(f.temp.path().join("wrong-host-now")).unwrap();
        }
        assert!(Box::pin(f.refresh()).await, "never retried after {fault}");
        assert!(f.wait_file("cold-forward", Duration::from_secs(2)).await);
        Box::pin(f.inspect()).await.unwrap();
        Box::pin(f.close()).await;
    }
}

#[tokio::test]
async fn carrier_loss_stop_during_absence_proof_prevents_creation() {
    let f = Fixture::new().await;
    Box::pin(f.lose_owned_session()).await;
    f.mark("hold-absence");
    let (stop, receive) = watch::channel(false);
    let runtime = f.runtime.clone();
    let mut refresh =
        tokio::spawn(async move { runtime.refresh_holder(&receive).await.is_ready() });
    let entered = tokio::select! {
        entered = f.wait_file("absence-read", Duration::from_secs(5)) => entered,
        result = &mut refresh => panic!("refresh returned before proving absence: {result:?}"),
    };
    stop.send(true).unwrap();
    f.mark("release-absence");
    assert!(!refresh.await.unwrap());
    assert!(entered, "recovery did not check exact session absence");
    assert!(!f.temp.path().join("created").exists());
    Box::pin(f.close()).await;
}

#[tokio::test]
async fn carrier_loss_cleanup_accepts_an_already_destroyed_exact_session() {
    let f = Fixture::new().await;
    Box::pin(f.lose_owned_session()).await;
    Box::pin(f.close()).await;
    assert!(f.destroyed_session().is_none());
    assert!(!f.temp.path().join("created").exists());
}

#[test]
fn m3_a5_b_holder_backoff_grows_and_caps() {
    assert_eq!(
        [0, 1, 2, 3, 4, u32::MAX].map(|n| holder_retry_delay(n).as_secs()),
        [1, 2, 4, 8, 8, 8]
    );
}

#[tokio::test]
async fn m3_a5_a_only_the_remembered_stale_inode_can_start_a_replacement() {
    for substitute in [false, true] {
        let f = Fixture::new().await;
        f.boot().await;
        f.stale_outbound();
        f.remember_fixture_hello().await;
        let old = f.kill_and_reap().await;
        if substitute {
            fs::rename(f.outbound(), f.temp.path().join("original.sock")).unwrap();
            f.stale_outbound();
        }
        let inode = fs::symlink_metadata(f.outbound()).unwrap().ino();
        let ready = f.refresh().await;
        let status = if substitute {
            Some(f.runtime.status().await)
        } else {
            None
        };
        if ready {
            assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
            assert_ne!(f.pid(), old);
        }
        let cleanup = f.runtime.close(RexAdapter::deadline()).await;
        assert!(cleanup.is_err(), "the leftover socket must be reported");
        assert_eq!(fs::symlink_metadata(f.outbound()).unwrap().ino(), inode);
        assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
        assert_eq!(ready, !substitute);
        if let Some(status) = status {
            assert_eq!(status["state"], "orphaned");
            assert!(status["message"]
                .as_str()
                .unwrap()
                .contains("unproved local outbound"));
            assert_eq!(status["outbound_path"], json!(f.outbound()));
        }
    }
}

#[tokio::test]
async fn m3_a5_c_stop_between_startup_readback_and_launch_prevents_creation() {
    let f = Fixture::new().await;
    f.mark("hold-hosts-check");
    let (stop, receive) = watch::channel(false);
    let rt = f.runtime.clone();
    let job = tokio::spawn(async move { rt.refresh_holder(&receive).await.is_ready() });
    f.entered().await;
    stop.send(true).unwrap();
    f.mark("release");
    let ready = timeout(Duration::from_secs(7), job).await.unwrap().unwrap();
    f.close().await;
    assert!(!ready);
    assert!(!f.temp.path().join("created").exists());
    assert!(!f.temp.path().join("forward-pid").exists());
}

#[tokio::test]
async fn m3_n6_stop_after_create_cleans_exact_session_without_spawning() {
    let f = Fixture::new().await;
    f.mark("hold-create-receipt");
    f.mark("empty-owned");
    let (stop, receive) = watch::channel(false);
    let rt = f.runtime.clone();
    let job = tokio::spawn(async move { rt.refresh_holder(&receive).await.is_ready() });
    assert!(f.wait_file("created", Duration::from_secs(4)).await);
    stop.send(true).unwrap();
    f.mark("release-create");
    let ready = timeout(Duration::from_secs(7), job).await.unwrap().unwrap();
    let spawned = f.temp.path().join("active").is_file();
    f.close().await;
    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    assert!(!ready);
    assert!(
        !spawned,
        "a forward started after stop and the create receipt"
    );
}

#[tokio::test]
async fn m3_n3_removed_session_retries_only_after_operator_clears_owned_path() {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    f.stale_outbound();
    f.mark("empty-owned");
    let old = f.kill_and_reap().await;
    let inode = fs::symlink_metadata(f.outbound()).unwrap().ino();
    assert!(!Box::pin(f.refresh()).await);
    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    let status = Box::pin(f.runtime.status()).await;
    for flag in ["created", "active", "lost"] {
        fs::remove_file(f.temp.path().join(flag)).unwrap();
    }
    assert!(!Box::pin(f.refresh()).await);
    assert!(!f.temp.path().join("created").exists());
    assert_eq!(fs::symlink_metadata(f.outbound()).unwrap().ino(), inode);
    fs::remove_file(f.outbound()).unwrap();
    fs::remove_file(f.temp.path().join("forward-pid")).unwrap();
    let ready = Box::pin(f.refresh()).await;
    let replacement = if ready {
        assert!(f.wait_file("forward-pid", Duration::from_secs(2)).await);
        Some(f.pid())
    } else {
        None
    };
    let closed = Box::pin(f.runtime.close(RexAdapter::deadline())).await;
    assert!(
        ready,
        "retired carrier never retried after path custody was clear"
    );
    assert_ne!(replacement, Some(old));
    closed.unwrap();
    assert_eq!(status["available"], false);
    assert_eq!(status["outbound_path"], json!(f.outbound()));
    assert!(
        status["message"]
            .as_str()
            .unwrap()
            .contains(&format!("session {SESSION} removed")),
        "{status}"
    );
}

#[tokio::test]
async fn m3_a5_cg_refresh_keeps_exact_session_visible_and_honors_stop() {
    let f = Fixture::new().await;
    f.boot().await;
    f.pin_then_remove_fixture_outbound().await;
    f.kill_and_reap().await;
    f.mark("hold-hosts-check");
    let (stop, receive) = watch::channel(false);
    let rt = f.runtime.clone();
    let job = tokio::spawn(async move { rt.refresh_holder(&receive).await.is_ready() });
    f.entered().await;
    let status = f.runtime.status().await;
    stop.send(true).unwrap();
    f.mark("release");
    let ready = timeout(Duration::from_secs(7), job).await.unwrap().unwrap();
    f.close().await;
    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    assert_eq!(status["state"], "takeover_pending");
    assert_eq!(status["session_id"], SESSION);
    assert_eq!(status["available"], false);
    assert!(!ready);
    assert!(!f.temp.path().join("replaced").exists());
}

async fn retire_unproved(before_readback: bool, replacement: bool, reason: &str) {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    f.stale_outbound();
    if before_readback {
        f.mark("empty-owned");
    } else if replacement {
        Box::pin(f.remember_fixture_hello()).await;
    } else {
        Box::pin(f.inspect()).await.unwrap();
    }
    let original = f.kill_and_reap().await;
    let inode = fs::symlink_metadata(f.outbound()).unwrap().ino();
    if replacement {
        assert!(Box::pin(f.refresh()).await);
        assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
        assert_ne!(f.kill_and_reap().await, original);
    }
    let ready = Box::pin(f.refresh()).await;
    let status = Box::pin(f.runtime.status()).await;
    let exact_cleanup = f.destroyed_session();
    let _ = Box::pin(f.runtime.close(RexAdapter::deadline())).await;
    assert!(!ready);
    assert_eq!(exact_cleanup.as_deref(), Some(SESSION));
    assert_eq!(fs::symlink_metadata(f.outbound()).unwrap().ino(), inode);
    assert_eq!(status["available"], false);
    assert_eq!(status["state"], "away");
    assert_eq!(status["outbound_path"], json!(f.outbound()));
    assert!(
        status["message"].as_str().unwrap().contains(reason),
        "{status}"
    );
}

#[tokio::test]
async fn m3_a5_d_dead_before_readback_has_no_adoption_and_cleans_only_owned_session() {
    retire_unproved(true, false, "first proved readback").await;
}

#[tokio::test]
async fn m3_a5_d_dead_before_hello_does_not_use_unpinned_endpoint() {
    retire_unproved(false, false, "first checked Hello").await;
}

#[tokio::test]
async fn m3_a5_d_replacement_death_before_proof_does_not_adopt_moved_owner() {
    retire_unproved(false, true, "replacement exited before checked Hello").await;
}

#[tokio::test]
async fn m3_a5_e_takeover_requires_new_owner_and_same_block_ids() {
    for (flag, reason) in [
        ("keep-old-owner", "new Rex owner"),
        ("replace-blocks", "different block IDs"),
    ] {
        let f = Fixture::new().await;
        f.boot().await;
        f.pin_then_remove_fixture_outbound().await;
        f.kill_and_reap().await;
        f.mark(flag);
        assert!(f.refresh().await);
        assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
        let status = f.runtime.status().await;
        let cleanup = f.runtime.close(RexAdapter::deadline()).await;
        assert_eq!(cleanup.is_err(), flag == "replace-blocks");
        assert_eq!(status["available"], false);
        assert_eq!(status["state"], "takeover_pending");
        assert!(
            status["message"].as_str().unwrap().contains(reason),
            "{status}"
        );
    }
}

#[derive(Clone, Copy)]
enum PeerBeforeLoss {
    Unchanged,
    RestoreAfterLoss,
    RestoredReadback,
    RestoredHello,
}

async fn take_over_without_last_owner(peer: PeerBeforeLoss, omit_on_replacement: bool) {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    if matches!(
        peer,
        PeerBeforeLoss::RestoredReadback | PeerBeforeLoss::RestoredHello
    ) {
        f.mark("keep-old-owner");
        f.mark("restarted-rex");
        let (seen, _) = Box::pin(
            f.runtime
                .context(RexAdapter::deadline(), Inspection::Outbound),
        )
        .await
        .unwrap();
        assert_eq!(seen.independently_observed_rex.unwrap().1, "peer-new-run");
        if matches!(peer, PeerBeforeLoss::RestoredHello) {
            Box::pin(f.pin_then_remove_fixture_outbound()).await;
        }
        fs::remove_file(f.temp.path().join("keep-old-owner")).unwrap();
    }
    let previous = f.kill_and_reap().await;
    if matches!(peer, PeerBeforeLoss::RestoreAfterLoss) {
        f.mark("restarted-rex");
    }
    f.mark("orphan-no-last-owner");
    if omit_on_replacement {
        f.mark("replacement-no-last-owner");
    }
    let ready = Box::pin(f.refresh()).await;
    if ready {
        assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
        assert_ne!(f.pid(), previous);
    }
    let launched = f.temp.path().join("replaced").exists();
    let result = if ready {
        Some(Box::pin(f.inspect()).await)
    } else {
        None
    };
    let refusal = if ready {
        None
    } else {
        Some(f.runtime.holder.lock().await.unavailable().message)
    };
    Box::pin(f.close()).await;
    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    let eligible = matches!(
        peer,
        PeerBeforeLoss::RestoreAfterLoss | PeerBeforeLoss::RestoredReadback
    );
    assert_eq!(
        (ready, launched),
        (eligible, eligible),
        "orphan without last_owner requires a different instance from the last checked Hello: {refusal:?}"
    );
    if omit_on_replacement {
        assert_eq!(
            result.unwrap().unwrap_err().message,
            "Rex tunnel.info readback disagrees with the paired forwards"
        );
    } else if eligible {
        result.unwrap().unwrap();
    } else {
        assert_eq!(
            refusal.as_deref(),
            Some("Rex tunnel.info readback disagrees with the paired forwards")
        );
    }
}

#[tokio::test]
async fn m3_f1_restored_orphan_without_last_owner_takes_over() {
    take_over_without_last_owner(PeerBeforeLoss::RestoreAfterLoss, false).await;
}

#[tokio::test]
async fn m3_fix_f1_same_instance_as_ordinary_hello_refuses_before_spawn() {
    take_over_without_last_owner(PeerBeforeLoss::RestoredHello, false).await;
}

#[tokio::test]
async fn m3_fix_f1_readback_alone_does_not_replace_last_checked_instance() {
    take_over_without_last_owner(PeerBeforeLoss::RestoredReadback, false).await;
}

async fn lose_child_after_reading_restored_owner() -> (Fixture, u32) {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    f.mark("restarted-rex");
    let (seen, _) = Box::pin(
        f.runtime
            .context(RexAdapter::deadline(), Inspection::Outbound),
    )
    .await
    .unwrap();
    assert_eq!(seen.independently_observed_rex.unwrap().1, "peer-new-run");
    assert_eq!(seen.carrier.owner, NEW_OWNER);
    let original = f.kill_and_reap().await;
    f.mark("orphan-no-last-owner");
    (f, original)
}

#[tokio::test]
async fn h4_c1_single_restore_with_observed_last_owner_stays_held_without_spawn() {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    f.mark("restarted-rex");
    let (seen, _) = Box::pin(
        f.runtime
            .context(RexAdapter::deadline(), Inspection::Outbound),
    )
    .await
    .unwrap();
    assert_eq!(seen.independently_observed_rex.unwrap().1, "peer-new-run");
    assert_eq!(seen.carrier.owner, NEW_OWNER);
    let original = f.kill_and_reap().await;
    // Unlike the older double-restore fixture, a single restore retains Y
    // in both last_owner fields after the observed child is lost.
    assert!(!f.temp.path().join("orphan-no-last-owner").exists());
    let ready = Box::pin(f.refresh()).await;
    let launched = f.temp.path().join("replaced").exists();
    let (held, state, refusal) = {
        let mut holder = f.runtime.holder.lock().await;
        (
            matches!(&*holder, Holder::Held(_, Some(_))),
            holder.state(),
            holder.unavailable(),
        )
    };
    let unchanged_pid = f.pid() == original;
    Box::pin(f.close()).await;
    assert_eq!(
        (ready, launched, held, unchanged_pid),
        (false, false, true, true)
    );
    assert_eq!(state, "orphaned");
    assert_eq!(
        refusal.message,
        "Rex tunnel.info readback disagrees with the paired forwards"
    );
}

#[tokio::test]
async fn m3_fix_f1_connected_observed_owner_refuses_before_spawn() {
    let (f, original) = Box::pin(lose_child_after_reading_restored_owner()).await;
    f.mark("connected-observed-owner");
    let ready = Box::pin(f.refresh()).await;
    if ready {
        assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
    }
    let refusal = f.runtime.holder.lock().await.unavailable();
    Box::pin(f.close()).await;

    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    let launched = f.temp.path().join("replaced").exists();
    assert_eq!(
        (ready, launched),
        (false, false),
        "a connected pre-loss observed owner must prevent replacement launch"
    );
    assert_eq!(f.pid(), original);
    assert_eq!(
        refusal.message,
        "the saved Rex orphan has an unproved block or current owner"
    );
}

#[tokio::test]
async fn m3_fix_f1_observed_owner_cannot_confirm_takeover() {
    let (f, original) = Box::pin(lose_child_after_reading_restored_owner()).await;
    assert!(Box::pin(f.refresh()).await);
    assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
    assert_ne!(f.pid(), original);
    let readback = Box::pin(f.inspect()).await;
    let pending = matches!(&*f.runtime.holder.lock().await,
        Holder::Held(held, _) if held.takeover_pending());
    Box::pin(f.close()).await;

    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    assert!(pending);
    let refusal = readback.expect_err("the pre-loss observed owner cannot confirm takeover");
    assert_eq!(
        refusal.message,
        "Rex takeover did not acquire a new Rex owner"
    );
}

#[tokio::test]
async fn m3_fix_f1_fresh_owner_confirms_after_observed_owner_changes() {
    let (f, original) = Box::pin(lose_child_after_reading_restored_owner()).await;
    f.mark("fresh-replacement-owner");
    assert!(Box::pin(f.refresh()).await);
    assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
    assert_ne!(f.pid(), original);
    let (seen, _) = Box::pin(
        f.runtime
            .context(RexAdapter::deadline(), Inspection::Outbound),
    )
    .await
    .unwrap();
    assert_eq!(seen.independently_observed_rex.unwrap().1, "peer-new-run");
    assert_eq!(seen.carrier.owner, FRESH_OWNER);
    assert!(matches!(&*f.runtime.holder.lock().await,
        Holder::Held(held, _) if held.takeover_pending()));
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    let promoted = matches!(&*f.runtime.holder.lock().await,
        Holder::Held(held, _) if !held.takeover_pending());
    Box::pin(f.close()).await;

    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    assert!(promoted, "a fresh checked Hello must promote the new owner");
}

#[tokio::test]
async fn m3_f1_same_instance_without_last_owner_refuses_before_spawn() {
    take_over_without_last_owner(PeerBeforeLoss::Unchanged, false).await;
}

#[tokio::test]
async fn m3_fix_f1_old_hello_cannot_refresh_custody() {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    f.stale_outbound();
    let (_, old) = Box::pin(
        f.runtime
            .context(RexAdapter::deadline(), Inspection::Outbound),
    )
    .await
    .unwrap();
    let pin = unix_path::inspect(&f.outbound(), unsafe { libc::geteuid() }).unwrap();
    f.mark("keep-old-owner");
    f.mark("restarted-rex");
    Box::pin(f.remember_fixture_hello()).await;

    let recorded = {
        let mut holder = f.runtime.holder.lock().await;
        let Holder::Held(held, _) = &mut *holder else {
            panic!("no fixture forward")
        };
        held.remember_outbound(&old, pin)
    };
    fs::remove_file(f.outbound()).unwrap();
    Box::pin(f.close()).await;
    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    assert!(
        recorded.is_err(),
        "a Hello checked before the current Rex instance cannot repin custody"
    );
}

#[tokio::test]
async fn m3_fix_f1_old_readback_cannot_reopen_a_previous_custody_scope() {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    // New carriers establish durable creation provenance before becoming
    // live; the old-readback control starts from that established scope.
    Box::pin(f.inspect()).await.unwrap();
    let old = {
        let mut holder = f.runtime.holder.lock().await;
        let Holder::Held(held, _) = &mut *holder else {
            panic!("no fixture forward")
        };
        held.readback()
    };
    let facts = Box::pin(old.inspect(&f.runtime.rex, RexAdapter::deadline(), None))
        .await
        .unwrap();
    f.mark("keep-old-owner");
    f.mark("restarted-rex");
    Box::pin(f.pin_then_remove_fixture_outbound()).await;

    let accepted = {
        let mut holder = f.runtime.holder.lock().await;
        let Holder::Held(held, _) = &mut *holder else {
            panic!("no fixture forward")
        };
        held.confirm_readback(&old, &facts)
    };
    Box::pin(f.close()).await;
    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    assert!(
        accepted.is_err(),
        "an older readback cannot make the previous Rex instance current"
    );
}

#[tokio::test]
async fn m3_f1_restored_orphan_with_foreign_last_owner_refuses_before_spawn() {
    let f = Fixture::new().await;
    f.boot().await;
    f.pin_then_remove_fixture_outbound().await;
    f.kill_and_reap().await;
    f.mark("restarted-rex");
    f.mark("orphan-foreign-last-owner");
    let ready = f.refresh().await;
    let launched = f.temp.path().join("replaced").exists();
    let failure = f.runtime.holder.lock().await.unavailable();
    f.close().await;
    assert!(!ready && !launched);
    assert_eq!(
        failure.message,
        "Rex tunnel.info readback disagrees with the paired forwards"
    );
}

#[tokio::test]
async fn m3_f1_new_owner_still_needs_a_matching_last_owner_after_takeover() {
    take_over_without_last_owner(PeerBeforeLoss::RestoreAfterLoss, true).await;
}

#[tokio::test]
async fn m3_f1_confirmed_takeover_pins_the_new_instance_for_the_next_loss() {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    f.kill_and_reap().await;
    f.mark("restarted-rex");
    f.mark("orphan-no-last-owner");
    let first = Box::pin(f.refresh()).await;
    if !first {
        Box::pin(f.close()).await;
        panic!("the restored pair never started a takeover child");
    }
    assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    f.kill_and_reap().await;
    fs::remove_file(f.temp.path().join("replaced")).unwrap();

    let ready = Box::pin(f.refresh()).await;
    let launched = f.temp.path().join("replaced").exists();
    let refusal = f.runtime.holder.lock().await.unavailable();
    Box::pin(f.close()).await;
    assert!(
        !ready && !launched,
        "the same restored instance is not a second restore"
    );
    assert_eq!(
        refusal.message,
        "Rex tunnel.info readback disagrees with the paired forwards"
    );
}

#[tokio::test]
async fn m3_g2_f1_01_changed_instance_refuses_pending_takeover() {
    let f = Fixture::new().await;
    Box::pin(f.boot()).await;
    Box::pin(f.pin_then_remove_fixture_outbound()).await;
    let original = f.kill_and_reap().await;
    f.mark("restarted-rex");
    f.mark("orphan-no-last-owner");
    assert!(Box::pin(f.refresh()).await);
    assert!(f.wait_file("replaced", Duration::from_secs(2)).await);
    let replacement = f.pid();
    assert_ne!(original, replacement);

    f.mark("restarted-rex-again");
    let inspection = Box::pin(f.inspect()).await;
    let pending = matches!(&*f.runtime.holder.lock().await,
        Holder::Held(held, _) if held.takeover_pending());

    assert_eq!(f.kill_and_reap().await, replacement);
    fs::remove_file(f.temp.path().join("replaced")).unwrap();
    let retried = Box::pin(f.refresh()).await;
    let status = Box::pin(f.runtime.status()).await;
    let record = f.temp.path().join("state/rex-link/holder-custody.json");
    let saved = fs::read(&record).unwrap();
    let cleanup = f.runtime.close(RexAdapter::deadline()).await.unwrap_err();
    assert_eq!(cleanup.context.as_ref().unwrap()["session_id"], SESSION);
    assert_eq!(cleanup.context.unwrap()["custody_record_preserved"], true);
    assert_eq!(fs::read(record).unwrap(), saved);

    let refusal = inspection.expect_err("another Rex instance cannot confirm the pending takeover");
    assert_eq!(refusal.code, "backend_host_unreachable");
    assert_eq!(
        refusal.message,
        "Rex instance changed before takeover confirmation"
    );
    assert!(pending, "rejected custody must not promote the replacement");
    assert!(!retried && !f.temp.path().join("replaced").exists());
    assert_eq!(f.destroyed_session().as_deref(), Some(SESSION));
    assert_eq!(status["available"], false);
    assert_eq!(
        status["message"],
        "replacement exited before checked Hello; its owner transition is not proved"
    );
}

#[tokio::test]
async fn m3_a5_f_unconfirmed_takeover_child_is_visible_and_preserved_at_close() {
    let f = Fixture::new().await;
    f.boot().await;
    f.pin_then_remove_fixture_outbound().await;
    f.kill_and_reap().await;
    f.mark("unconfirmed-kill");
    assert!(!f.refresh().await);
    let status = f.runtime.status().await;
    let close = f.runtime.close(RexAdapter::deadline()).await;
    assert_eq!(status["available"], false);
    assert!(status["message"]
        .as_str()
        .unwrap()
        .contains("child shutdown was not confirmed"));
    assert_eq!(status["session_id"], SESSION);
    assert!(close
        .unwrap_err()
        .message
        .contains("child shutdown was not confirmed"));
    assert!(f.destroyed_session().is_none());
}
