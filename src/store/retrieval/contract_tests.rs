use super::query_with_model as query;
use super::*;
use crate::{
    authority::{fixture_sender, CallerHints},
    core::{
        endpoint::fixture_target,
        message::{SendCommand, TraceSpec},
        submission::{BoundSend, Submission},
    },
    store::{
        writer::{Admission, Writer, WriterTask},
        StoreIdentity,
    },
};
use sqlx::Connection;
use std::{os::unix::fs::PermissionsExt, sync::Arc};

async fn fixture() -> (tempfile::TempDir, Writer, WriterTask) {
    let temp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let (writer, task) = Writer::start(
        &temp.path().join("messages.db"),
        StoreIdentity {
            backend_host_id: "host".into(),
            zynk_instance_id: "instance".into(),
        },
        "ns".into(),
    )
    .await
    .unwrap();
    (temp, writer, task)
}

async fn seed(writer: &Writer, body: &str, trace: Option<&str>) -> String {
    let send = BoundSend {
        source: fixture_sender("a", Some("pi"), Some("S")),
        target: fixture_target("b"),
        input: Submission {
            command: SendCommand::ZynkSend,
            request_id: writer.epoch().issue().unwrap(),
            body: body.into(),
            message_type: Some("review".into()),
            trace: trace.map(|id| TraceSpec::Explicit(id.into())),
            force: false,
            retry_only: false,
            hints: CallerHints::default(),
        },
    };
    let Admission::New(record) = writer.fixture_admit(Arc::new(send)).await.unwrap() else {
        panic!("seed")
    };
    record.persisted.message_id
}

#[tokio::test]
async fn gate3_11_cutoff_does_not_claim_filtered_vector_or_hybrid_completeness() {
    let (temp, writer, task) = fixture().await;
    for _ in 0..8 {
        seed(&writer, "foreign needle", Some("trace-A")).await;
    }
    let wanted = seed(&writer, "wanted needle", Some("trace-B")).await;
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql("INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE WHEN json_extract(meta_json,'$.trace_id')='trace-B' THEN '[0,1,0,0]' ELSE '[1,0,0,0]' END FROM messages").await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let mut responses = Vec::new();
    for mode in [QueryMode::Vector, QueryMode::Hybrid] {
        responses.push(
            serde_json::to_value(
                query(
                    &mut reader,
                    "needle",
                    QueryFilters {
                        trace_id: Some("trace-B".into()),
                        limit: 1,
                        ..QueryFilters::default()
                    },
                    mode,
                    EmbeddingModel::Fake,
                    Some(&[1., 0., 0., 0.]),
                )
                .await,
            )
            .unwrap(),
        );
    }
    let uncapped = serde_json::to_value(
        query(
            &mut reader,
            "needle",
            QueryFilters {
                trace_id: Some("trace-B".into()),
                limit: 2,
                ..QueryFilters::default()
            },
            QueryMode::Vector,
            EmbeddingModel::Fake,
            Some(&[1., 0., 0., 0.]),
        )
        .await,
    )
    .unwrap();
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
    for result in &responses {
        assert_eq!(result["vector_index"]["complete"], false, "{result}");
        assert_eq!(result["vector_index"]["candidate_limit"], 8);
        assert_eq!(result["vector_index"]["ready"], false);
    }
    assert_eq!(responses[0]["count"], 0);
    assert_eq!(responses[1]["results"][0]["message_id"], wanted);
    assert_eq!(uncapped["results"][0]["message_id"], wanted);
    assert_ne!(uncapped["vector_index"]["complete"], false);
}

