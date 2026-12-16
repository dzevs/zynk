use super::*;
use crate::test_support::TestTempDir;

#[test]
fn gate2_minor1_unrecorded_cli_failure_omits_message_id() {
    let temp = TestTempDir::new();
    let locations = Locations {
        config: temp.path().join("private.toml"),
        state: temp.path().join("state"),
        socket: Ok(temp.path().join("not-started.sock")),
    };
    let result = run_with(
        &["send".into(), "host/rex/target".into(), "body".into()],
        &locations,
    );
    assert_eq!(result.code, 1);
    let value: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(value["error"]["code"], "local_zynk_unavailable");
    assert!(value.get("message_id").is_none());
}

#[test]
fn g2_delta_n1_absent_daemon_cannot_reconcile_an_earlier_attempt() {
    let temp = TestTempDir::new();
    let locations = Locations {
        config: temp.path().join("private.toml"),
        state: temp.path().join("state"),
        socket: Ok(temp.path().join("not-started.sock")),
    };
    let id = crate::core::request_id::Epoch::random()
        .unwrap()
        .issue()
        .unwrap();
    for command in ["send", "reply"] {
        let result = run_with(
            &[command, "--retry-request", id.as_str()].map(str::to_owned),
            &locations,
        );
        let value: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(result.code, 1);
        assert_eq!(value["request_id"], id.as_str());
        assert_eq!(value["error"]["code"], "local_zynk_unavailable");
        assert_eq!(
            value["error"]["context"]["effect"], "unknown",
            "an unavailable daemon did not reconcile anything"
        );
    }
}

#[test]
fn g2_delta_n1_absent_daemon_distinguishes_explicit_id_from_new_send() {
    let temp = TestTempDir::new();
    let locations = Locations {
        config: temp.path().join("private.toml"),
        state: temp.path().join("state"),
        socket: Ok(temp.path().join("not-started.sock")),
    };
    let id = crate::core::request_id::Epoch::random()
        .unwrap()
        .issue()
        .unwrap();
    for command in ["send", "reply"] {
        for explicit in [true, false] {
            let mut args = vec![command, "host/rex/target"];
            if explicit {
                args.extend(["--request-id", id.as_str()]);
            }
            args.extend(["--", "owned body"]);
            let result = run_with(
                &args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                &locations,
            );
            let value: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
            assert_eq!(result.code, 1);
            assert_eq!(
                value["request_id"].as_str(),
                explicit.then_some(id.as_str())
            );
            assert_eq!(value["error"]["code"], "local_zynk_unavailable");
            assert_eq!(value["error"]["context"]["effect"], "not_submitted");
            assert_eq!(
                value["error"]["context"]["earlier_attempt_unverified"].as_bool(),
                explicit.then_some(true),
                "a caller-supplied ID may name an earlier attempt"
            );
        }
    }
}

#[test]
fn m2_mach_approval_refusal_explains_known_no_dispatch_without_asserting_earlier_outcome() {
    let id = crate::core::request_id::Epoch::random()
        .unwrap()
        .issue()
        .unwrap();
    for command in ["send", "reply"] {
        for explicit in [false, true] {
            let mut args = vec![command.into(), "host/rex/target".into()];
            if explicit {
                args.extend(["--request-id".into(), id.as_str().into()]);
            }
            args.push("body".into());
            let action = crate::cli::parse(&args).unwrap();
            let result = failure(
                &action,
                DbError::new("authority_approval_required", "native lookup denied"),
            );
            assert_eq!(result.code, 1);
            let value: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
            assert_eq!(value["error"]["code"], "authority_approval_required");
            assert_eq!(value["error"]["context"]["effect"], "not_submitted");
            assert_eq!(value["error"]["context"]["approval_required"], true);
            assert_eq!(value["error"]["context"]["transport"], "darwin_mach");
            assert!(value["next"]
                .as_str()
                .unwrap()
                .contains("one-time approval"));
            assert_eq!(
                value["request_id"].as_str(),
                explicit.then_some(id.as_str())
            );
            assert_eq!(
                value["error"]["context"]
                    .get("earlier_attempt_unverified")
                    .is_some(),
                explicit
            );
            for field in ["message_id", "proof", "submitted_at", "delivery_status"] {
                assert!(value.get(field).is_none());
            }
        }
    }
}

