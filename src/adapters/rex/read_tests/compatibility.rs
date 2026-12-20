use super::*;
use crate::adapters::rex::cli::LinkRead;

fn schema(fields: &[(&str, Value)]) -> Value {
    json!({
        "type":"object",
        "properties":fields.iter().map(|(name, value)| (name.to_string(), value.clone()))
            .collect::<serde_json::Map<_, _>>()
    })
}

fn fields<'a>(types: &[(&'a str, &str)]) -> Vec<(&'a str, Value)> {
    types
        .iter()
        .map(|(name, kind)| (*name, json!({"type":kind})))
        .collect()
}

pub(super) fn help() -> Value {
    let simple = |types: &[(&str, &str)]| schema(&fields(types));
    let typed = |kind: &str| json!({"type":kind});
    let rows = |item: Value| json!({"type":["null","array"],"items":item});
    let session = simple(&[("session_id", "string"), ("label", "string")]);
    let block = simple(&[
        ("block_id", "string"),
        ("creator_name", "string"),
        ("host_id", "string"),
        ("label", "string"),
        ("flavor", "string"),
        ("owner", "string"),
    ]);
    let listeners = schema(&[
        ("endpoint", typed("string")),
        ("primary", typed("boolean")),
        ("transport", typed("string")),
        ("admission", typed("string")),
        ("addresses", rows(typed("string"))),
    ]);
    let status = schema(&[
        ("host_id", typed("string")),
        ("instance_id", typed("string")),
        ("pid", typed("integer")),
        ("api_revision", typed("integer")),
        ("session_count", typed("integer")),
        ("listeners", rows(listeners)),
    ]);
    let object = |name, input: Value, output: Value| {
        json!({
            "name":name,"input_schema":input,"output_schema":output
        })
    };
    let empty = || schema(&[]);
    let session_args = || simple(&[("session_id", "string")]);
    let scope_args = || simple(&[("event_scope", "string")]);
    let block_method = schema(&[
        ("session_id", typed("string")),
        ("block_id", typed("string")),
        ("method", typed("string")),
        ("args", json!({})),
    ]);
    let event = schema(&[("type", typed("string")), ("payload", json!({}))]);
    let block_event = schema(&[
        ("session_id", typed("string")),
        ("block_id", typed("string")),
        ("event", event),
    ]);
    let methods = [
        object("help.all", empty(), empty()),
        object("server.status", empty(), status),
        object(
            "server.whoami",
            empty(),
            schema(&[(
                "principal",
                simple(&[
                    ("kind", "string"),
                    ("transport", "string"),
                    ("uid", "integer"),
                ]),
            )]),
        ),
        object(
            "server.version",
            empty(),
            simple(&[("rex_version", "string"), ("api_revision", "integer")]),
        ),
        object(
            "session.list",
            empty(),
            schema(&[("sessions", rows(session))]),
        ),
        object(
            "session.list_blocks",
            session_args(),
            schema(&[("blocks", rows(block))]),
        ),
        object("session.attach_all", scope_args(), empty()),
        object("block.method", block_method, empty()),
        object("block.event", block_event, empty()),
        object(
            "hosts.list",
            empty(),
            schema(&[("hosts", rows(simple(&[("label", "string")])))]),
        ),
        object(
            "client.list",
            empty(),
            schema(&[(
                "clients",
                rows(simple(&[
                    ("client_id", "string"),
                    ("connection_state", "string"),
                ])),
            )]),
        ),
        object(
            "session.create",
            simple(&[("label", "string")]),
            session_args(),
        ),
        object("session.destroy", session_args(), empty()),
    ];
    let mode = simple(&[
        ("name", "string"),
        ("number", "integer"),
        ("set", "boolean"),
    ]);
    json!({
        "methods":methods, "block_types":[
            {"creator":"com.superlogical.terminal","methods":[
                {"name":"process","output_schema":simple(&[("last_exit","object")])},
                {"name":"program_status","output_schema":schema(&[("records",rows(simple(&[("state","string")])) )])},
                {"name":"modes","output_schema":schema(&[("modes",rows(mode))])}
            ]},
            {"creator":"com.superlogical.tunnel","methods":[
                {"name":"info","output_schema":simple(&[("flavor","string")])}
            ]}
        ]
    })
}

