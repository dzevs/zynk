use super::{
    endpoint::ResolvedTarget,
    message::{body_hash, lowercase_hex_sha256, SendCommand, TraceSpec},
    request_id::RequestId,
};
use crate::authority::VerifiedSender;

#[derive(Clone, Debug)]
pub struct Submission {
    pub command: SendCommand,
    pub request_id: RequestId,
    pub body: String,
    pub message_type: Option<String>,
    pub trace: Option<TraceSpec>,
    pub force: bool,
    pub retry_only: bool,
    pub hints: crate::authority::CallerHints,
}

#[derive(Clone, Debug)]
pub struct BoundSend {
    pub source: VerifiedSender,
    pub target: ResolvedTarget,
    pub input: Submission,
}

impl BoundSend {
    pub fn fingerprint(&self) -> Result<String, serde_json::Error> {
        self.input
            .fingerprint(&self.source, serde_json::json!(self.target.key()))
    }
}

impl Submission {
    pub(crate) fn unresolved_fingerprint(
        &self,
        source: &VerifiedSender,
        selector: &str,
    ) -> Result<String, serde_json::Error> {
        self.fingerprint(source, serde_json::json!({"unresolved_selector":selector}))
    }

    pub(crate) fn fingerprint(
        &self,
        source: &VerifiedSender,
        target: serde_json::Value,
    ) -> Result<String, serde_json::Error> {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "source":source.identity(),
            "target":target,
            "body_hash":body_hash(&self.body),
            "command":self.command.as_str(),
            "type":self.message_type,
            "trace":self.trace,
            "force":self.force,
        }))?;
        Ok(lowercase_hex_sha256(&bytes))
    }
}
