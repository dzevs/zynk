pub mod rex;
#[cfg(test)]
mod rex_contract_tests;

// Input acknowledgements are created by compiled adapter implementations, not
// deserialized from a caller. M2 adds measured Rex operations and their DDL.
#[derive(Clone, Debug)]
pub struct InputProof {
    operation: &'static str,
}

impl InputProof {
    pub(crate) const MAX_OPERATION_BYTES: usize = 128;
    pub fn operation(&self) -> &'static str {
        self.operation
    }

    pub(crate) fn accepts_operation(_operation: &str) -> bool {
        // M1 has no production adapter or approved real operation name.
        // M2 adds only its measured operations here and in the proof DDL.
        #[cfg(test)]
        {
            _operation == Self::fake().operation() && _operation.len() <= Self::MAX_OPERATION_BYTES
        }
        #[cfg(not(test))]
        {
            false
        }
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
    core::{endpoint::ResolvedTarget, message::SendError},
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
    fn input(
        &self,
        target: &ResolvedTarget,
        text: String,
    ) -> impl Future<Output = InputResult> + Send;

    fn revalidate_target(
        &self,
        _target: &ResolvedTarget,
    ) -> impl Future<Output = Result<(), SendError>> + Send {
        async {
            Err(SendError {
                code: "backend_unsupported".into(),
                message: "adapter has no target-only peer admission".into(),
                context: None,
            })
        }
    }
    fn revalidate_source(
        &self,
        _source: &VerifiedSender,
    ) -> impl Future<Output = Result<(), SendError>> + Send {
        async {
            Err(SendError {
                code: "backend_unsupported".into(),
                message: "adapter has no origin-only revalidation".into(),
                context: None,
            })
        }
    }
}

/// Provided inventory/identity/health operations, not a second transport.
/// Only compiled adapters resolve typed targets; IPC cannot provide a proof.
pub trait LocalBackend: DeliveryBackend {
    fn resolve(
        &self,
        target: &str,
    ) -> impl Future<Output = Result<ResolvedTarget, SendError>> + Send;
    fn topology(
        &self,
    ) -> impl Future<Output = Result<Vec<crate::core::message::Party>, SendError>> + Send;
    fn health(&self) -> impl Future<Output = Result<serde_json::Value, SendError>> + Send;
}
