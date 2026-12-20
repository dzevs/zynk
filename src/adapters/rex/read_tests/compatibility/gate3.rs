use super::*;
use tracing::instrument::WithSubscriber;

fn holder() -> link::LinkSide<'static> {
    link::LinkSide::Holder {
        label: "owned-peer",
        owned_session: "session:00000000-0000-0000-0000-000000000001",
    }
}

async fn submit_local(fixture: &Fixture) -> InputResult {
    let sender = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    fixture
        .adapter
        .attempt(
            Some(&sender),
            &target,
            "owned capability control".into(),
            &Allowed,
            RexAdapter::deadline(),
        )
        .await
}

#[tokio::test]
async fn rex_capability_g3_open_objects_and_prefix_items_remain_usable() {
    for object in [
        json!({"type":"object","properties":{},"additionalProperties":true}),
        json!({"type":"object","properties":{},"additionalProperties":{"type":"string"}}),
        json!({"type":"object","properties":{}}),
        json!({"type":"object","properties":{},"additionalProperties":false,
            "patternProperties":{"^state$":{"type":"string"}}}),
        json!({"type":"object","properties":{},"additionalProperties":false,
            "unevaluatedProperties":{"type":"string"}}),
    ] {
        program_status_admission(schema(&[(
            "records",
            json!({"type":"array","items":object}),
        )]))
        .await
        .unwrap();
    }
    let fixture = Fixture::configured_with(0, "host", false, |model| {
        let method=model["help"]["methods"].as_array_mut().unwrap().iter_mut()
            .find(|m|m["name"]=="server.status").unwrap();
        method["output_schema"]["properties"]["listeners"]["items"]["properties"]["addresses"] =
            json!({"type":"array","prefixItems":[{"type":"string"}],"items":{"type":"null"},
                "minItems":1,"maxItems":1});
    }, false).await;
    let ready = fixture.adapter.startup().await;
    fixture.close().await;
    ready.unwrap();
}

#[tokio::test]
async fn rex_capability_g3_last_exit_shape_does_not_block_a_live_send() {
    let fixture = Fixture::configured_with(
        1,
        "host",
        false,
        |model| {
            model["help"]["block_types"][0]["methods"][0]["output_schema"]["properties"]
                ["last_exit"]["type"] = json!(["null", "string"]);
        },
        false,
    )
    .await;
    fixture.adapter.startup().await.unwrap();
    assert!(matches!(
        submit_local(&fixture).await,
        InputResult::Accepted(_)
    ));
    fixture.close().await;
}

#[tokio::test]
async fn rex_capability_g3_explicit_event_exclusion_refuses_before_paste() {
    for restriction in [
        json!({"type":"string","enum":["paste"]}),
        json!({"type":"string","const":"key"}),
        json!({"anyOf":[{"type":"string","enum":["paste"]},{"type":"null"}]}),
        json!({"allOf":[{"type":"string","enum":["paste","key"]},{"enum":["paste"]}]}),
        json!({"type":"string","enum":["paste","key"],"allOf":[{"const":"paste"}]}),
        json!({"$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"string","enum":["paste","key"],"$ref":"#only-paste",
            "$defs":{"only-paste":{"$anchor":"only-paste","enum":["paste"]}}}),
    ] {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                let method = model["help"]["methods"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|m| m["name"] == "block.event")
                    .unwrap();
                method["input_schema"]["properties"]["event"]["properties"]["type"] = restriction;
            },
            false,
        )
        .await;
        let result = fixture.adapter.startup().await;
        let events = fixture
            .frames
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "block.event")
            .count();
        fixture.close().await;
        let error = result.unwrap_err();
        assert_eq!(error.code, "backend_unsupported");
        assert!(error.message.contains("event.type"), "{error:?}");
        assert_eq!(events, 0);
    }
}

#[tokio::test]
async fn rex_capability_g3_possible_event_literals_keep_live_delivery() {
    for declaration in [
        json!({"allOf":[{"enum":["paste","key"]},{"anyOf":[{"const":"paste"},{"const":"key"}]}]}),
        json!({"anyOf":[{"enum":["paste"]},{}]}),
        json!({"enum":["paste","key"],"$ref":"#unresolved-optional-constraint"}),
    ] {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                let method = model["help"]["methods"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|method| method["name"] == "block.event")
                    .unwrap();
                method["input_schema"]["properties"]["event"]["properties"]["type"] = declaration;
            },
            false,
        )
        .await;
        fixture.adapter.startup().await.unwrap();
        assert!(matches!(
            submit_local(&fixture).await,
            InputResult::Accepted(_)
        ));
        fixture.close().await;
    }
}

