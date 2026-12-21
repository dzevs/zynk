use super::*;
use crate::core::config::{RexConfig, RexLinkConfig, RexLinkRole};
use std::os::unix::fs::MetadataExt;

mod json_shadow;

#[tokio::test]
async fn history_named_w2_peer_unavailable_rows_keep_short_tokens_and_json_addresses() {
    use crate::{
        adapters::{UnavailableReason, UnavailableTerminal},
        bridge::wire::{self, Hello, Request, Response, Role},
        core::{
            frame::{read_frame_async, write_frame_async},
            presentation::{canonical, PanePresentation, Roster, RosterPane},
        },
    };
    use serde_json::json;

    const HOST: &str = "fixture-holder";
    const LIVE: &str = "block:00000000-0000-0000-0000-000000301fae";
    const BLOCKS: [&str; 3] = [
        "block:00000000-0000-0000-0000-000000afe7cc",
        "block:00000000-0000-0000-0000-000000beef12",
        "block:00000000-0000-0000-0000-000000ca11ed",
    ];
    let (_temp, options, _, backend, ingress) = fixture();
    let (link, outbound, _owned) =
        Box::pin(link::Runtime::fixture_history_attached("macmini")).await;
    let mut daemon = Daemon::open(options, backend, ingress).await.unwrap();
    let service = Arc::get_mut(&mut daemon.service).unwrap();
    service.link = Some(link.clone());
    let missing = || Roster {
        panes: vec![RosterPane {
            pane: PanePresentation {
                block: LIVE.into(),
                label: Some("editor".into()),
                suffix: None,
            },
            kind: "claude".into(),
        }],
        unavailable: BLOCKS
            .iter()
            .map(|block| UnavailableTerminal {
                pane: canonical(HOST, block),
                endpoint: (*block).into(),
                reason: UnavailableReason::OwnerUnverified,
            })
            .collect(),
    };
    let ((text, machine), ()) = tokio::join!(
        async {
            let former = service
                .present_roster("fixture", true, false, RexAdapter::deadline())
                .await
                .unwrap();
            assert_eq!(
                former["remote"]["panes"][0]["address"],
                canonical(HOST, BLOCKS[0])
            );
            let text = service
                .present_roster("fixture", true, true, RexAdapter::deadline())
                .await
                .unwrap();
            let machine = service
                .present_roster("fixture", true, false, RexAdapter::deadline())
                .await
                .unwrap();
            (text, machine)
        },
        async {
            let former = Roster {
                panes: vec![RosterPane {
                    kind: "pi".into(),
                    pane: PanePresentation {
                        block: BLOCKS[0].into(),
                        suffix: Some("0afe7cc".into()),
                        label: Some("reviewer".into()),
                    },
                }],
                unavailable: vec![],
            };
            for roster in [former, missing(), missing()] {
                let (mut stream, _) = outbound.listener.accept().await.unwrap();
                let frame = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
                    .await
                    .unwrap();
                let Request::Hello(hello) = wire::decode(&frame, wire::REQUEST_LIMIT).unwrap()
                else {
                    panic!("roster must first check Hello")
                };
                let reply = Response::Hello(Hello {
                    from: hello.to,
                    to: hello.from,
                    carrier: hello.carrier,
                    role: Role::Holder,
                });
                write_frame_async(
                    &mut stream,
                    &wire::encode(&reply, wire::REPLY_LIMIT).unwrap(),
                    wire::REPLY_LIMIT,
                )
                .await
                .unwrap();
                let frame = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
                    .await
                    .unwrap();
                assert!(matches!(
                    wire::decode(&frame, wire::REQUEST_LIMIT).unwrap(),
                    Request::Roster { blocks: None }
                ));
                let reply = Response::Roster(roster);
                write_frame_async(
                    &mut stream,
                    &wire::encode(&reply, wire::ROSTER_REPLY_LIMIT).unwrap(),
                    wire::ROSTER_REPLY_LIMIT,
                )
                .await
                .unwrap();
            }
        }
    );

    println!("V9_G2_LINKED_JSON={machine}");
    assert_eq!(text["remote"]["available"], true);
    let unavailable = &text["remote"]["unavailable"];
    assert_eq!(
        unavailable[1]["display_pane"], "macmini::beef12",
        "{unavailable}"
    );
    assert_eq!(
        unavailable[2]["display_pane"], "macmini::ca11ed",
        "{unavailable}"
    );
    assert_eq!(
        unavailable[0]["display_pane"], "macmini::0afe7cc",
        "{unavailable}"
    );
    assert!(
        unavailable[0].get("kind").is_none(),
        "the unavailable former pi row must omit its stale display kind: {unavailable}"
    );
    assert!(unavailable[1].get("kind").is_none());
    assert!(unavailable[2].get("kind").is_none());
    assert!(link
        .presentation(HOST, |view| {
            view.hint(BLOCKS[0]).and_then(|pane| pane.label.as_deref()) == Some("reviewer")
        })
        .unwrap());
    let expected = BLOCKS.map(|block| {
        json!({
            "host": HOST, "address": canonical(HOST, block), "pane": canonical(HOST, block),
            "endpoint": block, "reason": "owner_unverified"
        })
    });
    assert_eq!(
        machine["remote"]["unavailable"].to_string(),
        json!(expected).to_string()
    );
    assert_eq!(text["remote"]["panes"][0]["pane"], "macmini::301fae");
    assert_eq!(
        machine["remote"]["panes"][0],
        json!({
            "host": HOST, "address": canonical(HOST, LIVE), "pane": canonical(HOST, LIVE),
            "kind": "claude", "label": "editor",
        })
    );
}

