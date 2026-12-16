use super::*;
use crate::{
    adapters::rex::link::fixture_pair,
    bridge::wire::{self, CarrierIds, Request, Response, Role},
    core::TARGET_SLOT_LIMIT,
};

fn exchange() -> (Context, Scope, PeerMessage) {
    let mut message = crate::store::writer::peer::tests::message();
    message.destination_zynk_instance_id = Some("destination".into());
    let remote = Scope {
        host_id: message.target.backend_host_id.clone(),
        rex_instance_id: message.target.backend_instance_id.clone(),
        zynk_instance_id: "destination".into(),
    };
    let local = Scope {
        host_id: message.source.backend_host_id.clone(),
        rex_instance_id: message.source.backend_instance_id.clone(),
        zynk_instance_id: message.origin_zynk_instance_id.clone(),
    };
    let carrier = CarrierIds {
        session: "session:00000000-0000-0000-0000-000000000001".into(),
        dial: "block:00000000-0000-0000-0000-000000000001".into(),
        listen: "block:00000000-0000-0000-0000-000000000002".into(),
        owner: "client:00000000-0000-0000-0000-000000000001".into(),
    };
    let context = Context {
        local,
        carrier,
        peer_instance: remote.zynk_instance_id.clone(),
        role: Role::Holder,
        independently_observed_rex: Some((remote.host_id.clone(), remote.rex_instance_id.clone())),
    };
    (context, remote, message)
}

async fn receipt_round_trip(
    query: bool,
    result: serde_json::Value,
    mut context: Context,
    mut remote: Scope,
    copy: PeerMessage,
) -> Result<(PeerQuery, ReceivedEffect), PeerFailure> {
    if query {
        // A new carrier connects the same stores after Rex restarted. The
        // recorded endpoints still describe the old generations and anchors.
        context.local.rex_instance_id = "new-origin-rex".into();
        remote.rex_instance_id = "new-target-rex".into();
        context.independently_observed_rex =
            Some((remote.host_id.clone(), remote.rex_instance_id.clone()));
    }
    let (_dir, dial, mut peer) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT;
    let expected = copy.query().unwrap();
    let (readback, ()) = tokio::join!(
        async {
            let origin = OriginExchange::open(dial, context, None, deadline)
                .await
                .unwrap();
            if query {
                origin
                    .query(
                        PeerReconciliation {
                            key: expected.clone(),
                            binding: ReceiptBinding::from(&copy),
                        },
                        deadline,
                    )
                    .await
            } else {
                origin
                    .resolve(copy.target.address(), deadline)
                    .await
                    .unwrap()
                    .submit(copy.clone(), InputEffect::default(), deadline)
                    .await
            }
        },
        async {
            let Request::Hello(hello) = peer.read_request(deadline).await.unwrap() else {
                panic!("expected Hello");
            };
            assert_eq!(hello.to, remote);
            peer.write_response(
                &Response::Hello(wire::Hello {
                    from: hello.to.clone(),
                    to: hello.from.clone(),
                    role: Role::Attached,
                    carrier: hello.carrier,
                }),
                deadline,
            )
            .await
            .unwrap();
            let request = peer.read_request(deadline).await.unwrap();
            let key = if query {
                let Request::Query { key } = request else {
                    panic!("reconciliation must query")
                };
                key
            } else {
                assert!(matches!(request, Request::Resolve { .. }));
                peer.write_response(
                    &Response::Resolved {
                        key: copy.target.clone(),
                        party: Box::new(copy.to.clone()),
                    },
                    deadline,
                )
                .await
                .unwrap();
                let Request::Submit {
                    fingerprint, copy, ..
                } = peer.read_request(deadline).await.unwrap()
                else {
                    panic!("missing Submit")
                };
                wire::check_submit(&copy, &fingerprint, &hello.from, &hello.to).unwrap()
            };
            assert_eq!(key, expected);
            peer.write_response(&Response::Outcome(wire::Receipt { key, result }), deadline)
                .await
                .unwrap();
        },
    );
    readback
}

