use super::*;

#[test]
fn pane_identity_peer_revision_two_rejects_revision_one() {
    let bytes = encode(
        &Request::Resolve {
            selector: "agent".into(),
        },
        REQUEST_LIMIT,
    )
    .unwrap();
    let mut envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(envelope["revision"], 3);
    envelope["revision"] = 1.into();
    assert_eq!(
        decode::<Request>(&serde_json::to_vec(&envelope).unwrap(), REQUEST_LIMIT)
            .unwrap_err()
            .code,
        "protocol_mismatch"
    );
}

fn fixture() -> (Scope, Scope, CarrierIds) {
    let scope = |name: &str| Scope {
        host_id: format!("{name}-host"),
        rex_instance_id: format!("{name}-run"),
        zynk_instance_id: format!("{name}-store"),
    };
    (
        scope("local"),
        scope("peer"),
        CarrierIds {
            session: "session:00000000-0000-0000-0000-000000000001".into(),
            dial: "block:00000000-0000-0000-0000-000000000001".into(),
            listen: "block:00000000-0000-0000-0000-000000000002".into(),
            owner: "client:00000000-0000-0000-0000-000000000001".into(),
        },
    )
}

#[test]
fn m3_g2_w1_foreign_cli_and_unknown_frame_kind_are_protocol_mismatches() {
    let cli = crate::core::protocol::Request {
        protocol: crate::core::protocol::PROTOCOL.into(),
        major: crate::core::protocol::MAJOR,
        instance: "owned".into(),
        namespace: "/owned/api.sock".into(),
        method: crate::core::protocol::Method::Status,
    };
    let foreign = serde_json::to_vec(&cli).unwrap();
    let unknown = serde_json::to_vec(&serde_json::json!({
        "app":APP,"protocol":PROTOCOL,"revision":REVISION,
        "data":{"method":"replay","params":{}}
    }))
    .unwrap();
    let invalid = serde_json::to_vec(&serde_json::json!({
        "app":APP,"protocol":PROTOCOL,"revision":REVISION,
        "data":{"method":"submit","params":{}}
    }))
    .unwrap();
    let codes = [foreign, unknown, invalid]
        .map(|bytes| decode::<Request>(&bytes, REQUEST_LIMIT).unwrap_err().code);
    assert_eq!(
        codes,
        [
            "protocol_mismatch",
            "protocol_mismatch",
            "peer_record_invalid"
        ]
    );
}

#[test]
fn m3_a3_foreign_and_unknown_responses_are_protocol_mismatches() {
    use serde_json::json;
    let cli = crate::core::protocol::Response::for_exchange(
        "owned",
        "/owned/api.sock",
        json!({"result":"ok","command":"zynk status"}),
    );
    let foreign = serde_json::to_vec(&cli).unwrap();
    let frame = |method| {
        serde_json::to_vec(&json!({
            "app":APP,"protocol":PROTOCOL,"revision":REVISION,
            "data":{"method":method,"data":{}}
        }))
        .unwrap()
    };
    assert_eq!(
        [foreign, frame("future_response"), frame("outcome")].map(|bytes| decode::<Response>(
            &bytes,
            REPLY_LIMIT
        )
        .unwrap_err()
        .code),
        [
            "protocol_mismatch",
            "protocol_mismatch",
            "peer_record_invalid"
        ]
    );
}

#[test]
fn m3_peer_wire_app_protocol_revision_take_precedence_over_payload() {
    for (key, value) in [
        ("app", serde_json::json!("rex")),
        ("protocol", serde_json::json!("zynk.v4.cli")),
        ("revision", serde_json::json!(1)),
    ] {
        let mut frame =
            serde_json::json!({"app":APP,"protocol":PROTOCOL,"revision":REVISION,"data":4});
        frame[key] = value;
        assert_eq!(
            decode::<Request>(&serde_json::to_vec(&frame).unwrap(), REQUEST_LIMIT)
                .unwrap_err()
                .code,
            "protocol_mismatch"
        );
    }
    let (local, peer, carrier) = fixture();
    let hello = Hello {
        from: peer,
        to: local,
        role: Role::Holder,
        carrier,
    };
    let frame = Request::Hello(hello.clone());
    let bytes = encode(&frame, REQUEST_LIMIT).unwrap();
    assert!(
        matches!(decode::<Request>(&bytes, bytes.len()).unwrap(), Request::Hello(decoded) if decoded == hello)
    );
    assert_eq!(
        decode::<Request>(&bytes, bytes.len() - 1).unwrap_err().code,
        "peer_record_invalid"
    );
    assert_eq!(
        encode(&frame, bytes.len() - 1).unwrap_err().code,
        "peer_record_invalid"
    );
}