#[tokio::test]
async fn rex_capability_g3_unusable_inventory_is_cached_for_both_scopes() {
    let mut cases = vec![
        json!({}),
        json!({"methods":{},"block_types":[]}),
        json!({"methods":[],"block_types":{}}),
        json!({"methods":[{}],"block_types":[]}),
    ];
    let mut duplicate = help();
    let row = duplicate["methods"][0].clone();
    duplicate["methods"].as_array_mut().unwrap().push(row);
    cases.push(duplicate);
    let mut duplicate_creator = help();
    let row = duplicate_creator["block_types"][0].clone();
    duplicate_creator["block_types"]
        .as_array_mut()
        .unwrap()
        .push(row);
    cases.push(duplicate_creator);
    let mut duplicate_block_method = help();
    let row = duplicate_block_method["block_types"][0]["methods"][0].clone();
    duplicate_block_method["block_types"][0]["methods"]
        .as_array_mut()
        .unwrap()
        .push(row);
    cases.push(duplicate_block_method);
    let mut missing_help = help();
    missing_help["methods"]
        .as_array_mut()
        .unwrap()
        .retain(|m| m["name"] != "help.all");
    cases.push(missing_help);
    let mut oversized = help();
    oversized["padding"] = "a".repeat(4 * 1024 * 1024).into();
    cases.push(oversized);
    for linked in [false, true] {
        for document in &cases {
            let uncorrelated_capacity =
                !linked && serde_json::to_vec(document).unwrap().len() > 4 * 1024 * 1024;
            let fixture = Fixture::configured_with(
                1,
                "host",
                false,
                |model| {
                    model[if linked { "peer_help" } else { "help" }] = document.clone();
                },
                linked,
            )
            .await;
            if uncorrelated_capacity {
                assert_eq!(
                    fixture.adapter.startup().await.unwrap_err().code,
                    "backend_unavailable"
                );
                fixture.model.lock().unwrap()["help"] = help();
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
                continue;
            }
            if linked {
                fixture
                    .adapter
                    .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
                    .await
                    .unwrap();
            } else {
                fixture.adapter.startup().await.unwrap();
            }
            fixture.model.lock().unwrap()[if linked { "peer_help" } else { "help" }] = help();
            fixture.publish_model();
            if linked {
                fixture
                    .adapter
                    .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
                    .await
                    .unwrap();
                assert_eq!(
                    fixture
                        .cli_reads()
                        .lines()
                        .filter(|s| *s == "linked:api:help.all")
                        .count(),
                    1
                );
            } else {
                fixture.adapter.startup().await.unwrap();
                assert_eq!(
                    fixture
                        .requests
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|s| s.as_str() == "help.all")
                        .count(),
                    1
                );
            }
            assert!(matches!(
                submit_local(&fixture).await,
                InputResult::Accepted(_)
            ));
            fixture.close().await;
        }
    }
}

#[tokio::test]
async fn rex_capability_g3_help_refusals_are_indeterminate_for_both_scopes() {
    for linked in [false, true] {
        for code in ["too_large", "method_not_found"] {
            let fixture = Fixture::configured_with(
                1,
                "host",
                false,
                |model| {
                    if !linked {
                        model["help_error"] = code.into();
                    }
                },
                linked,
            )
            .await;
            fixture.model.lock().unwrap()["help_error"] = code.into();
            fixture.publish_model();
            for _ in 0..2 {
                if linked {
                    fixture
                        .adapter
                        .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
                        .await
                        .unwrap();
                } else {
                    fixture.adapter.startup().await.unwrap();
                }
            }
            let calls = if linked {
                fixture
                    .cli_reads()
                    .lines()
                    .filter(|s| *s == "linked:api:help.all")
                    .count()
            } else {
                fixture
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|s| s.as_str() == "help.all")
                    .count()
            };
            assert_eq!(calls, 1);
            assert!(matches!(
                submit_local(&fixture).await,
                InputResult::Accepted(_)
            ));
            fixture.close().await;
        }
    }
}

