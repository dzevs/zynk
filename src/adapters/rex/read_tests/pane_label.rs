use super::*;
use crate::{
    cli::execution::{run_with, Locations},
    core::config::Config,
    service::daemon::{Daemon, ServiceOptions},
    store::StoreIdentity,
};
use sqlx::Connection;

const BLOCK_0: &str = "block:00000000-0000-0000-0000-000000301fae";
const BLOCK_1: &str = "block:00000000-0000-0000-0000-000000abcdef";
const BLOCK_2: &str = "block:00000000-0000-0000-0000-000000fedcba";
const SESS_0: &str = "session:00000000-0000-0000-0000-000000000010";
const SESS_1: &str = "session:00000000-0000-0000-0000-000000000011";
const SESS_2: &str = "session:00000000-0000-0000-0000-000000000012";

struct InboxIngress {
    adapter: RexAdapter,
    root: Mutex<Snapshot>,
}

impl crate::authority::LocalIngress for InboxIngress {
    async fn caller(
        &self,
        _: &crate::authority::UnixCaller,
        method: &crate::core::protocol::Method,
    ) -> Result<crate::authority::VerifiedSender, crate::core::message::SendError> {
        let caller = *self.root.lock().unwrap();
        crate::authority::fixture_read_sender_for(self.adapter.clone(), caller, method).await
    }
}

#[tokio::test]
async fn history_named_g3_implicit_inbox_uses_the_native_callers_header_form() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::configured(3, "host", true).await;
            configure_blocks(
                &fixture,
                &[
                    (SESS_0, "editable", BLOCK_0, "implementer", "/fixture"),
                    (SESS_1, "unlabeled", BLOCK_1, "", "/fixture"),
                    (SESS_2, "sender", BLOCK_2, "sender", "/fixture"),
                ],
            );
            let (options, locations, _) = setup_locations(&fixture);
            let ingress = Arc::new(InboxIngress {
                adapter: fixture.adapter.clone(),
                root: Mutex::new(fixture.roots[0]),
            });
            let daemon = Daemon::open(options, Arc::new(fixture.adapter.clone()), ingress.clone())
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let empty = cli_call(&locations, &["inbox"]).await;
            let empty_json = cli_call(&locations, &["inbox", "--json"]).await;
            *ingress.root.lock().unwrap() = fixture.roots[2];
            for (block, body) in [
                (BLOCK_0, "only for the labeled pane"),
                (BLOCK_1, "only for the unlabeled pane"),
            ] {
                let sent = cli_call(&locations, &["send", block, "--", body]).await;
                assert_eq!(sent.code, 0, "{}", sent.stdout);
            }
            *ingress.root.lock().unwrap() = fixture.roots[0];
            let labeled = cli_call(&locations, &["inbox"]).await;
            let labeled_json = cli_call(&locations, &["inbox", "--json"]).await;
            *ingress.root.lock().unwrap() = fixture.roots[1];
            let unlabeled = cli_call(&locations, &["inbox"]).await;
            let explicit = cli_call(&locations, &["inbox", "--agent", "pi"]).await;
            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            fixture.close().await;

            assert_eq!(
                empty.stdout,
                "inbox for pi implementer (301fae)\n0 message(s)\n"
            );
            assert!(
                labeled
                    .stdout
                    .starts_with("inbox for pi implementer (301fae)\n"),
                "{}",
                labeled.stdout
            );
            assert!(labeled.stdout.contains("only for the labeled pane"));
            assert!(!labeled.stdout.contains("only for the unlabeled pane"));
            assert!(
                unlabeled.stdout.starts_with("inbox for pi abcdef\n"),
                "{}",
                unlabeled.stdout
            );
            assert!(unlabeled.stdout.contains("only for the unlabeled pane"));
            assert!(!unlabeled.stdout.contains("only for the labeled pane"));
            assert!(
                explicit
                    .stdout
                    .starts_with("inbox for pi\nexplicit label-wide history\n"),
                "{}",
                explicit.stdout
            );
            assert!(explicit.stdout.contains("only for the unlabeled pane"));
            assert!(explicit.stdout.contains("only for the labeled pane"));
            for (output, count) in [(empty_json, 0), (labeled_json, 1)] {
                assert_eq!(output.code, 0, "{}", output.stdout);
                let row: Value = serde_json::from_str(&output.stdout).unwrap();
                assert_eq!(row["endpoint"], format!("host/rex/{BLOCK_0}"));
                assert_eq!(row["scope"], "endpoint");
                assert_eq!(row["count"], count);
                assert!(row.get("caller_heading").is_none());
            }
        })
        .await;
}