#[test]
fn m3_peer_wire_hello_checks_both_scopes_role_and_exact_carrier() {
    let (local, peer, carrier) = fixture();
    let hello = Hello {
        from: peer.clone(),
        to: local.clone(),
        role: Role::Holder,
        carrier: carrier.clone(),
    };
    let expect = ExpectedHello {
        local: &local,
        peer_instance: &peer.zynk_instance_id,
        independently_observed_rex: Some((&peer.host_id, &peer.rex_instance_id)),
        carrier: &carrier,
        role: Role::Holder,
    };
    for bad in 0..8 {
        let mut altered = hello.clone();
        match bad {
            0 => altered.to.host_id.push('x'),
            1 => altered.to.rex_instance_id.push('x'),
            2 => altered.to.zynk_instance_id.push('x'),
            3 => altered.from.host_id.push('x'),
            4 => altered.from.rex_instance_id.push('x'),
            5 => altered.from.zynk_instance_id.push('x'),
            6 => altered.carrier.owner.push('x'),
            _ => altered.role = Role::Attached,
        }
        assert_eq!(
            check_hello(altered, expect).unwrap_err().code,
            "protocol_mismatch"
        );
    }
    let checked = check_hello(hello.clone(), expect).unwrap();
    assert_eq!(checked.peer, peer);
    assert!(checked.peer_rex_scope_verified);
    let announced = check_hello(
        hello,
        ExpectedHello {
            independently_observed_rex: None,
            ..expect
        },
    )
    .unwrap();
    assert_eq!(announced.peer, peer);
    assert!(!announced.peer_rex_scope_verified);
}

#[tokio::test(start_paused = true)]
async fn m3_peer_wire_receiver_clamps_from_its_earlier_anchor_not_arrival() {
    let origin_budget = Duration::from_secs(3);
    let anchor = Instant::now();
    tokio::time::advance(Duration::from_millis(600)).await;
    let received = Instant::now();
    let d = destination_deadline(anchor, received, origin_budget).unwrap();
    assert_eq!(d, anchor + origin_budget);
    assert!(d < received + origin_budget);
    let bounded = destination_deadline(anchor, received, Duration::from_secs(60)).unwrap();
    assert_eq!(bounded, anchor + TARGET_SLOT_LIMIT);
    tokio::time::advance(Duration::from_secs(6)).await;
    assert!(destination_deadline(anchor, Instant::now(), Duration::from_secs(1)).is_none());
}

#[test]
fn m3_peer_exchange_requires_hello_binds_a_single_action_and_never_reopens() {
    let (local, peer, carrier) = fixture();
    let hello = Request::Hello(Hello {
        from: peer,
        to: local,
        role: Role::Holder,
        carrier,
    });
    let resolve = Request::Resolve {
        selector: "pi".into(),
    };
    let copy = crate::store::writer::peer::tests::message();
    let query = Request::Query {
        key: copy.query().unwrap(),
    };
    let submit = Request::Submit {
        remaining_ms: 500,
        fingerprint: copy.fingerprint().unwrap(),
        copy: Box::new(copy),
        presentation: None,
    };
    assert_eq!(
        Phase::First.advance(&query).unwrap_err().code,
        "protocol_mismatch"
    );
    assert_eq!(
        Phase::First.advance(&submit).unwrap_err().code,
        "protocol_mismatch"
    );
    let ready = Phase::First.advance(&hello).unwrap();
    assert_eq!(ready, Phase::Ready);
    assert!(ready.advance(&hello).is_err());
    assert_eq!(ready.advance(&query).unwrap(), Phase::Finished);
    let resolved = ready.advance(&resolve).unwrap();
    assert!(resolved.advance(&query).is_err());
    assert!(resolved.advance(&resolve).is_err());
    let finished = resolved.advance(&submit).unwrap();
    // Finished is terminal. The receiver returns and closes the stream;
    // it does not parse extra requests or send another refusal.
    assert_eq!(finished, Phase::Finished);
}