#[tokio::test]
async fn rex_capability_preview_reaches_startup_with_api31_control() {
    let fixture = Fixture::configured_with(
        0,
        "host",
        false,
        |model| {
            model["status"]["api_revision"] = 57.into();
            model["version"] =
                json!({"rex_version":"1.1.0-preview.1","api_revision":57,"dirty":true});
        },
        false,
    )
    .await;
    let result = fixture.adapter.health().await;
    fixture.close().await;
    let status = result.unwrap();
    assert_eq!(status["version"], "1.1.0-preview.1");
    assert_eq!(status["api_revision"], 57);
}

#[tokio::test]
async fn rex_capability_startup_refuses_missing_method_and_required_field() {
    for (field, detail) in [
        (false, "Rex method block.event is missing"),
        (
            true,
            "Rex method com.superlogical.terminal.program_status lacks output field records",
        ),
    ] {
        let fixture = Fixture::configured_with(
            0,
            "host",
            false,
            |model| {
                if field {
                    model["help"]["block_types"][0]["methods"][1]["output_schema"]["properties"]
                        .as_object_mut()
                        .unwrap()
                        .remove("records");
                } else {
                    model["help"]["methods"]
                        .as_array_mut()
                        .unwrap()
                        .retain(|method| method["name"] != "block.event");
                }
            },
            false,
        )
        .await;
        let result = fixture.adapter.startup().await;
        fixture.close().await;
        let error = result.unwrap_err();
        assert_eq!(error.code, "backend_unsupported");
        assert!(error.message.ends_with(detail), "{error:?}");
    }
}

#[tokio::test]
async fn rex_capability_help_has_separate_response_bound() {
    for (size, supported) in [(2 * 1024 * 1024, true), (4 * 1024 * 1024, false)] {
        let fixture = Fixture::configured_with(
            0,
            "host",
            false,
            |model| {
                model["help"]["unneeded_documentation"] = "a".repeat(size).into();
            },
            false,
        )
        .await;
        let result = fixture.adapter.startup().await;
        fixture.close().await;
        if supported {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code, "backend_unsupported");
            assert!(
                error
                    .message
                    .ends_with("Rex help.all exceeds the 4194304-byte response limit"),
                "{error:?}"
            );
        }
    }
}

#[tokio::test]
async fn rex_capability_requires_welcome_to_select_api31() {
    let fixture = Fixture::configured_with(
        0,
        "host",
        false,
        |model| model["welcome_revision"] = 57.into(),
        false,
    )
    .await;
    let result = fixture.adapter.startup().await;
    fixture.close().await;
    let error = result.unwrap_err();
    assert_eq!(error.code, "backend_unsupported");
    assert_eq!(
        error.message,
        "control.open on the local Rex server: Rex control welcome did not select API31"
    );
}

#[tokio::test]
async fn rex_capability_ignores_optional_schema_fields_and_build_metadata() {
    let fixture = Fixture::configured_with(
        1,
        "host",
        false,
        |model| {
            let methods = model["help"]["methods"].as_array_mut().unwrap();
            let version = methods
                .iter_mut()
                .find(|row| row["name"] == "server.version")
                .unwrap();
            version["output_schema"]["properties"]["rex_version"]["type"] = "array".into();
            let blocks = methods
                .iter_mut()
                .find(|row| row["name"] == "session.list_blocks")
                .unwrap();
            blocks["output_schema"]["properties"]["blocks"]["items"]["properties"]
                .as_object_mut()
                .unwrap()
                .remove("owner");
            model["version"]["rex_version"] = json!(["unusable optional value"]);
        },
        false,
    )
    .await;
    let result = fixture.adapter.health().await;
    fixture.close().await;
    let status = result.unwrap();
    assert!(status["version"].is_null());
    assert_eq!(status["api_revision"], 31);
}