#[tokio::test]
async fn history_named_h2_h3_live_miss_does_not_call_the_peer_and_checks_local_labels() {
    use crate::{
        authority::fixture_sender_from_key,
        bridge::AdmittedPeer,
        store::{history, writer::peer::tests::message},
    };
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };

    const REMOTE: &str = "block:00000000-0000-0000-0000-000000afe7cc";
    const LOCAL: &str = "block:00000000-0000-0000-0000-000000301fae";
    let (_temp, mut options, _, backend, ingress) = fixture();
    let (link, outbound, _owned) =
        Box::pin(link::Runtime::fixture_history_attached("holder-store")).await;
    let (remote_host, name) = link.history_peer().unwrap();
    let named = format!("{name}::afe7cc");
    options.identity.backend_host_id = "fixture-attached".into();
    options.identity.zynk_instance_id = "attached-store".into();
    options.config.instance = "attached-store".into();
    let mut copy = message();
    copy.origin_backend_host_id.clone_from(&remote_host);
    copy.origin_zynk_instance_id = name.into();
    copy.source.backend_host_id = remote_host;
    copy.source.endpoint_id = REMOTE.into();
    let source = fixture_sender_from_key(copy.source.clone(), Some("pi"));
    copy.from = source.party().clone();
    copy.source_identity = source.identity().clone();
    copy.target.backend_host_id = options.identity.backend_host_id.clone();
    copy.target.endpoint_id = LOCAL.into();
    copy.to = copy.target.party(Some("pi".into()));
    copy.destination_zynk_instance_id = Some(options.identity.zynk_instance_id.clone());
    let canonical = copy.source.address();
    let mut daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let service = Arc::get_mut(&mut daemon.service).unwrap();
    service.link = Some(link.clone());
    let sent = service
        .engine
        .receive_peer(AdmittedPeer::fixture(copy))
        .await
        .unwrap();
    assert_eq!(sent["delivery_status"], "submitted");
    let mut reader = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let conv = sent["conversation_id"].as_str().unwrap();

    for (label, live_shadow) in [
        (Some("reviewer"), false),
        (Some(named.as_str()), false),
        (Some(named.as_str()), true),
        (Some(name), false),
        (None, false),
    ] {
        *backend.history_labels.lock().unwrap() =
            label.map(|label| [(LOCAL.into(), label.into())].into());
        *backend.literal.lock().unwrap() =
            live_shadow.then(|| (named.clone(), vec![format!("fixture-attached/rex/{LOCAL}")]));
        let mut thread = history::thread(&mut reader, "fixture", conv).await.unwrap();
        let mut inbox = history::inbox(&mut reader, "fixture", Some("pi"), None, 20)
            .await
            .unwrap();
        for messages in [&mut thread.messages, &mut inbox.messages] {
            let mut view = Box::pin(service.label_history(
                messages.as_mut().unwrap(),
                true,
                RexAdapter::deadline(),
            ));
            let first = poll_fn(|cx| Poll::Ready(view.as_mut().poll(cx))).await;
            assert!(first.is_ready(), "history waited on a live peer roster");
        }
        let token = if live_shadow { &canonical } else { &named };
        for view in [thread.to_human(), inbox.to_human()] {
            assert!(view.contains(&format!("pi {token}")), "{view}");
            if token == &named {
                assert!(!view.contains(&canonical), "{view}");
            }
        }
    }

    let unproved = format!("unproved-host/rex/{REMOTE}");
    let mut unknown = history::thread(&mut reader, "fixture", conv).await.unwrap();
    let messages = unknown.messages.as_mut().unwrap();
    for target in messages
        .iter_mut()
        .flat_map(crate::store::history::ThreadMessage::targets_mut)
    {
        if target.block == REMOTE {
            target.host = "unproved-host".into();
            target.address.clone_from(&unproved);
        }
    }
    service
        .label_history(messages, true, RexAdapter::deadline())
        .await;
    assert!(unknown.to_human().contains(&format!("pi {unproved}")));
    assert!(!unknown.to_human().contains(&named));
    reader.close().await.unwrap();
    assert!(poll_fn(|cx| Poll::Ready(outbound.listener.poll_accept(cx)))
        .await
        .is_pending());
}

