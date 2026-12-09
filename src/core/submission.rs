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
        let bytes = serde_json::to_vec(&serde_json::json!({
            "source":self.source.identity(),
            "target":self.target.key(),
            "body_hash":body_hash(&self.input.body),
            "command":self.input.command.as_str(),
            "type":self.input.message_type,
            "trace":self.input.trace,
            "force":self.input.force,
        }))?;
        Ok(lowercase_hex_sha256(&bytes))
    }
}
