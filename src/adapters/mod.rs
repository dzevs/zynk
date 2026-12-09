// Input acknowledgements are created by compiled adapter implementations, not
// deserialized from a caller. M2 adds measured Rex operations and their DDL.
#[derive(Clone, Debug)]
pub struct InputProof {
    operation: &'static str,
}

impl InputProof {
    pub fn operation(&self) -> &'static str {
        self.operation
    }
    #[cfg(test)]
    pub(crate) fn fake() -> Self {
        Self {
            operation: "fake.block.event+write",
        }
    }
}
use crate::{
    authority::VerifiedSender,
    core::{endpoint::ResolvedTarget, message::SendError, submission::BoundSend},
};
use std::future::Future;

#[derive(Clone, Debug, serde::Serialize)]
pub struct ProgramStatus {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
}

pub enum InputResult {
    Accepted(InputProof),
    Refused(SendError),
    Unknown,
}

/// Composes authority revalidation and provided input/status operations. These
/// are Rust boundaries, not invented Rex method names. M2 binds the real APIs.
pub trait DeliveryBackend: Send + Sync + 'static {
    fn revalidate(
        &self,
        source: &VerifiedSender,
        target: &ResolvedTarget,
    ) -> impl Future<Output = Result<(), SendError>> + Send;
    fn status(
        &self,
        target: &ResolvedTarget,
    ) -> impl Future<Output = Result<Option<ProgramStatus>, SendError>> + Send;
    fn input(&self, send: &BoundSend, text: String) -> impl Future<Output = InputResult> + Send;
}