#[test]
fn g2_m5_mach_pre_dispatch_overload_with_issued_id_is_not_submitted() {
    let id = crate::core::request_id::Epoch::random()
        .unwrap()
        .issue()
        .unwrap();
    let args = [
        "send",
        "host/rex/target",
        "--request-id",
        id.as_str(),
        "--",
        "body",
    ]
    .map(str::to_owned);
    let action = crate::cli::parse(&args).unwrap();
    let value =
        serde_json::json!({"command":"zynk protocol","result":"failed","code":"overloaded"});
    for just_issued in [false, true] {
        let mut error = super::super::client::mach_overload(&value).unwrap();
        // The client can populate Submit's ID before Mach sends its request.
        error.issued_request_id = just_issued;
        let result = failure(&action, error);
        let value: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(value["request_id"], id.as_str());
        assert_eq!(value["error"]["code"], "overloaded");
        assert_eq!(value["error"]["context"]["effect"], "not_submitted");
        assert_eq!(
            value["error"]["context"]["earlier_attempt_unverified"].as_bool(),
            (!just_issued).then_some(true)
        );
    }
}

#[test]
fn cli_entrypoint_routes_static_config_and_removed_usage_without_runtime_discovery() {
    let strings = |args: &[&str]| args.iter().map(|s| (*s).into()).collect::<Vec<String>>();
    let output = run(&strings(&["--default-config"]));
    assert_eq!(output.code, 0);
    let config = Config::parse(&output.stdout).expect("entrypoint prints the actual config");
    assert_eq!(config.instance, "default");
    assert_eq!(
        config.retrieval.embedding,
        crate::core::embedding::EmbeddingProvider::Off
    );
    let removed = run(&strings(&["tab", "list"]));
    assert_eq!(removed.code, 2);
    assert!(removed.stderr.contains("Usage:"));
    assert!(removed.stdout.is_empty());
}

#[test]
fn cli_temporary_socket_canonicalizes_the_os_temp_prefix_before_private_namespace_binding() {
    let temp = TestTempDir::new();
    let actual = temp.path().join("actual");
    std::fs::create_dir(&actual).unwrap();
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&actual, &alias).unwrap();
    assert_eq!(
        temporary_socket(&alias).unwrap(),
        actual.canonicalize().unwrap().join("zynk/api.sock")
    );
    assert!(
        !actual.join("zynk").exists(),
        "path discovery must not create a namespace"
    );
}

#[test]
fn cli_status_human_shows_namespace_db_epoch_adapter_and_model_without_hiding_outages() {
    let data = serde_json::json!({"result":"ok","command":"zynk status","running":true,"instance":"alpha","socket_namespace":"/private/v4/api.sock","db":{"format":"zynk-message-v4","journal_mode":"wal","synchronous":"NORMAL"},"request_epoch":"epoch-1","adapter":{"name":"fake","available":true},"model":{"provider":"off","busy":false,"stalled":false}});
    let output = render(&Method::Status, data.clone(), false);
    assert_eq!(output.code, 0);
    for fragment in [
        "daemon: running",
        "instance: alpha",
        "socket: /private/v4/api.sock",
        "DB: zynk-message-v4 / wal / NORMAL",
        "request epoch: epoch-1",
        "adapter: fake (available)",
        "model: off (idle)",
    ] {
        assert!(
            output.stdout.contains(fragment),
            "missing {fragment:?}: {output:?}"
        );
    }
    let mut offline = data;
    offline["adapter"] = serde_json::json!({"available":false,"code":"backend_unavailable"});
    let output = render(&Method::Status, offline, false);
    assert_eq!(output.code, 0);
    assert!(output.stdout.contains("daemon: running"));
    assert!(output
        .stdout
        .contains("adapter: unavailable [backend_unavailable]"));
}
fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).into()).collect()
}
fn fixture() -> (TestTempDir, Locations) {
    let temp = TestTempDir::new();
    let locations = Locations {
        config: temp.path().join("config.toml"),
        state: temp.path().join("state"),
        socket: Ok(temp.path().join("api.sock")),
    };
    (temp, locations)
}
fn assert_no_runtime(locations: &Locations) {
    assert!(!locations.state.exists());
    assert!(!locations.socket.as_ref().unwrap().exists());
}