#[tokio::test]
async fn v8_history_keeps_the_exact_label_with_short6_after_expiry_and_outage() {
    use crate::{
        authority::fixture_sender_from_key,
        bridge::{wire, AdmittedPeer},
        core::{
            frame::{read_frame_async, write_frame_async},
            presentation::{PanePresentation, Roster, RosterPane},
        },
        store::{history, writer::peer::tests::message},
    };

    const REMOTE: &str = "block:00000000-0000-0000-0000-0000008829b3";
    const LOCAL: &str = "block:00000000-0000-0000-0000-000000301fae";
    const RETAINED: &str = "claude t7-reviewer (macmini::8829b3)";
    let (_temp, mut options, _, backend, ingress) = fixture();
    let (link, outbound, _owned) =
        Box::pin(link::Runtime::fixture_history_attached("macmini")).await;
    let (remote_host, _) = link.history_peer().unwrap();
    options.identity.backend_host_id = "fixture-attached".into();
    options.identity.zynk_instance_id = "attached-store".into();
    options.config.instance = "attached-store".into();
    let mut copy = message();
    copy.origin_backend_host_id.clone_from(&remote_host);
    copy.origin_zynk_instance_id = "macmini".into();
    copy.source.backend_host_id = remote_host;
    copy.source.endpoint_id = REMOTE.into();
    let source = fixture_sender_from_key(copy.source.clone(), Some("claude"));
    copy.from = source.party().clone();
    copy.source_identity = source.identity().clone();
    copy.target.backend_host_id = options.identity.backend_host_id.clone();
    copy.target.endpoint_id = LOCAL.into();
    copy.to = copy.target.party(Some("pi".into()));
    copy.destination_zynk_instance_id = Some(options.identity.zynk_instance_id.clone());
    let mut daemon = Daemon::open(options.clone(), backend, ingress)
        .await
        .unwrap();
    let service = Arc::get_mut(&mut daemon.service).unwrap();
    service.link = Some(link.clone());
    let sent = service
        .engine
        .receive_peer(AdmittedPeer::fixture(copy))
        .await
        .unwrap();
    assert_eq!(sent["delivery_status"], "submitted");
    let mut reader = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let thread = history::thread(
        &mut reader,
        "fixture",
        sent["conversation_id"].as_str().unwrap(),
    )
    .await
    .unwrap();
    let inbox = history::inbox(&mut reader, "fixture", Some("pi"), None, 20)
        .await
        .unwrap();
    reader.close().await.unwrap();

    let peer = async {
        let (mut stream, _) = outbound.listener.accept().await.unwrap();
        let hello = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        let wire::Request::Hello(hello) = wire::decode(&hello, wire::REQUEST_LIMIT).unwrap() else {
            panic!("expected checked Hello")
        };
        let hello = wire::Response::Hello(wire::Hello {
            from: hello.to,
            to: hello.from,
            carrier: hello.carrier,
            role: wire::Role::Holder,
        });
        write_frame_async(
            &mut stream,
            &wire::encode(&hello, wire::REPLY_LIMIT).unwrap(),
            wire::REPLY_LIMIT,
        )
        .await
        .unwrap();
        let roster = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        assert!(matches!(
            wire::decode(&roster, wire::REQUEST_LIMIT).unwrap(),
            wire::Request::Roster { blocks: None }
        ));
        let response = wire::Response::Roster(Roster {
            panes: vec![RosterPane {
                kind: "claude".into(),
                pane: PanePresentation {
                    block: REMOTE.into(),
                    label: Some("t7-reviewer".into()),
                    suffix: Some("08829b3".into()),
                },
            }],
            unavailable: vec![],
        });
        write_frame_async(
            &mut stream,
            &wire::encode(&response, wire::ROSTER_REPLY_LIMIT).unwrap(),
            wire::ROSTER_REPLY_LIMIT,
        )
        .await
        .unwrap();
    };
    let (roster, ()) = tokio::join!(link.roster(RexAdapter::deadline()), peer);
    roster.unwrap();
    tokio::time::pause();
    for (phase, expected) in [
        ("fresh", "claude t7-reviewer (macmini::08829b3)"),
        ("expired", RETAINED),
        ("down", RETAINED),
    ] {
        if phase == "expired" {
            tokio::time::advance(Duration::from_secs(301)).await;
        }
        let mut thread = thread.clone();
        let mut inbox = inbox.clone();
        for messages in [&mut thread.messages, &mut inbox.messages] {
            service
                .label_history(messages.as_mut().unwrap(), true, RexAdapter::deadline())
                .await;
        }
        for result in [thread.to_human(), inbox.to_human()] {
            assert!(result.contains(expected), "{phase}: {result}");
        }
        if phase == "expired" {
            // Removing the owned listener deactivates history freshness without a roster call.
            let path = outbound.listener.local_addr().unwrap();
            std::fs::remove_file(path.as_pathname().unwrap()).unwrap();
            assert!(link.history_peer().is_none());
        }
    }
}