#[tokio::test]
async fn history_named_w2_local_unavailable_uses_catalog_suffix_and_keeps_json_bytes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::new(2).await;
            configure_blocks(&fixture, &[
                (SESS_0, "live", BLOCK_0, "abcdef", "/fixture"),
                (SESS_1, "unavailable", BLOCK_1, "former agy", "/fixture"),
            ]);
            fixture.model.lock().unwrap()["statuses"][BLOCK_1] = json!({
                "records": [{"app":"antigravity", "owner":{"pid":u32::MAX}, "state":"idle"}]
            });
            fixture.publish_model();
            let (options, locations, _) = setup_locations(&fixture);
            let namespace = options.socket.to_string_lossy().into_owned();
            let instance = options.config.instance.clone();
            let daemon = Daemon::open(options, Arc::new(fixture.adapter.clone()), Arc::new(LiveIngress {
                adapter: fixture.adapter.clone(), root: fixture.roots[0],
            })).await.unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let text = cli_call(&locations, &["who"]).await;
            let linked_text = cli_call(&locations, &["who", "--linked"]).await;
            let linked = cli_call(&locations, &["who", "--linked", "--json"]).await;
            let local = cli_call(&locations, &["who", "--json"]).await;
            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            fixture.close().await;

            assert_eq!(text.code, 0, "{}", text.stdout);
            assert_eq!(linked_text.code, 0, "{}", linked_text.stdout);
            for view in [text, linked_text] {
                assert!(view.stdout.contains("-  0abcdef  owner unverified\n"), "{}", view.stdout);
            }
            let canonical = format!("host/rex/{BLOCK_1}");
            let omitted = json!({"pane":canonical,"endpoint":BLOCK_1,"reason":"owner_unverified"});
            assert_eq!(linked.code, 0, "{}", linked.stdout);
            assert_eq!(linked.stdout, format!("{}\n", json!({
                "command":"zynk who", "result":"ok", "type":"zynk_who_roster_result",
                "socket_namespace":namespace,
                "local": {"name":instance, "panes":[{"address":format!("host/rex/{BLOCK_0}"),
                    "host":"host", "pane":"301fae", "kind":"pi", "label":"abcdef"}],
                    "unavailable":[{"host":"host", "address":canonical, "pane":canonical,
                      "endpoint":BLOCK_1,"reason":"owner_unverified"}]},
                "remote":{"available":false,"code":"backend_host_unregistered","message":"no Rex peer link is configured"}
            })));
            assert_eq!(local.code, 0, "{}", local.stdout);
            let plain: Value = serde_json::from_str(&local.stdout).unwrap();
            assert_eq!(plain["unavailable"], json!([omitted]));
        }).await;
}

struct LiveIngress {
    adapter: RexAdapter,
    root: Snapshot,
}

