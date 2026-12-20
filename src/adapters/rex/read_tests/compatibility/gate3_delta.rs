use super::*;

fn event_schema(model: &mut Value) -> &mut Value {
    &mut model["help"]["methods"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["name"] == "block.event")
        .unwrap()["input_schema"]
}

async fn delivery(fixture: &Fixture) -> InputResult {
    let sender = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    fixture
        .adapter
        .attempt(
            Some(&sender),
            &target,
            "owned schema control".into(),
            &Allowed,
            RexAdapter::deadline(),
        )
        .await
}

#[tokio::test]
async fn rex_capability_g3d2_nested_resource_and_dialect_keep_live_delivery() {
    for (outer, inner, dialect) in [
        (
            json!(["paste"]),
            json!(["paste", "key"]),
            "https://json-schema.org/draft/2020-12/schema",
        ),
        (
            json!(["key"]),
            json!(["paste", "key"]),
            "https://json-schema.org/draft/2020-12/schema",
        ),
        (
            json!(["paste"]),
            json!(["paste", "key"]),
            "http://json-schema.org/draft-07/schema#",
        ),
    ] {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                let root = event_schema(model);
                root["$schema"] = dialect.into();
                let mut event = root["properties"]["event"].clone();
                event["$id"] = "https://schema.invalid/rex-event".into();
                event["properties"]["type"] = json!({"$ref":"#/$defs/field"});
                event["$defs"] = json!({"field":{"type":"string","enum":inner}});
                root["$defs"] = json!({"field":{"type":"string","enum":outer},"event":event});
                root["properties"]["event"] = json!({"$ref":"#/$defs/event"});
            },
            false,
        )
        .await;
        fixture.adapter.startup().await.unwrap();
        assert!(matches!(delivery(&fixture).await, InputResult::Accepted(_)));
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_capability_wd2_reversed_nested_resource_refuses_before_events() {
    let fixture = Fixture::configured_with(
        1,
        "host",
        false,
        |model| {
            let root = event_schema(model);
            root["$schema"] = "https://json-schema.org/draft/2020-12/schema".into();
            let mut event = root["properties"]["event"].clone();
            event["$id"] = "https://schema.invalid/restricted-event".into();
            event["properties"]["type"] = json!({"$ref":"#/$defs/field"});
            event["$defs"] = json!({"field":{"type":"string","enum":["paste"]}});
            root["$defs"] = json!({"field":{"type":"string","enum":["paste","key"]},"event":event});
            root["properties"]["event"] = json!({"$ref":"#/$defs/event"});
        },
        false,
    )
    .await;
    let error = fixture.adapter.startup().await.unwrap_err();
    assert_eq!(error.code, "backend_unsupported");
    assert!(error.message.contains("event.type value key"), "{error:?}");
    assert!(!fixture
        .frames
        .lock()
        .unwrap()
        .iter()
        .any(|frame| frame["method"] == "block.event"));
    fixture.close().await;
}

