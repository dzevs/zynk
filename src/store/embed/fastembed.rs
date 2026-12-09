use super::{EmbedError, Embedder};
use fastembed::{
    InitOptionsUserDefined, Pooling, TextEmbedding, TokenizerFiles, UserDefinedEmbeddingModel,
};
use std::path::Path;

/// The stable model id persisted alongside vectors and returned by
/// the configured `fastembed` provider. Mirrors the default
/// model `intfloat/multilingual-e5-small` (dim 384).
pub const REAL_EMBED_MODEL_ID: &str = "multilingual-e5-small@1";

/// The fixed embedding dimension of the default model (`multilingual-e5-small`).
pub const REAL_EMBED_DIM: usize = 384;

/// A real, fastembed-backed embedder loaded OFFLINE from a provisioned local dir.
pub struct RealEmbedder {
    model: TextEmbedding,
}

/// Read the first file from `dir` that exists among `candidates`, as bytes.
fn read_required(dir: &std::path::Path, candidates: &[&str]) -> Result<Vec<u8>, EmbedError> {
    for cand in candidates {
        let p = dir.join(cand);
        if p.is_file() {
            return std::fs::read(&p).map_err(|e| {
                EmbedError::ModelUnavailable(format!("reading {}: {e}", p.display()))
            });
        }
    }
    Err(EmbedError::ModelUnavailable(format!(
        "none of {candidates:?} found under {}",
        dir.display()
    )))
}

/// Read exactly `name` from `dir` as bytes, mapping a missing file to `ModelUnavailable`.
fn read_one(dir: &std::path::Path, name: &str) -> Result<Vec<u8>, EmbedError> {
    let p = dir.join(name);
    std::fs::read(&p)
        .map_err(|e| EmbedError::ModelUnavailable(format!("reading {}: {e}", p.display())))
}

impl RealEmbedder {
    /// Load the explicitly configured, pre-provisioned local directory only.
    ///
    /// Missing files return ModelUnavailable; no implicit download occurs.
    pub fn new(dir: &Path) -> Result<Self, EmbedError> {
        if !dir.is_absolute() {
            return Err(EmbedError::ModelUnavailable("retrieval.model_dir must be an absolute provisioned path; no implicit download occurs".into()));
        }

        let onnx = read_required(dir, &["model.onnx", "onnx/model.onnx"])?;
        let tokenizer_files = TokenizerFiles {
            tokenizer_file: read_one(dir, "tokenizer.json")?,
            config_file: read_one(dir, "config.json")?,
            special_tokens_map_file: read_one(dir, "special_tokens_map.json")?,
            tokenizer_config_file: read_one(dir, "tokenizer_config.json")?,
        };

        // `multilingual-e5-small` is a mean-pooled e5 model; declare the pooling so the
        // sentence embedding matches the upstream definition exactly.
        let user_model =
            UserDefinedEmbeddingModel::new(onnx, tokenizer_files).with_pooling(Pooling::Mean);

        let model =
            TextEmbedding::try_new_from_user_defined(user_model, InitOptionsUserDefined::default())
                .map_err(|e| {
                    EmbedError::ModelUnavailable(format!(
                        "fastembed failed to load model from {}: {e}",
                        dir.display()
                    ))
                })?;

        Ok(Self { model })
    }
}

impl Embedder for RealEmbedder {
    fn dim(&self) -> usize {
        REAL_EMBED_DIM
    }

    fn model_id(&self) -> &str {
        REAL_EMBED_MODEL_ID
    }

    fn embed(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        // fastembed wants owned strings; the batch size `None` uses its default.
        let owned: Vec<String> = texts.iter().map(|t| t.to_string()).collect();
        self.model
            .embed(owned, None)
            .map_err(|e| EmbedError::Provider(format!("fastembed embed failed: {e}")))
    }
}
