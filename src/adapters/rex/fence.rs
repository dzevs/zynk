use crate::{
    adapters::{InputEffect, InputProof, InputResult},
    core::message::SendError,
};
use std::future::Future;
use tokio::time::Instant;

pub(in crate::adapters) struct RexSubmission(());

#[derive(Debug)]
pub(super) enum PasteError {
    Gate(SendError),
    Native(SendError),
}

impl From<SendError> for PasteError {
    fn from(error: SendError) -> Self {
        Self::Native(error)
    }
}

pub(super) trait FencedInput: Send {
    fn paste(
        &mut self,
        text: String,
        effect: &InputEffect,
    ) -> impl Future<Output = Result<(), PasteError>> + Send;
    fn enter(&mut self) -> impl Future<Output = Result<(), SendError>> + Send;
    fn recheck(&mut self) -> impl Future<Output = Result<(), SendError>> + Send;
}

pub(super) async fn complete(
    deadline: Instant,
    input: &mut impl FencedInput,
    text: String,
    effect: &InputEffect,
) -> InputResult {
    if let Err(error) = input.paste(text, effect).await {
        return if effect.has_written() {
            InputResult::Unknown
        } else {
            match error {
                PasteError::Gate(error) => InputResult::BeforeInput(error),
                PasteError::Native(error) => InputResult::Refused(error),
            }
        };
    }
    if input.recheck().await.is_err() || Instant::now() >= deadline {
        return InputResult::UnsubmittedText;
    }
    if input.enter().await.is_err() || input.recheck().await.is_err() {
        return InputResult::Unknown;
    }
    match InputProof::from_rex(RexSubmission(()), deadline) {
        Some(proof) => InputResult::Accepted(proof),
        None => InputResult::Unknown,
    }
}