#[test]
fn m3_peer_exchange_copy_scope_checks_announced_source_generation_and_destination_store() {
    let mut copy = crate::store::writer::peer::tests::message();
    copy.destination_zynk_instance_id = Some("dest-store".into());
    let source = Scope {
        host_id: copy.origin_backend_host_id.clone(),
        rex_instance_id: copy.source.backend_instance_id.clone(),
        zynk_instance_id: copy.origin_zynk_instance_id.clone(),
    };
    let target = Scope {
        host_id: copy.target.backend_host_id.clone(),
        rex_instance_id: copy.target.backend_instance_id.clone(),
        zynk_instance_id: "dest-store".into(),
    };
    check_copy_scope(&copy, &source, &target).unwrap();
    for field in 0..5 {
        let mut bad = copy.clone();
        match field {
            0 => bad.source.backend_instance_id.push('x'),
            1 => bad.origin_zynk_instance_id.push('x'),
            2 => bad.target.backend_instance_id.push('x'),
            3 => bad.destination_zynk_instance_id = None,
            _ => bad.from.host = Some("forged-host".into()),
        }
        assert_eq!(
            check_copy_scope(&bad, &source, &target).unwrap_err().code,
            "peer_record_invalid"
        );
    }
}

#[test]
fn m3_wire_submit_binds_the_entire_copy_to_the_announced_fingerprint() {
    let mut copy = crate::store::writer::peer::tests::message();
    copy.destination_zynk_instance_id = Some("dest-store".into());
    let origin = Scope {
        host_id: copy.source.backend_host_id.clone(),
        rex_instance_id: copy.source.backend_instance_id.clone(),
        zynk_instance_id: copy.origin_zynk_instance_id.clone(),
    };
    let target = Scope {
        host_id: copy.target.backend_host_id.clone(),
        rex_instance_id: copy.target.backend_instance_id.clone(),
        zynk_instance_id: "dest-store".into(),
    };
    let original = copy.query().unwrap();
    assert_eq!(
        check_submit(&copy, &original.fingerprint, &origin, &target).unwrap(),
        original,
    );
    let mut changed = copy;
    changed.body.push_str(" changed");
    changed.body_hash = crate::core::message::body_hash(&changed.body);
    assert_eq!(
        check_submit(&changed, &original.fingerprint, &origin, &target)
            .unwrap_err()
            .code,
        "peer_record_invalid",
        "a recomputed body hash does not attest the old immutable copy",
    );
}

#[test]
fn m3_wire_submit_query_keeps_exact_store_scope_but_survives_rex_restart() {
    let mut copy = crate::store::writer::peer::tests::message();
    copy.destination_zynk_instance_id = Some("dest-store".into());
    let origin = Scope {
        host_id: copy.source.backend_host_id.clone(),
        rex_instance_id: "new-origin-rex".into(),
        zynk_instance_id: copy.origin_zynk_instance_id.clone(),
    };
    let target = Scope {
        host_id: copy.target.backend_host_id.clone(),
        rex_instance_id: "new-destination-rex".into(),
        zynk_instance_id: "dest-store".into(),
    };
    let query = copy.query().unwrap();
    check_query(&query, &origin, &target).unwrap();
    for mutate in 0..4 {
        let mut bad = query.clone();
        match mutate {
            0 => bad.origin_zynk_instance_id.push('x'),
            1 => bad.target_zynk_instance_id = Some("substitute".into()),
            2 => bad.origin_backend_host_id.push('x'),
            _ => bad.fingerprint = "not-the-fingerprint".into(),
        }
        assert_eq!(
            check_query(&bad, &origin, &target).unwrap_err().code,
            "peer_record_invalid"
        );
    }
}

