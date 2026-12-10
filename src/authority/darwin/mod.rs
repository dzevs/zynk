//! Per-message authority at the Mach receive boundary, separate from Unix IPC.
mod mach;
mod proof;
mod registrar;
mod registrar_command;
pub use registrar::run_registrar;
pub(crate) use registrar::{Client, Registration};

use super::{placement::unverified, RexIngress, VerifiedSender};
use crate::core::{
    message::SendError,
    protocol::{Method, CODEX_HOOK_LIMIT},
    MAX_REPLY_BYTES, MAX_REQUEST_BYTES,
};
pub(crate) use mach::LookupDenied;
use mach::Port;
use proof::AuthorityProof;
use std::{
    io,
    time::{Duration, Instant},
};

pub struct MachInbox(Port);

pub struct MachCall {
    bytes: Vec<u8>,
    reply: Port,
    proof: AuthorityProof,
}

impl MachInbox {
    /// The owned namespace registrar supplies this generated label, never IPC.
    pub fn check_in(service: &str) -> io::Result<Self> {
        let prefix = format!("gg.zynk.v4.authority.{}.", unsafe { libc::geteuid() });
        if !service.strip_prefix(&prefix).is_some_and(|suffix| {
            suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid owned Mach service label",
            ));
        }
        Ok(Self(Port::check_in(service)?))
    }

    pub fn receive(&self, wait: Duration) -> io::Result<MachCall> {
        let received = mach::receive(&self.0, MAX_REQUEST_BYTES, wait.min(Duration::from_secs(5)))?;
        if received.right.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected transferred Mach right on a request",
            ));
        }
        let proof =
            AuthorityProof::capture(received.audit, Instant::now() + Duration::from_secs(5))?;
        let reply = received
            .reply
            .ok_or_else(|| io::Error::other("missing Mach reply right"))?;
        Ok(MachCall {
            bytes: received.bytes,
            reply,
            proof,
        })
    }

    pub(crate) fn custody_failed(error: &io::Error) -> bool {
        mach::custody_is_unknown(error)
    }
}

impl MachCall {
    pub fn refusal_account(&self) -> Option<super::RefusalAccount> {
        self.proof
            .validate()
            .and_then(super::RefusalAccount::from_native)
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub async fn caller(
        &mut self,
        ingress: &RexIngress,
        method: &Method,
    ) -> Result<VerifiedSender, SendError> {
        let captured = self.proof.validate().ok_or_else(unverified)?;
        let mut deadline = tokio::time::Instant::from_std(self.proof.deadline);
        if matches!(method, Method::CodexSessionStart { .. }) {
            deadline = deadline.min(tokio::time::Instant::now() + CODEX_HOOK_LIMIT);
        }
        let sender = ingress.prove(captured, method, deadline).await?;
        if self.proof.validate() != Some(captured) {
            return Err(unverified());
        }
        Ok(sender)
    }

    pub fn reply(self, bytes: &[u8], timeout: Duration) -> io::Result<()> {
        if bytes.len() > MAX_REPLY_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Mach reply exceeds the v4 response budget",
            ));
        }
        mach::send(
            &self.reply,
            None,
            None,
            bytes,
            timeout.min(Duration::from_secs(5)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m2_mach_request_requires_an_audited_message_and_a_reply_right() {
        let inbox = MachInbox(Port::receive().unwrap());
        let destination = inbox.0.make_send().unwrap();
        let wait = Duration::from_secs(1);
        mach::send(&destination, None, None, b"not a request", wait).unwrap();
        assert!(inbox.receive(wait).is_err());
        let unexpected = Port::receive().unwrap();
        // Rejecting a send-once right can notify its receiver. Keep the
        // negative's reply port separate from the valid request.
        let rejected_reply = Port::receive().unwrap();
        mach::send(
            &destination,
            Some(&rejected_reply),
            Some(unexpected),
            b"frame",
            wait,
        )
        .unwrap();
        let rejected = inbox.receive(wait);
        assert!(rejected.is_err_and(|error| error.kind() == io::ErrorKind::InvalidData));
        let reply = Port::receive().unwrap();
        mach::send(&destination, Some(&reply), None, b"frame", wait).unwrap();
        let request = inbox.receive(wait).unwrap();
        assert_eq!(request.bytes(), b"frame");
        assert_eq!(
            request.proof.validate(),
            crate::authority::native::snapshot(std::process::id())
        );
        request.reply(b"result", wait).unwrap();
        assert_eq!(
            mach::receive(&reply, MAX_REPLY_BYTES, wait).unwrap().bytes,
            b"result"
        );
    }
}
