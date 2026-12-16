use super::*;
use crate::{
    core::{message::SendCommand, request_id::Epoch},
    store::retrieval::QueryMode,
};
fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| (*v).into()).collect()
}

#[test]
fn cli_static_help_version_config_and_completion_have_no_runtime_dependency() {
    for (input, expected) in [
        (vec![], "help"),
        (vec!["--help"], "help"),
        (vec!["--version"], "version"),
        (vec!["--default-config"], "default_config"),
        (vec!["config", "check"], "config_check"),
        (vec!["completion", "zsh"], "completion"),
        (vec!["completions", "bash"], "completion"),
    ] {
        let value = serde_json::to_value(parse(&args(&input)).unwrap()).unwrap();
        assert_eq!(value["action"], expected);
    }
}

#[test]
fn cli_query_modes_keep_legacy_filters_and_exact_is_not_ignored_by_vector() {
    for mode in ["auto", "fts", "vector", "hybrid"] {
        let action = parse(&args(&[
            "query", "alpha", "beta", "--mode", mode, "--json", "--trace", "T", "--agent", "pi",
            "--limit", "7",
        ]))
        .unwrap();
        let Action::Rpc {
            method:
                Method::Query {
                    text,
                    filters,
                    mode: actual,
                },
            json,
        } = action
        else {
            panic!("query")
        };
        assert_eq!(text, "alpha beta");
        assert!(json);
        assert_eq!(filters.trace_id.as_deref(), Some("T"));
        assert_eq!(filters.agent.as_deref(), Some("pi"));
        assert_eq!(filters.limit, 7);
        assert_eq!(serde_json::to_value(actual).unwrap(), mode);
        let exact = parse(&args(&["query", "alpha", "--mode", mode, "--exact"]));
        let fts_syntax = parse(&args(&["query", "alpha", "--mode", mode, "--fts-syntax"]));
        if matches!(mode, "vector" | "hybrid") {
            assert!(exact.is_err());
            assert!(fts_syntax.is_err());
        } else {
            assert!(exact.is_ok());
            assert!(fts_syntax.is_ok());
        }
        assert!(parse(&args(&[
            "query",
            "alpha",
            "--mode",
            mode,
            "--exact",
            "--fts-syntax",
        ]))
        .is_err());
    }
    assert!(parse(&args(&["query", "   "])).is_err());
    for prefix in [vec!["query", "alpha"], vec!["zynk", "query", "alpha"]] {
        assert!(matches!(
            parse(&args(&prefix)).unwrap(),
            Action::Rpc {
                method: Method::Query {
                    mode: QueryMode::Auto,
                    ..
                },
                json: false
            }
        ));
    }
}

