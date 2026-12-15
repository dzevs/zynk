#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestId(String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Epoch([u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayDecision {
    New,
    Recorded,
    Conflict,
    Unknown,
}

impl RequestId {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        let parts: Vec<_> = value.split('.').collect();
        if parts.len() != 3
            || parts[0] != "req4"
            || !lower_hex(parts[1], 64)
            || !lower_hex(parts[2], 32)
        {
            return Err("expected a zynk-issued req4.<epoch>.<nonce> request ID");
        }
        Ok(Self(value.into()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn epoch_hex(&self) -> &str {
        // The private newtype is constructed only by the strict parser or issuer.
        &self.0[5..69]
    }
    pub fn belongs_to(&self, epoch: &Epoch) -> bool {
        self.0.starts_with(&format!("req4.{}.", epoch.hex()))
    }
}
impl Epoch {
    pub fn random() -> Result<Self, &'static str> {
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| "OS randomness unavailable for request epoch")?;
        Ok(Self(bytes))
    }
    pub fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
    pub fn issue(&self) -> Result<RequestId, &'static str> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| "OS randomness unavailable for request ID")?;
        let nonce: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(RequestId(format!("req4.{}.{nonce}", self.hex())))
    }
}
pub fn replay_decision(
    recorded_matches: Option<bool>,
    current_epoch: bool,
    retry_only: bool,
) -> ReplayDecision {
    match recorded_matches {
        Some(true) => ReplayDecision::Recorded,
        Some(false) => ReplayDecision::Conflict,
        None if retry_only || !current_epoch => ReplayDecision::Unknown,
        None => ReplayDecision::New,
    }
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_or_malformed_id_is_not_silently_epoch_qualified() {
        for value in ["user-chosen", "", "req4.bad.bad", "req4..", " req4.bad.bad"] {
            assert!(RequestId::parse(value).is_err(), "{value}");
        }
    }
    #[test]
    fn each_run_and_each_issued_id_are_fresh() {
        let first = Epoch::random().unwrap();
        let second = Epoch::random().unwrap();
        assert_ne!(first, second);
        let a = first.issue().unwrap();
        let b = first.issue().unwrap();
        assert_ne!(a, b);
        assert!(a.belongs_to(&first));
        assert!(!a.belongs_to(&second));
        assert_eq!(RequestId::parse(a.as_str()).unwrap(), a);
    }
    #[test]
    fn lookup_precedes_epoch_and_old_or_retry_absence_is_unknown() {
        assert_eq!(
            replay_decision(Some(true), false, false),
            ReplayDecision::Recorded
        );
        assert_eq!(
            replay_decision(Some(false), false, false),
            ReplayDecision::Conflict
        );
        assert_eq!(replay_decision(None, true, false), ReplayDecision::New);
        assert_eq!(replay_decision(None, false, false), ReplayDecision::Unknown);
        assert_eq!(replay_decision(None, true, true), ReplayDecision::Unknown);
        assert_eq!(replay_decision(None, false, true), ReplayDecision::Unknown);
    }
}
