use crate::{
    core::config::RetrievalConfig,
    store::{db::DbError, embed::Embedder},
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

pub const MODEL_DEADLINE: Duration = Duration::from_secs(30);
pub use crate::core::embedding::{MODEL_BATCH_BYTES, MODEL_BATCH_LIMIT};

#[derive(Clone, Debug, serde::Serialize)]
pub struct ModelStatus {
    pub provider: &'static str,
    pub busy: bool,
    pub stalled: bool,
    pub last_error: Option<String>,
}

struct State {
    status: ModelStatus,
    loaded: Option<Box<dyn Embedder>>,
    sequence: u64,
}

#[derive(Clone)]
pub struct ModelExecutor {
    state: Arc<Mutex<State>>,
    gate: Arc<tokio::sync::Semaphore>,
    config: RetrievalConfig,
    deadline: Duration,
}

impl ModelExecutor {
    pub fn new(config: RetrievalConfig) -> Self {
        Self {
            gate: Arc::new(tokio::sync::Semaphore::new(1)),
            state: Arc::new(Mutex::new(State {
                status: ModelStatus {
                    provider: match config.embedding {
                        crate::core::embedding::EmbeddingProvider::Off => "off",
                        crate::core::embedding::EmbeddingProvider::Fastembed => "fastembed",
                    },
                    busy: false,
                    stalled: false,
                    last_error: None,
                },
                loaded: None,
                sequence: 0,
            })),
            config,
            deadline: MODEL_DEADLINE,
        }
    }

    pub fn status(&self) -> ModelStatus {
        let mut status = match self.state.lock() {
            Ok(state) => state.status.clone(),
            Err(error) => ModelStatus {
                stalled: true,
                last_error: Some(model_state_error().message),
                ..error.into_inner().status.clone()
            },
        };
        status.busy |= self.gate.available_permits() == 0;
        status
    }

    pub async fn index_once(
        &self,
        writer: &crate::store::writer::Writer,
    ) -> Result<usize, DbError> {
        if self.status().provider == "off" {
            return Ok(0);
        }
        // Reserve before claiming: query work cannot consume the model slot
        // between a durable job claim and its compute, or burn retry attempts.
        let permit = self.reserve()?;
        let batch = writer.claim_embeddings().await?;
        if batch.is_empty() {
            return Ok(0);
        }
        let count = batch.len();
        let result = self.compute_reserved(batch.texts(), permit).await;
        match result {
            Ok(vectors) => {
                writer.complete_embeddings(batch, Ok(vectors)).await?;
                Ok(count)
            }
            Err(error) => {
                writer
                    .complete_embeddings(batch, Err(error.to_string()))
                    .await?;
                Err(error)
            }
        }
    }

    pub async fn compute(&self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, DbError> {
        let permit = self.reserve()?;
        self.compute_reserved(texts, permit).await
    }

    fn reserve(&self) -> Result<tokio::sync::OwnedSemaphorePermit, DbError> {
        self.gate.clone().try_acquire_owned().map_err(|_| {
            DbError::new(
                if self.status().stalled {
                    "embedding_stalled"
                } else {
                    "embedding_busy"
                },
                "the single model call is still running; no additional call was queued",
            )
        })
    }

    async fn compute_reserved(
        &self,
        texts: Vec<String>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<Vec<Vec<f32>>, DbError> {
        let deadline = tokio::time::Instant::now() + self.deadline;
        if texts.len() > MODEL_BATCH_LIMIT
            || texts
                .iter()
                .try_fold(0usize, |n, text| n.checked_add(text.len()))
                .is_none_or(|n| n > MODEL_BATCH_BYTES)
        {
            return Err(DbError::new(
                "embedding_batch_too_large",
                "model batch exceeds 32 texts or 1 MiB",
            ));
        }
        let (mut loaded, sequence) = {
            let mut state = self.state.lock().map_err(|_| model_state_error())?;
            if state.status.provider == "off" {
                return Err(DbError::new(
                    "embeddings_off",
                    "embeddings are off; no model work was started",
                ));
            }
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            state.status.busy = true;
            state.sequence = state.sequence.wrapping_add(1);
            (state.loaded.take(), state.sequence)
        };
        let state = self.state.clone();
        let config = self.config.clone();
        let (reply, receive) = tokio::sync::oneshot::channel();
        // A started blocking call cannot be aborted. The retained busy bit lasts
        // until it returns; the daemon bounds runtime shutdown, then exits.
        drop(tokio::task::spawn_blocking(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if loaded.is_none() {
                    loaded = Some(load_model(&config)?);
                }
                let embedder = loaded.as_mut().ok_or_else(model_state_error)?;
                let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                let vectors = embedder.embed(&refs).map_err(|error| {
                    let code = match error {
                        crate::store::embed::EmbedError::ModelUnavailable(_) => "model_unavailable",
                        _ => "embedding_failed",
                    };
                    DbError::new(code, error.to_string())
                })?;
                if vectors.len() != texts.len()
                    || vectors.iter().any(|v| {
                        v.len() != embedder.dim()
                            || v.is_empty()
                            || v.iter().any(|value| !value.is_finite())
                    })
                {
                    return Err(DbError::new(
                        "embedding_failed",
                        "model returned an invalid batch count, dimension or non-finite vector",
                    ));
                }
                Ok(vectors)
            }))
            .unwrap_or_else(|_| {
                loaded = None;
                Err(DbError::new(
                    "embedding_failed",
                    "model panicked; no vectors were accepted",
                ))
            });
            let Ok(mut state) = state.lock() else {
                let _ = reply.send(Err(model_state_error()));
                return;
            };
            state.loaded = loaded;
            state.status.busy = false;
            state.status.stalled = false;
            if !reply.is_closed() {
                state.status.last_error = result.as_ref().err().map(ToString::to_string);
            }
            // No DB handle or completion callback is reachable from this thread.
            // A timed-out receiver is gone, so a late result cannot be committed.
            drop(state);
            drop(permit);
            let _ = reply.send(result);
        }));
        match tokio::time::timeout_at(deadline, receive).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(DbError::new(
                "embedding_failed",
                "model worker exited without a result",
            )),
            Err(_) => {
                let mut state = self.state.lock().map_err(|_| model_state_error())?;
                if state.sequence == sequence {
                    state.status.stalled = state.status.busy;
                    state.status.last_error =
                        Some("model deadline exceeded; late output is discarded".into());
                }
                Err(DbError::new(
                    "embedding_timeout",
                    "model deadline exceeded; batch is retryable and late output is discarded",
                ))
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture(embedder: Box<dyn Embedder>, deadline: Duration) -> Self {
        let mut executor = Self::new(RetrievalConfig::default());
        {
            let mut state = executor.state.lock().unwrap();
            state.loaded = Some(embedder);
            state.status.provider = "fake";
        }
        executor.deadline = deadline;
        executor
    }
}

fn model_state_error() -> DbError {
    DbError::new(
        "embedding_failed",
        "model state is unavailable; restart the daemon",
    )
}

fn load_model(config: &RetrievalConfig) -> Result<Box<dyn Embedder>, DbError> {
    #[cfg(feature = "fastembed")]
    {
        let dir = config.model_dir.as_ref().ok_or_else(|| DbError::new("model_unavailable",
            "set retrieval.model_dir to explicitly provisioned ONNX/tokenizer files; no download occurs"))?;
        crate::store::embed::fastembed::RealEmbedder::new(dir)
            .map(|model| Box::new(model) as Box<dyn Embedder>)
            .map_err(|e| {
                DbError::new(
                    "model_unavailable",
                    format!("{e}; provision the model and ORT explicitly, or select embedding=off"),
                )
            })
    }
    #[cfg(not(feature = "fastembed"))]
    {
        let _ = config;
        Err(DbError::new("model_unavailable", "this binary lacks fastembed; build with --features fastembed, explicitly provision ORT and retrieval.model_dir, or select embedding=off"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::embed::{
        fake::{BlockingFakeEmbedder, FakeEmbedder},
        EmbedError,
    };
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Release(PathBuf);
    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"release");
        }
    }

    struct Counted {
        calls: Arc<AtomicUsize>,
        inner: Box<dyn Embedder>,
    }
    impl Embedder for Counted {
        fn dim(&self) -> usize {
            self.inner.dim()
        }
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        fn embed(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.embed(texts)
        }
    }

    #[tokio::test]
    async fn model_deadline_releases_waiter_without_piling_up_and_discards_late_result() {
        let temp = crate::test_support::TestTempDir::new();
        let release = Release(temp.path().join("release"));
        let calls = Arc::new(AtomicUsize::new(0));
        let executor = ModelExecutor::fixture(
            Box::new(Counted {
                calls: calls.clone(),
                inner: Box::new(BlockingFakeEmbedder::new(release.0.clone())),
            }),
            Duration::from_millis(100),
        );
        let error = executor.compute(vec!["alpha".into()]).await.unwrap_err();
        assert_eq!(error.code, "embedding_timeout");
        assert!(executor.status().busy);
        assert!(executor.status().stalled);
        for _ in 0..3 {
            let error = executor.compute(vec!["beta".into()]).await.unwrap_err();
            assert_eq!(error.code, "embedding_stalled");
        }
        std::fs::write(&release.0, b"release").unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while executor.status().busy {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!executor.status().stalled);
        assert!(executor.status().last_error.unwrap().contains("deadline"));
        let vectors = executor.compute(vec!["beta".into()]).await.unwrap();
        let mut expected = FakeEmbedder::new();
        assert_eq!(
            vectors,
            expected.embed(&["beta"]).unwrap(),
            "late alpha is never returned to the next request"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(executor.status().last_error.is_none());
    }

    #[tokio::test]
    async fn model_batch_limits_refuse_before_compute_and_off_never_loads() {
        let calls = Arc::new(AtomicUsize::new(0));
        let executor = ModelExecutor::fixture(
            Box::new(Counted {
                calls: calls.clone(),
                inner: Box::new(FakeEmbedder::new()),
            }),
            Duration::from_secs(1),
        );
        for texts in [
            vec!["a".into(); MODEL_BATCH_LIMIT + 1],
            vec!["a".repeat(MODEL_BATCH_BYTES + 1)],
        ] {
            assert_eq!(
                executor.compute(texts).await.unwrap_err().code,
                "embedding_batch_too_large"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            ModelExecutor::new(RetrievalConfig::default())
                .compute(vec!["a".into()])
                .await
                .unwrap_err()
                .code,
            "embeddings_off"
        );
        assert!(!executor.status().busy);
    }

    #[tokio::test]
    async fn model_failure_keeps_the_executor_usable_and_clears_the_error_on_recovery() {
        let executor = ModelExecutor::fixture(
            Box::new(FakeEmbedder::failing_then_ok(1)),
            Duration::from_secs(1),
        );
        assert_eq!(
            executor
                .compute(vec!["alpha".into()])
                .await
                .unwrap_err()
                .code,
            "embedding_failed"
        );
        assert!(!executor.status().busy);
        assert!(executor.status().last_error.is_some());
        assert_eq!(
            executor.compute(vec!["beta".into()]).await.unwrap().len(),
            1
        );
        assert!(executor.status().last_error.is_none());
    }

    #[cfg(not(feature = "fastembed"))]
    #[tokio::test]
    async fn model_missing_feature_has_an_actionable_error_without_a_download() {
        let executor = ModelExecutor::new(RetrievalConfig {
            embedding: crate::core::embedding::EmbeddingProvider::Fastembed,
            model_dir: None,
        });
        let error = executor.compute(vec!["alpha".into()]).await.unwrap_err();
        assert_eq!(error.code, "model_unavailable");
        assert!(error.message.contains("--features fastembed"));
        assert!(error.message.contains("retrieval.model_dir"));
        assert!(!executor.status().busy);
    }

    #[test]
    fn model_runtime_shutdown_exits_bounded_with_an_unreleased_call() {
        const CHILD: &str = "ZYNK_V4_TEST_MODEL_SHUTDOWN";
        if let Some(release) = std::env::var_os(CHILD) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let executor = ModelExecutor::fixture(
                    Box::new(BlockingFakeEmbedder::new(release.into())),
                    Duration::from_millis(100),
                );
                assert_eq!(
                    executor
                        .compute(vec!["alpha".into()])
                        .await
                        .unwrap_err()
                        .code,
                    "embedding_timeout"
                );
                assert!(executor.status().stalled);
            });
            runtime.shutdown_timeout(Duration::from_millis(50));
            std::process::exit(0);
        }
        let temp = crate::test_support::TestTempDir::new();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "service::embedding::tests::model_runtime_shutdown_exits_bounded_with_an_unreleased_call", "--nocapture"])
            .env(CHILD, temp.path().join("never-released"))
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
        let limit = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if std::time::Instant::now() >= limit {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("runtime shutdown stranded an in-process model call");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