#[tokio::test]
async fn rex_capability_only_linked_help_gets_the_larger_cli_capture() {
    let fixture = Fixture::new(0).await;
    let deadline = RexAdapter::deadline();
    let cli = fixture.adapter.cli(deadline).await.unwrap();
    let registry = cli.registry(deadline).await.unwrap();
    let label = registry.exact("owned-peer").unwrap();
    {
        let mut model = fixture.model.lock().unwrap();
        model["peer_help"] = help();
        model["peer_help"]["padding"] = "a".repeat(2 * 1024 * 1024).into();
        model["link"]["forwards"]["padding"] = model["peer_help"]["padding"].clone();
    }
    fixture.publish_model();
    let result: Value = cli
        .read_link(Some(&label), LinkRead::Help, deadline)
        .await
        .unwrap();
    assert_eq!(result["padding"].as_str().unwrap().len(), 2 * 1024 * 1024);
    let normal = cli
        .read_link::<Value>(Some(&label), LinkRead::Forwards, deadline)
        .await
        .unwrap_err();
    assert_eq!(normal.code, "backend_unavailable");
    assert!(normal.message.contains("exceeded the response budget"));
    fixture.model.lock().unwrap()["peer_help"]["padding"] = "a".repeat(4 * 1024 * 1024).into();
    fixture.publish_model();
    let too_large = cli
        .read_link::<Value>(Some(&label), LinkRead::Help, deadline)
        .await
        .unwrap_err();
    fixture.close().await;
    assert_eq!(too_large.code, "backend_unsupported");
    assert_eq!(
        too_large.message,
        "help.all on registered Rex host owned-peer: Rex help.all exceeds the 4194304-byte response limit"
    );
}

#[tokio::test]
async fn rex_capability_incompatible_peer_does_not_block_local_input() {
    let fixture = Fixture::configured_with(
        1,
        "host",
        false,
        |model| {
            let mut peer = help();
            peer["methods"]
                .as_array_mut()
                .unwrap()
                .retain(|method| method["name"] != "session.destroy");
            model["peer_help"] = peer;
        },
        true,
    )
    .await;
    let side = link::LinkSide::Holder {
        label: "owned-peer",
        owned_session: "session:00000000-0000-0000-0000-000000000001",
    };
    for _ in 0..2 {
        let error = fixture
            .adapter
            .inspect_link(side, &fixture.paths, RexAdapter::deadline(), None)
            .await
            .err()
            .expect("missing peer method must refuse");
        assert_eq!(error.code, "backend_host_unsupported");
        assert_eq!(
            error.message,
            "help.all on registered Rex host owned-peer: Rex method session.destroy is missing"
        );
    }
    assert_eq!(
        fixture
            .cli_reads()
            .lines()
            .filter(|line| *line == "linked:api:help.all")
            .count(),
        1
    );
    let sender = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    let result = fixture
        .adapter
        .attempt(
            Some(&sender),
            &target,
            "owned local send".into(),
            &Allowed,
            RexAdapter::deadline(),
        )
        .await;
    fixture.close().await;
    assert!(matches!(result, InputResult::Accepted(_)));
}

