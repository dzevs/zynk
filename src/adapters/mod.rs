pub mod rex;
#[cfg(test)]
mod rex_contract_tests;

// Input acknowledgements are created by compiled adapters, not caller data.
#[derive(Clone, Debug)]
pub struct InputProof {
    operation: &'static str,
}

impl InputProof {
    pub(crate) const MAX_OPERATION_BYTES: usize = 128;
    pub fn operation(&self) -> &'static str {
        self.operation
    }

    const REX_SUBMISSION: &'static str = "rex.block.event+send-key";

    fn from_rex(_: rex::RexSubmission) -> Self {
        Self {
            operation: Self::REX_SUBMISSION,
        }
    }

    pub(crate) fn accepts_operation(operation: &str) -> bool {
        if operation.len() > Self::MAX_OPERATION_BYTES {
            return false;
        }
        #[cfg(test)]
        if operation == Self::fake().operation() {
            return true;
        }
        operation == Self::REX_SUBMISSION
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
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProgramStatus {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
}

pub enum InputResult {
    Accepted(InputProof),
    BeforeInput(SendError),
    Refused(SendError),
    Unknown,
    UnsubmittedText,
}

#[derive(Clone, Default)]
pub struct InputEffect(Arc<AtomicBool>);

impl InputEffect {
    pub(crate) fn mark_written(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) fn has_written(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// The engine owns policy and the ledger; the adapter owns connection and bytes.
pub trait InputPolicy: Sync {
    fn status_unavailable(&self);
    fn before_paste(
        &self,
        status: Option<ProgramStatus>,
    ) -> impl Future<Output = Result<InputEffect, SendError>> + Send;
}

/// Composes authority revalidation and provided input/status operations. These
/// are Rust boundaries, not invented Rex method names. M2 binds the real APIs.
pub trait DeliveryBackend: Send + Sync + 'static {
    fn revalidate(
        &self,
        source: &VerifiedSender,
        target: &ResolvedTarget,
    ) -> impl Future<Output = Result<(), SendError>> + Send;
    #[cfg(test)]
    fn status(
        &self,
        _target: &ResolvedTarget,
    ) -> impl Future<Output = Result<Option<ProgramStatus>, SendError>> + Send {
        async { Ok(None) }
    }
    #[cfg(test)]
    fn input(
        &self,
        _target: &ResolvedTarget,
        _text: String,
    ) -> impl Future<Output = InputResult> + Send {
        async { InputResult::Unknown }
    }

    fn attempt(
        &self,
        source: Option<&VerifiedSender>,
        target: &ResolvedTarget,
        text: String,
        policy: &impl InputPolicy,
        deadline: Instant,
    ) -> impl Future<Output = InputResult> + Send {
        async move {
            #[cfg(test)]
            {
                let _ = deadline;
                let status = match self.status(target).await {
                    Ok(status) => status,
                    Err(_) => {
                        policy.status_unavailable();
                        None
                    }
                };
                let checked = match source {
                    Some(source) => self.revalidate(source, target).await,
                    None => self.revalidate_target(target).await,
                };
                if let Err(error) = checked {
                    return InputResult::BeforeInput(error);
                }
                match policy.before_paste(status).await {
                    Err(error) => InputResult::BeforeInput(error),
                    Ok(effect) => {
                        effect.mark_written();
                        self.input(target, text).await
                    }
                }
            }
            #[cfg(not(test))]
            {
                let _ = (source, target, text, policy, deadline);
                InputResult::BeforeInput(SendError {
                    code: "backend_unsupported".into(),
                    message: "adapter has no fenced input implementation".into(),
                    context: None,
                })
            }
        }
    }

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