async fn check_receipt_identities(query: bool) {
    let (context, remote, copy) = exchange();
    let mut value = serde_json::json!({
        "command":copy.command.as_str(), "message_id":copy.message_id,
        "request_id":copy.request_id, "body_hash":copy.body_hash,
        "from":copy.from, "to":copy.to, "target_resolution":"resolved", "next":"one recorded attempt",
    });
    let mut contradictions = Vec::new();
    for refused in [false, true] {
        value["result"] = if refused { "failed" } else { "ok" }.into();
        if refused {
            for field in ["delivery_status", "proof", "submitted_at"] {
                value.as_object_mut().unwrap().remove(field);
            }
            value["error"] = serde_json::json!({
                "code":"agent_blocked", "message":"destination refused", "context":{"effect":"not_submitted"}
            });
        } else {
            value["delivery_status"] = "submitted".into();
            value["proof"] = serde_json::json!({"proof_source":"rex.block.event+send-key"});
            value["submitted_at"] = "2026-12-11T00:00:00Z".into();
        }
        let mut control = value.clone();
        control["to"].as_object_mut().unwrap().remove("terminal_id");
        control["to"]["tab"] = "a changed display label".into();
        let (_, valid) = receipt_round_trip(
            query,
            control,
            context.clone(),
            remote.clone(),
            copy.clone(),
        )
        .await
        .ok()
        .expect("a receipt for the historical endpoints is valid");
        assert!(match valid.disposition {
            PeerEffect::Submitted { .. } => !refused,
            PeerEffect::Refused(error) => refused && error.code == "agent_blocked",
            PeerEffect::Unknown => false,
        });
        for (side, field) in [
            ("to", "endpoint"),
            ("to", "generation"),
            ("from", "endpoint"),
            ("from", "backend"),
            ("to", "terminal_id"),
            ("from", "pane"),
        ] {
            let mut mismatched = value.clone();
            mismatched[side][field] = "different-identity".into();
            let result = receipt_round_trip(
                query,
                mismatched,
                context.clone(),
                remote.clone(),
                copy.clone(),
            )
            .await;
            if !matches!(result, Err(PeerFailure::Unknown)) {
                contradictions.push((refused, side, field));
            }
        }
    }
    assert!(
        contradictions.is_empty(),
        "accepted contradictions: {contradictions:?}"
    );
}

#[tokio::test]
async fn m3_g3_02_submit_receipt_is_bound_to_both_historical_identities() {
    check_receipt_identities(false).await;
}

#[tokio::test]
async fn m3_g3_02_query_receipt_is_bound_across_a_rex_restart() {
    check_receipt_identities(true).await;
}

#[test]
fn m3_g2_w2_peer_backend_failures_are_not_attributed_to_the_origin() {
    let (_, _, copy) = exchange();
    let key = copy.query().unwrap();
    for (code, translated) in [
        ("backend_unavailable", "backend_host_unreachable"),
        ("backend_unsupported", "backend_host_unsupported"),
        ("target_not_found", "target_not_found"),
    ] {
        let original = SendError {
            code: code.into(),
            message: "destination fixture".into(),
            context: Some(serde_json::json!({"effect":"not_submitted"})),
        };
        let before = pre_dispatch_refusal(original.clone());
        let receipt = wire::Receipt {
            key: key.clone(),
            result: serde_json::json!({
                "result":"failed","command":copy.command,"message_id":copy.message_id,
                "request_id":copy.request_id,"body_hash":copy.body_hash,"from":copy.from,"to":copy.to,
                "target_resolution":"resolved","error":original,"next":"destination refused"
            }),
        };
        let Ok((
            _,
            ReceivedEffect {
                disposition: PeerEffect::Refused(after),
                ..
            },
        )) = checked_outcome(key.clone(), &ReceiptBinding::from(&copy), receipt)
        else {
            panic!("a bound refusal was not retained");
        };
        assert_eq!(
            [before.code.as_str(), after.code.as_str()],
            [translated, translated]
        );
        if code != translated {
            for observed in [before, after] {
                assert_eq!(observed.context.unwrap()["peer_code"], code);
            }
        }
    }
}

#[test]
fn m3_g2_e2_peer_refusal_keeps_effect_and_omits_unbounded_details() {
    let error = SendError {
        code: "backend_unavailable".into(),
        message: "owned refusal".into(),
        context: Some(serde_json::json!({"effect":"not_submitted","detail":"x".repeat(128*1024)})),
    };
    assert!(known_refusal(&error));
    let kept = pre_dispatch_refusal(error).context.unwrap();
    assert_eq!(kept["effect"], "not_submitted");
    assert_eq!(kept["details_omitted"], true);
    assert!(kept.get("detail").is_none());
    assert_eq!(kept["peer_code"], "backend_unavailable");
}

