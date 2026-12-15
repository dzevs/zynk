use super::mach::AuditToken;
use crate::authority::native::{self, Snapshot};
use std::{io, time::Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AuthorityProof {
    audit: AuditToken,
    principal: Snapshot,
    pub(super) deadline: Instant,
}

impl AuthorityProof {
    pub(super) fn capture(audit: AuditToken, deadline: Instant) -> io::Result<Self> {
        audit.live_path()?;
        let uid = unsafe { libc::geteuid() };
        if audit.uid() != uid || uid == 0 || audit.pid() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "foreign Mach sender",
            ));
        }
        let principal = native::snapshot(audit.pid())
            .filter(|value| value.uid == uid)
            .ok_or_else(|| io::Error::other("Mach sender process facts unavailable"))?;
        let proof = Self {
            audit,
            principal,
            deadline,
        };
        proof
            .validate()
            .ok_or_else(|| io::Error::other("Mach sender changed"))?;
        Ok(proof)
    }

    pub(super) fn validate(self) -> Option<Snapshot> {
        if Instant::now() >= self.deadline
            || self.audit.uid() != unsafe { libc::geteuid() }
            || self.audit.live_path().is_err()
            || native::snapshot(self.principal.principal.pid) != Some(self.principal)
            || self.audit.live_path().is_err()
        {
            return None;
        }
        Some(self.principal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn m2_mach_proof_checks_audit_generation_uid_native_birth_and_expiry() {
        let proof = AuthorityProof::capture(
            AuditToken::current().unwrap(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
        assert!(proof.validate().is_some());
        let mut generation = proof;
        let mut value = serde_json::to_value(generation.audit).unwrap();
        value[7] = serde_json::json!(value[7].as_u64().unwrap() ^ 1);
        generation.audit = serde_json::from_value(value).unwrap();
        assert!(generation.validate().is_none());
        let mut foreign = proof;
        let mut value = serde_json::to_value(foreign.audit).unwrap();
        value[1] = serde_json::json!(value[1].as_u64().unwrap() + 1);
        foreign.audit = serde_json::from_value(value).unwrap();
        assert!(foreign.validate().is_none());
        let mut changed_start = proof;
        changed_start.principal.principal.start_time ^= 1;
        assert!(changed_start.validate().is_none());
        let mut expired = proof;
        expired.deadline = Instant::now();
        assert!(expired.validate().is_none());
    }
}