#[test]
fn next_hint_cli_reports_lexical_refusal_before_dial() {
    use serde_json::json;

    let locations = execution::Locations {
        config: "/unused/config.toml".into(),
        state: "/unused/state".into(),
        socket: Err("unused socket".into()),
    };
    let cases = [
        (
            &["--exact"][..],
            "--exact cannot be combined with --mode hybrid",
            json!({"mode":"hybrid","exact":true}),
            "use --mode auto or --mode fts with --exact, or drop --exact for hybrid ranking",
        ),
        (
            &["--fts-syntax"][..],
            "--fts-syntax cannot be combined with --mode hybrid",
            json!({"mode":"hybrid","fts_syntax":true}),
            "use --mode auto or --mode fts with --fts-syntax, or drop --fts-syntax for hybrid ranking",
        ),
        (
            &["--exact", "--fts-syntax"][..],
            "--fts-syntax cannot be combined with --exact",
            json!({"exact":true,"fts_syntax":true}),
            "use --mode auto or --mode fts with either --exact or --fts-syntax, or drop both flags for hybrid ranking",
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (flags, message, context, next) in cases {
        let mut input = vec!["query", "GO landing #696", "--mode", "hybrid", "--json"];
        input.extend(flags);
        let result = execution::run_with(&args(&input), &locations);
        let value: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(result.code, 1, "{value}");
        assert!(result.stderr.is_empty());
        assert_eq!(value["code"], "invalid_filter", "{value}");
        assert_eq!(value["message"], message);
        observed.push((value["context"].clone(), value["next"].clone()));
        expected.push((context, json!(next)));
    }
    assert_eq!(observed, expected);
}

#[test]
fn next_hint_cli_preserves_generic_since_hint() {
    let locations = execution::Locations {
        config: "/unused/config.toml".into(),
        state: "/unused/state".into(),
        socket: Err("unused socket".into()),
    };
    let since = execution::run_with(
        &args(&["query", "alpha", "--since", "yesterday", "--json"]),
        &locations,
    );
    let value: serde_json::Value = serde_json::from_str(&since.stdout).unwrap();
    assert_eq!(since.code, 1);
    assert_eq!(value["code"], "invalid_filter");
    assert_eq!(value["context"], serde_json::json!({}));
    assert_eq!(
        value["next"],
        "correct the filter value (--since must be RFC3339; --limit a non-negative integer)"
    );
}

#[test]
fn h2_cli_vector_and_dual_flag_refusals_use_query_output() {
    use serde_json::json;

    let locations = execution::Locations {
        config: "/unused/config.toml".into(),
        state: "/unused/state".into(),
        socket: Err("unused socket".into()),
    };
    let cases = [
        (
            "vector",
            &["--exact"][..],
            "--exact cannot be combined with --mode vector",
            json!({"mode":"vector","exact":true}),
            "use --mode auto or --mode fts with --exact, or drop --exact for vector ranking",
        ),
        (
            "vector",
            &["--fts-syntax"][..],
            "--fts-syntax cannot be combined with --mode vector",
            json!({"mode":"vector","fts_syntax":true}),
            "use --mode auto or --mode fts with --fts-syntax, or drop --fts-syntax for vector ranking",
        ),
        (
            "vector",
            &["--exact", "--fts-syntax"][..],
            "--fts-syntax cannot be combined with --exact",
            json!({"exact":true,"fts_syntax":true}),
            "use --mode auto or --mode fts with either --exact or --fts-syntax, or drop both flags for vector ranking",
        ),
        (
            "auto",
            &["--exact", "--fts-syntax"][..],
            "--fts-syntax cannot be combined with --exact",
            json!({"exact":true,"fts_syntax":true}),
            "use either --exact or --fts-syntax, not both",
        ),
        (
            "fts",
            &["--exact", "--fts-syntax"][..],
            "--fts-syntax cannot be combined with --exact",
            json!({"exact":true,"fts_syntax":true}),
            "use either --exact or --fts-syntax, not both",
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (mode, flags, message, context, next) in cases {
        let mut input = vec!["query", "alpha", "--mode", mode];
        input.extend(flags);
        let human = execution::run_with(&args(&input), &locations);
        input.push("--json");
        let structured = execution::run_with(&args(&input), &locations);
        observed.push((
            human.code,
            human.stdout,
            human.stderr.is_empty(),
            structured.code,
            serde_json::from_str::<serde_json::Value>(&structured.stdout).ok(),
            structured.stderr.is_empty(),
        ));
        expected.push((
            1,
            format!("query failed [invalid_filter]: {message}\n"),
            true,
            1,
            Some(json!({
                "result":"failed", "command":"zynk query", "code":"invalid_filter",
                "message":message, "context":context, "next":next
            })),
            true,
        ));
    }
    assert_eq!(observed, expected);
}

#[test]
fn cli_send_keeps_leading_options_and_literal_body_barrier_with_issued_ids() {
    let id = Epoch::random().unwrap().issue().unwrap();
    for (verb, command) in [
        ("send", SendCommand::ZynkSend),
        ("reply", SendCommand::ZynkReply),
    ] {
        let action = parse(&args(&[
            verb,
            "host/rex/block",
            "--trace",
            "inherit",
            "--request-id",
            id.as_str(),
            "--type",
            "request-review",
            "--force",
            "--",
            "literal",
            "--help",
            "--force",
            "--request_id",
        ]))
        .unwrap();
        let Action::Rpc {
            method: Method::Submit(params),
            json,
        } = action
        else {
            panic!("submit")
        };
        assert!(json);
        assert_eq!(params.command, command);
        assert!(params.force);
        assert_eq!(params.body, "literal --help --force --request_id");
        assert_eq!(params.message_type.as_deref(), Some("request-review"));
        assert_eq!(params.request_id.as_deref(), Some(id.as_str()));
        assert!(matches!(
            parse(&args(&[verb, "--retry-request", id.as_str()])).unwrap(),
            Action::Rpc {
                method: Method::Reconcile { .. },
                ..
            }
        ));
        assert!(parse(&args(&[
            verb,
            "host/rex/block",
            "--request-id",
            "raw-literal",
            "body"
        ]))
        .is_err());
    }
}

#[test]
fn h3_send_reply_refuse_unknown_options_and_missing_or_attached_values() {
    let locations = execution::Locations {
        config: "/unused/config.toml".into(),
        state: "/unused/state".into(),
        socket: Err("unused socket".into()),
    };
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for verb in ["send", "reply"] {
        for token in ["--json", "--spelling-12=value", "--dry_run=value", "-n"] {
            let run = execution::run_with(
                &args(&[verb, "host/rex/b", token, "--", "body"]),
                &locations,
            );
            observed.push((
                run.code,
                run.stdout.is_empty(),
                run.stderr.lines().next().unwrap_or_default().to_owned(),
            ));
            expected.push((
                2,
                true,
                format!("unknown {verb} option {token}. Put -- before text that starts with -."),
            ));
        }
        for option in ["--type", "--trace", "--request-id"] {
            let attached = format!("{option}=note");
            let run = execution::run_with(
                &args(&[verb, "host/rex/b", &attached, "--", "body"]),
                &locations,
            );
            observed.push((
                run.code,
                run.stdout.is_empty(),
                run.stderr.lines().next().unwrap_or_default().to_owned(),
            ));
            expected.push((
                2,
                true,
                format!("{option} requires a separate value. Use {option} VALUE."),
            ));

            let run = execution::run_with(&args(&[verb, "host/rex/b", option]), &locations);
            observed.push((
                run.code,
                run.stdout.is_empty(),
                run.stderr.lines().next().unwrap_or_default().to_owned(),
            ));
            expected.push((2, true, format!("{option} needs a value")));
        }
    }
    assert_eq!(observed, expected);
}

#[test]
fn h3_send_reply_help_before_body_prints_usage() {
    let locations = execution::Locations {
        config: "/unused/config.toml".into(),
        state: "/unused/state".into(),
        socket: Err("unused socket".into()),
    };
    let mut observed = Vec::new();
    for verb in ["send", "reply"] {
        for flag in ["--help", "-h"] {
            for input in [
                vec![verb, flag],
                vec![verb, "host/rex/b", "--type", "note", flag],
            ] {
                let run = execution::run_with(&args(&input), &locations);
                observed.push((
                    run.code,
                    run.stderr.is_empty(),
                    run.stdout.contains("Usage:"),
                    run.stdout.contains("send TARGET [--type T] [--trace ID|inherit] [--request-id ID] [--force] [--] TEXT"),
                    run.stdout.contains("reply TARGET [--type T] [--trace ID|inherit] [--request-id ID] [--force] [--] TEXT"),
                    run.stdout.contains("Unknown leading options are refused."),
                ));
            }
        }
    }
    assert_eq!(observed, vec![(0, true, true, true, true, true); 8]);
}

#[test]
fn h3_send_reply_keep_literal_body_boundaries() {
    let cases = [
        (&["--", "--json", "x"][..], "--json x"),
        (&["--help me please"][..], "--help me please"),
        (&["- item one"][..], "- item one"),
        (&["--- separator"][..], "--- separator"),
        (&["-5", "degrees"][..], "-5 degrees"),
        (&["-"][..], "-"),
        (&["---x"][..], "---x"),
        (
            &["hello", "world", "--json", "-h"][..],
            "hello world --json -h",
        ),
        (&["--", "--help"][..], "--help"),
        (&["hello", "world"][..], "hello world"),
    ];
    for verb in ["send", "reply"] {
        for (body, expected) in cases {
            let mut input = vec![verb, "host/rex/b"];
            input.extend(body);
            let Action::Rpc {
                method: Method::Submit(params),
                json: true,
            } = parse(&args(&input)).unwrap()
            else {
                panic!("expected literal submit {input:?}");
            };
            assert_eq!(params.body, expected, "{input:?}");
            assert!(params.message_type.is_none());
            assert!(params.trace.is_none());
            assert!(params.request_id.is_none());
        }
    }
}

#[test]
fn cli_status_and_server_lifecycle_are_distinct_and_backfill_is_explicit() {
    for json in [false, true] {
        let input = if json {
            vec!["status", "--json"]
        } else {
            vec!["status"]
        };
        assert!(
            matches!(parse(&args(&input)).unwrap(), Action::Rpc { method: Method::Status, json: value } if value == json)
        );
    }
    assert!(
        matches!(parse(&args(&["server","run","--instance","work"])).unwrap(), Action::ServerRun { instance: Some(value) } if value == "work")
    );
    assert!(matches!(
        parse(&args(&["server", "stop"])).unwrap(),
        Action::Rpc {
            method: Method::Stop,
            ..
        }
    ));
    assert!(parse(&args(&["server", "status"])).is_err());
    assert!(matches!(
        parse(&args(&["db", "backfill-embeddings", "--json"])).unwrap(),
        Action::Rpc {
            method: Method::Backfill,
            json: true
        }
    ));
}

#[test]
fn unsupported_legacy_commands_remain_rejected() {
    assert!(parse(&args(&["pane", "move", "301fae"])).is_err());
    assert!(parse(&args(&["pane", "focus", "301fae"])).is_err());
    for command in [
        "workspace",
        "worktree",
        "tab",
        "session",
        "agent",
        "update",
        "channel",
        "message-received",
    ] {
        assert!(parse(&args(&[command])).is_err(), "{command}");
    }
    assert!(parse(&args(&["--remote", "macmini"])).is_err());
}

#[test]
fn db_import_is_removed_with_adopt_guidance_and_help_explains_adopt() {
    let locations = execution::Locations {
        config: std::path::PathBuf::from("/tmp/zynk-test-config.toml"),
        state: std::path::PathBuf::from("/tmp/zynk-test-state"),
        socket: Err("unused".into()),
    };
    for input in [vec!["db", "import"], vec!["db", "import", "--json"]] {
        let output = execution::run_with(&args(&input), &locations);
        assert_eq!(output.code, 2, "{input:?}: {:?}", output);
        assert!(
            output.stderr.contains(
                "v4 has no history import command; adopt moves a foreign file aside and starts an empty store"
            ),
            "{input:?}: stderr={}",
            output.stderr
        );
    }
    assert!(!execution::HELP.contains("adopt|import"));
    assert!(execution::HELP.contains("db backup"));
    assert!(execution::HELP.contains("db adopt"));
    assert!(execution::HELP.contains("empty"));
}

#[test]
fn cli_pane_and_wait_parse_all_in_scope_commands() {
    assert!(matches!(
        parse(&args(&["pane", "list", "--json"])).unwrap(),
        Action::Pane {
            command: pane::PaneCommand::List {
                json: true,
                workspace: None
            }
        }
    ));
    assert!(matches!(
        parse(&args(&["pane", "get", "301fae"])).unwrap(),
        Action::Pane {
            command: pane::PaneCommand::Get { .. }
        }
    ));
    assert!(matches!(
        parse(&args(&[
            "pane",
            "read",
            "301fae",
            "--source",
            "recent-unwrapped",
            "--lines",
            "25",
            "--format",
            "ansi"
        ]))
        .unwrap(),
        Action::Pane {
            command: pane::PaneCommand::Read {
                source: pane::ReadSource::RecentUnwrapped,
                lines: Some(25),
                format: pane::ReadFormat::Ansi,
                ..
            }
        }
    ));
    assert!(matches!(
        parse(&args(&["pane", "run", "301fae", "--", "--help"])).unwrap(),
        Action::Pane {
            command: pane::PaneCommand::Run { ref command, .. }
        } if command == "--help"
    ));
    assert!(matches!(
        parse(&args(&[
            "pane",
            "split",
            "301fae",
            "--direction",
            "down",
            "--cwd",
            "/tmp",
            "--",
            "sh",
            "-c",
            "echo hi"
        ]))
        .unwrap(),
        Action::Pane {
            command: pane::PaneCommand::Split {
                direction: pane::SplitDirection::Down,
                ..
            }
        }
    ));
    assert!(matches!(
        parse(&args(&["pane", "send-text", "301fae", "hello"])).unwrap(),
        Action::Pane {
            command: pane::PaneCommand::SendText { .. }
        }
    ));
    assert!(matches!(
        parse(&args(&["pane", "send-keys", "301fae", "ctrl+c", "enter"])).unwrap(),
        Action::Pane {
            command: pane::PaneCommand::SendKeys { .. }
        }
    ));
    assert!(matches!(
        parse(&args(&["pane", "close", "301fae"])).unwrap(),
        Action::Pane {
            command: pane::PaneCommand::Close { .. }
        }
    ));
    assert!(matches!(
        parse(&args(&[
            "wait",
            "output",
            "301fae",
            "--regex",
            "done-[0-9]+",
            "--timeout",
            "500"
        ]))
        .unwrap(),
        Action::Wait {
            command: pane::WaitCommand::Output {
                matcher: pane::OutputMatch::Regex(_),
                format: pane::ReadFormat::Text,
                timeout_ms: Some(500),
                ..
            }
        }
    ));
    // SF-5 & SF-6: --raw -> Ansi, --regex before <id>, leading-'-' pattern, duplicate --regex refused
    assert!(matches!(
        parse(&args(&[
            "wait",
            "output",
            "--regex",
            "-err-[0-9]+",
            "301fae",
            "--raw"
        ]))
        .unwrap(),
        Action::Wait {
            command: pane::WaitCommand::Output {
                ref id,
                matcher: pane::OutputMatch::Regex(ref pat),
                format: pane::ReadFormat::Ansi,
                ..
            }
        } if id == "301fae" && pat == "-err-[0-9]+"
    ));
    assert!(matches!(
        parse(&args(&[
            "wait",
            "output",
            "--regex",
            "--match",
            "-err",
            "301fae"
        ]))
        .unwrap(),
        Action::Wait {
            command: pane::WaitCommand::Output {
                ref id,
                matcher: pane::OutputMatch::Regex(ref pat),
                ..
            }
        } if id == "301fae" && pat == "-err"
    ));
    assert!(parse(&args(&[
        "wait", "output", "301fae", "--regex", "a", "--regex", "b"
    ]))
    .is_err());
    assert!(parse(&args(&[
        "wait",
        "output",
        "301fae",
        "--regex=a",
        "--regex",
        "b"
    ]))
    .is_err());
    assert!(parse(&args(&[
        "wait", "output", "301fae", "--match", "a", "--regex", "--regex"
    ]))
    .is_err());
    assert!(parse(&args(&[
        "wait",
        "output",
        "301fae",
        "--match",
        "a",
        "--regex=b"
    ]))
    .is_err());
    assert!(parse(&args(&["wait", "output", "301fae", "--regex"])).is_err());
    assert!(matches!(
        parse(&args(&[
            "wait",
            "agent-status",
            "301fae",
            "--status",
            "idle",
            "--timeout",
            "1000"
        ]))
        .unwrap(),
        Action::Wait {
            command: pane::WaitCommand::AgentStatus {
                status: pane::AgentStatus::Idle,
                timeout_ms: Some(1000),
                ..
            }
        }
    ));
}

#[test]
fn cli_read_grammar_and_malformed_filters_never_turn_into_other_commands() {
    for input in [
        vec!["thread", "msg_A", "--json"],
        vec!["inbox", "--agent", "pi", "--limit", "2"],
        vec!["trace", "T"],
        vec!["whoami"],
        vec!["who", "--json"],
        vec!["request-id"],
        vec!["db", "status"],
    ] {
        assert!(matches!(parse(&args(&input)).unwrap(), Action::Rpc { .. }));
    }
    for input in [
        vec!["query", "alpha", "--mode", "random"],
        vec!["query", "alpha", "--since", "yesterday"],
        vec!["query", "alpha", "--limit", "-1"],
        vec!["inbox", "--verified"],
        vec!["send"],
        vec!["reply", "--retry-request", "literal"],
    ] {
        assert!(parse(&args(&input)).is_err(), "{input:?}");
    }
}

#[test]
fn cli_retry_flag_with_a_target_never_turns_into_a_fresh_message_body() {
    let id = Epoch::random().unwrap().issue().unwrap();
    for verb in ["send", "reply"] {
        assert!(
            parse(&args(&[
                verb,
                "host/rex/block",
                "--retry-request",
                id.as_str()
            ]))
            .is_err(),
            "reconciliation must not be interpreted as a new body and issued a fresh request ID"
        );
        let action = parse(&args(&[
            verb,
            "host/rex/block",
            "--",
            "--retry-request",
            id.as_str(),
        ]))
        .unwrap();
        let Action::Rpc {
            method: Method::Submit(params),
            ..
        } = action
        else {
            panic!("literal body")
        };
        assert_eq!(params.body, format!("--retry-request {}", id.as_str()));
    }
}