#[tokio::test]
async fn rex_capability_g3_linked_false_refusal_heals_on_next_preflight() {
    let fixture = Fixture::configured_with(
        1,
        "host",
        false,
        |model| {
            let mut wrong = help();
            wrong["methods"]
                .as_array_mut()
                .unwrap()
                .retain(|m| m["name"] != "session.destroy");
            model["peer_help"] = wrong;
            model["peer_after_help"] = json!([model["peer"].clone(), help()]);
        },
        true,
    )
    .await;
    let error = fixture
        .adapter
        .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, "backend_host_unsupported");
    fixture
        .adapter
        .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
        .await
        .unwrap();
    fixture
        .adapter
        .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
        .await
        .unwrap();
    assert_eq!(
        fixture
            .cli_reads()
            .lines()
            .filter(|s| *s == "linked:api:help.all")
            .count(),
        2
    );
    fixture.close().await;
}

#[tokio::test]
async fn rex_capability_g3_foreground_joins_one_slow_capability_fetch() {
    let fixture = Fixture::configured_with(
        0,
        "host",
        false,
        |model| {
            model["help_delay_ms"] = 2300.into();
        },
        false,
    )
    .await;
    let mut entered = fixture.entered.subscribe();
    let adapter = fixture.adapter.clone();
    let background = tokio::spawn(async move {
        let deadline = RexAdapter::deadline();
        let cli = adapter
            .cli(deadline)
            .await
            .unwrap()
            .for_link(Some(adapter.foreground.subscribe()));
        let mut scope = adapter.read_scope_with(cli, deadline).await?;
        scope.close().await;
        Ok::<(), SendError>(())
    });
    timeout_at(RexAdapter::deadline(), entered.wait_for(|n| *n >= 1))
        .await
        .unwrap()
        .unwrap();
    let start = std::time::Instant::now();
    let result = fixture.adapter.health().await;
    assert!(start.elapsed() < Duration::from_secs(4));
    let _ = background.await.unwrap();
    let calls = fixture
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.as_str() == "help.all")
        .count();
    fixture.close().await;
    result.unwrap();
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn rex_capability_g3_unknown_policy_close_is_an_availability_error() {
    let fixture = Fixture::configured_with(
        0,
        "host",
        false,
        |model| model["welcome_policy"] = true.into(),
        false,
    )
    .await;
    let result = fixture.adapter.startup().await;
    fixture.close().await;
    assert_eq!(result.unwrap_err().code, "backend_unavailable");
}

#[tokio::test]
async fn rex_capability_g3_warning_names_scope_without_backend_text() {
    let logs = crate::adapters::rex::diagnostics_tests::Logs::default();
    async {
        let fixture = Fixture::configured_with(
            0,
            "host",
            false,
            |model| {
                model["help_error"] = "too_large".into();
            },
            false,
        )
        .await;
        fixture.adapter.startup().await.unwrap();
        fixture.adapter.startup().await.unwrap();
        fixture.close().await;
    }
    .with_subscriber(logs.subscriber())
    .await;
    let text = logs.text();
    assert_eq!(
        text.matches(
            "Rex help.all unusable (too_large); capability admission left to runtime checks"
        )
        .count(),
        1
    );
    assert!(
        text.contains("WARN") && text.contains("scope=\"local\""),
        "{text}"
    );
    assert!(!text.contains("private help failure"));
}

#[tokio::test]
async fn rex_capability_g3_transport_refusals_are_not_cached() {
    for linked in [false, true] {
        let fixture = Fixture::configured_with(
            1,
            "host",
            false,
            |model| {
                if !linked {
                    model["help_error"] = "timeout".into();
                }
            },
            linked,
        )
        .await;
        if linked {
            fixture.model.lock().unwrap()["help_error"] = "timeout".into();
            fixture.publish_model();
            let failure = fixture
                .adapter
                .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
                .await
                .err()
                .unwrap();
            assert_eq!(failure.code, "backend_host_unreachable");
        } else {
            assert_eq!(
                fixture.adapter.startup().await.unwrap_err().code,
                "backend_unavailable"
            );
        }
        fixture
            .model
            .lock()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("help_error");
        fixture.publish_model();
        if linked {
            fixture
                .adapter
                .inspect_link(holder(), &fixture.paths, RexAdapter::deadline(), None)
                .await
                .unwrap();
            assert_eq!(
                fixture
                    .cli_reads()
                    .lines()
                    .filter(|s| *s == "linked:api:help.all")
                    .count(),
                2
            );
        } else {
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
        }
        fixture.close().await;
    }
}