#[tokio::test]
async fn v8_only_live_literal_roots_shadow_named_remote_display() {
    let fixture = Fixture::new(2).await;
    const TOKEN: &str = "macmini::8829b3";
    configure_blocks(
        &fixture,
        &[
            (SESS_0, "destination", BLOCK_0, "reviewer", "/fixture"),
            (SESS_1, "literal", BLOCK_1, TOKEN, "/fixture"),
        ],
    );

    let adapter = &fixture.adapter;
    let live = fixture.model.lock().unwrap()["processes"][BLOCK_1].clone();
    for (process, shadowed) in [
        (json!({"child": null, "last_exit": {"exit_code": 0}}), false),
        (live, true),
    ] {
        fixture.model.lock().unwrap()["processes"][BLOCK_1] = process;
        fixture.publish_model();
        let candidates = adapter.literal_addresses(TOKEN).await.unwrap();
        assert_eq!(!candidates.is_empty(), shadowed);
        let target = adapter.resolve_local(BLOCK_0).await.unwrap();
        assert_eq!(
            target.catalog_address_is_free(TOKEN),
            !shadowed,
            "header collision permits exactly the live-candidate set"
        );
        let local = adapter
            .presentation_roster(None, None, true, RexAdapter::deadline())
            .await
            .unwrap();
        assert!(local.catalog_literals.unwrap().contains(TOKEN));
        assert_eq!(local.live_shadows.contains(TOKEN), shadowed);
        let result = crate::bridge::addressing::check_literal_collision(
            crate::bridge::addressing::parse(TOKEN, "host").unwrap(),
            &candidates,
        );
        if shadowed {
            assert_eq!(result.unwrap_err().code, "target_ambiguous");
        } else {
            assert!(result.is_ok());
        }
    }
    fixture.close().await;
}

impl crate::authority::LocalIngress for LiveIngress {
    async fn caller(
        &self,
        _: &crate::authority::UnixCaller,
        _: &crate::core::protocol::Method,
    ) -> Result<crate::authority::VerifiedSender, crate::core::message::SendError> {
        fixture_read_sender(self.adapter.clone(), self.root).await
    }
}

fn configure_blocks(fixture: &Fixture, specs: &[(&str, &str, &str, &str, &str)]) {
    let mut model = fixture.model.lock().unwrap();
    let mut sessions = Vec::new();
    let mut pages = serde_json::Map::new();
    let mut processes = serde_json::Map::new();
    let mut statuses = serde_json::Map::new();
    for (i, (session_id, session_label, block_id, block_label, cwd)) in specs.iter().enumerate() {
        let root = fixture.roots[i];
        sessions.push(json!({"session_id": session_id, "label": session_label}));
        pages.insert(
            (*session_id).to_owned(),
            json!({"blocks":[{"block_id": block_id, "creator_name": catalog::TERMINAL, "host_id": "host", "label": block_label}]}),
        );
        processes.insert(
            (*block_id).to_owned(),
            json!({
                "child": {"pid": root.principal.pid, "user_id": root.uid, "cwd": cwd},
                "foreground": {"pid": root.principal.pid, "user_id": root.uid, "cwd": cwd},
                "last_exit": null
            }),
        );
        statuses.insert(
            (*block_id).to_owned(),
            json!({"records":[{"app":"pi","owner":{"pid":root.principal.pid},"state":"working"}]}),
        );
    }
    model["status"]["session_count"] = json!(specs.len());
    model["sessions"] = json!({"sessions": sessions});
    model["pages"] = Value::Object(pages);
    model["processes"] = Value::Object(processes);
    model["statuses"] = Value::Object(statuses);
}

fn pasted_texts(fixture: &Fixture) -> Vec<String> {
    fixture
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| {
            frame["method"] == "block.event" && frame["payload"]["event"]["type"] == "paste"
        })
        .map(|frame| {
            frame["payload"]["event"]["payload"]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

fn input_events(fixture: &Fixture) -> usize {
    fixture
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| frame["method"] == "block.event")
        .count()
}

async fn cli_call(locations: &Locations, args: &[&str]) -> crate::cli::execution::Output {
    let locations = locations.clone();
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    tokio::task::spawn_blocking(move || run_with(&args, &locations))
        .await
        .unwrap()
}

fn setup_locations(fixture: &Fixture) -> (ServiceOptions, Locations, std::path::PathBuf) {
    let db = fixture.temp.path().join("store/messages.db");
    let socket = fixture.temp.path().join("run/z.sock");
    let options = ServiceOptions {
        socket: socket.clone(),
        db: db.clone(),
        config: Config::default(),
        identity: StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "default".into(),
        },
    };
    let locations = Locations {
        config: fixture.temp.path().join("config.toml"),
        state: fixture.temp.path().join("store"),
        socket: Ok(socket),
    };
    (options, locations, db)
}

