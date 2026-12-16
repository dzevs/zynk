use super::*;
use crate::{
    authority::fixture_sender_from_key,
    cli::execution::{run_with, Locations, Output},
    core::{
        config::Config,
        endpoint::{fixture_key, fixture_target},
        message::{SendCommand, TraceSpec},
        submission::{BoundSend, Submission},
    },
    service::daemon::{Daemon, ServiceOptions},
    store::{
        writer::{Admission, Writer},
        StoreIdentity,
    },
};
use sqlx::Connection;

const LABELLED: &str = "block:00000000-0000-0000-0000-000000000010";
const SHELL: &str = "block:00000000-0000-0000-0000-000000000011";
const GONE: &str = "block:00000000-0000-0000-0000-000000000012";

async fn seed(writer: &Writer, from: &str, body: &str) -> String {
    let source = fixture_sender_from_key(fixture_key(from), Some("codex"));
    let target = fixture_target(SHELL);
    let Admission::New(record) = writer
        .fixture_admit(Arc::new(BoundSend {
            source,
            target,
            input: Submission {
                command: SendCommand::ZynkSend,
                request_id: writer.epoch().issue().unwrap(),
                body: body.into(),
                message_type: Some("review".into()),
                trace: Some(TraceSpec::Explicit("reaudit-history".into())),
                force: false,
                retry_only: false,
            },
        }))
        .await
        .unwrap()
    else {
        panic!("seed history")
    };
    record.persisted.message_id
}

async fn seed_linked(writer: &Writer) -> String {
    let mut copy = crate::store::writer::peer::tests::message();
    let mut key = fixture_key(LABELLED);
    key.backend_host_id = copy.origin_backend_host_id.clone();
    let source = fixture_sender_from_key(key, Some("codex"));
    let target = fixture_target(SHELL);
    copy.source = source.endpoint().clone();
    copy.from = source.party().clone();
    copy.source_identity = source.identity().clone();
    copy.target = target.key().clone();
    copy.to = target.party().clone();
    copy.trace_id = Some("reaudit-history".into());
    let id = copy.message_id.clone();
    assert!(matches!(
        writer
            .fixture_import(Arc::new(crate::bridge::AdmittedPeer::fixture(copy)))
            .await
            .unwrap(),
        Admission::New(_)
    ));
    id
}

async fn invoke(locations: &Locations, args: &[&str]) -> Output {
    let locations = locations.clone();
    let cli_args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
    let response = tokio::task::spawn_blocking(move || run_with(&cli_args, &locations))
        .await
        .unwrap();
    assert_eq!(
        response.code, 0,
        "{args:?}: {} {}",
        response.stdout, response.stderr
    );
    response
}

fn json_response(output: Output) -> Value {
    serde_json::from_str(&output.stdout).unwrap()
}

fn target(block: &str, short_id: &str, label: Option<&str>, address: &str) -> Value {
    json!({"block":block,"short_id":short_id,"label":label,"address":address})
}

fn assert_compatible(observed: &Value, original: &Value, from: &Value, to: &Value) {
    let mut old_fields = observed.as_object().unwrap().clone();
    assert_eq!(old_fields.remove("from_target").as_ref(), Some(from));
    assert_eq!(old_fields.remove("to_target").as_ref(), Some(to));
    assert_eq!(
        serde_json::to_vec(&old_fields).unwrap(),
        serde_json::to_vec(original).unwrap(),
    );
}

fn message<'a>(response: &'a Value, id: &str) -> &'a Value {
    response["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["message_id"] == id)
        .unwrap()
}

async fn ledger_counts(db: &std::path::Path) -> (i64, i64, i64) {
    let mut reader = crate::store::db::open_query_readonly_at(db).await.unwrap();
    let counts = sqlx::query_as(
        "SELECT (SELECT count(*) FROM messages),(SELECT count(*) FROM v4_attempts),(SELECT count(*) FROM delivery_events)",
    ).fetch_one(&mut reader).await.unwrap();
    reader.close().await.unwrap();
    counts
}