#[tokio::test]
async fn rex_capability_g3d2_unsupported_reference_semantics_are_indeterminate() {
    let cases = [
        json!({"$ref":"https://schema.invalid/type","enum":["paste"]}),
        json!({"$ref":"other.json#type","enum":["paste"]}),
        json!({"$dynamicRef":"#type","enum":["paste"]}),
        json!({"enum":"malformed","anyOf":[{"enum":["paste"]}]}),
        json!({"$recursiveRef":"#type","enum":["paste"]}),
        json!({"$ref":"#/$defs/type","enum":["paste"],"$defs":{"type":{"enum":["paste","key"]}}}),
        json!({"$schema":"http://json-schema.org/draft-07/schema#","$ref":"#/$defs/type",
            "enum":["paste"],"$defs":{"type":{"enum":["paste","key"]}}}),
        json!({"$schema":"http://json-schema.org/draft-07/schema#","$ref":"#/$defs/type",
            "enum":["paste","key"],"$defs":{"type":{"enum":["paste"]}}}),
    ];
    for field in cases {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                event_schema(model)["properties"]["event"]["properties"]["type"] = field;
            },
            false,
        )
        .await;
        fixture.adapter.startup().await.unwrap();
        assert!(matches!(delivery(&fixture).await, InputResult::Accepted(_)));
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_capability_g3d2_same_resource_and_empty_enum_refuse_before_events() {
    for field in [
        json!({"$ref":"#type","$defs":{"type":{"$anchor":"type","enum":["paste"]}}}),
        json!({"type":"string","anyOf":[{"enum":["paste"]},{"enum":[]}]}),
    ] {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                event_schema(model)["properties"]["event"]["properties"]["type"] = field;
            },
            false,
        )
        .await;
        let error = fixture.adapter.startup().await.unwrap_err();
        assert_eq!(error.code, "backend_unsupported");
        assert!(
            error
                .message
                .contains("excludes required input event.type value key"),
            "{error:?}"
        );
        assert!(!fixture
            .frames
            .lock()
            .unwrap()
            .iter()
            .any(|frame| frame["method"] == "block.event"));
        fixture.close().await;
    }
}

async fn raw_duplicate_members(linked: bool) {
    let full = serde_json::to_string(&help()).unwrap();
    let raw = format!(
        "{},\"methods\":[{{\"name\":\"help.all\"}}]}}",
        full.strip_suffix('}').unwrap()
    );
    {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                model[if linked { "peer_raw_help" } else { "raw_help" }] = raw.clone().into();
            },
            linked,
        )
        .await;
        for _ in 0..2 {
            if linked {
                fixture
                    .adapter
                    .inspect_link(
                        link::LinkSide::Holder {
                            label: "owned-peer",
                            owned_session: "session:00000000-0000-0000-0000-000000000001",
                        },
                        &fixture.paths,
                        RexAdapter::deadline(),
                        None,
                    )
                    .await
                    .unwrap();
            } else {
                fixture.adapter.startup().await.unwrap();
            }
            fixture
                .model
                .lock()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(if linked { "peer_raw_help" } else { "raw_help" });
            fixture.publish_model();
        }
        let count = if linked {
            fixture
                .cli_reads()
                .lines()
                .filter(|line| *line == "linked:api:help.all")
                .count()
        } else {
            fixture
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|line| line.as_str() == "help.all")
                .count()
        };
        assert_eq!(count, 1);
        assert!(matches!(delivery(&fixture).await, InputResult::Accepted(_)));
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_capability_g3d2_raw_local_duplicates_admit_and_cache_indeterminate() {
    raw_duplicate_members(false).await;
}

#[tokio::test]
async fn rex_capability_g3d2_raw_linked_duplicates_admit_and_cache_indeterminate() {
    raw_duplicate_members(true).await;
}

async fn failed_leader(closing: bool) {
    let fixture = Fixture::configured_with(
        0,
        "host",
        false,
        |model| {
            model[if closing {
                "closing_status_delay_ms"
            } else {
                "help_delay_ms"
            }] = 900.into();
        },
        false,
    )
    .await;
    let mut entered = fixture.entered.subscribe();
    let adapter = fixture.adapter.clone();
    let leader = tokio::spawn(async move {
        let deadline = Instant::now() + Duration::from_millis(650);
        let cli = adapter
            .cli(deadline)
            .await?
            .for_link(Some(adapter.foreground.subscribe()));
        let mut scope = adapter.read_scope_with(cli, deadline).await?;
        scope.close().await;
        Ok::<_, SendError>(())
    });
    timeout_at(RexAdapter::deadline(), entered.wait_for(|n| *n != 0))
        .await
        .unwrap()
        .unwrap();
    fixture
        .model
        .lock()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove(if closing {
            "closing_status_delay_ms"
        } else {
            "help_delay_ms"
        });
    fixture.publish_model();
    let adapter = fixture.adapter.clone();
    let follower = async move {
        let mut scope = adapter.read_scope(RexAdapter::deadline()).await?;
        scope.close().await;
        Ok::<_, SendError>(())
    }
    .await;
    let first = leader.await.unwrap().unwrap_err();
    assert_eq!(first.code, "backend_unavailable");
    let calls = fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.as_str() == "help.all")
        .count();
    assert_eq!(calls, 1, "an attached waiter must share the failed attempt");
    assert_eq!(follower.unwrap_err().code, "backend_unavailable");
    fixture.adapter.startup().await.unwrap();
    assert_eq!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.as_str() == "help.all")
            .count(),
        2
    );
    fixture.close().await;
}