#[tokio::test]
async fn pane_label_header_formats_label_short_id_and_shell_fallback() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::configured(3, "host", true).await;
            configure_blocks(
                &fixture,
                &[
                    (SESS_0, "ops-session", BLOCK_0, "sysadmin", "/owned/source"),
                    (SESS_1, "work-session", BLOCK_1, "shell", "/owned/target1"),
                    (SESS_2, "empty-session", BLOCK_2, "", "/owned/target2"),
                ],
            );
            let (options, locations, db) = setup_locations(&fixture);
            let daemon = Daemon::open(
                options,
                Arc::new(fixture.adapter.clone()),
                Arc::new(LiveIngress {
                    adapter: fixture.adapter.clone(),
                    root: fixture.roots[0],
                }),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let sent_shell = cli_call(&locations, &["send", BLOCK_1, "--", "to shell target"]).await;
            let sent_empty = cli_call(&locations, &["send", BLOCK_2, "--", "to empty target"]).await;

            // Rename block 2 to a real label and send again; header must show label + short id.
            fixture.model.lock().unwrap()["pages"][SESS_2]["blocks"][0]["label"] = json!("worker");
            let sent_labeled =
                cli_call(&locations, &["send", BLOCK_2, "--", "to labeled target"]).await;

            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();

            let pastes = pasted_texts(&fixture);
            let mut reader = crate::store::db::open_query_readonly_at(&db).await.unwrap();
            let stored: Vec<(String, String)> = sqlx::query_as(
                "SELECT p.pane_id, q.pane_id FROM messages m JOIN conversation_participants p ON p.id=m.from_participant_id JOIN conversation_participants q ON q.id=m.to_participant_id ORDER BY m.rowid",
            )
            .fetch_all(&mut reader)
            .await
            .unwrap();
            reader.close().await.unwrap();
            fixture.close().await;

            assert_eq!(sent_shell.code, 0, "{}", sent_shell.stdout);
            assert_eq!(sent_empty.code, 0, "{}", sent_empty.stdout);
            assert_eq!(sent_labeled.code, 0, "{}", sent_labeled.stdout);
            let sent_json: Value = serde_json::from_str(&sent_labeled.stdout).unwrap();
            assert_eq!(sent_json["from"]["pane"], format!("host/rex/{BLOCK_0}"));
            assert_eq!(sent_json["to"]["pane"], format!("host/rex/{BLOCK_2}"));

            assert_eq!(pastes.len(), 3);
            assert!(
                pastes[0].contains("from:  pi sysadmin (301fae)  cwd: /owned/source"),
                "{}",
                pastes[0]
            );
            assert!(
                pastes[0].contains("to:    pi abcdef  cwd: /owned/target1"),
                "{}",
                pastes[0]
            );
            assert!(!pastes[0].contains("ops-session"), "{}", pastes[0]);
            assert!(!pastes[0].contains("work-session"), "{}", pastes[0]);
            assert!(!pastes[0].contains("host/rex/"), "{}", pastes[0]);

            assert!(
                pastes[1].contains("to:    pi fedcba  cwd: /owned/target2"),
                "{}",
                pastes[1]
            );
            assert!(
                pastes[2].contains("to:    pi worker (fedcba)  cwd: /owned/target2"),
                "{}",
                pastes[2]
            );
            assert_eq!(
                stored[0],
                (format!("host/rex/{BLOCK_0}"), format!("host/rex/{BLOCK_1}"))
            );
            assert_eq!(
                stored[2],
                (format!("host/rex/{BLOCK_0}"), format!("host/rex/{BLOCK_2}"))
            );
        })
        .await;
}