#[tokio::test]
async fn presentation_r2_down_link_history_never_waits_for_the_holder() {
    use crate::{
        authority::fixture_sender_from_key,
        bridge::AdmittedPeer,
        store::{history, writer::peer::tests::message},
    };
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };
    const REMOTE: &str = "block:00000000-0000-0000-0000-000000afe7cc";
    const LOCAL: &str = "block:00000000-0000-0000-0000-000000301fae";
    let (_temp, mut options, _, backend, ingress) = fixture();
    let (link, carrier) = Box::pin(link::Runtime::fixture_destroyed_holder()).await;
    let mut copy = message();
    copy.source.endpoint_id = REMOTE.into();
    let source = fixture_sender_from_key(copy.source.clone(), Some("pi"));
    copy.from = source.party().clone();
    copy.source_identity = source.identity().clone();
    copy.target.endpoint_id = LOCAL.into();
    copy.to = copy.target.party(Some("pi".into()));
    copy.destination_zynk_instance_id = Some("link-fixture".into());
    options.identity.zynk_instance_id = "link-fixture".into();
    options.config.instance = "link-fixture".into();
    *backend.history_labels.lock().unwrap() = Some([(LOCAL.into(), "reviewer".into())].into());
    let mut daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let service = Arc::get_mut(&mut daemon.service).unwrap();
    let remote_host = copy.source.backend_host_id.clone();
    let canonical = copy.from.pane.clone().unwrap();
    let named = format!("{}::afe7cc", link.peer_name());
    link.fixture_display_peer(&remote_host);
    service.link = Some(link.clone());
    let sent = service
        .engine
        .receive_peer(AdmittedPeer::fixture(copy))
        .await
        .unwrap();
    assert_eq!(sent["delivery_status"], "submitted");
    let mut reader = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let conv = sent["conversation_id"].as_str().unwrap();
    let mut thread = history::thread(&mut reader, "fixture", conv).await.unwrap();
    let mut inbox = history::inbox(&mut reader, "fixture", Some("pi"), None, 20)
        .await
        .unwrap();
    reader.close().await.unwrap();

    let held = link.fixture_hold_holder().await;
    for messages in [&mut thread.messages, &mut inbox.messages] {
        let mut view = Box::pin(service.label_history(
            messages.as_mut().unwrap(),
            true,
            RexAdapter::deadline(),
        ));
        let first = poll_fn(|cx| Poll::Ready(view.as_mut().poll(cx))).await;
        assert!(first.is_ready(), "history waited for the down holder");
    }
    for view in [thread.to_human(), inbox.to_human()] {
        assert!(view.contains(&format!("pi {named}")), "{view}");
        assert!(!view.contains(&canonical), "{view}");
    }
    assert_eq!(backend.writes.lock().unwrap().len(), 1);
    assert!(!carrier.path().join("cold-forward").exists());
    drop(held);
    std::fs::write(carrier.path().join("release-absence"), b"").unwrap();
    link.close(RexAdapter::deadline()).await.unwrap();
}