#[tokio::test]
async fn rex_capability_g3d2_failed_help_is_shared_only_with_existing_waiters() {
    failed_leader(false).await;
}

#[tokio::test]
async fn rex_capability_g3d2_failed_closing_status_is_shared_only_with_existing_waiters() {
    failed_leader(true).await;
}

#[tokio::test]
async fn rex_capability_g3d2_uncorrelated_bad_frames_are_uncached_availability() {
    for frame in ["{not-json".to_owned(), "x".repeat(4 * 1024 * 1024 + 1)] {
        let fixture = Fixture::configured_with(
            0,
            "host",
            false,
            |model| model["raw_help_frame"] = frame.into(),
            false,
        )
        .await;
        let error = fixture.adapter.startup().await.unwrap_err();
        assert_eq!(error.code, "backend_unavailable");
        fixture
            .model
            .lock()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("raw_help_frame");
        fixture.publish_model();
        fixture.adapter.startup().await.unwrap();
        assert_eq!(
            fixture
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|s| s.as_str() == "help.all")
                .count(),
            2
        );
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_capability_g3d2_health_reports_verified_and_indeterminate_scopes() {
    for unusable in [false, true] {
        let fixture = Fixture::configured_with(
            0,
            "host",
            false,
            |model| {
                if unusable {
                    model["help"] = json!({});
                }
            },
            false,
        )
        .await;
        let health = fixture.adapter.health().await.unwrap();
        assert_eq!(
            health["capabilities"]["local"]["state"],
            if unusable {
                "indeterminate"
            } else {
                "verified"
            }
        );
        if unusable {
            assert_eq!(health["capabilities"]["local"]["cause"], "malformed");
        }
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_capability_g3d2_health_reports_unsupported_local_and_linked_admission() {
    for linked in [false, true] {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                if !linked {
                    model["help"]["methods"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|row| row["name"] != "block.event");
                }
            },
            linked,
        )
        .await;
        if linked {
            let mut missing = help();
            missing["methods"]
                .as_array_mut()
                .unwrap()
                .retain(|row| row["name"] != "session.create");
            fixture.model.lock().unwrap()["peer_help"] = missing;
            fixture.publish_model();
            assert_eq!(
                fixture
                    .adapter
                    .inspect_link(
                        link::LinkSide::Holder {
                            label: "owned-peer",
                            owned_session: "session:00000000-0000-0000-0000-000000000001"
                        },
                        &fixture.paths,
                        RexAdapter::deadline(),
                        None
                    )
                    .await
                    .err()
                    .unwrap()
                    .code,
                "backend_host_unsupported"
            );
            let health = fixture.adapter.health().await.unwrap();
            assert_eq!(health["capabilities"]["linked"]["state"], "unsupported");
            assert_eq!(health["capabilities"]["local"]["state"], "verified");
            assert!(matches!(delivery(&fixture).await, InputResult::Accepted(_)));
        } else {
            let error = fixture.adapter.health().await.unwrap_err();
            assert_eq!(error.code, "backend_unsupported");
            assert_eq!(
                error.context.unwrap()["rex_capabilities"]["local"]["state"],
                "unsupported"
            );
        }
        fixture.close().await;
    }
}

async fn failed_linked_leader(closing: bool) {
    let fixture = Fixture::configured_with(0, "host", false, |_| {}, true).await;
    fixture.model.lock().unwrap()[if closing {
        "closing_status_delay_ms"
    } else {
        "help_delay_ms"
    }] = 900.into();
    fixture.publish_model();
    let deadline = RexAdapter::deadline();
    let cli = fixture.adapter.cli(deadline).await.unwrap();
    let label = cli
        .registry(deadline)
        .await
        .unwrap()
        .exact("owned-peer")
        .unwrap();
    let before: link::ServerStamp =
        serde_json::from_value(fixture.model.lock().unwrap()["peer"].clone()).unwrap();
    let leader_cli = cli.clone();
    let leader_label = cli
        .registry(deadline)
        .await
        .unwrap()
        .exact("owned-peer")
        .unwrap();
    let leader_before = before.clone();
    let leader = tokio::spawn(async move {
        leader_cli
            .capabilities
            .require_linked(
                &leader_cli,
                &leader_label,
                &leader_before,
                Instant::now() + Duration::from_millis(650),
            )
            .await
    });
    timeout_at(deadline, async {
        loop {
            let entered = if closing {
                fixture.temp.path().join(".linked-status-held").exists()
            } else {
                fixture.cli_reads().contains("linked:api:help.all")
            };
            if entered {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    fixture
        .model
        .lock()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove(if closing {
            "closing_status_delay_ms"
        } else {
            "help_delay_ms"
        });
    fixture.publish_model();
    let follower = cli
        .capabilities
        .require_linked(&cli, &label, &before, RexAdapter::deadline())
        .await;
    let first = leader.await.unwrap().unwrap_err();
    assert_eq!(
        fixture
            .cli_reads()
            .lines()
            .filter(|row| *row == "linked:api:help.all")
            .count(),
        1
    );
    let follower: SendError = follower.unwrap_err().into();
    let first: SendError = first.into();
    assert_eq!(follower.code, first.code);
    cli.capabilities
        .require_linked(&cli, &label, &before, RexAdapter::deadline())
        .await
        .unwrap();
    assert_eq!(
        fixture
            .cli_reads()
            .lines()
            .filter(|row| *row == "linked:api:help.all")
            .count(),
        2
    );
    fixture.close().await;
}

#[tokio::test]
async fn rex_capability_g3d2_linked_failed_help_is_shared_once() {
    failed_linked_leader(false).await;
}

#[tokio::test]
async fn rex_capability_g3d2_linked_failed_closing_status_is_shared_once() {
    failed_linked_leader(true).await;
}

#[tokio::test]
async fn rex_capability_g3d2_status_follows_the_current_cached_scope() {
    let fixture = Fixture::configured_with(0, "host", false, |_| {}, true).await;
    let original = fixture.model.lock().unwrap()["peer"].clone();
    let holder = || link::LinkSide::Holder {
        label: "owned-peer",
        owned_session: "session:00000000-0000-0000-0000-000000000001",
    };
    fixture
        .adapter
        .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
        .await
        .unwrap();
    {
        let mut model = fixture.model.lock().unwrap();
        model["peer"]["instance_id"] = "unsupported-intermediate".into();
        let mut missing = help();
        missing["methods"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["name"] != "session.create");
        model["peer_help"] = missing;
    }
    fixture.publish_model();
    assert!(fixture
        .adapter
        .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
        .await
        .is_err());
    fixture.model.lock().unwrap()["peer"] = original.clone();
    fixture.publish_model();
    // The checked original scope already has successful admission. Its cache
    // hit must also replace the diagnostic from the intermediate scope.
    fixture
        .adapter
        .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
        .await
        .unwrap();
    let status = fixture.adapter.health().await.unwrap();
    assert_eq!(status["capabilities"]["linked"]["state"], "verified");
    assert_eq!(
        status["capabilities"]["linked"]["instance_id"],
        original["instance_id"]
    );
    assert_eq!(
        fixture
            .cli_reads()
            .lines()
            .filter(|row| *row == "linked:api:help.all")
            .count(),
        2
    );
    fixture.close().await;
}