#[test]
fn m3_peer_exchange_receipts_bind_correlation_command_body_and_submission_proof() {
    let mut copy = crate::store::writer::peer::tests::message();
    copy.destination_zynk_instance_id = Some("dest-store".into());
    let key = copy.query().unwrap();
    let binding = ReceiptBinding::from(&copy);
    let check = |receipt| check_receipt(&key, &binding, receipt);
    let result = serde_json::json!({
        "result":"ok","command":copy.command,"message_id":copy.message_id,
        "request_id":copy.request_id,"body_hash":copy.body_hash,"from":copy.from,"to":copy.to,
        "target_resolution":"resolved","delivery_status":"submitted",
        "proof":{"proof_source":"rex.block.event+send-key"},"submitted_at":"2026-12-11T00:00:00Z",
        "next":"peer submitted"
    });
    let receipt = Receipt {
        key: key.clone(),
        result,
    };
    assert!(matches!(
        check(receipt.clone()).unwrap(),
        PeerEffect::Submitted { .. }
    ));
    for field in [
        "request_id",
        "message_id",
        "command",
        "body_hash",
        "from",
        "to",
        "proof",
        "submitted_at",
        "next",
    ] {
        let mut bad = receipt.clone();
        bad.result.as_object_mut().unwrap().remove(field);
        assert!(check(bad).is_err(), "{field} omission");
    }
    let mut bad = receipt.clone();
    bad.key.target_zynk_instance_id = Some("different-store".into());
    assert!(check(bad).is_err());
    let mut bad = receipt.clone();
    bad.result["proof"]["proof_source"] = "fake.block.event+write".into();
    assert!(check(bad).is_err());
    let mut bad = receipt.clone();
    bad.result["submitted_at"] = "2026-02-31T00:00:00Z".into();
    assert!(check(bad).is_err());
    let mut bad = receipt.clone();
    bad.result["from"]["agent"] = serde_json::json!(9);
    assert!(check(bad).is_err());
    let mut unknown = receipt;
    let object = unknown.result.as_object_mut().unwrap();
    for k in ["delivery_status", "proof", "submitted_at"] {
        object.remove(k);
    }
    object.insert("result".into(), "failed".into());
    object.insert("error".into(),serde_json::json!({"code":"delivery_unknown","message":"ACK lost","context":{"effect":"unknown"}}));
    assert!(matches!(check(unknown).unwrap(), PeerEffect::Unknown));
}
#[test]
fn presentation_roster_is_bounded_and_uses_its_own_checked_exchange() {
    let block = "block:00000000-0000-0000-0000-000000000001".to_owned();
    let request = Request::Roster {
        blocks: Some(vec![block.clone()]),
    };
    assert_eq!(Phase::Ready.advance(&request).unwrap(), Phase::Finished);
    for phase in [Phase::First, Phase::Resolved, Phase::Finished] {
        assert_eq!(
            phase.advance(&request).unwrap_err().code,
            "protocol_mismatch"
        );
    }
    for blocks in [
        vec![],
        vec![block.clone(), block],
        vec!["not a block".into()],
    ] {
        assert_eq!(
            Phase::Ready
                .advance(&Request::Roster {
                    blocks: Some(blocks)
                })
                .unwrap_err()
                .code,
            "peer_record_invalid"
        );
    }
}

#[test]
fn presentation_submit_omits_the_hint_at_the_existing_frame_limit() {
    use crate::core::presentation::PanePresentation;
    let copy = crate::store::writer::peer::tests::message();
    let fingerprint = copy.fingerprint().unwrap();
    let mut request = Request::Submit {
        remaining_ms: 2000,
        fingerprint: fingerprint.clone(),
        copy: Box::new(copy),
        presentation: None,
    };
    let plain = encode(&request, REQUEST_LIMIT).unwrap();
    let Request::Submit { presentation, .. } = &mut request else {
        unreachable!()
    };
    *presentation = Some(PanePresentation {
        block: "block:00000000-0000-0000-0000-000000afe7cc".into(),
        label: Some("reviewer".into()),
        suffix: Some("afe7cc".into()),
    });
    assert!(encode(&request, plain.len()).is_err());
    assert_eq!(encode_dispatch(request, plain.len()).unwrap(), plain);
    let Request::Submit {
        copy,
        presentation: None,
        ..
    } = decode(&plain, plain.len()).unwrap()
    else {
        panic!("the complete message must fit with no hint")
    };
    assert_eq!(copy.fingerprint().unwrap(), fingerprint);
}