#[tokio::test]
async fn pane_label_targets_by_label_short_id_and_bare_uuid() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::configured(2, "host", true).await;
            configure_blocks(
                &fixture,
                &[
                    (SESS_0, "alpha-sess", BLOCK_0, "sysadmin", "/owned/source"),
                    (SESS_1, "beta-sess", BLOCK_1, "worker", "/owned/target"),
                ],
            );
            let (options, locations, _) = setup_locations(&fixture);
            let daemon = Daemon::open(
                options,
                Arc::new(fixture.adapter.clone()),
                Arc::new(LiveIngress {
                    adapter: fixture.adapter.clone(),
                    root: fixture.roots[0],
                }),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let by_label = cli_call(&locations, &["send", "worker", "--", "by label"]).await;
            let by_short_lower = cli_call(&locations, &["send", "abcdef", "--", "by short"]).await;
            let by_short_upper = cli_call(&locations, &["send", "ABCDEF", "--", "by upper"]).await;
            let by_bare_uuid = cli_call(
                &locations,
                &[
                    "send",
                    "00000000-0000-0000-0000-000000abcdef",
                    "--",
                    "by uuid",
                ],
            )
            .await;
            let by_session = cli_call(&locations, &["send", "beta-sess", "--", "no session"]).await;
            let too_short = cli_call(&locations, &["send", "bcdef", "--", "too short"]).await;

            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            let pastes = pasted_texts(&fixture);
            fixture.close().await;

            for (name, out) in [
                ("label", &by_label),
                ("short_lower", &by_short_lower),
                ("short_upper", &by_short_upper),
                ("bare_uuid", &by_bare_uuid),
            ] {
                assert_eq!(out.code, 0, "{name}: {}", out.stdout);
                let parsed: Value = serde_json::from_str(&out.stdout).unwrap();
                assert_eq!(
                    parsed["to"]["pane"],
                    format!("host/rex/{BLOCK_1}"),
                    "{name}"
                );
            }
            assert_eq!(pastes.len(), 4);

            assert_eq!(by_session.code, 1, "{}", by_session.stdout);
            let sess_json: Value = serde_json::from_str(&by_session.stdout).unwrap();
            assert_eq!(sess_json["error"]["code"], "target_not_found");

            assert_eq!(too_short.code, 1, "{}", too_short.stdout);
            let short_json: Value = serde_json::from_str(&too_short.stdout).unwrap();
            assert_eq!(short_json["error"]["code"], "target_not_found");
        })
        .await;
}

