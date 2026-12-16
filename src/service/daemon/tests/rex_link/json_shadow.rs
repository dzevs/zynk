use super::*;
use crate::{
    adapters::rex::read_tests::Fixture,
    authority::fixture_sender_from_key,
    bridge::{wire, AdmittedPeer},
    core::{
        frame::{read_frame_async, write_frame_async},
        presentation::{canonical, PanePresentation, Roster, RosterPane},
    },
    store::writer::peer::tests::message,
};

const LOCAL: &str = "block:00000000-0000-0000-0000-000000000010";
const LOCAL_HOST: &str = "fixture-attached";
const REMOTE: &str = "block:00000000-0000-0000-0000-0000008829b3";
const SHORT: &str = "macmini::8829b3";

async fn shadow_views(live: bool, json: bool) -> [String; 3] {
    let full_literal = format!("macmini::{REMOTE}");
    let rex = Fixture::with_address_literals(LOCAL_HOST, &[&full_literal, SHORT], live).await;
    let (_temp, mut options, locations, _, ingress) = fixture();
    let (link, outbound, _owned) =
        Box::pin(link::Runtime::fixture_history_attached("macmini")).await;
    let (remote_host, _) = link.history_peer().unwrap();
    options.identity.backend_host_id = LOCAL_HOST.into();
    options.identity.zynk_instance_id = "attached-store".into();
    options.config.instance = "attached-store".into();
    std::fs::write(&locations.config, "instance = \"attached-store\"\n").unwrap();
    let mut copy = message();
    copy.origin_backend_host_id.clone_from(&remote_host);
    copy.origin_zynk_instance_id = "macmini".into();
    copy.source.backend_host_id = remote_host;
    copy.source.endpoint_id = REMOTE.into();
    copy.message_id = "msg_0000000000000001".into();
    copy.created_at = "2026-12-16T00:00:00Z".into();
    let remote = fixture_sender_from_key(copy.source.clone(), Some("pi"));
    copy.from = remote.party().clone();
    copy.source_identity = remote.identity().clone();
    let target = rex.adapter.resolve(LOCAL).await.unwrap();
    copy.target = target.key().clone();
    copy.to = target.party().clone();
    copy.destination_zynk_instance_id = Some(options.identity.zynk_instance_id.clone());
    *ingress.source.lock().unwrap() = Ok(fixture_sender_from_key(target.key().clone(), Some("pi")));

    let mut admitted = AdmittedPeer::fixture(copy);
    admitted.target = target;
    let mut daemon = Daemon::open(options.clone(), Arc::new(rex.adapter.clone()), ingress)
        .await
        .unwrap();
    let service = Arc::get_mut(&mut daemon.service).unwrap();
    service.link = Some(link);
    let sent = service.engine.receive_peer(admitted).await.unwrap();
    assert_eq!(sent["delivery_status"], "submitted", "{sent}");
    let conversation = sent["conversation_id"].as_str().unwrap();

    let peer = tokio::spawn(async move {
        loop {
            let (mut stream, _) = outbound.listener.accept().await.unwrap();
            let frame = read_frame_async(&mut stream, wire::REQUEST_LIMIT)
                .await
                .unwrap();
            let wire::Request::Hello(hello) = wire::decode(&frame, wire::REQUEST_LIMIT).unwrap()
            else {
                panic!("expected checked Hello");
            };
            let reply = wire::Response::Hello(wire::Hello {
                from: hello.to,
                to: hello.from,
                carrier: hello.carrier,
                role: wire::Role::Holder,
            });
            write_frame_async(
                &mut stream,
                &wire::encode(&reply, wire::REPLY_LIMIT).unwrap(),
                wire::REPLY_LIMIT,
            )
            .await
            .unwrap();
            let Ok(frame) = read_frame_async(&mut stream, wire::REQUEST_LIMIT).await else {
                continue;
            };
            assert!(matches!(
                wire::decode(&frame, wire::REQUEST_LIMIT).unwrap(),
                wire::Request::Roster { blocks: None }
            ));
            let reply = wire::Response::Roster(Roster {
                panes: vec![RosterPane {
                    pane: PanePresentation {
                        block: REMOTE.into(),
                        label: None,
                        suffix: Some("8829b3".into()),
                    },
                    kind: "pi".into(),
                }],
                unavailable: vec![],
            });
            write_frame_async(
                &mut stream,
                &wire::encode(&reply, wire::ROSTER_REPLY_LIMIT).unwrap(),
                wire::ROSTER_REPLY_LIMIT,
            )
            .await
            .unwrap();
        }
    });
    let task = tokio::task::spawn_local(daemon.run());
    let mut views = Vec::new();
    for mut args in [
        vec!["thread", conversation],
        vec!["inbox", "--agent", "pi"],
        vec!["who", "--linked"],
    ] {
        if json {
            args.push("--json");
        }
        let response = cli(&locations, &args).await;
        assert_eq!(response.code, 0, "{args:?}: {response:?}");
        // Substitute only the generated test conversation and temporary socket.
        views.push(
            response
                .stdout
                .replace(conversation, "conv_fixture")
                .replace(options.socket.to_str().unwrap(), "<fixture-socket>"),
        );
    }
    if live {
        let result = cli(
            &locations,
            &["send", SHORT, "--", "must not reach the peer"],
        )
        .await;
        assert_eq!(result.code, 1, "{result:?}");
        let refusal = value(&result);
        assert_eq!(refusal["error"]["code"], "target_ambiguous", "{refusal}");
        assert_eq!(refusal["error"]["context"]["effect"], "not_submitted");
    }
    assert_eq!(cli(&locations, &["server", "stop"]).await.code, 0);
    task.await.unwrap().unwrap();
    peer.abort();
    assert!(peer.await.unwrap_err().is_cancelled());
    rex.close().await;
    views.try_into().unwrap()
}

#[tokio::test]
async fn v8_g3_01_exited_literals_preserve_legacy_json() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let views = Box::pin(shadow_views(false, true)).await;
            for (name, stdout) in ["thread", "inbox", "who-linked"].into_iter().zip(&views) {
                eprintln!("V8-G3-01 {name} {}", serde_json::json!(stdout));
            }
            let [thread, inbox, who] =
                views.map(|stdout| serde_json::from_str::<serde_json::Value>(&stdout).unwrap());
            let address = canonical("fixture-holder", REMOTE);
            assert_eq!(
                [
                    &thread["messages"][0]["from_target"]["address"],
                    &inbox["messages"][0]["from_target"]["address"],
                    &who["remote"]["panes"][0]["pane"],
                ],
                [&serde_json::json!(address); 3],
                "legacy thread, inbox and linked who keep the catalog collision"
            );
        })
        .await;
}

#[tokio::test]
async fn v8_g3_01_human_views_use_live_literal_shadows() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for live in [false, true] {
                let views = Box::pin(shadow_views(live, false)).await;
                let token = if live {
                    canonical("fixture-holder", REMOTE)
                } else {
                    SHORT.into()
                };
                for stdout in views {
                    assert!(stdout.contains(&token), "expected {token}: {stdout}");
                }
            }
        })
        .await;
}
