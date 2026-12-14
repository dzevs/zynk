use super::*;

async fn late_final_reply(tie: bool, before_enter: bool) {
    let fixture = Fixture::new(1).await;
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    let live = fixture
        .adapter
        .observe_server(RexAdapter::deadline())
        .await
        .unwrap();
    let deadline = Instant::now() + crate::core::TARGET_SLOT_LIMIT;
    let control = control::Control::open_fixture(live, deadline)
        .await
        .unwrap();
    let mut input = control::Attempt::fixture(control, target.rex_pin().unwrap());
    let mut readable = input.fixture_read_wakes();
    *fixture.mode.lock().unwrap() = if before_enter {
        "pre-enter-status-held"
    } else {
        "final-status-held"
    };
    let mut held = fixture.entered.subscribe();
    let mut sent = fixture.reply_sent.subscribe();
    let effect = InputEffect::default();
    let mut completing = Box::pin(tokio::task::unconstrained(timeout_at(
        deadline,
        fence::complete(
            deadline,
            &mut input,
            "owned deadline receipt".into(),
            &effect,
        ),
    )));
    tokio::select! {
        signal=held.wait_for(|n|*n>0)=>{signal.unwrap();},
        result=&mut completing=>panic!("completed before final status hold: {}",result.is_ok()),
    }
    // This future is deliberately unpolled until BOTH the reply and timer
    // are ready. The server and IO reactor continue; no scheduling race.
    tokio::time::pause();
    let previous = *readable.borrow();
    let remaining = deadline.saturating_duration_since(Instant::now());
    tokio::time::advance(
        remaining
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
    let result = completing.await;
    tokio::time::resume();
    drop(input);
    fixture.drain().await;
    let events = fixture
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter(|f| f["method"] == "block.event")
        .count();
    fixture.close().await;
    assert!(effect.has_written());
    if before_enter {
        assert_eq!(events, 1, "Enter escaped after the withheld boundary");
        assert!(
            matches!(result, Ok(InputResult::UnsubmittedText)),
            "Enter-withheld classification was lost"
        );
    } else {
        assert_eq!(events, 3);
        assert!(
            matches!(result, Ok(InputResult::Unknown)),
            "late final status minted an accepted proof"
        );
    }
}

#[tokio::test]
async fn rrc2_01_control_final_reply_after_expiry_is_unknown() {
    late_final_reply(false, false).await;
}
#[tokio::test]
async fn rrc2_01_control_reply_timer_tie_refuses_proof() {
    late_final_reply(true, false).await;
}
#[tokio::test]
async fn rrc2_01_control_expiry_before_enter_keeps_withheld() {
    late_final_reply(false, true).await;
}