#[tokio::test]
async fn pane_label_duplicate_label_and_label_vs_suffix_collision_refuse_without_typing() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::configured(3, "host", true).await;
            configure_blocks(
                &fixture,
                &[
                    (SESS_0, "sess-zero", BLOCK_0, "abcdef", "/owned/source"),
                    (SESS_1, "sess-one", BLOCK_1, "dup", "/owned/one"),
                    (SESS_2, "sess-two", BLOCK_2, "dup", "/owned/two"),
                ],
            );
            let (options, locations, _) = setup_locations(&fixture);
            let daemon = Daemon::open(
                options,
                Arc::new(fixture.adapter.clone()),
                Arc::new(LiveIngress {
                    adapter: fixture.adapter.clone(),
                    root: fixture.roots[0],
                }),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let dup_out = cli_call(&locations, &["send", "dup", "--", "must not type"]).await;
            let cross_out = cli_call(&locations, &["send", "abcdef", "--", "must not type"]).await;

            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            let events = input_events(&fixture);
            fixture.close().await;

            assert_eq!(events, 0, "ambiguous selectors must never type input");

            assert_eq!(dup_out.code, 1, "{}", dup_out.stdout);
            let dup: Value = serde_json::from_str(&dup_out.stdout).unwrap();
            assert_eq!(dup["target_resolution"], "ambiguous");
            assert_eq!(dup["error"]["code"], "target_ambiguous");
            let dup_msg = dup["error"]["message"].as_str().unwrap();
            for expected in [BLOCK_1, BLOCK_2, "dup", "sess-one", "sess-two"] {
                assert!(
                    dup_msg.contains(expected)
                        || dup["error"]["context"].to_string().contains(expected),
                    "duplicate-label refusal missing candidate field {expected}: {dup}"
                );
            }
            let dup_candidates = dup["error"]["context"]["candidates"]
                .as_array()
                .expect("candidates array in context");
            assert_eq!(dup_candidates.len(), 2, "{dup}");

            assert_eq!(cross_out.code, 1, "{}", cross_out.stdout);
            let cross: Value = serde_json::from_str(&cross_out.stdout).unwrap();
            assert_eq!(cross["target_resolution"], "ambiguous");
            assert_eq!(cross["error"]["code"], "target_ambiguous");
            let cross_msg = cross["error"]["message"].as_str().unwrap();
            for expected in [BLOCK_0, BLOCK_1, "abcdef", "dup", "sess-zero", "sess-one"] {
                assert!(
                    cross_msg.contains(expected)
                        || cross["error"]["context"].to_string().contains(expected),
                    "label-vs-suffix refusal missing candidate field {expected}: {cross}"
                );
            }
            let cross_candidates = cross["error"]["context"]["candidates"]
                .as_array()
                .expect("candidates array in context");
            assert_eq!(cross_candidates.len(), 2, "{cross}");
        })
        .await;
}

#[tokio::test]
async fn pane_label_v3_id_returns_specific_error_without_typing() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::configured(2, "host", true).await;
            configure_blocks(
                &fixture,
                &[
                    (SESS_0, "sess-zero", BLOCK_0, "sysadmin", "/owned/source"),
                    (SESS_1, "sess-one", BLOCK_1, "worker", "/owned/target"),
                ],
            );
            let (options, locations, _) = setup_locations(&fixture);
            let daemon = Daemon::open(
                options,
                Arc::new(fixture.adapter.clone()),
                Arc::new(LiveIngress {
                    adapter: fixture.adapter.clone(),
                    root: fixture.roots[0],
                }),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let out = cli_call(&locations, &["send", "w4:p10", "--", "v3 id"]).await;

            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            let events = input_events(&fixture);
            fixture.close().await;

            assert_eq!(events, 0);
            assert_eq!(out.code, 1, "{}", out.stdout);
            let parsed: Value = serde_json::from_str(&out.stdout).unwrap();
            assert_eq!(parsed["error"]["code"], "target_not_found");
            assert_eq!(
                parsed["error"]["message"],
                "v3 pane ids no longer exist; use `zynk pane list` for Rex block ids or labels"
            );
        })
        .await;
}