fn identity_output(input: &[&str], value: serde_json::Value) -> Output {
    let Action::Rpc { method, json } = crate::cli::parse(&args(input)).unwrap() else {
        panic!("expected an identity request");
    };
    render(&method, value, json)
}

#[test]
fn presentation_e1_who_uses_roster_rows_and_whoami_uses_the_header_form() {
    let roster = serde_json::json!({
        "result": "ok",
        "local": {
            "name": "void",
            "panes": [
                {"kind": "claude", "pane": "301fae", "label": "sysadmin", "host": "local-id",
                 "address": "local-id/rex/block:00000000-0000-0000-0000-000000301fae"}
            ],
            "unavailable": []
        }
    });
    let output = identity_output(&["who"], roster);
    assert_eq!(output.code, 0);
    assert!(
        output.stdout.contains("Kind    Pane    Label"),
        "{output:?}"
    );
    assert!(
        output.stdout.contains("claude  301fae  sysadmin"),
        "{output:?}"
    );
    let identity = identity_output(
        &["whoami"],
        serde_json::json!({
            "result": "ok", "agent": "claude", "label": "sysadmin", "selector": "301fae",
            "instance": "void", "cwd": "/fixture"
        }),
    );
    assert_eq!(identity.code, 0);
    assert_eq!(
        identity.stdout,
        "claude sysadmin (301fae)\nInstance: void\nCwd: /fixture\n"
    );
}

#[test]
fn e1_who_shows_participants_and_unavailable_panes_in_text() {
    let data = serde_json::json!({
        "result": "ok",
        "command": "zynk who",
        "type": "zynk_who_result",
        "socket_namespace": "/fixture/api.sock",
        "participants": [
            {"pane": "alpha/rex/block:a", "endpoint": "block:a", "agent": "claude"},
            {"pane": "alpha/rex/block:b", "endpoint": "block:b"},
            {"pane": "alpha/rex/block:c", "endpoint": "block:c", "identity_verification": "unverified"}
        ],
        "unavailable": [
            {"pane": "alpha/rex/block:d", "endpoint": "block:d", "reason": "no_live_process"}
        ],
        "next": "qualified endpoints belong only to this runtime"
    });
    let json = identity_output(&["who", "--json"], data.clone());
    assert_eq!(json.code, 0);
    assert_eq!(json.stdout, format!("{data}\n"));
    assert!(json.stderr.is_empty());
    let human = identity_output(
        &["who"],
        serde_json::json!({
            "result": "ok",
            "local": {
                "name": "alpha",
                "panes": [
                    {"kind": "claude", "pane": "301fae", "label": "sysadmin"},
                    {"kind": "plain", "pane": "aabb11", "label": "shell"},
                    {"kind": "unverified", "pane": "aabb12", "label": null}
                ],
                "unavailable": data["unavailable"]
            }
        }),
    );
    assert_eq!(human.code, 0);
    assert!(human.stderr.is_empty());
    assert_eq!(
        human.stdout,
        concat!(
            "alpha\n",
            "Kind        Pane    Label\n",
            "claude      301fae  sysadmin\n",
            "plain       aabb11  -\n",
            "unverified  aabb12  -\n",
            "\nUnavailable panes\n",
            "-  alpha/rex/block:d  no live process\n",
        )
    );
}

#[test]
fn history_named_w1_linked_roster_aligns_escaped_columns_per_host() {
    let data = serde_json::json!({
        "result": "ok",
        "local": {"name": "void", "panes": [
            {"kind": "claude", "pane": "301fae", "label": "管理者"},
            {"kind": "pi", "pane": "aa11bbcc", "label": "line\nbreak"}
        ]},
        "remote": {"name": "macmini", "available": true, "panes": [
            {"kind": "pi", "pane": "macmini::afe7cc", "label": "研究"},
            {"kind": "agy", "pane": "macmini::0ffcf7", "label": null}
        ]}
    });
    let output = identity_output(&["who", "--linked"], data.clone());
    assert_eq!(
        output.stdout,
        concat!(
            "void\n",
            "Kind    Pane      Label\n",
            "claude  301fae    管理者\n",
            "pi      aa11bbcc  line\\nbreak\n",
            "\nmacmini\n",
            "Kind  Pane             Label\n",
            "pi    macmini::afe7cc  研究\n",
            "agy   macmini::0ffcf7  -\n",
        )
    );
    let json = identity_output(&["who", "--linked", "--json"], data.clone());
    assert_eq!(json.stdout, format!("{data}\n"));
}