struct HistoryIngress;
impl crate::authority::LocalIngress for HistoryIngress {
    async fn caller(
        &self,
        _: &crate::authority::UnixCaller,
        _: &crate::core::protocol::Method,
    ) -> Result<crate::authority::VerifiedSender, crate::core::message::SendError> {
        Ok(fixture_sender_from_key(fixture_key(SHELL), Some("pi")))
    }
}

#[tokio::test]
async fn reaudit_f3_transcripts_keep_original_fields_and_add_live_reply_targets() {
    tokio::task::LocalSet::new().run_until(async {
        let fixture = Fixture::configured(2, "host", true).await;
        {
            let mut model = fixture.model.lock().unwrap();
            for (index, label) in ["triage", "shell"].into_iter().enumerate() {
                let session = model["sessions"]["sessions"][index]["session_id"]
                    .as_str().unwrap().to_owned();
                model["pages"][&session]["blocks"][0]["label"] = json!(label);
            }
        }
        let db = fixture.temp.path().join("store/messages.db");
        let socket = fixture.temp.path().join("run/z.sock");
        let identity = StoreIdentity { backend_host_id:"host".into(), zynk_instance_id:"default".into() };
        let (writer, writer_task) = Writer::start(&db, identity.clone(), socket.display().to_string()).await.unwrap();
        let labelled = seed(&writer, LABELLED, "labelled and shell").await;
        let gone = seed(&writer, GONE, "gone block").await;
        let linked = seed_linked(&writer).await;
        let imported = seed(&writer, "legacy-fixture", "imported row").await;
        writer.fixture_sql("UPDATE conversation_participants SET pane_id='w4:p1',terminal_id=NULL WHERE pane_id='host/rex/legacy-fixture'").await.unwrap();
        drop(writer);
        writer_task.join().await.unwrap();
        let locations = Locations {
            config: fixture.temp.path().join("config.toml"),
            state: fixture.temp.path().join("store"),
            socket: Ok(socket.clone()),
        };
        let daemon = Daemon::open(
            ServiceOptions { socket, db: db.clone(), config: Config::default(), identity },
            Arc::new(fixture.adapter.clone()),
            Arc::new(HistoryIngress),
        ).await.unwrap();
        let before = ledger_counts(&db).await;
        let daemon = tokio::task::spawn_local(daemon.run());

        let initial_reads = fixture.requests.lock().unwrap().len();
        let inbox = json_response(invoke(&locations, &["inbox", "--agent", "pi", "--json"]).await);
        let inbox_reads = fixture.requests.lock().unwrap()[initial_reads..].to_vec();
        let inbox_text = invoke(&locations, &["inbox", "--agent", "pi"]).await.stdout;
        let trace = json_response(invoke(&locations, &["trace", "reaudit-history", "--json"]).await);

        let mut threads = Vec::new();
        for id in [&labelled, &gone, &linked, &imported] {
            let start = fixture.requests.lock().unwrap().len();
            let thread = json_response(invoke(&locations, &["thread", id, "--json"]).await);
            let reads = fixture.requests.lock().unwrap()[start..].to_vec();
            let text = invoke(&locations, &["thread", id]).await.stdout;
            threads.push((thread, text, reads));
        }

        *fixture.mode.lock().unwrap() = "bad-json";
        let without_rex = json_response(invoke(&locations, &["inbox", "--agent", "pi", "--json"]).await);
        *fixture.mode.lock().unwrap() = "held";
        let held_reads = *fixture.entered.borrow();
        let timed_out = json_response(invoke(&locations, &["inbox", "--agent", "pi", "--json"]).await);
        assert_eq!(*fixture.entered.borrow(), held_reads + 1);
        fixture.release.notify_waiters();

        let after = ledger_counts(&db).await;
        invoke(&locations, &["server", "stop"]).await;
        daemon.await.unwrap().unwrap();
        fixture.close().await;

        let to = target(SHELL, "000011", Some("shell"), SHELL);
        let linked_address = format!("origin-host/rex/{LABELLED}");
        let linked_text = format!("codex {linked_address}→pi 000011");
        let cases = [
            (&labelled, target(LABELLED, "000010", Some("triage"), LABELLED), "codex triage (000010)→pi 000011"),
            (&gone, target(GONE, "000012", None, GONE), "codex 000012→pi 000011"),
            (&linked, target(LABELLED, "000010", None, &linked_address), &linked_text),
            (&imported, Value::Null, "codex→pi 000011"),
        ];
        assert_eq!(inbox["count"], 4);
        for ((id, from, expected_text), (thread, text, reads)) in cases.into_iter().zip(threads) {
            let original = message(&trace, id);
            assert!(original.get("from_target").is_none());
            assert!(original.get("to_target").is_none());
            assert_compatible(message(&inbox, id), original, &from, &to);
            assert_compatible(message(&thread, id), original, &from, &to);
            assert!(inbox_text.contains(expected_text), "{inbox_text}");
            assert!(text.contains(expected_text), "{text}");
            assert_single_listing(&reads);
            let mut fallback_from = from;
            if fallback_from.is_object() { fallback_from["label"] = Value::Null; }
            for response in [&without_rex, &timed_out] {
                assert_compatible(message(response, id), original, &fallback_from, &target(SHELL, "000011", None, SHELL));
            }
        }
        assert_single_listing(&inbox_reads);
        assert_eq!(before, after, "transcripts are read-only");
    }).await;
}

