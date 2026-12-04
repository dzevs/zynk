use crate::api::schema::{Method, ResponseResult, SuccessResponse};

pub(crate) const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;

/// A Mach request is either claimed by the app or cancelled before dispatch.
/// Claim and cancellation cannot both succeed, including during handoff.
#[derive(Default)]
pub(crate) struct MachAdmission(std::sync::atomic::AtomicU8);

impl MachAdmission {
    pub(crate) fn claim(&self) -> bool {
        self.0
            .compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn cancel(&self) -> bool {
        self.0
            .compare_exchange(
                0,
                2,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }
}

pub(crate) fn handoff_not_submitted(id: &str) -> String {
    serde_json::json!({"id":id,"error":{
        "code":"authority_initializing",
        "message":"Darwin authority handoff in progress; request not submitted"
    }})
    .to_string()
}

/// The single caller-bound roster. Transport choice cannot expand this set.
pub(crate) fn pane_bound_target(method: &Method) -> Option<(&'static str, &str)> {
    match method {
        Method::PaneReportAgent(params) => Some(("pane.report_agent", &params.pane_id)),
        Method::PaneReportAgentSession(params) => {
            Some(("pane.report_agent_session", &params.pane_id))
        }
        Method::ZynkMessageReceived(params) => Some(("zynk.message_received", &params.pane_id)),
        Method::PaneInputSet(params) => Some(("pane.input.set", &params.pane_id)),
        Method::PaneCurrent(params) => params
            .caller_pane_id
            .as_deref()
            .map(|id| ("pane.current", id)),
        _ => None,
    }
}

pub(crate) fn oversized_reply(id: &str, actual: usize) -> String {
    serde_json::json!({
        "id": id,
        "error": {
            "code": "response_too_large",
            "message": "Mach response exceeds the reply budget",
            "context": {"actual_bytes": actual, "limit_bytes": MAX_REPLY_BYTES}
        }
    })
    .to_string()
}

pub(crate) fn limit_reply(id: &str, response: String) -> String {
    if response.len() > MAX_REPLY_BYTES {
        oversized_reply(id, response.len())
    } else {
        response
    }
}

pub(crate) fn preflight_reply(id: &str, result: ResponseResult) -> Option<String> {
    let response =
        match serde_json::to_string(&SuccessResponse {
            id: id.into(),
            result,
        }) {
            Ok(response) => response,
            Err(_) => return Some(
                serde_json::json!({"id":id,"error":{
                    "code":"response_encoding_failed","message":"Mach response could not be encoded"
                }})
                .to_string(),
            ),
        };
    (response.len() > MAX_REPLY_BYTES).then(|| oversized_reply(id, response.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mach_admission_cancellation_and_app_claim_are_exclusive() {
        let cancelled = MachAdmission::default();
        assert!(cancelled.cancel());
        assert!(!cancelled.claim());
        let claimed = MachAdmission::default();
        assert!(claimed.claim());
        assert!(!claimed.cancel());
        assert!(!claimed.claim());
    }

    #[test]
    fn mach_fixed_mutation_reply_fits_even_a_maximum_unescaped_request_id() {
        let response = serde_json::to_vec(&SuccessResponse {
            id: "\0".repeat(1024 * 1024), // ADR 0017's Mach-only request budget.
            result: ResponseResult::Ok {},
        })
        .unwrap();
        assert!(response.len() < MAX_REPLY_BYTES);
    }

    #[test]
    fn mach_reply_budget_refuses_instead_of_truncating() {
        let original = "x".repeat(MAX_REPLY_BYTES + 1);
        let refusal: serde_json::Value =
            serde_json::from_str(&limit_reply("id", original)).unwrap();
        assert_eq!(refusal["error"]["code"], "response_too_large");
        assert_eq!(
            refusal["error"]["context"]["actual_bytes"],
            MAX_REPLY_BYTES + 1
        );
        assert_eq!(refusal["error"]["context"]["limit_bytes"], MAX_REPLY_BYTES);
        let exact = "x".repeat(MAX_REPLY_BYTES);
        assert_eq!(limit_reply("id", exact.clone()), exact);
    }
}
