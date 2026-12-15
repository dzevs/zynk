use super::*;

async fn final_reply(tie: bool) {
    let mut fixture = Fixture::configured(2, "host", true).await;
    let observed = tokio::sync::watch::channel(0).0;
    let cli = fixture
        .adapter
        .cli(RexAdapter::deadline())
        .await
        .unwrap()
        .clone()
        .fixture_with_read_wakes(observed.clone());
    fixture.adapter.cli = Arc::new(OnceCell::new_with(Some(cli)));
    let service = ServiceRun::start(&mut fixture).await;
    let mut slot_deadline = service.deadline.clone();
    *fixture.mode.lock().unwrap() = "final-status-held";
    let method = service.submit();
    let Method::Submit(params) = &method else {
        unreachable!()
    };
    let id = params.request_id.clone().unwrap();
    let mut held = fixture.entered.subscribe();
    let mut sent = fixture.reply_sent.subscribe();
    let mut readable = observed.subscribe();
    let mut call = Box::pin(service.call(method));
    tokio::select! {
        signal=held.wait_for(|n|*n>0)=>{signal.unwrap();},
        value=&mut call=>panic!("not held at final status: {value}"),
    }
    service.held.send_replace(true);
    let deadline = slot_deadline
        .wait_for(Option::is_some)
        .await
        .unwrap()
        .unwrap();
    let previous = *readable.borrow();
    tokio::time::pause();
    tokio::time::advance(
        deadline.saturating_duration_since(Instant::now())
            + if tie {
                Duration::ZERO
            } else {
                Duration::from_millis(1)
            },
    )
    .await;
    fixture.release.notify_one();
    sent.wait_for(|n| *n > 0).await.unwrap();
    readable.wait_for(|n| *n > previous).await.unwrap();
    service.held.send_replace(false);
    let result = call.as_mut().await;
    drop(call);
    tokio::time::resume();
    service.writer.ready().await.unwrap();
    assert_eq!(result["error"]["code"], "delivery_unknown", "{result}");
    assert!(result.get("proof").is_none() && result.get("delivery_status").is_none());
    assert!(
        service.active.lock().unwrap().is_empty(),
        "expired attempt retained its slot"
    );
    let mut conn = crate::store::db::open_query_readonly_at(&service.options.db)
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("SELECT state FROM v4_attempts WHERE request_id=?")
        .bind(&id)
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(state, "unknown", "caller unknown but ledger submitted");
    use sqlx::Connection;
    conn.close().await.unwrap();
    assert_eq!(events(&fixture), 3);
    *fixture.mode.lock().unwrap() = "";
    let reconciled = service
        .call(Method::Reconcile {
            command: SendCommand::ZynkSend,
            request_id: id,
        })
        .await;
    assert_eq!(reconciled["error"]["code"], "delivery_unknown");
    assert!(reconciled.get("proof").is_none());
    assert_eq!(events(&fixture), 3, "same ID retyped input");
    let fresh = service.call(service.submit()).await;
    assert_eq!(
        fresh["delivery_status"], "submitted",
        "fresh same-target slot did not progress: {fresh}"
    );
    assert_eq!(events(&fixture), 6);
    service.close(&mut fixture).await;
    fixture.close().await;
}

#[tokio::test]
async fn rrc2_01_service_late_final_reply_stays_unknown_without_replay() {
    tokio::task::LocalSet::new()
        .run_until(final_reply(false))
        .await;
}
#[tokio::test]
async fn rrc2_01_service_reply_timer_tie_stays_unknown_without_replay() {
    tokio::task::LocalSet::new()
        .run_until(final_reply(true))
        .await;
}

#[tokio::test]
async fn rrc2_01_valid_proof_before_expiry_survives_late_db_ack() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = Fixture::configured(2, "host", true).await;
            let service = ServiceRun::start(&mut fixture).await;
            let mut deadline = service.deadline.clone();
            let mut completed = service.completed.clone();
            *fixture.mode.lock().unwrap() = "final-status-held";
            let method = service.submit();
            let Method::Submit(params) = &method else {
                unreachable!()
            };
            let id = params.request_id.clone().unwrap();
            let mut entered = fixture.entered.subscribe();
            let mut call = Box::pin(service.call(method));
            tokio::select! {
                reached=entered.wait_for(|n|*n>0)=>{reached.unwrap();},
                result=&mut call=>panic!("not held at final status: {result}"),
            }
            let (paused, release) = service.writer.fixture_hold_writes();
            paused.await.unwrap();
            fixture.release.notify_one();
            let outcome = *completed.wait_for(Option::is_some).await.unwrap();
            assert_eq!(
                outcome,
                Some("submitted"),
                "no valid pre-deadline proof was obtained"
            );
            let end = deadline.wait_for(Option::is_some).await.unwrap().unwrap();
            assert!(
                Instant::now() < end,
                "proof did not complete before the slot deadline"
            );
            tokio::time::pause();
            tokio::time::advance(
                end.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
            )
            .await;
            let response = call.as_mut().await;
            drop(call);
            tokio::time::resume();
            assert_eq!(response["error"]["code"], "delivery_unknown");
            assert!(
                response.get("proof").is_none(),
                "uncommitted completion leaked a proof"
            );
            assert!(service.active.lock().unwrap().is_empty());
            assert_eq!(events(&fixture), 3);
            release.send(()).unwrap();
            service.writer.ready().await.unwrap();
            *fixture.mode.lock().unwrap() = "";
            let reconciled = service
                .call(Method::Reconcile {
                    command: SendCommand::ZynkSend,
                    request_id: id.clone(),
                })
                .await;
            // Unlike a first receipt after expiry, this completion already held
            // its valid proof before the deadline. Preserve it through slow SQL.
            assert_eq!(reconciled["delivery_status"], "submitted", "{reconciled}");
            assert_eq!(reconciled["request_id"], id);
            assert_eq!(events(&fixture), 3, "late DB acknowledgement retyped input");
            service.close(&mut fixture).await;
            fixture.close().await;
        })
        .await;
}
