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

    pub(crate) const REX_SUBMISSION: &'static str = "rex.block.event+send-key";

    fn from_rex(_: rex::RexSubmission, deadline: Instant) -> Option<Self> {
        if Instant::now() >= deadline {
            return None;
        }
        Some(Self {
            operation: Self::REX_SUBMISSION,
        })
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

impl ProgramStatus {
    pub(crate) const AUDIT_BYTES: usize = 4096;

    pub(crate) fn bounded_kind(&self) -> Option<Option<String>> {
        match self
            .kind
            .as_deref()
            .map(crate::core::header::escape_metadata)
        {
            Some(value) if value.len() > 128 => None,
            value => Some(value),
        }
    }
}

pub enum InputResult {
    Accepted(InputProof),
    BeforeInput(SendError),
    Refused(SendError),
    Unknown,
    UnsubmittedText,
}

#[derive(Clone, Default)]
pub struct InputEffect {
    written: Arc<AtomicBool>,
    committed_override: Option<ProgramStatus>,
}

impl InputEffect {
    pub(crate) fn mark_written(&self) {
        self.written.store(true, Ordering::Release);
    }

    pub(crate) fn has_written(&self) -> bool {
        self.written.load(Ordering::Acquire)
    }

    pub(crate) fn with_committed_override(mut self, status: Option<ProgramStatus>) -> Self {
        self.committed_override = status;
        self
    }

    fn verify_status(&self, target: &str, current: &ProgramStatus) -> Result<(), SendError> {
        use crate::core::{frame::encode_json, header::escape_metadata};
        if current.state != "blocked" {
            return Ok(());
        }
        let kind = current.bounded_kind();
        if self.committed_override.as_ref().is_some_and(|status| {
            status.state == current.state && kind.as_ref() == Some(&status.kind)
        }) {
            return Ok(());
        }
        let kind = kind.flatten();
        let detail = match current.msg.as_deref() {
            Some(msg) if encode_json(&msg, ProgramStatus::AUDIT_BYTES).is_ok() => msg,
            Some(_) => "waiting for the user; status detail exceeded its budget",
            None => "waiting for the user",
        };
        Err(SendError {
            code: "agent_blocked".into(),
            message: format!(
                "{target} is blocked ({}): {}; retry once the user has answered",
                kind.as_deref().unwrap_or("unspecified"),
                escape_metadata(detail)
            ),
            context: Some(serde_json::json!({"target":target,"kind":kind})),
        })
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
                match policy.before_paste(status.clone()).await {
                    Err(error) => InputResult::BeforeInput(error),
                    Ok(effect) => {
                        if let Some(status) = status {
                            if let Err(error) =
                                effect.verify_status(&target.key().address(), &status)
                            {
                                return InputResult::BeforeInput(error);
                            }
                        }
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

/// Proven live participants and fixed route-level omissions for `who`.
#[derive(Debug, Default, serde::Serialize)]
pub struct Topology {
    pub participants: Vec<crate::core::message::Party>,
    pub unavailable: Vec<UnavailableTerminal>,
    #[serde(skip)]
    pub(crate) unavailable_kinds: std::collections::HashMap<String, &'static str>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnavailableTerminal {
    pub endpoint: String,
    pub pane: String,
    pub reason: UnavailableReason,
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnavailableReason {
    Closed,
    NoLiveProcess,
    RootUnproven,
    OwnerUnverified,
    RootChanged,
}

pub struct HistoryPaneLabels {
    pub(crate) by_block: std::collections::BTreeMap<String, String>,
    pub(crate) shadows: std::collections::HashSet<String>,
}

/// Provided inventory/identity/health operations, not a second transport.
/// Only compiled adapters resolve typed targets; IPC cannot provide a proof.
pub trait LocalBackend: DeliveryBackend {
    fn resolve(
        &self,
        target: &str,
    ) -> impl Future<Output = Result<ResolvedTarget, SendError>> + Send;
    fn topology(&self) -> impl Future<Output = Result<Topology, SendError>> + Send;
    fn presentation_roster(
        &self,
        blocks: Option<&[String]>,
        _peer_local: Option<&crate::bridge::wire::Scope>,
        _include_unavailable: bool,
        _deadline: tokio::time::Instant,
    ) -> impl Future<Output = Result<crate::core::presentation::LocalRoster, SendError>> + Send
    {
        async move {
            use crate::core::presentation::{LocalRoster, Roster};
            let mut roster = Roster::from_topology(self.topology().await?);
            if let Some(blocks) = blocks {
                roster.panes.retain(|row| blocks.contains(&row.pane.block));
                roster
                    .unavailable
                    .retain(|row| blocks.contains(&row.endpoint));
            }
            Ok(LocalRoster {
                roster,
                catalog_literals: None,
                live_shadows: Default::default(),
                unavailable: Default::default(),
            })
        }
    }
    fn literal_addresses(
        &self,
        _label: &str,
    ) -> impl Future<Output = Result<Vec<String>, SendError>> + Send {
        async { Ok(Vec::new()) }
    }
    fn history_pane_labels(
        &self,
        _include_shadows: bool,
        _deadline: tokio::time::Instant,
    ) -> impl Future<Output = Option<HistoryPaneLabels>> + Send {
        async { None }
    }
    fn health(&self) -> impl Future<Output = Result<serde_json::Value, SendError>> + Send;
}
