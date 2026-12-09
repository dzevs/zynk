//! Explicit model providers; fake implementation is compiled only in tests.
#[cfg(test)]
pub mod fake;
#[cfg(feature = "fastembed")]
pub mod fastembed;
pub mod vec;
impl std::error::Error for EmbedError {}

/// Internal embedding error (NOT serialized to the F4 envelope).
#[derive(Debug, Clone)]
pub enum EmbedError {
    /// The provider failed to produce an embedding (transient/runtime failure).
    Provider(String),
    /// The model is not loaded/provisioned (used by the real embedder in B5, and
    /// by the selector for the not-yet-built `fastembed` arm / unknown providers).
    ModelUnavailable(String),
}

pub trait Embedder: Send {
    /// The fixed embedding dimension every returned vector has.
    fn dim(&self) -> usize;

    /// A stable identifier for the model/provider (persisted alongside vectors so
    /// the `vec0` table dim stays model-driven and consistent across runs).
    fn model_id(&self) -> &str;

    /// Embed `texts`, returning one `dim()`-length vector per input, in order.
    fn embed(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError>;
}

impl std::fmt::Display for EmbedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmbedError::Provider(msg) => write!(f, "embed_provider: {msg}"),
            EmbedError::ModelUnavailable(msg) => write!(f, "model_unavailable: {msg}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embed_error_display_distinguishes_variants() {
        let p = EmbedError::Provider("boom".into());
        let m = EmbedError::ModelUnavailable("not loaded".into());
        assert_eq!(p.to_string(), "embed_provider: boom");
        assert_eq!(m.to_string(), "model_unavailable: not loaded");
        // It is a std::error::Error (usable as Box<dyn Error>).
        let _boxed: Box<dyn std::error::Error> = Box::new(p);
    }
}