#[tokio::test]
async fn g3m_02_failed_attached_preflight_skips_history_rosters() {
    use crate::{
        authority::fixture_sender_from_key,
        bridge::{addressing::Qualifier, wire, AdmittedPeer},
        core::frame::{read_frame_async, write_frame_async},
        store::{history, writer::peer::tests::message},
    };
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };
    use tokio::io::AsyncReadExt;

    const REMOTE: &str = "block:00000000-0000-0000-0000-000000afe7cc";
    const LOCAL: &str = "block:00000000-0000-0000-0000-000000301fae";
    let (_temp, mut options, _, backend, ingress) = fixture();
    let (link, outbound, _owned) =
        Box::pin(link::Runtime::fixture_history_attached("holder-store")).await;
    let (remote_host, name) = link.history_peer().unwrap();
    options.identity.backend_host_id = "fixture-attached".into();
    options.identity.zynk_instance_id = "attached-store".into();
    options.config.instance = "attached-store".into();
    let mut copy = message();
    copy.origin_backend_host_id = remote_host.clone();
    copy.origin_zynk_instance_id = name.into();
    copy.source.backend_host_id = remote_host;
    copy.source.endpoint_id = REMOTE.into();
    let source = fixture_sender_from_key(copy.source.clone(), Some("pi"));
    copy.from = source.party().clone();
    copy.source_identity = source.identity().clone();
    copy.target.backend_host_id = options.identity.backend_host_id.clone();
    copy.target.endpoint_id = LOCAL.into();
    copy.to = copy.target.party(Some("pi".into()));
    copy.destination_zynk_instance_id = Some(options.identity.zynk_instance_id.clone());
    let canonical = copy.source.address();
    *backend.history_labels.lock().unwrap() = Some([(LOCAL.into(), "reviewer".into())].into());
    let mut daemon = Daemon::open(options.clone(), backend.clone(), ingress)
        .await
        .unwrap();
    let service = Arc::get_mut(&mut daemon.service).unwrap();
    service.link = Some(link.clone());
    let sent = service
        .engine
        .receive_peer(AdmittedPeer::fixture(copy))
        .await
        .unwrap();
    assert_eq!(sent["delivery_status"], "submitted");
    let mut reader = crate::store::db::open_query_readonly_at(&options.db)
        .await
        .unwrap();
    let conv = sent["conversation_id"].as_str().unwrap();
    let mut thread = history::thread(&mut reader, "fixture", conv).await.unwrap();
    let mut inbox = history::inbox(&mut reader, "fixture", Some("pi"), None, 20)
        .await
        .unwrap();
    reader.close().await.unwrap();

    let mut origin = Box::pin(link.prepare_outbound(
        Qualifier::Name(name),
        REMOTE.into(),
        Instant::now() + Duration::from_secs(10),
    ));
    let resolve_refusal = async {
        let (mut stream, _) = outbound.listener.accept().await.unwrap();
        let hello = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        let wire::Request::Hello(hello) = wire::decode(&hello, wire::REQUEST_LIMIT).unwrap() else {
            panic!("expected checked Hello first")
        };
        let response = wire::Response::Hello(wire::Hello {
            from: hello.to,
            to: hello.from,
            role: wire::Role::Holder,
            carrier: hello.carrier,
        });
        write_frame_async(
            &mut stream,
            &wire::encode(&response, wire::REPLY_LIMIT).unwrap(),
            wire::REPLY_LIMIT,
        )
        .await
        .unwrap();
        let request = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        assert!(
            matches!(wire::decode(&request, wire::REQUEST_LIMIT).unwrap(),
                wire::Request::Resolve { selector } if selector == REMOTE)
        );
        let refused = wire::Response::Refused(SendError {
            code: "target_not_found".into(),
            message: "there is no matching local Rex terminal".into(),
            context: None,
        });
        write_frame_async(
            &mut stream,
            &wire::encode(&refused, wire::REPLY_LIMIT).unwrap(),
            wire::REPLY_LIMIT,
        )
        .await
        .unwrap();
    };
    tokio::select! {
        biased;
        () = resolve_refusal => {}
        result = &mut origin => panic!("preflight finished before Resolve: {:?}", result.err()),
    }
    let error = origin.await.err().unwrap();
    assert_eq!(error.code, "target_not_found");
    assert_eq!(error.message, format!("no matching Rex terminal on {name}"));
    assert!(
        link.history_peer().is_some(),
        "Resolve refusal cleared the healthy Hello"
    );

    let mut origin = Box::pin(link.prepare_outbound(
        Qualifier::Name(name),
        REMOTE.into(),
        Instant::now() + Duration::from_secs(10),
    ));
    let hold_hello = async {
        let (mut stream, _) = outbound.listener.accept().await.unwrap();
        let hello = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
            .await
            .unwrap();
        assert!(matches!(
            wire::decode::<wire::Request>(&hello, wire::REQUEST_LIMIT).unwrap(),
            wire::Request::Hello(_)
        ));
        stream
    };
    let mut stream = tokio::select! {
        biased;
        stream = hold_hello => stream,
        result = &mut origin => panic!("preflight finished before Hello: {:?}", result.err()),
    };
    // The open daemon has a blocking writer. Pause after the inspection and
    // advance the clock explicitly with Hello outstanding.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    assert_eq!(origin.await.err().unwrap().code, "peer_zynk_unavailable");
    assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
    for messages in [&mut thread.messages, &mut inbox.messages] {
        let mut view = Box::pin(service.label_history(
            messages.as_mut().unwrap(),
            true,
            RexAdapter::deadline(),
        ));
        let first = poll_fn(|cx| Poll::Ready(view.as_mut().poll(cx))).await;
        assert!(
            first.is_ready(),
            "history attempted a roster after the failed peer Hello"
        );
    }
    let named = format!("{name}::afe7cc");
    for view in [thread.to_human(), inbox.to_human()] {
        assert!(view.contains(&format!("pi {named}")), "{view}");
        assert!(!view.contains(&canonical), "{view}");
    }
    assert!(poll_fn(|cx| Poll::Ready(outbound.listener.poll_accept(cx)))
        .await
        .is_pending());
    assert_eq!(backend.writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn carrier_loss_local_send_and_reply_work_with_the_holder_down() {
    local_work_during_carrier_loss(false).await;
}

#[tokio::test]
async fn auto_recovery_slow_background_phase_keeps_foreground_work_available() {
    local_work_during_carrier_loss(true).await;
}

async fn local_work_during_carrier_loss(slow_recovery: bool) {
    use crate::{authority::fixture_sender_from_key, core::endpoint::fixture_key};
    use tokio::time::{sleep, timeout};

    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, mut options, locations, backend, ingress) = fixture();
            let (link, carrier) = if slow_recovery {
                Box::pin(link::Runtime::fixture_slow_recorded_recovery()).await
            } else {
                Box::pin(link::Runtime::fixture_destroyed_holder()).await
            };
            let local_read = link.clone();
            let receipt_path = carrier.path().join("state/rex-link/holder-custody.json");
            let original_receipt = slow_recovery.then(|| std::fs::read(&receipt_path).unwrap());
            options.identity.backend_host_id = "fixture-local".into();
            options.identity.zynk_instance_id = "link-fixture".into();
            options.config.instance = options.identity.zynk_instance_id.clone();
            std::fs::write(&locations.config, "instance = \"link-fixture\"\n").unwrap();
            let mut daemon = Daemon::open(options.clone(), backend.clone(), ingress.clone())
                .await
                .unwrap();
            let service = Arc::get_mut(&mut daemon.service).unwrap();
            service.engine.set_reconciliation_peer(link.clone());
            service.link = Some(link);
            let task = tokio::task::spawn_local(daemon.run());

            let local_key = |id| {
                let mut key = fixture_key(id);
                key.backend_host_id = options.identity.backend_host_id.clone();
                key
            };
            let local_turn = |from, to| {
                *ingress.source.lock().unwrap() =
                    Ok(fixture_sender_from_key(local_key(from), Some("pi")));
                let target = local_key(to);
                *backend.resolve_override.lock().unwrap() = Some(
                    ResolvedTarget::from_backend(target.clone(), target.party(Some("pi".into())))
                        .map_err(error),
                );
            };
            if slow_recovery {
                timeout(link::Runtime::fixture_background_wait(1), async {
                    while !carrier.path().join("budget-read-entered").exists() {
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            }
            let started = Instant::now();
            let (send, reply) = timeout(Duration::from_secs(4), async {
                local_turn("a", "b");
                if slow_recovery {
                    // Uses the same Rex adapter, CLI permits and capability state
                    // as the background proof, unlike the scripted input backend.
                    local_read.fixture_local_read_during_recovery().await;
                }
                let unavailable = value(&cli(&locations, &["status", "--json"]).await);
                assert_eq!(unavailable["rex_links"][0]["available"], false);
                let remote_started = Instant::now();
                let remote =
                    value(&cli(&locations, &["send", "owned-peer::owned", "remote refusal"]).await);
                assert!(
                    remote_started.elapsed() < Duration::from_secs(1),
                    "{remote}"
                );
                assert_eq!(
                    remote["error"]["code"], "backend_host_unreachable",
                    "{remote}"
                );
                assert_eq!(
                    remote["error"]["context"]["effect"], "not_submitted",
                    "{remote}"
                );
                assert!(backend.writes.lock().unwrap().is_empty());
                let send = value(
                    &cli(
                        &locations,
                        &["send", "fixture-local/rex/b", "local during loss"],
                    )
                    .await,
                );
                local_turn("b", "a");
                let reply = value(
                    &cli(
                        &locations,
                        &["reply", "fixture-local/rex/a", "local reply during loss"],
                    )
                    .await,
                );
                (send, reply)
            })
            .await
            .expect("foreground work waited for a background recovery phase");
            eprintln!(
                "foreground during recovery: slow={slow_recovery}, elapsed_us={}",
                started.elapsed().as_micros()
            );
            assert_eq!(send["delivery_status"], "submitted");
            assert_eq!(reply["delivery_status"], "submitted");
            assert!(!carrier.path().join("cold-forward").exists());
            let calls = backend.writes.lock().unwrap().clone();
            assert_eq!(calls.len(), 2);
            for (call, from, to, body) in [
                (&calls[0], "a", "b", "local during loss"),
                (&calls[1], "b", "a", "local reply during loss"),
            ] {
                assert!(call.contains(&format!("from:  pi {from}")), "{call}");
                assert!(call.contains(&format!("to:    pi {to}")), "{call}");
                assert!(call.ends_with(body), "{call}");
            }
            let mut db = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
                "SELECT id, body, derived_parent_id FROM messages ORDER BY conversation_seq",
            )
            .fetch_all(&mut db)
            .await
            .unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].0, send["message_id"].as_str().unwrap());
            assert_eq!(rows[0].1, "local during loss");
            assert_eq!(rows[1].0, reply["message_id"].as_str().unwrap());
            assert_eq!(rows[1].1, "local reply during loss");
            assert_eq!(rows[1].2.as_deref(), Some(rows[0].0.as_str()));
            let intents: i64 = sqlx::query_scalar("SELECT count(*) FROM v4_origin_intents")
                .fetch_one(&mut db)
                .await
                .unwrap();
            assert_eq!(intents, 0);
            db.close().await.unwrap();
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            std::fs::write(carrier.path().join("release-absence"), b"").unwrap();
            let stopped = task.await.unwrap();
            if slow_recovery {
                // Stop interrupts before exact removal. CAR-01 keeps the
                // receipt rather than claiming that a recovery state cleaned up.
                let error = stopped.expect_err("recorded carrier cleanup was unproved");
                assert_eq!(error.code, "backend_host_unreachable", "{error:?}");
                assert_eq!(
                    std::fs::read(&receipt_path).unwrap(),
                    original_receipt.unwrap()
                );
                assert!(!carrier.path().join("destroy-params").exists());
            } else {
                stopped.unwrap();
            }
            assert!(!carrier.path().join("cold-forward").exists());
        })
        .await;
}

