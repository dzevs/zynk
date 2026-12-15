use super::*;
use crate::{core::protocol::SubmitParams, service::tests::history::retained_rows};
use tokio::net::UnixStream;

#[tokio::test]
async fn pane_identity_d2_04_normal_submit_of_pre_upgrade_id_conflicts_before_dispatch() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (_temp, mut options, _, backend, ingress) = fixture();
            options.config.instance = "instance".into();
            options.identity.zynk_instance_id = "instance".into();
            let parent = options.db.parent().unwrap();
            std::fs::create_dir_all(parent).unwrap();
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            let (writer, task) = crate::store::writer::Writer::start(
                &options.db,
                options.identity.clone(),
                options.socket.to_string_lossy().into_owned(),
            )
            .await
            .unwrap();
            drop(writer);
            task.join().await.unwrap();
            let connect = sqlx::sqlite::SqliteConnectOptions::new().filename(&options.db);
            let mut before = sqlx::SqliteConnection::connect_with(&connect)
                .await
                .unwrap();
            sqlx::raw_sql(include_str!("../../tests/fixtures/pre-pane-identity.sql"))
                .execute(&mut before)
                .await
                .unwrap();
            let original = retained_rows(&mut before).await;
            let request: String = sqlx::query_scalar("SELECT request_id FROM v4_attempts")
                .fetch_one(&mut before)
                .await
                .unwrap();
            before.close().await.unwrap();

            let daemon = Daemon::open(options.clone(), backend.clone(), ingress)
                .await
                .unwrap();
            let task = tokio::task::spawn_local(daemon.run());
            let mut client = UnixStream::connect(&options.socket).await.unwrap();
            assert_eq!(
                wire::exchange(&mut client, &wire::request(&options, Method::Hello)).await
                    ["result"],
                "ok"
            );
            let submit = Method::Submit(SubmitParams {
                command: crate::core::message::SendCommand::ZynkSend,
                target: "host/rex/b".into(),
                body: "pre-upgrade original body".into(),
                message_type: Some("review".into()),
                trace: Some(crate::core::message::TraceSpec::Explicit(
                    "pre-upgrade-trace".into(),
                )),
                request_id: Some(request),
                force: false,
            });
            let response = wire::exchange(&mut client, &wire::request(&options, submit)).await;
            assert_eq!(response["error"]["code"], "request_conflict", "{response}");
            assert!(response.get("proof").is_none());
            assert!(response.get("delivery_status").is_none());
            assert_eq!(backend.resolves.load(Ordering::SeqCst), 0);
            assert!(backend.writes.lock().unwrap().is_empty());
            let mut reader = crate::store::db::open_query_readonly_at(&options.db)
                .await
                .unwrap();
            assert_eq!(retained_rows(&mut reader).await, original);
            reader.close().await.unwrap();
            assert_eq!(
                wire::exchange(&mut client, &wire::request(&options, Method::Stop)).await["result"],
                "ok"
            );
            task.await.unwrap().unwrap();
        })
        .await;
}