#[tokio::test]
async fn g3d_d_01_filled_hybrid_window_discloses_a_ranking_material_filtered_cutoff() {
    let (temp, writer, task) = fixture().await;
    for _ in 0..7 {
        seed(&writer, "foreign", Some("trace-A")).await;
    }
    let north = seed(&writer, "north", Some("trace-B")).await;
    let south = seed(&writer, "south", Some("trace-B")).await;
    // RRF breaks an equal score by ID. Put the smaller ID in the KNN
    // prefix and make the larger ID the sole lexical match at global rank 9.
    let (prefix, ninth, needle, vector) = if north < south {
        (north, south, "south", [1., 0., 0., 0.])
    } else {
        (south, north, "north", [0., 1., 0., 0.])
    };
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql(
        "INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE body WHEN 'north' THEN '[1,0,0,0]' WHEN 'south' THEN '[0,1,0,0]' ELSE '[0.7,0.7,0,0]' END FROM messages"
    ).await.unwrap();
    let filters = QueryFilters {
        trace_id: Some("trace-B".into()),
        limit: 1,
        ..QueryFilters::default()
    };
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let mut outcomes = Vec::new();
    for mode in [QueryMode::Auto, QueryMode::Hybrid, QueryMode::Vector] {
        outcomes.push(
            query(
                &mut reader,
                needle,
                filters.clone(),
                mode,
                EmbeddingModel::Fake,
                Some(&vector),
            )
            .await,
        );
    }
    let uncapped = query(
        &mut reader,
        needle,
        QueryFilters {
            limit: 2,
            ..filters
        },
        QueryMode::Hybrid,
        EmbeddingModel::Fake,
        Some(&vector),
    )
    .await;
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();

    let uncapped = serde_json::to_value(uncapped).unwrap();
    assert_eq!(uncapped["results"][0]["message_id"], ninth);
    assert_eq!(
        uncapped["results"][0]["matched_modes"],
        serde_json::json!(["bm25", "vector"])
    );
    assert_eq!(uncapped["vector_index"]["ready"], true);
    for response in &outcomes[..2] {
        let result = serde_json::to_value(response).unwrap();
        assert_eq!(result["count"], 1);
        assert_eq!(result["ranking"], "rrf");
        assert_eq!(result["results"][0]["message_id"], prefix);
        assert_eq!(result["vector_index"]["complete"], false, "{result}");
        assert_eq!(result["vector_index"]["candidate_limit"], 8);
        assert_eq!(result["vector_index"]["ready"], false);
        let human = response.to_human();
        assert!(human.contains("ranking: rrf"), "{human}");
        assert!(
            human.contains("vector index: incomplete (candidate limit: 8)"),
            "{human}"
        );
        assert!(human.contains("global candidate limit reached"), "{human}");
    }
    let vector = serde_json::to_value(&outcomes[2]).unwrap();
    assert_eq!(vector["results"][0]["message_id"], prefix);
    assert_eq!(vector["vector_index"]["ready"], true);
    assert!(vector["vector_index"].get("candidate_limit").is_none());
}

#[tokio::test]
async fn gate3_n03_human_query_names_off_provider_actual_bm25_and_index_state() {
    let (temp, writer, task) = fixture().await;
    seed(&writer, "needle", None).await;
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let mut human = Vec::new();
    for text in ["needle", "notpresent"] {
        let result = query(
            &mut reader,
            text,
            QueryFilters::default(),
            QueryMode::Auto,
            EmbeddingModel::Off,
            None,
        )
        .await;
        assert_eq!(result.provider.as_deref(), Some("off"));
        assert_eq!(result.ranking.as_deref(), Some("bm25"));
        human.push(result.to_human());
    }
    let hybrid = query(
        &mut reader,
        "needle",
        QueryFilters::default(),
        QueryMode::Hybrid,
        EmbeddingModel::Fake,
        None,
    )
    .await;
    assert_eq!(hybrid.ranking.as_deref(), Some("bm25"));
    human.push(hybrid.to_human());
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
    for output in &human[..2] {
        assert!(
            output.contains("provider: off") && output.contains("ranking: bm25"),
            "{output}"
        );
    }
    assert!(
        human[2].contains("provider: fake") && human[2].contains("ranking: bm25"),
        "{}",
        human[2]
    );
    assert!(human[2].contains("vector index: not ready"), "{}", human[2]);
}