async fn stop_with_real_link_writer(role: RexLinkRole) {
    let (temp, mut options, _, backend, ingress) = fixture();
    let holder_dir = temp.path().join("holder");
    let attached_dir = temp.path().join("attached");
    let holder = role == RexLinkRole::Holder;
    let inbound = (if holder { &holder_dir } else { &attached_dir }).join(RexLinkConfig::INBOUND);
    options.config.backend.rex = Some(RexConfig {
        link: Some(RexLinkConfig {
            role,
            label: holder.then(|| "owned-peer".into()),
            peer_instance: "peer-store".into(),
            holder_dir,
            attached_dir,
        }),
    });
    let mut daemon = Daemon::open(options.clone(), backend, ingress)
        .await
        .unwrap();
    let rex = RexAdapter::fixture_cli("/usr/bin/false".into());
    RexIngress::new(rex.clone())
        .attach_writer(daemon.service.engine.writer.clone())
        .unwrap();
    daemon.attach_rex_link(Arc::new(rex)).await.unwrap();
    assert!(inbound.exists());
    assert!(options.socket.exists());
    tokio::time::timeout(
        TARGET_SLOT_LIMIT * 2,
        daemon.run_until(std::future::ready(())),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!inbound.exists());
    assert!(!options.socket.exists());
}

