use super::*;

#[tokio::test]
async fn rrc3_silent_pre_enter_after_acked_paste_is_withheld_without_replay() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut fixture = Fixture::configured(2, "host", true).await;
            let service = ServiceRun::start(&mut fixture).await;
            *fixture.mode.lock().unwrap() = "pre-enter-status-held";
            let mut entered = fixture.entered.subscribe();
            let method = service.submit();
            let Method::Submit(params) = &method else {
                unreachable!()
            };
            let id = params.request_id.clone().unwrap();
            let mut call = Box::pin(service.call(method));
            tokio::select! {
                reached = entered.wait_for(|n| *n == 1) => { reached.unwrap(); },
                value = &mut call => panic!("did not reach the silent pre-Enter check: {value}"),
            }
            // Receipt of the pre-Enter status request means the paste ACK was
            // already consumed. Leave this request silent through the timer.
            assert_eq!(events(&fixture), 1);
            let deadline = service.deadline.borrow().unwrap();
            tokio::time::pause();
            // Tokio rounds up to millisecond ticks. The active writer
            // inhibits auto-advance, so cross that tick explicitly.
            tokio::time::advance(
                deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
            )
            .await;
            let result = call.as_mut().await;
            drop(call);
            tokio::time::resume();
            service.writer.ready().await.unwrap();
            assert_eq!(result["error"]["code"], "delivery_unknown", "{result}");
            assert_eq!(
                result["error"]["context"]["enter_withheld"], true,
                "{result}"
            );
            assert_eq!(result["error"]["context"]["effect"], "unknown");
            assert!(result.get("proof").is_none() && result.get("delivery_status").is_none());
            assert!(service.active.lock().unwrap().is_empty());
            let mut conn = crate::store::db::open_query_readonly_at(&service.options.db)
                .await
                .unwrap();
            let (state, persisted): (String, String) =
                sqlx::query_as("SELECT state,result_json FROM v4_attempts WHERE request_id=?")
                    .bind(&id)
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
            use sqlx::Connection;
            conn.close().await.unwrap();
            assert_eq!(state, "unknown");
            assert_eq!(
                serde_json::from_str::<Value>(&persisted).unwrap()["error"]["context"]
                    ["enter_withheld"],
                true
            );
            let queried = service
                .call(Method::Reconcile {
                    command: SendCommand::ZynkSend,
                    request_id: id,
                })
                .await;
            assert_eq!(queried["error"]["code"], "delivery_unknown");
            assert_eq!(queried["error"]["context"]["enter_withheld"], true);
            let actual: Vec<_> = fixture
                .frames
                .lock()
                .unwrap()
                .iter()
                .filter(|f| f["method"] == "block.event")
                .map(|f| f["payload"]["event"]["type"].clone())
                .collect();
            assert_eq!(actual, [json!("paste")], "exactly one paste and zero keys");
            service.close(&mut fixture).await;
            fixture.close().await;
        })
        .await;
}