#[tokio::test]
async fn pane_label_rename_after_send_keeps_history_and_reply_by_id() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::configured(2, "host", true).await;
            configure_blocks(
                &fixture,
                &[
                    (SESS_0, "sess-zero", BLOCK_0, "alpha", "/owned/source"),
                    (SESS_1, "sess-one", BLOCK_1, "beta", "/owned/target"),
                ],
            );
            let (options, locations, db) = setup_locations(&fixture);
            let daemon = Daemon::open(
                options,
                Arc::new(fixture.adapter.clone()),
                Arc::new(LiveIngress {
                    adapter: fixture.adapter.clone(),
                    root: fixture.roots[0],
                }),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let first = cli_call(&locations, &["send", "beta", "--", "before rename"]).await;
            assert_eq!(first.code, 0, "{}", first.stdout);
            let first_json: Value = serde_json::from_str(&first.stdout).unwrap();
            let conv_id = first_json["conversation_id"].as_str().unwrap().to_owned();
            let msg_id = first_json["message_id"].as_str().unwrap().to_owned();

            // Rename target block from "beta" to "gamma" in Rex catalog.
            fixture.model.lock().unwrap()["pages"][SESS_1]["blocks"][0]["label"] = json!("gamma");

            let old_label = cli_call(&locations, &["send", "beta", "--", "stale label"]).await;
            let reply_by_canonical = cli_call(
                &locations,
                &[
                    "reply",
                    &format!("host/rex/{BLOCK_1}"),
                    "--",
                    "after rename by id",
                ],
            )
            .await;
            let reply_by_short =
                cli_call(&locations, &["reply", "abcdef", "--", "after rename by short"]).await;
            let thread = cli_call(&locations, &["thread", &msg_id, "--json"]).await;

            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            let pastes = pasted_texts(&fixture);
            let mut reader = crate::store::db::open_query_readonly_at(&db).await.unwrap();
            let stored_panes: Vec<(String, String)> = sqlx::query_as(
                "SELECT p.pane_id, q.pane_id FROM messages m JOIN conversation_participants p ON p.id=m.from_participant_id JOIN conversation_participants q ON q.id=m.to_participant_id ORDER BY m.rowid",
            )
            .fetch_all(&mut reader)
            .await
            .unwrap();
            reader.close().await.unwrap();
            fixture.close().await;

            assert_eq!(old_label.code, 1);
            assert_eq!(
                serde_json::from_str::<Value>(&old_label.stdout).unwrap()["error"]["code"],
                "target_not_found"
            );

            assert_eq!(reply_by_canonical.code, 0, "{}", reply_by_canonical.stdout);
            let reply_json: Value = serde_json::from_str(&reply_by_canonical.stdout).unwrap();
            assert_eq!(reply_json["conversation_id"], conv_id);
            assert_eq!(reply_json["conversation_seq"], 2);
            assert_eq!(reply_json["to"]["pane"], format!("host/rex/{BLOCK_1}"));

            assert_eq!(reply_by_short.code, 0, "{}", reply_by_short.stdout);
            let short_json: Value = serde_json::from_str(&reply_by_short.stdout).unwrap();
            assert_eq!(short_json["conversation_id"], conv_id);
            assert_eq!(short_json["conversation_seq"], 3);

            assert_eq!(thread.code, 0, "{}", thread.stderr);
            let thread_json: Value = serde_json::from_str(&thread.stdout).unwrap();
            assert_eq!(thread_json["conversation_id"], conv_id);
            let messages = thread_json["messages"].as_array().unwrap();
            assert_eq!(messages.len(), 3);
            assert_eq!(messages[0]["message_id"], msg_id);
            assert_eq!(messages[1]["conversation_seq"], 2);
            assert_eq!(messages[2]["conversation_seq"], 3);
            assert_eq!(
                stored_panes,
                vec![
                    (format!("host/rex/{BLOCK_0}"), format!("host/rex/{BLOCK_1}"));
                    3
                ]
            );

            assert_eq!(pastes.len(), 3);
            assert!(pastes[0].contains("to:    pi beta (abcdef)"), "{}", pastes[0]);
            assert!(pastes[1].contains("to:    pi gamma (abcdef)"), "{}", pastes[1]);
            assert!(pastes[2].contains("to:    pi gamma (abcdef)"), "{}", pastes[2]);
        })
        .await;
}