#[test]
fn v9_g2_unavailable_text_uses_dash_and_proved_tokens() {
    let data = serde_json::json!({
        "result": "ok",
        "local": {"name": "void", "panes": [], "unavailable": [{
            "pane": "local/rex/block:00000000-0000-0000-0000-0000000ffcf7",
            "kind": "agy", "display_pane": "0ffcf7", "reason": "owner_unverified"
        }]},
        "remote": {"name": "macmini", "available": true, "panes": [], "unavailable": [
            {"pane": "peer/rex/block:00000000-0000-0000-0000-000000afe7cc",
             "kind": "pi", "display_pane": "macmini::afe7cc", "reason": "no_live_process"},
            {"pane": "peer/rex/block:00000000-0000-0000-0000-000000beef12",
             "display_pane": "macmini::beef12", "reason": "root_changed"},
            {"pane": "peer/rex/block:ambiguous", "reason": "root_unproven"}
        ]}
    });
    let machine = serde_json::json!({
        "result": "ok",
        "command": "zynk who",
        "type": "zynk_who_result",
        "socket_namespace": "/fixture/api.sock",
        "participants": [],
        "unavailable": [{
            "pane": "local/rex/block:00000000-0000-0000-0000-0000000ffcf7",
            "endpoint": "block:00000000-0000-0000-0000-0000000ffcf7",
            "reason": "owner_unverified"
        }],
        "next": "qualified endpoints belong only to this runtime"
    });
    let json = identity_output(&["who", "--json"], machine.clone());
    assert_eq!(json.stdout, format!("{machine}\n"));
    println!("V9_G2_LOCAL_JSON={}", json.stdout.trim_end());
    let plain = identity_output(&["who"], data.clone());
    let output = identity_output(&["who", "--linked"], data);

    assert!(
        plain.stdout.contains("-  0ffcf7  owner unverified\n")
            && output.stdout.contains("-  0ffcf7  owner unverified\n"),
        "stale agy kind must render as a dash: {plain:?}, {output:?}"
    );
    assert!(
        output
            .stdout
            .contains("-  macmini::afe7cc           no live process\n"),
        "{output:?}"
    );
    assert!(
        output
            .stdout
            .contains("-  macmini::beef12           root changed\n"),
        "{output:?}"
    );
    assert!(
        output
            .stdout
            .contains("-  peer/rex/block:ambiguous  root unproven\n"),
        "{output:?}"
    );
}

#[test]
fn e1_who_names_an_empty_roster() {
    let output = identity_output(
        &["who"],
        serde_json::json!({"result": "ok", "local": {"name": "alpha", "panes": [], "unavailable": []}}),
    );
    assert_eq!(output.code, 0);
    assert_eq!(output.stdout, "alpha\nNo live participants.\n");
}

#[test]
fn e1_whoami_shows_the_caller_pane_kind_and_optional_cwd() {
    let mut data = serde_json::json!({
        "result": "ok",
        "command": "zynk whoami",
        "type": "zynk_whoami_result",
        "socket_namespace": "/fixture/api.sock",
        "agent": "codex",
        "pane": "alpha/rex/block:a",
        "endpoint": "block:a",
        "cwd": "/fixture/with\nline break",
        "next": "identity is the native pane and live Rex program_status kind"
    });
    let json = identity_output(&["whoami", "--json"], data.clone());
    assert_eq!(json.code, 0);
    assert_eq!(json.stdout, format!("{data}\n"));
    assert!(json.stderr.is_empty());
    data["selector"] = "301fae".into();
    data["instance"] = "alpha".into();
    let human = identity_output(&["whoami"], data.clone());
    assert_eq!(human.code, 0);
    assert!(human.stderr.is_empty());
    assert_eq!(
        human.stdout,
        "codex 301fae\nInstance: alpha\nCwd: /fixture/with\\nline break\n"
    );
    data.as_object_mut().unwrap().remove("cwd");
    data.as_object_mut().unwrap().remove("agent");
    let plain = identity_output(&["whoami"], data);
    assert_eq!(plain.stdout, "plain 301fae\nInstance: alpha\nCwd: -\n");
}

