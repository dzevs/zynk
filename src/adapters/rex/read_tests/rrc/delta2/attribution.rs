use super::*;

#[tokio::test]
async fn rrc_d05_opening_status_mismatch_has_control_open_context() {
    let fixture = Fixture::new(1).await;
    *fixture.mode.lock().unwrap() = "opening-status-flap";
    let error = fixture
        .adapter
        .read_scope(RexAdapter::deadline())
        .await
        .err()
        .unwrap();
    fixture.close().await;
    assert!(
        error
            .message
            .contains("changed during local authentication"),
        "{error:?}"
    );
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "control.open"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
}

#[tokio::test]
async fn rrc_d05_input_opening_instance_mismatch_has_control_open_context() {
    let fixture = Fixture::new(1).await;
    let live = fixture
        .adapter
        .observe_server(RexAdapter::deadline())
        .await
        .unwrap();
    let cli = fixture.adapter.cli(RexAdapter::deadline()).await.unwrap();
    *fixture.mode.lock().unwrap() = "opening-instance";
    let error = control::Control::open(&cli, live, RexAdapter::deadline())
        .await
        .err()
        .unwrap();
    fixture.close().await;
    assert!(
        error.message.contains("server instance changed"),
        "{error:?}"
    );
    assert_eq!(
        error.context.as_ref().unwrap()["rex_operation"],
        "control.open"
    );
    assert_eq!(error.context.as_ref().unwrap()["rex_scope"], "local");
}