#[tokio::test]
async fn m3_smoke_s3_holder_shutdown_releases_real_writer() {
    stop_with_real_link_writer(RexLinkRole::Holder).await;
}

#[tokio::test]
async fn m3_smoke_s3_attached_shutdown_releases_real_writer() {
    stop_with_real_link_writer(RexLinkRole::Attached).await;
}

#[tokio::test]
async fn m3_last_slice_cli_status_and_db_status_show_migration_11() {
    const CHECKSUM: &str = "e689e0110b476ccc738a1a041dc61dd45b6b49eccf19d20cc26943b5fa14001656a7fa82b54517abb41ca7c88e72cb86";
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let status = value(&cli(&locations, &["status", "--json"]).await);
            let db = value(&cli(&locations, &["db", "status", "--json"]).await);
            for reply in [status, db] {
                assert_eq!(reply["db"]["migration_version"], 11);
                assert_eq!(reply["db"]["migration_checksum"], CHECKSUM);
            }
            let ready = cli(&locations, &["status"]).await;
            backend.online.store(false, Ordering::SeqCst);
            let degraded = cli(&locations, &["status"]).await;
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(ready.code, 0);
            assert_eq!(degraded.code, 1);
            for output in [ready, degraded] {
                assert!(
                    output.stdout.contains("DB migration: 11"),
                    "{}",
                    output.stdout
                );
                assert!(output.stdout.contains(CHECKSUM), "{}", output.stdout);
            }
        })
        .await;
}

#[tokio::test]
async fn m3_g2_w4_w5_cli_literal_collision_precedes_qualified_refusal() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let candidates = vec!["host/rex/live-a".to_string(), "host/rex/live-b".to_string()];
            let mut observed = Vec::new();
            for name in ["peer::owned", "invalid left::owned"] {
                *backend.literal.lock().unwrap() = Some((name.into(), candidates.clone()));
                let got = value(&cli(&locations, &["send", name, "not delivered"]).await);
                observed.push((
                    got["error"]["code"].clone(),
                    got["error"]["context"]["local_addresses"].clone(),
                ));
            }
            *backend.literal.lock().unwrap() = None;
            let invalid = value(
                &cli(
                    &locations,
                    &["send", "invalid left::owned", "not delivered"],
                )
                .await,
            );
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(
                observed,
                vec![("target_ambiguous".into(), serde_json::json!(candidates)); 2]
            );
            assert_eq!(invalid["error"]["code"], "invalid_params");
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn m3_a2_failed_literal_read_does_not_claim_a_recorded_id_never_submitted() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let first = value(&cli(&locations, &["send", "host/rex/b", "owned"]).await);
            assert_eq!(first["delivery_status"], "submitted");
            let id = first["request_id"].as_str().unwrap();
            backend.fail_literal.store(true, Ordering::SeqCst);
            let retry = value(
                &cli(
                    &locations,
                    &["send", "invalid left::owned", "--request-id", id, "owned"],
                )
                .await,
            );
            let new = value(&cli(&locations, &["send", "invalid left::owned", "owned"]).await);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(backend.writes.lock().unwrap().len(), 1);
            assert_eq!(retry["request_id"], id);
            assert_eq!(retry["error"]["code"], "backend_unavailable");
            assert_eq!(retry["error"]["context"]["effect"], "unknown");
            assert_eq!(new["error"]["code"], "backend_unavailable");
            assert_eq!(new["error"]["context"]["effect"], "not_submitted");
        })
        .await;
}