#[test]
fn e1_identity_refusals_remain_visible_in_both_formats() {
    let (_temp, locations) = fixture();
    std::fs::write(&locations.config, "broken {{ config").unwrap();
    for command in ["who", "whoami"] {
        let cli_json = run_with(&args(&[command, "--json"]), &locations);
        assert_eq!(cli_json.code, 1);
        let data: serde_json::Value = serde_json::from_str(&cli_json.stdout).unwrap();
        assert_eq!(data["code"], "config_invalid");
        assert_eq!(cli_json.stdout, format!("{data}\n"));
        let cli_text = run_with(&args(&[command]), &locations);
        assert_eq!(cli_text.code, 1);
        assert!(cli_text.stdout.starts_with("[config_invalid] "));
        assert!(cli_text.stdout.contains(data["next"].as_str().unwrap()));

        let data = serde_json::json!({
            "result": "failed", "command": format!("zynk {command}"),
            "code": "backend_unavailable", "message": "Rex read deadline elapsed",
            "context": {"rex_operation": "block.method"},
            "next": "check Rex status"
        });
        let json = identity_output(&[command, "--json"], data.clone());
        assert_eq!(json.code, 1);
        assert_eq!(json.stdout, format!("{data}\n"));
        let human = identity_output(&[command], data);
        assert_eq!(human.code, 1);
        assert_eq!(
            human.stdout,
            "[backend_unavailable] Rex read deadline elapsed\ncheck Rex status\n"
        );
    }
    assert_no_runtime(&locations);
}

#[test]
fn cli_execution_config_goldens_reject_future_backends_and_test_only_providers() {
    let (_temp, locations) = fixture();
    for name in ["herdr-core", "orca", "t3-code", "fake"] {
        std::fs::write(&locations.config, format!("[backend]\nname={name:?}\n")).unwrap();
        let output = run_with(&args(&["config", "check"]), &locations);
        assert_eq!(output.code, 1);
        let json: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(json["result"], "failed");
        assert_eq!(json["command"], "zynk config check");
        assert_eq!(json["code"], "config_invalid");
        assert!(json["message"].is_string());
        assert_no_runtime(&locations);
    }
    std::fs::write(&locations.config, "[retrieval]\nembedding='fake'\n").unwrap();
    assert_eq!(run_with(&args(&["config", "check"]), &locations).code, 1);
    std::fs::write(&locations.config, "[backend]\nname='rex'\n").unwrap();
    let output = run_with(&args(&["config", "check"]), &locations);
    assert_eq!(output.code, 0);
    let json: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(json["result"], "ok");
    assert_no_runtime(&locations);
}

#[test]
fn cli_execution_default_print_and_help_ignore_broken_config_without_autostart() {
    let (_temp, locations) = fixture();
    std::fs::write(&locations.config, "broken {{ config").unwrap();
    let output = run_with(&args(&["--default-config"]), &locations);
    assert_eq!(output.code, 0);
    let config = crate::core::config::Config::parse(&output.stdout).unwrap();
    let json = serde_json::to_value(config).unwrap();
    assert_eq!(json["instance"], "default");
    assert_eq!(json["header"]["style"], "full");
    assert_eq!(json["retrieval"]["embedding"], "off");
    assert_eq!(json["backend"]["name"], "rex");
    assert!(json["header"].get("verbose").is_none());
    assert!(json["header"].get("max_width").is_none());
    for input in [
        vec![],
        vec!["--help"],
        vec!["--version"],
        vec!["completion", "bash"],
    ] {
        assert_eq!(run_with(&args(&input), &locations).code, 0);
    }
    assert_eq!(
        std::fs::read_to_string(&locations.config).unwrap(),
        "broken {{ config"
    );
    assert_no_runtime(&locations);
}