#[tokio::test]
async fn retrieval_off_uses_only_real_fts_reports_provider_and_keeps_body_trace_pure() {
    let (temp, writer, task) = fixture().await;
    let wanted = seed(&writer, "alpha beta café", Some("trace-A")).await;
    let wrong = seed(&writer, "alpha only", Some("trace-B")).await;
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let response = query(
        &mut reader,
        "alpha beta",
        QueryFilters {
            exact: true,
            trace_id: Some("trace-A".into()),
            ..QueryFilters::default()
        },
        QueryMode::Auto,
        EmbeddingModel::Off,
        None,
    )
    .await;
    let value = serde_json::to_value(&response).unwrap();
    assert_eq!(value["result"], "ok");
    assert_eq!(value["provider"], "off");
    assert_eq!(value["ranking"], "bm25");
    assert_eq!(value["count"], 1);
    assert_eq!(value["results"][0]["message_id"], wanted);
    assert_ne!(value["results"][0]["message_id"], wrong);
    assert_eq!(
        value["results"][0]["matched_modes"],
        serde_json::json!(["bm25"])
    );
    assert!(!value["next"].as_str().unwrap().contains("still landing"));
    let header_only = query(
        &mut reader,
        "\"Zynk message\"",
        QueryFilters::default(),
        QueryMode::Fts,
        EmbeddingModel::Off,
        None,
    )
    .await;
    assert_eq!(header_only.count, Some(0));
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM delivery_events")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM embedding_jobs")
        .fetch_one(&mut reader)
        .await
        .unwrap();
    assert_eq!((events, jobs), (0, 0));
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn retrieval_explicit_vector_and_hybrid_off_refuse_with_complete_read_f4() {
    let (temp, writer, task) = fixture().await;
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    for mode in [QueryMode::Vector, QueryMode::Hybrid] {
        let response = query(
            &mut reader,
            "alpha",
            QueryFilters::default(),
            mode,
            EmbeddingModel::Off,
            None,
        )
        .await;
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["result"], "failed");
        assert_eq!(value["command"], "zynk query");
        assert_eq!(value["code"], "embeddings_off");
        assert!(value["message"].is_string());
        assert!(value["context"].is_object());
        assert!(value["next"].is_string());
        assert!(value.get("results").is_none());
        assert!(value.get("ranking").is_none());
    }
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn retrieval_enabled_uses_controlled_vectors_rrf_prefilters_and_honest_degradation() {
    let (temp, writer, task) = fixture().await;
    let wanted = seed(&writer, "alpha beta", Some("trace-A")).await;
    let foreign = seed(&writer, "foreign words", Some("trace-B")).await;
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','2026-12-09T00:00:00Z')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql("INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,'[1,0,0,0]' FROM messages").await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    for mode in [QueryMode::Auto, QueryMode::Hybrid, QueryMode::Vector] {
        let response = query(
            &mut reader,
            "alpha",
            QueryFilters {
                trace_id: Some("trace-A".into()),
                ..QueryFilters::default()
            },
            mode,
            EmbeddingModel::Fake,
            Some(&[1.0, 0.0, 0.0, 0.0]),
        )
        .await;
        let value = serde_json::to_value(response).unwrap();
        assert_eq!(value["result"], "ok", "a provisioned index must be usable");
        assert_eq!(value["count"], 1);
        assert_eq!(value["results"][0]["message_id"], wanted);
        assert_ne!(value["results"][0]["message_id"], foreign);
        assert_eq!(value["vector_index"]["ready"], true);
        assert_eq!(value["results"][0]["vector_rank"], 1);
        if matches!(mode, QueryMode::Vector) {
            assert_eq!(value["ranking"], "vector");
            assert!(value["results"][0].get("bm25_rank").is_none());
        } else {
            assert_eq!(value["ranking"], "rrf");
            assert_eq!(
                value["results"][0]["matched_modes"],
                serde_json::json!(["bm25", "vector"])
            );
        }
    }
    for mode in [QueryMode::Auto, QueryMode::Hybrid, QueryMode::Vector] {
        let response = query(
            &mut reader,
            "alpha",
            QueryFilters::default(),
            mode,
            EmbeddingModel::Fake,
            Some(&[1.0]),
        )
        .await;
        let value = serde_json::to_value(response).unwrap();
        if matches!(mode, QueryMode::Vector) {
            assert_eq!(value["code"], "vector_unavailable");
            assert!(value.get("results").is_none());
        } else {
            assert_eq!(value["result"], "ok");
            assert_eq!(value["ranking"], "bm25");
            assert_eq!(value["vector_index"]["ready"], false);
        }
    }
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}
