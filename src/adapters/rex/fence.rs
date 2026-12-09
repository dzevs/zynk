use crate::{
    adapters::{InputEffect, InputProof, InputResult},
    core::message::SendError,
};
use std::future::Future;

pub(in crate::adapters) struct RexSubmission(());

pub(super) trait FencedInput: Send {
    fn paste(
        &mut self,
        text: String,
        effect: &InputEffect,
    ) -> impl Future<Output = Result<(), SendError>> + Send;
    fn enter(&mut self) -> impl Future<Output = Result<(), SendError>> + Send;
    fn recheck(&mut self) -> impl Future<Output = Result<(), SendError>> + Send;
}

pub(super) async fn complete(
    input: &mut impl FencedInput,
    text: String,
    effect: &InputEffect,
) -> InputResult {
    if let Err(error) = input.paste(text, effect).await {
        return if effect.has_written() {
            InputResult::Unknown
        } else {
            InputResult::Refused(error)
        };
    }
    if input.recheck().await.is_err() {
        return InputResult::UnsubmittedText;
    }
    if input.enter().await.is_err() || input.recheck().await.is_err() {
        return InputResult::Unknown;
    }
    InputResult::Accepted(InputProof::from_rex(RexSubmission(())))
}
