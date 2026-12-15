use super::*;
use sqlx::Connection;

#[tokio::test]
async fn header_cwd_proven_parties_use_owner_process_metadata_without_extra_reads() {
    let fixture = Fixture::new(2).await;
    {
        let mut model = fixture.model.lock().unwrap();
        for block in ["block:b0", "block:b1"] {
            model["processes"][block]["child"]["cwd"] = json!("/owned/child");
            model["processes"][block]["foreground"]["cwd"] = json!("/owned/foreground");
        }
    }
    let source = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
        .await
        .unwrap();
    let target = fixture.adapter.resolve_local("block:b1").await.unwrap();
    let calls = fixture.requests.lock().unwrap().clone();
    let cli = fixture.cli_reads();
    fixture.close().await;
    assert_eq!(source.party().cwd.as_deref(), Some("/owned/foreground"));
    assert_eq!(target.party().cwd.as_deref(), Some("/owned/foreground"));
    assert!(cli.is_empty(), "{cli:?}");
    assert_eq!(
        calls
            .iter()
            .filter(|m| m.as_str() == "block.method")
            .count(),
        8,
        "{calls:?}"
    );
}

#[tokio::test]
async fn header_cwd_foreground_metadata_does_not_change_the_native_owner() {
    let fixture = Fixture::new(1).await;
    {
        let mut model = fixture.model.lock().unwrap();
        model["processes"]["block:b0"]["child"]["cwd"] = json!("/owned/child");
        model["processes"]["block:b0"]["foreground"] = json!({"pid":std::process::id(),"user_id":unsafe{libc::geteuid()},"cwd":"/owned/other-foreground"});
    }
    let target = fixture.adapter.resolve_local("block:b0").await.unwrap();
    fixture.close().await;
    assert_eq!(
        target.party().cwd.as_deref(),
        Some("/owned/other-foreground")
    );
    assert_eq!(target.party().agent.as_deref(), Some("pi"));
}

struct ProvenIngress(crate::authority::VerifiedSender);
impl crate::authority::LocalIngress for ProvenIngress {
    async fn caller(
        &self,
        _: &crate::authority::UnixCaller,
        _: &crate::core::protocol::Method,
    ) -> Result<crate::authority::VerifiedSender, crate::core::message::SendError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn header_cwd_send_thread_query_roundtrip_keeps_canonical_participants() {
    use crate::{
        cli::execution::{run_with, Locations},
        core::config::Config,
        service::daemon::{Daemon, ServiceOptions},
        store::StoreIdentity,
    };
    tokio::task::LocalSet::new()
        .run_until(async {
            let fixture = Fixture::new(2).await;
            {
                let mut model = fixture.model.lock().unwrap();
                for (block, cwd) in [("block:b0", "/owned/source"), ("block:b1", "/owned/target")] {
                    model["processes"][block]["child"]["cwd"] = json!(cwd);
                    model["processes"][block]["foreground"]["cwd"] = json!(cwd);
                }
            }
            let source = fixture_read_sender(fixture.adapter.clone(), fixture.roots[0])
                .await
                .unwrap();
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
            let daemon = Daemon::open(
                options,
                Arc::new(fixture.adapter.clone()),
                Arc::new(ProvenIngress(source)),
            )
            .await
            .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let call = |args: Vec<String>| {
                let locations = locations.clone();
                async move {
                    tokio::task::spawn_blocking(move || run_with(&args, &locations))
                        .await
                        .unwrap()
                }
            };
            let sent = call(
                ["send", "host/rex/block:b1", "--", "header-cwd exact body"]
                    .map(str::to_owned)
                    .to_vec(),
            )
            .await;
            let sent: Value = serde_json::from_str(&sent.stdout).unwrap();
            let message = sent["message_id"].as_str().unwrap().to_owned();
            let thread = call(vec!["thread".into(), message.clone(), "--json".into()]).await;
            let query = call(
                ["query", "header-cwd", "--exact", "--cwd", "/owned/source", "--json"]
                    .map(str::to_owned)
                    .to_vec(),
            )
            .await;
            let misses = call(
                ["query", "header-cwd", "--exact", "--cwd", "/owned/target", "--json"]
                    .map(str::to_owned)
                    .to_vec(),
            )
            .await;
            let stopped = call(vec!["server".into(), "stop".into()]).await;
            task.await.unwrap().unwrap();
            let mut reader = crate::store::db::open_query_readonly_at(&db).await.unwrap();
            let parties: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
                "SELECT p.pane_id,q.pane_id,m.cwd,m.foreground_cwd FROM messages m JOIN conversation_participants p ON p.id=m.from_participant_id JOIN conversation_participants q ON q.id=m.to_participant_id",
            )
            .fetch_all(&mut reader)
            .await
            .unwrap();
            reader.close().await.unwrap();
            let paste = fixture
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
                .collect::<Vec<_>>();
            fixture.close().await;
            assert_eq!(sent["result"], "ok", "{sent}");
            assert_eq!(thread.code, 0, "{}", thread.stderr);
            assert_eq!(query.code, 0, "stdout={} stderr={}", query.stdout, query.stderr);
            assert_eq!(stopped.code, 0);
            let thread: Value = serde_json::from_str(&thread.stdout).unwrap();
            let query: Value = serde_json::from_str(&query.stdout).unwrap();
            let misses: Value = serde_json::from_str(&misses.stdout).unwrap();
            assert_eq!(thread["messages"][0]["cwd"], "/owned/source");
            assert_eq!(thread["messages"][0]["body"], "header-cwd exact body");
            assert_eq!(query["count"], 1, "{query}");
            assert_eq!(query["results"][0]["message_id"], message, "{query}");
            assert_eq!(misses["count"], 0, "{misses}");
            assert_eq!(parties, vec![("host/rex/block:b0".into(), "host/rex/block:b1".into(), Some("/owned/source".into()), Some("/owned/target".into()))]);
            assert_eq!(paste.len(), 1);
            assert!(
                paste[0].contains("from: pi b0 (block:b0)  cwd: /owned/source"),
                "{}",
                paste[0]
            );
            assert!(
                paste[0].contains("to:   pi b1 (block:b1)  cwd: /owned/target"),
                "{}",
                paste[0]
            );
            assert!(paste[0].ends_with("\n\nheader-cwd exact body"));
        })
        .await;
}