#[test]
fn cli_execution_absent_status_reports_clearly_in_human_and_json_without_starting() {
    let (_temp, locations) = fixture();
    for json in [false, true] {
        let input = if json {
            vec!["status", "--json"]
        } else {
            vec!["status"]
        };
        let output = run_with(&args(&input), &locations);
        assert_eq!(output.code, 1);
        if json {
            let json: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
            assert_eq!(json["result"], "failed");
            assert_eq!(json["command"], "zynk status");
            assert_eq!(json["code"], "local_zynk_unavailable");
            assert_eq!(json["running"], false);
            assert_eq!(json["instance"], "default");
            assert_eq!(
                json["socket_namespace"],
                locations.socket.as_ref().unwrap().to_str().unwrap()
            );
        } else {
            assert!(output.stdout.contains("not running"));
        }
        assert_no_runtime(&locations);
    }
    assert!(!locations.config.exists());
}

#[test]
fn cli_execution_absent_send_and_reply_have_one_complete_f4_without_delivery_fields() {
    let (_temp, locations) = fixture();
    for command in ["send", "reply"] {
        let output = run_with(
            &args(&[command, "host/rex/block", "--", "body"]),
            &locations,
        );
        assert_eq!(output.code, 1);
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout.lines().count(), 1);
        let json: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(json["result"], "failed");
        assert_eq!(json["command"], format!("zynk {command}"));
        assert_eq!(json["error"]["code"], "local_zynk_unavailable");
        for field in ["delivery_status", "proof", "submitted_at"] {
            assert!(json.get(field).is_none());
        }
        assert_no_runtime(&locations);
    }
}

#[test]
fn cli_execution_instance_mismatch_and_malformed_usage_refuse_before_binding() {
    let (_temp, locations) = fixture();
    std::fs::write(&locations.config, "instance='one'\n").unwrap();
    let output = run_with(&args(&["server", "run", "--instance", "two"]), &locations);
    assert_eq!(output.code, 1);
    let json: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(json["code"], "instance_mismatch");
    for bad in [
        vec!["query", "alpha", "--exact", "--mode", "vector"],
        vec!["query", "alpha", "--fts-syntax", "--mode", "vector"],
        vec!["query", "alpha", "--fts-syntax", "--exact"],
    ] {
        let output = run_with(&args(&bad), &locations);
        assert_eq!(output.code, 1, "{bad:?}");
        assert!(
            output.stdout.starts_with("query failed [invalid_filter]: "),
            "{bad:?}"
        );
        assert!(output.stderr.is_empty(), "{bad:?}");
        assert_no_runtime(&locations);
    }
}

#[test]
fn cli_execution_legacy_query_errors_keep_the_read_f4_instead_of_stderr_only_usage() {
    let (_temp, locations) = fixture();
    std::fs::write(&locations.config, "broken config").unwrap();
    for (input, code) in [
        (
            vec!["query", "alpha", "--since", "yesterday", "--json"],
            "invalid_filter",
        ),
        (
            vec!["query", "alpha", "--unknown", "--json"],
            "invalid_filter",
        ),
        (vec!["query", "--json"], "invalid_query"),
    ] {
        let output = run_with(&args(&input), &locations);
        assert_eq!(
            output.code, 1,
            "legacy query filter errors are read F4, not bare usage"
        );
        assert!(output.stderr.is_empty());
        let value: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(value["result"], "failed");
        assert_eq!(value["command"], "zynk query");
        assert_eq!(value["code"], code);
        assert!(value["context"].is_object());
        assert!(value["next"].is_string());
        assert!(value.get("results").is_none());
        assert_no_runtime(&locations);
    }
}

#[test]
fn final_names_v3_config_refuses_with_archive_guidance_without_creating_state() {
    let temp = TestTempDir::new();
    let config = temp.path().join("zynk/config.toml");
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    let original = b"[zynk]\nsqlite_home='legacy'\n[header]\nverbose=false\nmax_width=100\n";
    std::fs::write(&config, original).unwrap();
    let locations = Locations {
        config: config.clone(),
        state: temp.path().join("state/zynk"),
        socket: Ok(temp.path().join("run/zynk/api.sock")),
    };
    let result = run_with(&["config".into(), "check".into()], &locations);
    assert_eq!(result.code, 1, "{result:?}");
    let value: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(value["code"], "config_invalid");
    assert!(
        value["message"].as_str().unwrap().contains("Archive"),
        "{value}"
    );
    assert!(
        value["message"].as_str().unwrap().contains("v3 config"),
        "{value}"
    );
    assert_eq!(std::fs::read(config).unwrap(), original);
    assert!(!locations.state.exists());
    assert!(!locations.socket.unwrap().exists());
}