#[tokio::test]
async fn crosshost_history_uses_canonical_sender_when_local_label_collides() {
    tokio::task::LocalSet::new().run_until(async {
        let fixture = Fixture::configured(2, "host", true).await;
        let root = fixture.temp.path();
        let db = root.join("store/messages.db");
        let socket = root.join("run/z.sock");
        let identity = StoreIdentity { backend_host_id: "host".into(), zynk_instance_id: "default".into() };
        let (writer, actor) = Writer::start(&db, identity.clone(), socket.display().to_string()).await.unwrap();
        let linked = seed_linked(&writer).await;
        drop(writer);
        actor.join().await.unwrap();
        let config = Config::parse(&format!(
            "[backend.rex.link]\nrole = 'attached'\npeer_instance = 'owned-peer'\nholder_dir = '{}'\nattached_dir = '{}'\n",
            root.join("holder").display(), root.join("attached").display(),
        )).unwrap();
        let locations = Locations {
            config: root.join("config.toml"),
            state: root.join("store"),
            socket: Ok(socket.clone()),
        };
        let rex = Arc::new(fixture.adapter.clone());
        let mut daemon = Daemon::open(ServiceOptions { socket, db, config, identity },
            rex.clone(), Arc::new(HistoryIngress)).await.unwrap();
        daemon.fixture_display_peer(rex, "origin-host").await;
        let daemon = tokio::task::spawn_local(daemon.run());
        let alias = format!("owned-peer::{LABELLED}");
        let canonical = format!("origin-host/rex/{LABELLED}");
        let start = fixture.requests.lock().unwrap().len();
        let before = json_response(invoke(&locations, &["thread", &linked, "--json"]).await);
        assert_single_listing(&fixture.requests.lock().unwrap()[start..]);
        {
            let mut model = fixture.model.lock().unwrap();
            let session = model["sessions"]["sessions"][0]["session_id"].as_str().unwrap().to_owned();
            model["pages"][&session]["blocks"][0]["label"] = json!(alias);
        }
        let start = fixture.requests.lock().unwrap().len();
        let inbox = json_response(invoke(&locations, &["inbox", "--agent", "pi", "--json"]).await);
        assert_eq!(message(&inbox, &linked)["from_target"]["address"], canonical);
        assert_eq!(message(&before, &linked)["from_target"]["address"], alias);
        assert_single_listing(&fixture.requests.lock().unwrap()[start..]);
        *fixture.mode.lock().unwrap() = "bad-json";
        let unavailable = json_response(invoke(&locations, &["thread", &linked, "--json"]).await);
        assert_eq!(message(&unavailable, &linked)["from_target"]["address"], canonical);
        invoke(&locations, &["server", "stop"]).await;
        daemon.await.unwrap().unwrap();
        fixture.close().await;
    }).await;
}

fn assert_single_listing(reads: &[String]) {
    assert_eq!(
        reads.iter().filter(|op| *op == "session.list").count(),
        1,
        "{reads:?}"
    );
    assert_eq!(
        reads
            .iter()
            .filter(|op| *op == "session.list_blocks")
            .count(),
        2,
        "{reads:?}"
    );
}
