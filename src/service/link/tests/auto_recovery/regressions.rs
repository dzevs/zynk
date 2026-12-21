use super::*;

async fn automatic_recovery(f: &Fixture, old: Holder) {
    let (stop, task, actor) = f.maintain_job().await;
    let launched = f.wait_file("cold-forward", Duration::from_secs(16)).await;
    if launched {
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
    task.await.unwrap();
    clean_after(f, old).await;
    actor.join_until(RexAdapter::deadline()).await.unwrap();
    assert!(launched, "released transient evidence never recovered");
    assert_eq!(
        fs::read_to_string(f.temp.path().join("create-history"))
            .unwrap()
            .lines()
            .count(),
        2,
        "recovery must create exactly one fresh carrier"
    );
}

async fn stop_recovery(marker: &str) {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let saved = fs::read(receipt(&f)).unwrap();
    let old = forget_holder(&f).await;
    f.mark(marker);
    assert!(!refresh(&f).await);
    let stopped = f.runtime.close(RexAdapter::deadline()).await;
    let retained = fs::read(receipt(&f)).ok();
    let mutated = f.temp.path().join("destroy-params").exists();
    fs::remove_file(f.temp.path().join(marker)).unwrap();
    if retained.as_ref() != Some(&saved) || stopped.is_ok() {
        clean_after(&f, old).await;
        panic!(
            "stop lost or claimed removal of a recovering carrier: {stopped:?}; retained={}",
            retained.is_some()
        );
    }
    let context = stopped.unwrap_err().context.unwrap();
    assert_eq!(context["session_id"], SESSION);
    assert_eq!(context["custody_record_preserved"], true);
    assert!(!mutated, "stop must add no remote recovery cleanup");
    automatic_recovery(&f, old).await;
}

#[tokio::test]
async fn car_01_stop_during_connected_owner_keeps_receipt_and_recovers() {
    stop_recovery("connected-observed-owner").await;
}

#[tokio::test]
async fn car_01_stop_during_unavailable_recovery_keeps_receipt_and_recovers() {
    stop_recovery("auto-blocks-missing").await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn car_02a_receipt_emfile_is_retryable_and_recovers_after_release() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let saved = fs::read(receipt(&f)).unwrap();
    let old = forget_holder(&f).await;
    {
        let _pressure = crate::test_support::fd_pressure::Pressure::new();
        assert!(!refresh(&f).await);
    }
    let retrying = matches!(&*f.runtime.holder.lock().await, Holder::Away(Some(e))
        if crate::adapters::rex::link::custody::retrying(e));
    assert_eq!(fs::read(receipt(&f)).unwrap(), saved);
    assert!(!f.temp.path().join("destroy-params").exists());
    if !retrying {
        clean_after(&f, old).await;
        panic!("transient receipt EMFILE became terminal preservation");
    }
    automatic_recovery(&f, old).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn car_02b_final_native_emfile_is_read_and_recovers_after_release() {
    let f = Fixture::new().await;
    f.boot().await;
    f.inspect().await.unwrap();
    let old = forget_holder(&f).await;
    let before = f
        .runtime
        .rex
        .observe_server(RexAdapter::deadline())
        .await
        .unwrap();
    f.mark("unused.native-emfile");
    assert!(!refresh(&f).await);
    assert!(f.temp.path().join("unused.native-emfile-hit").exists());
    let retrying = matches!(&*f.runtime.holder.lock().await, Holder::Away(Some(e))
        if crate::adapters::rex::link::custody::retrying(e)
        && e.context.as_ref().is_none_or(|c| c["carrier_scope_changed"] != true));
    let after = f
        .runtime
        .rex
        .observe_server(RexAdapter::deadline())
        .await
        .unwrap();
    assert_eq!(before.native, after.native);
    assert_eq!(before.record.epoch, after.record.epoch);
    assert!(!f.temp.path().join("destroy-params").exists());
    if !retrying {
        clean_after(&f, old).await;
        panic!("unreadable final native sampling became a proved scope change");
    }
    automatic_recovery(&f, old).await;
}