#[tokio::test]
async fn g3_sf2_ambiguous_candidates_fit_unresolved_4096_byte_budget() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dup_count = 26usize;
            let fixture = Fixture::configured(2, "host", true).await;
            let long_session = "long-session-label-for-budget-testing-alpha-beta-gamma-0123456789";
            {
                let mut model = fixture.model.lock().unwrap();
                let root0 = fixture.roots[0];
                let root1 = fixture.roots[1];
                let mut dup_blocks = Vec::with_capacity(dup_count);
                let mut processes = serde_json::Map::new();
                let mut statuses = serde_json::Map::new();
                processes.insert(
                    BLOCK_0.to_owned(),
                    json!({
                        "child": {"pid": root0.principal.pid, "user_id": root0.uid, "cwd": "/owned/src"},
                        "foreground": {"pid": root0.principal.pid, "user_id": root0.uid, "cwd": "/owned/src"},
                        "last_exit": null
                    }),
                );
                statuses.insert(
                    BLOCK_0.to_owned(),
                    json!({"records":[{"app":"pi","owner":{"pid":root0.principal.pid},"state":"working"}]}),
                );
                for i in 0..dup_count {
                    let bid = format!("block:00000000-0000-0000-0000-00000001{i:04x}");
                    dup_blocks.push(json!({
                        "block_id": bid,
                        "creator_name": catalog::TERMINAL,
                        "host_id": "host",
                        "label": "shell",
                    }));
                    processes.insert(
                        bid.clone(),
                        json!({
                            "child": {"pid": root1.principal.pid, "user_id": root1.uid, "cwd": "/owned/dst"},
                            "foreground": {"pid": root1.principal.pid, "user_id": root1.uid, "cwd": "/owned/dst"},
                            "last_exit": null
                        }),
                    );
                    statuses.insert(
                        bid,
                        json!({"records":[{"app":"pi","owner":{"pid":root1.principal.pid},"state":"working"}]}),
                    );
                }
                model["status"]["session_count"] = json!(2);
                model["sessions"] = json!({"sessions": [
                    {"session_id": SESS_0, "label": "source-sess"},
                    {"session_id": SESS_1, "label": long_session},
                ]});
                model["pages"] = json!({
                    SESS_0: {"blocks": [{
                        "block_id": BLOCK_0,
                        "creator_name": catalog::TERMINAL,
                        "host_id": "host",
                        "label": "source-pane",
                    }]},
                    SESS_1: {"blocks": dup_blocks},
                });
                model["processes"] = Value::Object(processes);
                model["statuses"] = Value::Object(statuses);
            }
            let (options, locations, _) = setup_locations(&fixture);
            let daemon = Daemon::open(
                options,
                Arc::new(fixture.adapter.clone()),
                Arc::new(LiveIngress {
                    adapter: fixture.adapter.clone(),
                    root: fixture.roots[0],
                }),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());

            let out = cli_call(&locations, &["send", "shell", "--", "must not type"]).await;
            let v3_upper = cli_call(&locations, &["send", "W4:P10", "--", "v3 upper"]).await;
            let v3_tab = cli_call(&locations, &["send", "w1:t2:p3", "--", "v3 tab"]).await;

            assert_eq!(cli_call(&locations, &["server", "stop"]).await.code, 0);
            task.await.unwrap().unwrap();
            let events = input_events(&fixture);
            fixture.close().await;

            assert_eq!(events, 0);
            assert_eq!(out.code, 1, "{}", out.stdout);
            let parsed: Value = serde_json::from_str(&out.stdout).unwrap();
            assert_eq!(parsed["error"]["code"], "target_ambiguous");
            let msg = parsed["error"]["message"].as_str().unwrap();
            assert!(
                !msg.contains("exceeds its reply budget"),
                "SF-2 budget overflow wiped out candidates: {parsed}"
            );
            assert!(msg.contains("more)"), "expected (+N more) in message: {msg}");
            let ctx = &parsed["error"]["context"];
            let candidates = ctx["candidates"].as_array().expect("candidates preserved");
            assert!(!candidates.is_empty() && candidates.len() < dup_count, "{parsed}");
            assert_eq!(ctx["truncated"], true, "{parsed}");
            assert_eq!(ctx["total"], dup_count, "{parsed}");

            for (name, res) in [("v3_upper", v3_upper), ("v3_tab", v3_tab)] {
                assert_eq!(res.code, 1, "{name}: {}", res.stdout);
                let body: Value = serde_json::from_str(&res.stdout).unwrap();
                assert_eq!(
                    body["error"]["message"],
                    "v3 pane ids no longer exist; use `zynk pane list` for Rex block ids or labels",
                    "{name}: {body}"
                );
            }
        })
        .await;
}