#[tokio::test]
async fn rex_capability_discards_linked_help_when_the_registered_scope_changes() {
    let fixture = Fixture::configured_with(
        1,
        "host",
        false,
        |model| {
            let mut peer = help();
            peer["methods"]
                .as_array_mut()
                .unwrap()
                .retain(|method| method["name"] != "session.destroy");
            model["peer_help"] = peer;
            let mut remapped = model["peer"].clone();
            remapped["host_id"] = "remapped-host".into();
            remapped["instance_id"] = "remapped-instance".into();
            model["peer_after_help"] = json!([remapped, help()]);
        },
        true,
    )
    .await;
    let side = link::LinkSide::Holder {
        label: "owned-peer",
        owned_session: "session:00000000-0000-0000-0000-000000000001",
    };
    let result = fixture
        .adapter
        .inspect_link(side, &fixture.paths, RexAdapter::deadline(), None)
        .await;
    let error = result.err().expect("the stamp changed during help.all");
    assert_eq!(error.code, "backend_host_unreachable");
    assert!(error
        .message
        .ends_with("registered Rex scope changed during the capability check"));
    for _ in 0..2 {
        fixture
            .adapter
            .inspect_link(side, &fixture.paths, RexAdapter::deadline(), None)
            .await
            .unwrap();
    }
    assert_eq!(
        fixture
            .cli_reads()
            .lines()
            .filter(|line| *line == "linked:api:help.all")
            .count(),
        2
    );
    fixture.close().await;
}

async fn program_status_admission(output: Value) -> Result<(), SendError> {
    let fixture = Fixture::configured_with(
        0,
        "host",
        false,
        |model| model["help"]["block_types"][0]["methods"][1]["output_schema"] = output,
        false,
    )
    .await;
    let result = fixture.adapter.startup().await.map(|_| ());
    fixture.close().await;
    result
}

fn status_with_state(state: Value) -> Value {
    schema(&[(
        "records",
        json!({"type":"array","items":schema(&[("state",state)])}),
    )])
}

#[tokio::test]
async fn rex_capability_schema_accepts_anchored_and_pointer_paths() {
    let records = json!({
        "type":"array",
        "items":{"oneOf":[{"type":"null"},{"$ref":"#record-state"}]}
    });
    let output = json!({
        "allOf":[{"$ref":"#records-output"},{"type":"object","properties":{}}],
        "$defs":{
            "output":{"$id":"#records-output","type":"object","properties":{
                "records":{"anyOf":[{"type":"null"},{"$ref":"#/$defs/records~1array%20shape"}]}
            }},
            "records/array shape":records,
            "status":{"$anchor":"record-state","type":"object","properties":{
                "state":{"anyOf":[{"type":"string"},{"type":"null"}]}
            }}
        }
    });
    program_status_admission(output).await.unwrap();
}

#[tokio::test]
async fn rex_capability_schema_accepts_nullable_and_indeterminate_types() {
    let mut failures = Vec::new();
    let mut many_alternatives = vec![json!({"type":"integer"}); 4096];
    many_alternatives.push(json!({"type":"string"}));
    for (name, state) in [
        (
            "nullable union",
            json!({"anyOf":[{"type":"string"},{"type":"null"}]}),
        ),
        ("type array", json!({"type":["string","null"]})),
        ("enum", json!({"enum":["working","idle"]})),
        ("const", json!({"const":"working"})),
        ("untyped", json!({})),
        (
            "undefined ref",
            json!({"$ref":"#unavailable-in-this-document"}),
        ),
        ("recursive ref", json!({"$id":"#state","$ref":"#state"})),
        ("bounded traversal", json!({"anyOf":many_alternatives})),
    ] {
        if let Err(error) = program_status_admission(status_with_state(state)).await {
            failures.push((name, error.message));
        }
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[tokio::test]
async fn rex_capability_schema_refuses_only_definite_missing_and_wrong_types() {
    let missing = schema(&[(
        "records",
        json!({"type":"array","items":{"anyOf":[
            {"type":"object","properties":{}},
            {"type":"object","properties":{"other":{"type":"string"}}}
        ]}}),
    )]);
    let wrong = status_with_state(json!({"oneOf":[{"type":"integer"},{"type":"null"}]}));
    for (output, detail) in [
        (missing, "lacks output field records[].state"),
        (
            wrong,
            "has incompatible output field records[].state; expected string",
        ),
    ] {
        let error = program_status_admission(output).await.unwrap_err();
        assert_eq!(error.code, "backend_unsupported");
        assert!(error.message.ends_with(detail), "{error:?}");
    }
}
