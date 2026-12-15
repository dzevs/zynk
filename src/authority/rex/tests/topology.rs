use super::*;

fn roster_fixture() -> (IngressState<Fake>, LiveServer, Vec<Route>) {
    let service = IngressState::fixture(Some("pi"));
    let (server, routes) = {
        let facts = service.backend.0.lock().unwrap();
        let live = facts.routes[0].clone();
        let mut other = live.clone();
        other.block = "block:other".into();
        (facts.server.clone(), vec![live, other])
    };
    (service, server, routes)
}

async fn roster(service: &IngressState<Fake>, server: &LiveServer, routes: &[Route]) -> Value {
    serde_json::to_value(
        observe_topology(
            &mut service.backend.clone(),
            &service.pins,
            routes,
            server,
            RexAdapter::deadline(),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

fn omitted(value: &Value, reason: &str) {
    assert_eq!(value["participants"].as_array().unwrap().len(), 1);
    assert_eq!(value["participants"][0]["agent"], "pi");
    assert_eq!(value["participants"][0]["pane"], "host/rex/block:a");
    assert_eq!(
        value["unavailable"],
        json!([{"endpoint":"block:other","pane":"host/rex/block:other","reason":reason}])
    );
}

#[tokio::test]
async fn who_skips_no_child_and_preserves_the_live_participant_bytes() {
    let (service, server, routes) = roster_fixture();
    service.edit(|f| {
        f.roots
            .insert("block:other".into(), VecDeque::from([RootFixture::NoChild]));
    });
    let value = roster(&service, &server, &routes).await;
    omitted(&value, "no_live_process");
    let only_live = roster(&service, &server, &routes[..1]).await;
    assert_eq!(
        serde_json::to_vec(&value["participants"]).unwrap(),
        serde_json::to_vec(&only_live["participants"]).unwrap()
    );
    assert_eq!(only_live["unavailable"], json!([]));
}

#[tokio::test]
async fn who_skips_unproven_root_without_exposing_backend_text() {
    let (service, server, routes) = roster_fixture();
    service.edit(|f| {
        f.roots.insert(
            "block:other".into(),
            VecDeque::from([RootFixture::Unproven(999)]),
        );
    });
    omitted(&roster(&service, &server, &routes).await, "root_unproven");
}

#[tokio::test]
async fn who_skips_a_failed_owner_observation() {
    let (service, server, routes) = roster_fixture();
    service.edit(|f| {
        f.statuses
            .push_back(json!({"records":null,"message":"backend diagnostic must not appear"}))
    });
    omitted(
        &roster(&service, &server, &routes).await,
        "owner_unverified",
    );
}

#[tokio::test]
async fn who_skips_a_root_that_changes_mid_read() {
    let (service, server, routes) = roster_fixture();
    service.edit(|f| {
        let mut changed = f.root;
        changed.principal.start_time += 1;
        f.roots.insert(
            "block:other".into(),
            VecDeque::from([RootFixture::Proven(f.root), RootFixture::Proven(changed)]),
        );
    });
    omitted(&roster(&service, &server, &routes).await, "root_changed");
}

#[tokio::test]
async fn who_global_server_change_still_refuses() {
    let (service, server, routes) = roster_fixture();
    service.edit(|f| {
        let mut changed = f.server.clone();
        changed.record.epoch.instance_id = "changed".into();
        f.next_server = Some(changed);
    });
    let error = observe_topology(
        &mut service.backend.clone(),
        &service.pins,
        &routes,
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "backend_unavailable");
}

#[tokio::test]
async fn who_global_root_and_status_read_errors_still_refuse() {
    for status in [false, true] {
        let (service, server, routes) = roster_fixture();
        service.edit(|f| {
            if status {
                f.status_failures = 1;
            } else {
                f.fail_root_after = Some(2);
            }
        });
        let error = observe_topology(
            &mut service.backend.clone(),
            &service.pins,
            &routes,
            &server,
            RexAdapter::deadline(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, unverified().code);
        assert_eq!(error.message, unverified().message);
    }
}

#[tokio::test(start_paused = true)]
async fn who_global_expired_deadline_still_refuses_even_for_an_empty_roster() {
    let (service, server, _) = roster_fixture();
    assert!(observe_topology(
        &mut service.backend.clone(),
        &service.pins,
        &[],
        &server,
        Instant::now()
    )
    .await
    .is_err());
}

#[tokio::test]
async fn who_omission_does_not_admit_the_same_dead_target_or_caller() {
    let (service, server, routes) = roster_fixture();
    service.edit(|f| {
        f.roots
            .insert("block:a".into(), VecDeque::from([RootFixture::NoChild]));
    });
    let error = observe_target(
        &mut service.backend.clone(),
        &service.pins,
        &routes[0],
        &server,
        RexAdapter::deadline(),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "backend_unavailable");
    assert!(service.admit(&Method::Whoami).await.is_err());
    assert!(service.admit(&send()).await.is_err());
}

#[tokio::test]
async fn who_live_owner_pin_is_durable_with_the_omitted_route_in_either_position() {
    for dead_first in [false, true] {
        let temp = crate::test_support::TestTempDir::new();
        let (writer, actor) = pin_store(&temp.path().join("messages.db")).await;
        let native = native::snapshot(std::process::id()).unwrap();
        let service = owner_pin_fixture("pi", native, native);
        service.pins.attach(writer.clone()).unwrap();
        let (server, mut routes) = {
            let f = service.backend.0.lock().unwrap();
            let mut other = f.routes[0].clone();
            other.block = "block:other".into();
            (f.server.clone(), vec![f.routes[0].clone(), other])
        };
        service.edit(|f| {
            f.roots
                .insert("block:other".into(), VecDeque::from([RootFixture::NoChild]));
        });
        if dead_first {
            routes.reverse();
        }
        omitted(&roster(&service, &server, &routes).await, "no_live_process");
        assert_eq!(
            writer
                .owner_pins(&pin_scope(&service), OwnerPins::Lookup)
                .await
                .unwrap(),
            [OwnerPin::from_native(native).unwrap()]
        );
        drop(service);
        drop(writer);
        join_pin_store(actor).await;
    }
}

fn route_error(api_code: Option<&str>) -> SendError {
    SendError {
        code: "backend_unavailable".into(),
        message: "private backend diagnostic says not found".into(),
        context: Some(
            json!({"rex_operation":"block.method","rex_scope":"local","rex_api_code":api_code}),
        ),
    }
}

#[tokio::test]
async fn who_f2_closed_during_root_status_or_recheck_omits_only_that_endpoint() {
    for phase in ["root", "status", "recheck"] {
        let (service, server, routes) = roster_fixture();
        service.edit(|f| {
            let error = route_error(Some("not_found"));
            if phase == "status" {
                f.status_fault = Some(("block:other".into(), error));
            } else {
                f.root_fault = Some(("block:other".into(), usize::from(phase == "recheck"), error));
            }
        });
        omitted(&roster(&service, &server, &routes).await, "closed");
    }
}

#[tokio::test]
async fn who_f2_other_codes_and_message_only_not_found_remain_global() {
    for code in [
        Some("method_not_found"),
        Some("internal"),
        Some("timeout"),
        None,
    ] {
        for phase in ["root", "status", "recheck"] {
            let (service, server, routes) = roster_fixture();
            let expected = route_error(code);
            service.edit(|f| {
                if phase == "status" {
                    f.status_fault = Some(("block:other".into(), expected.clone()));
                } else {
                    f.root_fault = Some((
                        "block:other".into(),
                        usize::from(phase == "recheck"),
                        expected.clone(),
                    ));
                }
            });
            let error = observe_topology(
                &mut service.backend.clone(),
                &service.pins,
                &routes,
                &server,
                RexAdapter::deadline(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, expected.code);
            assert_eq!(error.message, expected.message);
            assert_eq!(error.context, expected.context);
        }
    }
}

#[tokio::test]
async fn who_f2_prerequisite_not_found_remains_global() {
    for operation in ["control.open", "session.attach_all", "server.status"] {
        let (service, server, routes) = roster_fixture();
        let mut expected = route_error(Some("not_found"));
        expected.context.as_mut().unwrap()["rex_operation"] = json!(operation);
        service.edit(|f| f.root_fault = Some(("block:other".into(), 0, expected.clone())));
        let error = observe_topology(
            &mut service.backend.clone(),
            &service.pins,
            &routes,
            &server,
            RexAdapter::deadline(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.context, expected.context);
        assert_eq!(error.message, expected.message);
    }
}
