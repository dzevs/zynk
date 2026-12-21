use super::query_with_model as query;
use super::*;
use crate::{
    authority::fixture_sender,
    core::{
        endpoint::fixture_target,
        message::{SendCommand, TraceSpec},
        submission::{BoundSend, Submission},
    },
    store::{
        writer::{Admission, Writer, WriterTask},
        StoreIdentity,
    },
    test_support::TestTempDir,
};
use sqlx::Connection;
use std::sync::Arc;

async fn fixture() -> (TestTempDir, Writer, WriterTask) {
    let temp = TestTempDir::new();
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
        source: fixture_sender("a", Some("pi")),
        target: fixture_target("b"),
        input: Submission {
            command: SendCommand::ZynkSend,
            request_id: writer.epoch().issue().unwrap(),
            body: body.into(),
            message_type: Some("review".into()),
            trace: trace.map(|id| TraceSpec::Explicit(id.into())),
            force: false,
            retry_only: false,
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
        seed(&writer, "earlier needle", Some("trace-B")).await;
    }
    let wanted = seed(&writer, "wanted needle", Some("trace-B")).await;
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql("INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE WHEN body='wanted needle' THEN '[1,0,0,0]' ELSE '[0,1,0,0]' END FROM messages").await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let filters = QueryFilters {
        trace_id: Some("trace-B".into()),
        limit: 1,
        ..QueryFilters::default()
    };
    let mut responses = Vec::new();
    for mode in [QueryMode::Vector, QueryMode::Hybrid] {
        responses.push(
            serde_json::to_value(
                query_with_model_and_cap(
                    &mut reader,
                    "wanted",
                    filters.clone(),
                    mode,
                    EmbeddingModel::Fake,
                    Some(&[1., 0., 0., 0.]),
                    8,
                )
                .await,
            )
            .unwrap(),
        );
    }
    let uncapped = serde_json::to_value(
        query_with_model_and_cap(
            &mut reader,
            "wanted",
            filters,
            QueryMode::Vector,
            EmbeddingModel::Fake,
            Some(&[1., 0., 0., 0.]),
            9,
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
    assert_ne!(responses[0]["results"][0]["message_id"], wanted);
    assert_eq!(uncapped["results"][0]["message_id"], wanted);
    assert_eq!(uncapped["vector_index"]["complete"], true);
    assert_eq!(uncapped["vector_index"]["ready"], true);
    assert!(uncapped["vector_index"].get("candidate_limit").is_none());
}

#[tokio::test]
async fn g3d_d_01_filled_hybrid_window_discloses_a_ranking_material_filtered_cutoff() {
    let (temp, writer, task) = fixture().await;
    let mut ids = Vec::new();
    for _ in 0..8 {
        ids.push(seed(&writer, "earlier", Some("trace-B")).await);
    }
    let ninth = seed(&writer, "ninth_sole_lexical", Some("trace-B")).await;
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer
        .fixture_sql(
            "INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE body WHEN 'ninth_sole_lexical' THEN '[1,0,0,0]' ELSE '[0.7,0.7,0,0]' END FROM messages",
        )
        .await
        .unwrap();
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
            query_with_model_and_cap(
                &mut reader,
                "ninth_sole_lexical",
                filters.clone(),
                mode,
                EmbeddingModel::Fake,
                Some(&[1., 0., 0., 0.]),
                8,
            )
            .await,
        );
    }
    let uncapped = query_with_model_and_cap(
        &mut reader,
        "ninth_sole_lexical",
        filters,
        QueryMode::Hybrid,
        EmbeddingModel::Fake,
        Some(&[1., 0., 0., 0.]),
        9,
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
    assert_eq!(uncapped["vector_index"]["complete"], true);
    for response in &outcomes {
        let result = serde_json::to_value(response).unwrap();
        assert_eq!(result["count"], 1);
        assert_eq!(result["vector_index"]["complete"], false, "{result}");
        assert_eq!(result["vector_index"]["candidate_limit"], 8);
        assert_eq!(result["vector_index"]["ready"], false);
        let human = response.to_human();
        assert!(
            human.contains("vector index: incomplete (candidate limit: 8)"),
            "{human}"
        );
        assert!(
            human.contains("filtered candidate limit reached"),
            "{human}"
        );
    }
    let vector = serde_json::to_value(&outcomes[2]).unwrap();
    assert!(ids.contains(
        &vector["results"][0]["message_id"]
            .as_str()
            .unwrap()
            .to_owned()
    ));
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
    let header_trace = "headerpuritysentinel";
    let wanted = seed(&writer, "alpha beta café", Some(header_trace)).await;
    let wrong = seed(&writer, "alpha only", Some("trace-B")).await;
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let response = query(
        &mut reader,
        "alpha beta",
        QueryFilters {
            exact: true,
            trace_id: Some(header_trace.into()),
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
        header_trace,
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

#[tokio::test]
async fn query_plaintext_default_handles_punctuation_and_operators_across_modes() {
    let (temp, writer, task) = fixture().await;
    let examples = [
        ("re-audit", "please run a re-audit before merge"),
        ("apa masalahnya?", "tolong cek apa masalahnya? sekarang"),
        ("#565 duplicate", "closing #565 duplicate of earlier ticket"),
        ("status: done", "current status: done on this branch"),
        ("tracker, page", "open the tracker, page two"),
        ("it's late", "stop now because it's late"),
        ("C++ (test)", "compile C++ (test) harness"),
    ];
    let mut seeded = Vec::new();
    for (needle, body) in examples {
        let id = seed(&writer, body, None).await;
        seeded.push((needle, id));
    }
    let with_not = seed(&writer, "please do NOT push that branch", None).await;
    let without_not = seed(&writer, "do push that branch", None).await;
    let exact_hit = seed(&writer, "alpha beta gamma", None).await;
    let exact_miss = seed(&writer, "beta alpha gamma", None).await;

    writer
        .fixture_sql(
            "INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) \
             VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','2026-12-16T00:00:00Z')",
        )
        .await
        .unwrap();
    writer
        .fixture_sql(
            "CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(\
             message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)",
        )
        .await
        .unwrap();
    writer
        .fixture_sql(
            "INSERT INTO message_vec_fake_1(message_rowid,embedding) \
             SELECT rowid,'[1,0,0,0]' FROM messages",
        )
        .await
        .unwrap();

    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();

    for (needle, expected_id) in &seeded {
        for (mode, model, vec) in [
            (QueryMode::Auto, EmbeddingModel::Off, None),
            (QueryMode::Fts, EmbeddingModel::Off, None),
            (
                QueryMode::Hybrid,
                EmbeddingModel::Fake,
                Some(&[1.0_f32, 0.0, 0.0, 0.0][..]),
            ),
        ] {
            let response = query(
                &mut reader,
                needle,
                QueryFilters::default(),
                mode,
                model,
                vec,
            )
            .await;
            let value = serde_json::to_value(&response).unwrap();
            assert_eq!(
                value["result"], "ok",
                "plain-text query {needle:?} in mode {mode:?} failed: {value}"
            );
            let ids: Vec<&str> = value["results"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| row["message_id"].as_str())
                .collect();
            assert!(
                ids.contains(&expected_id.as_str()),
                "plain-text query {needle:?} in mode {mode:?} missed {expected_id}: {value}"
            );
        }
    }

    for mode in [QueryMode::Auto, QueryMode::Fts] {
        let response = query(
            &mut reader,
            "do NOT push",
            QueryFilters::default(),
            mode,
            EmbeddingModel::Off,
            None,
        )
        .await;
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["result"], "ok", "{value}");
        let ids: Vec<&str> = value["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["message_id"].as_str())
            .collect();
        assert!(
            ids.contains(&with_not.as_str()),
            "do NOT push should match text with all three words: {value}"
        );
        assert!(
            !ids.contains(&without_not.as_str()),
            "do NOT push must not treat NOT as boolean negation: {value}"
        );
    }

    let exact_resp = query(
        &mut reader,
        "alpha beta",
        QueryFilters {
            exact: true,
            ..QueryFilters::default()
        },
        QueryMode::Fts,
        EmbeddingModel::Off,
        None,
    )
    .await;
    let exact_val = serde_json::to_value(&exact_resp).unwrap();
    assert_eq!(exact_val["result"], "ok");
    let exact_ids: Vec<&str> = exact_val["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["message_id"].as_str())
        .collect();
    assert_eq!(exact_ids, vec![exact_hit.as_str()]);
    assert!(!exact_ids.contains(&exact_miss.as_str()));
    assert_eq!(exact_val["lexical_query"], "\"alpha beta\"");
    assert_eq!(exact_val["filters"]["exact"], true);
    assert_eq!(exact_val["filters"]["fts_syntax"], false);

    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn query_fts_syntax_supports_boolean_operators_and_rejects_bad_expressions_and_conflicts() {
    let (temp, writer, task) = fixture().await;
    let first = seed(&writer, "alpha only message", None).await;
    let second = seed(&writer, "beta only message", None).await;
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();

    // --fts-syntax allows raw FTS5 operators such as OR and echoes lexical_query.
    let or_resp = query(
        &mut reader,
        "alpha OR beta",
        QueryFilters {
            fts_syntax: true,
            ..QueryFilters::default()
        },
        QueryMode::Fts,
        EmbeddingModel::Off,
        None,
    )
    .await;
    let or_val = serde_json::to_value(&or_resp).unwrap();
    assert_eq!(or_val["result"], "ok", "{or_val}");
    assert_eq!(or_val["lexical_query"], "alpha OR beta");
    assert_eq!(or_val["filters"]["fts_syntax"], true);
    let or_ids: Vec<&str> = or_val["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["message_id"].as_str())
        .collect();
    assert!(or_ids.contains(&first.as_str()), "{or_val}");
    assert!(or_ids.contains(&second.as_str()), "{or_val}");

    // Plain-text default echoes quoted tokens and quotes internal double-quotes safely.
    let plain_resp = query(
        &mut reader,
        "alpha \"only\"",
        QueryFilters::default(),
        QueryMode::Fts,
        EmbeddingModel::Off,
        None,
    )
    .await;
    let plain_val = serde_json::to_value(&plain_resp).unwrap();
    assert_eq!(plain_val["result"], "ok", "{plain_val}");
    assert_eq!(plain_val["lexical_query"], "\"alpha\" \"\"\"only\"\"\"");
    assert_eq!(plain_val["filters"]["fts_syntax"], false);
    assert_eq!(plain_val["count"], 1);

    // Malformed FTS5 expressions under --fts-syntax still fail with invalid_query.
    for bad in ["re-audit", "\"unterminated", "OR"] {
        let err_resp = query(
            &mut reader,
            bad,
            QueryFilters {
                fts_syntax: true,
                ..QueryFilters::default()
            },
            QueryMode::Fts,
            EmbeddingModel::Off,
            None,
        )
        .await;
        let err_val = serde_json::to_value(&err_resp).unwrap();
        assert_eq!(err_val["result"], "failed", "{bad}: {err_val}");
        assert_eq!(err_val["code"], "invalid_query", "{bad}: {err_val}");
    }

    // Empty / whitespace-only input is invalid_query; punctuation-only plain text does not crash.
    for empty in ["", "   \t\n  "] {
        let err_resp = query(
            &mut reader,
            empty,
            QueryFilters::default(),
            QueryMode::Auto,
            EmbeddingModel::Off,
            None,
        )
        .await;
        let err_val = serde_json::to_value(&err_resp).unwrap();
        assert_eq!(err_val["result"], "failed", "{empty:?}: {err_val}");
        assert_eq!(err_val["code"], "invalid_query", "{empty:?}: {err_val}");
    }
    let punct_resp = query(
        &mut reader,
        "---",
        QueryFilters::default(),
        QueryMode::Fts,
        EmbeddingModel::Off,
        None,
    )
    .await;
    let punct_val = serde_json::to_value(&punct_resp).unwrap();
    assert_eq!(punct_val["result"], "ok", "{punct_val}");
    assert_eq!(punct_val["lexical_query"], "\"---\"");

    // Mutual exclusions enforced on the retrieval boundary as well.
    let conflict_exact = query(
        &mut reader,
        "alpha",
        QueryFilters {
            exact: true,
            fts_syntax: true,
            ..QueryFilters::default()
        },
        QueryMode::Fts,
        EmbeddingModel::Off,
        None,
    )
    .await;
    assert_eq!(conflict_exact.code.as_deref(), Some("invalid_filter"));

    let conflict_vector = query(
        &mut reader,
        "alpha",
        QueryFilters {
            fts_syntax: true,
            ..QueryFilters::default()
        },
        QueryMode::Vector,
        EmbeddingModel::Fake,
        None,
    )
    .await;
    assert_eq!(conflict_vector.code.as_deref(), Some("invalid_filter"));

    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn filtered_vector_and_hybrid_find_match_outside_global_top_80() {
    let (temp, writer, task) = fixture().await;
    for _ in 0..90 {
        seed(&writer, "foreign message", Some("trace-A")).await;
    }
    let wanted = seed(&writer, "wanted needle", Some("trace-B")).await;
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql("INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE WHEN json_extract(meta_json,'$.trace_id')='trace-B' THEN '[0,1,0,0]' ELSE '[1,0,0,0]' END FROM messages").await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let filters = QueryFilters {
        trace_id: Some("trace-B".into()),
        limit: 10,
        ..QueryFilters::default()
    };
    let mut responses = Vec::new();
    for mode in [QueryMode::Vector, QueryMode::Hybrid, QueryMode::Auto] {
        responses.push((
            mode,
            serde_json::to_value(
                query(
                    &mut reader,
                    "needle",
                    filters.clone(),
                    mode,
                    EmbeddingModel::Fake,
                    Some(&[1., 0., 0., 0.]),
                )
                .await,
            )
            .unwrap(),
        ));
    }
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
    for (mode, result) in &responses {
        assert_eq!(result["result"], "ok", "{mode:?}: {result}");
        assert_eq!(result["count"], 1, "{mode:?}: {result}");
        assert_eq!(
            result["results"][0]["message_id"], wanted,
            "{mode:?}: {result}"
        );
        assert_eq!(result["results"][0]["vector_rank"], 1, "{mode:?}: {result}");
        assert_eq!(result["vector_index"]["ready"], true, "{mode:?}: {result}");
        assert_eq!(
            result["vector_index"]["complete"], true,
            "{mode:?}: {result}"
        );
        assert!(
            result["vector_index"].get("candidate_limit").is_none(),
            "{mode:?}: {result}"
        );
        if matches!(mode, QueryMode::Vector) {
            assert_eq!(result["ranking"], "vector", "{mode:?}: {result}");
        } else {
            assert_eq!(result["ranking"], "rrf", "{mode:?}: {result}");
            assert_eq!(
                result["results"][0]["matched_modes"],
                serde_json::json!(["bm25", "vector"]),
                "{mode:?}: {result}"
            );
        }
    }
}

#[tokio::test]
async fn unfiltered_vector_keeps_knn_path_and_reports_complete() {
    let (temp, writer, task) = fixture().await;
    for _ in 0..90 {
        seed(&writer, "background item", None).await;
    }
    let best = seed(&writer, "exact target needle", None).await;
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql("INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE WHEN body='exact target needle' THEN '[1,0,0,0]' ELSE '[0,1,0,0]' END FROM messages").await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    for mode in [QueryMode::Vector, QueryMode::Hybrid] {
        let result = serde_json::to_value(
            query(
                &mut reader,
                "target",
                QueryFilters {
                    limit: 5,
                    ..QueryFilters::default()
                },
                mode,
                EmbeddingModel::Fake,
                Some(&[1., 0., 0., 0.]),
            )
            .await,
        )
        .unwrap();
        assert_eq!(result["result"], "ok", "{mode:?}: {result}");
        assert_eq!(result["count"], 5, "{mode:?}: {result}");
        assert_eq!(
            result["results"][0]["message_id"], best,
            "{mode:?}: {result}"
        );
        assert_eq!(result["vector_index"]["ready"], true, "{mode:?}: {result}");
        assert_eq!(
            result["vector_index"]["complete"], true,
            "{mode:?}: {result}"
        );
        assert!(
            result["vector_index"].get("candidate_limit").is_none(),
            "{mode:?}: {result}"
        );
    }
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn filtered_vector_cap_boundary_and_agent_cwd_filters() {
    let (temp, writer, task) = fixture().await;
    for _ in 0..5 {
        seed(&writer, "scoped body", Some("trace-cap")).await;
    }
    writer
        .fixture_sql(
            "UPDATE messages SET cwd='/repo/a', branch='main', type='status' WHERE rowid <= 5",
        )
        .await
        .unwrap();
    let extra = seed(&writer, "extra scoped body", Some("trace-cap")).await;
    writer
        .fixture_sql(
            "UPDATE messages SET cwd='/repo/b', branch='dev', type='review' WHERE rowid = 6",
        )
        .await
        .unwrap();
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql("INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE WHEN rowid=6 THEN '[1,0,0,0]' ELSE '[0,1,0,0]' END FROM messages").await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();

    // Exactly at cap (5 matching rows for cwd='/repo/a', cap=5) -> complete=true, ready=true.
    let at_cap = serde_json::to_value(
        query_with_model_and_cap(
            &mut reader,
            "scoped",
            QueryFilters {
                cwd: Some("/repo/a".into()),
                branch: Some("main".into()),
                message_type: Some("status".into()),
                agent: Some("pi".into()),
                limit: 2,
                ..QueryFilters::default()
            },
            QueryMode::Vector,
            EmbeddingModel::Fake,
            Some(&[1., 0., 0., 0.]),
            5,
        )
        .await,
    )
    .unwrap();
    assert_eq!(at_cap["count"], 2, "{at_cap}");
    assert_eq!(at_cap["vector_index"]["complete"], true, "{at_cap}");
    assert_eq!(at_cap["vector_index"]["ready"], true, "{at_cap}");
    assert!(at_cap["vector_index"].get("candidate_limit").is_none());

    // Over cap (6 matching rows for trace-cap, cap=5) -> complete=false, ready=false, candidate_limit=5.
    let over_cap = serde_json::to_value(
        query_with_model_and_cap(
            &mut reader,
            "scoped",
            QueryFilters {
                trace_id: Some("trace-cap".into()),
                limit: 1,
                ..QueryFilters::default()
            },
            QueryMode::Vector,
            EmbeddingModel::Fake,
            Some(&[1., 0., 0., 0.]),
            5,
        )
        .await,
    )
    .unwrap();
    assert_eq!(over_cap["count"], 1, "{over_cap}");
    assert_eq!(over_cap["vector_index"]["complete"], false, "{over_cap}");
    assert_eq!(over_cap["vector_index"]["ready"], false, "{over_cap}");
    assert_eq!(over_cap["vector_index"]["candidate_limit"], 5, "{over_cap}");

    // Narrow filter matching only row 6 via cwd='/repo/b' -> finds extra, complete=true.
    let narrow = serde_json::to_value(
        query_with_model_and_cap(
            &mut reader,
            "extra",
            QueryFilters {
                cwd: Some("/repo/b".into()),
                branch: Some("dev".into()),
                message_type: Some("review".into()),
                limit: 5,
                ..QueryFilters::default()
            },
            QueryMode::Hybrid,
            EmbeddingModel::Fake,
            Some(&[1., 0., 0., 0.]),
            5,
        )
        .await,
    )
    .unwrap();
    assert_eq!(narrow["count"], 1, "{narrow}");
    assert_eq!(narrow["results"][0]["message_id"], extra, "{narrow}");
    assert_eq!(narrow["vector_index"]["complete"], true, "{narrow}");
    assert_eq!(narrow["vector_index"]["ready"], true, "{narrow}");

    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();
}

#[tokio::test]
async fn reaudit_f1_lexical_constraints_exclude_vector_neighbors() {
    let (temp, writer, task) = fixture().await;
    let phrase = seed(&writer, "GO landing #696", None).await;
    let neighbor = seed(&writer, "GO landing delayed #696 with bar", None).await;
    writer.fixture_sql("INSERT INTO embedding_models (id,provider,model_name,dim,normalize,vec_table,created_at) VALUES ('fake@1','fake','fake@1',4,1,'message_vec_fake_1','now')").await.unwrap();
    writer.fixture_sql("CREATE VIRTUAL TABLE message_vec_fake_1 USING vec0(message_rowid INTEGER PRIMARY KEY, embedding float[4] distance_metric=cosine)").await.unwrap();
    writer.fixture_sql("INSERT INTO message_vec_fake_1(message_rowid,embedding) SELECT rowid,CASE WHEN body LIKE '%bar' THEN '[1,0,0,0]' ELSE '[0,1,0,0]' END FROM messages").await.unwrap();
    let mut reader = crate::store::db::open_query_readonly_at(&temp.path().join("messages.db"))
        .await
        .unwrap();
    let vector = Some(&[1.0, 0.0, 0.0, 0.0][..]);

    let control = query(
        &mut reader,
        "GO landing",
        QueryFilters::default(),
        QueryMode::Auto,
        EmbeddingModel::Fake,
        vector,
    )
    .await;
    let mut observed = Vec::new();
    for (text, flag, exact, fts_syntax) in [
        ("GO landing #696", "--exact", true, false),
        ("go NOT bar", "--fts-syntax", false, true),
    ] {
        let filters = QueryFilters {
            exact,
            fts_syntax,
            ..QueryFilters::default()
        };
        let auto = query(
            &mut reader,
            text,
            filters.clone(),
            QueryMode::Auto,
            EmbeddingModel::Fake,
            vector,
        )
        .await;
        let hybrid = query(
            &mut reader,
            text,
            filters,
            QueryMode::Hybrid,
            EmbeddingModel::Fake,
            vector,
        )
        .await;
        observed.push((
            auto.ranking,
            auto.results
                .unwrap()
                .into_iter()
                .map(|hit| (hit.message_id, hit.matched_modes))
                .collect::<Vec<_>>(),
            auto.next.contains(flag),
            hybrid.code,
        ));
    }
    reader.close().await.unwrap();
    drop(writer);
    task.join().await.unwrap();

    assert_eq!(control.ranking.as_deref(), Some("rrf"));
    assert!(control
        .results
        .unwrap()
        .iter()
        .any(|hit| { hit.message_id == neighbor && hit.vector_rank.is_some() }));
    let expected = (
        Some("bm25".to_owned()),
        vec![(phrase, vec!["bm25".into()])],
        true,
        Some("invalid_filter".to_owned()),
    );
    assert_eq!(observed, vec![expected.clone(), expected]);
}