#[test]
fn m3_g2_e2_resolved_peer_party_obeys_bounds_and_session_types() {
    let (_, _, copy) = exchange();
    let mut large = copy.to.clone();
    large.cwd = Some("x".repeat(128 * 1024));
    let mut wrong = copy.to.clone();
    wrong.agent_session = Some(serde_json::json!({"value":7}));
    assert!(PeerDestination::checked(copy.target.clone(), copy.to).is_ok());
    assert!([large, wrong]
        .into_iter()
        .all(|party| PeerDestination::checked(copy.target.clone(), party).is_err()));
}

async fn run(lose_reply: bool, expire_resolved: bool) {
    let (context, remote, copy) = exchange();
    let (_dir, dial, mut peer) = fixture_pair(context.carrier.clone()).await;
    let deadline = Instant::now() + TARGET_SLOT_LIMIT * 3;
    let sent = copy.clone();
    let effect = InputEffect::default();
    let (result, ()) = tokio::join!(
        async {
            let origin = OriginExchange::open(dial, context, None, deadline)
                .await
                .expect("checked Hello must reach the declared peer");
            let resolved = origin
                .resolve(sent.target.address(), deadline)
                .await
                .unwrap();
            assert_eq!(resolved.destination().key(), &sent.target);
            assert!(!effect.has_written());
            if expire_resolved {
                tokio::time::sleep(TARGET_SLOT_LIMIT + std::time::Duration::from_millis(1)).await;
            }
            resolved.submit(sent, effect.clone(), deadline).await
        },
        async {
            let Request::Hello(hello) = peer.read_request(deadline).await.unwrap() else {
                panic!("expected checked Hello first")
            };
            assert_eq!(hello.to, remote);
            peer.write_response(
                &Response::Hello(wire::Hello {
                    from: hello.to.clone(),
                    to: hello.from.clone(),
                    role: Role::Attached,
                    carrier: hello.carrier,
                }),
                deadline,
            )
            .await
            .unwrap();
            assert!(matches!(
                peer.read_request(deadline).await.unwrap(),
                Request::Resolve { .. }
            ));
            peer.write_response(
                &Response::Resolved {
                    key: copy.target.clone(),
                    party: Box::new(copy.to.clone()),
                },
                deadline,
            )
            .await
            .unwrap();
            let request = peer.read_request(deadline).await;
            if expire_resolved {
                assert!(
                    request.is_err(),
                    "expired Resolve sent a new request: {request:?}"
                );
                return;
            }
            let Request::Submit {
                remaining_ms,
                fingerprint,
                copy: frame,
                ..
            } = request.unwrap()
            else {
                panic!("expected a single submit on the resolved stream")
            };
            assert!(remaining_ms > 0 && u128::from(remaining_ms) <= TARGET_SLOT_LIMIT.as_millis());
            let key = wire::check_submit(&frame, &fingerprint, &hello.from, &hello.to).unwrap();
            if !lose_reply {
                let result = serde_json::json!({
                    "result":"ok",
                    "command":copy.command.as_str(),
                    "message_id":copy.message_id,
                    "request_id":copy.request_id,
                    "body_hash":copy.body_hash,
                    "from":copy.from,
                    "to":copy.to,
                    "delivery_status":"submitted",
                    "target_resolution":"resolved",
                    "proof":{"proof_source":"rex.block.event+send-key"},
                    "submitted_at":"2026-12-11T00:00:00Z",
                    "next":"fixture attests one destination attempt"
                });
                peer.write_response(&Response::Outcome(wire::Receipt { key, result }), deadline)
                    .await
                    .unwrap();
            }
            drop(peer);
        },
    );
    if expire_resolved {
        assert!(!effect.has_written());
        assert!(
            matches!(result, Err(PeerFailure::BeforeDispatch(err)) if err.code == "deadline_exceeded")
        );
        return;
    }
    assert!(effect.has_written());
    if lose_reply {
        assert!(matches!(result, Err(PeerFailure::Unknown)));
    } else {
        let expected = copy.query().unwrap();
        assert!(matches!(result, Ok((key,receipt)) if key==expected
            && matches!(receipt.disposition,PeerEffect::Submitted { .. })));
    }
}

#[tokio::test]
async fn m3_origin_wire_uses_the_checked_resolve_stream_and_accepts_only_a_bound_receipt() {
    run(false, false).await;
}

#[tokio::test]
async fn m3_origin_wire_missing_reply_after_submit_is_unknown() {
    run(true, false).await;
}

#[tokio::test(start_paused = true)]
async fn m3_a4_expired_resolve_refuses_without_writing_submit() {
    run(false, true).await;
}