#[tokio::test]
async fn m3_g2_e4b_oversize_submit_wrapper_refuses_before_link_lookup() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let body = "x".repeat(crate::core::MAX_REQUEST_BYTES - 1000);
            let got = value(&cli(&locations, &["send", "peer::owned", &body]).await);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            assert_eq!(got["error"]["code"], "request_too_large");
            assert_eq!(got["error"]["context"]["effect"], "not_submitted");
            assert!(got.get("message_id").is_none());
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
        })
        .await;
}

#[tokio::test]
async fn m3_link_cli_no_pair_records_an_origin_refusal_without_local_resolution() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let writer = daemon.service.engine.writer.clone();
            let task = tokio::task::spawn_local(daemon.run());
            let issued = value(&cli(&locations, &["request-id", "--json"]).await);
            let id = issued["request_id"].as_str().unwrap();
            let args = ["send", "peer::pi", "--request-id", id, "not delivered"];
            let first = value(&cli(&locations, &args).await);
            assert_eq!(first["error"]["code"], "backend_host_unregistered");
            assert_eq!(first["error"]["context"]["effect"], "not_submitted");
            assert!(first["attempt_id"].is_string());
            assert!(first.get("message_id").is_none());
            assert_eq!(value(&cli(&locations, &args).await), first);
            let changed = value(
                &cli(
                    &locations,
                    &["send", "peer::pi", "--request-id", id, "changed"],
                )
                .await,
            );
            assert_eq!(changed["error"]["code"], "request_conflict");
            assert!(backend.writes.lock().unwrap().is_empty());
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            let recorded = writer
                .recorded_request(RequestId::parse(id).unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(recorded.value, first);
            drop(writer);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test]
async fn m3_link_cli_local_backend_outage_has_a_refusal_only_row_for_native_accounts() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, options, locations, backend, ingress) = fixture();
            let daemon = Daemon::open(options, backend.clone(), ingress)
                .await
                .unwrap();
            let writer = daemon.service.engine.writer.clone();
            let task = tokio::task::spawn_local(daemon.run());
            let issued = value(&cli(&locations, &["request-id", "--json"]).await);
            let id = issued["request_id"].as_str().unwrap();
            backend.online.store(false, Ordering::SeqCst);
            let args = ["send", "peer::pi", "--request-id", id, "offline"];
            let first = value(&cli(&locations, &args).await);
            assert_eq!(first["error"]["code"], "backend_unavailable");
            assert!(first.get("message_id").is_none());
            let recorded = writer
                .recorded_request(RequestId::parse(id).unwrap())
                .await
                .unwrap();
            #[cfg(target_os = "linux")]
            {
                assert!(first["attempt_id"].is_string());
                let stored = recorded.unwrap();
                assert!(stored.is_offline_refusal());
                assert_eq!(stored.value, first);
                backend.online.store(true, Ordering::SeqCst);
                assert_eq!(value(&cli(&locations, &args).await), first);
            }
            #[cfg(target_os = "macos")]
            {
                // This is the ordinary Unix test path, not an audited Mach call.
                assert!(recorded.is_none());
                assert!(first.get("attempt_id").is_none());
            }
            assert!(backend.writes.lock().unwrap().is_empty());
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            drop(writer);
            assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
        })
        .await;
}

#[tokio::test]
async fn m3_link_daemon_refuses_peer_on_the_local_cli_socket_before_binding() {
    let (_temp, mut options, _, backend, ingress) = fixture();
    let parent = options.socket.parent().unwrap().to_owned();
    options.socket = parent.join(RexLinkConfig::INBOUND);
    options.config.backend.rex = Some(RexConfig {
        link: Some(RexLinkConfig {
            role: RexLinkRole::Attached,
            label: None,
            peer_instance: "peer-store".into(),
            holder_dir: parent.join("holder"),
            attached_dir: parent,
        }),
    });
    let result = Daemon::open(options.clone(), backend, ingress).await;
    assert!(matches!(result, Err(error) if error.code == "config_invalid"));
    assert!(!options.socket.exists());
    assert!(!options.db.exists());
}

#[tokio::test]
async fn m3_link_daemon_binds_only_the_opt_in_separate_listener() {
    let (temp, mut options, _, backend, ingress) = fixture();
    let parent = temp.path().join("peer");
    let path = parent.join(RexLinkConfig::INBOUND);
    options.config.backend.rex = Some(RexConfig {
        link: Some(RexLinkConfig {
            role: RexLinkRole::Attached,
            label: None,
            peer_instance: "peer-store".into(),
            holder_dir: parent.join("holder"),
            attached_dir: parent.clone(),
        }),
    });
    let mut daemon = Daemon::open(options.clone(), backend, ingress)
        .await
        .unwrap();
    assert!(!path.exists());
    daemon
        .attach_rex_link(Arc::new(RexAdapter::new()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::symlink_metadata(&path).unwrap().mode() & 0o7777,
        0o600
    );
    assert_eq!(
        std::fs::symlink_metadata(parent).unwrap().mode() & 0o7777,
        0o700
    );
    assert!(options.socket.exists());
    drop(daemon);
    assert!(!path.exists());
    assert!(!options.socket.exists());
}
