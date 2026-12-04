//! zynk fork (M3a): `zynk.message_received` API handler.
//!
//! Resolves the AUTHORITATIVE receiver identity from live hook authority (never
//! the detection fallback) and delegates the DB write to the App-owned receipt
//! worker. The handler stays synchronous and never opens a nested Tokio runtime.

use super::responses::{encode_error, encode_success};
use crate::api::schema::{ResponseResult, ZynkMessageReceivedParams};
use crate::app::App;
use crate::zynk::receipt::ReceiptRequest;
use crate::zynk::receipt_worker::receipt_timeout;

impl App {
    pub(crate) fn handle_zynk_message_received(
        &mut self,
        id: String,
        params: ZynkMessageReceivedParams,
    ) -> String {
        // Param validation: `receiver_seq`, if present, must be positive (plan D2).
        if matches!(params.receiver_seq, Some(seq) if seq <= 0) {
            return encode_error(
                id,
                "invalid_params",
                "receiver_seq must be positive when present",
            );
        }

        // Authoritative (hook-derived, never detection) receiver identity. A
        // detection-only or non-agent pane is NOT receipt-capable.
        let Some(receiver) = self.authoritative_receiver_identity(&params.pane_id) else {
            return encode_error(
                id,
                "receiver_identity_unverified",
                "pane has no hook-authoritative agent identity; not receipt-capable",
            );
        };

        // The receipt worker is installed by the headless server at startup; it is
        // absent in CLI / unit-test App contexts.
        let Some(worker) = self.zynk_receipt_worker.as_ref() else {
            return encode_error(
                id,
                "receipt_worker_unavailable",
                "receipt worker is not available in this runtime",
            );
        };

        let request = ReceiptRequest {
            message_id: params.message_id,
            conversation_id: params.conversation_id,
            conversation_seq: params.conversation_seq,
            runtime_session_id: params.runtime_session_id,
            socket_namespace: params.socket_namespace,
            receiver_seq: params.receiver_seq,
            timestamp: params.timestamp,
            status: params.status,
            receiver_agent_session_hint: params.receiver_agent_session,
        };

        let current_socket_namespace = crate::zynk::runtime::socket_namespace();
        let current_runtime_id = crate::zynk::runtime::read_runtime_id().unwrap_or_default();
        let now = crate::zynk::message::now_rfc3339();

        match worker.submit(
            request,
            receiver,
            current_socket_namespace,
            current_runtime_id,
            now,
            receipt_timeout(),
        ) {
            Ok(accepted) => encode_success(
                id,
                ResponseResult::ZynkMessageReceived {
                    message_id: accepted.message_id,
                    conversation_id: accepted.conversation_id,
                    conversation_seq: accepted.conversation_seq,
                    receipt_status: accepted.status.as_str().to_string(),
                    delivery_status: "received".to_string(),
                    receiver_pane_id: accepted.receiver_pane_id,
                    receiver_agent_label: accepted.receiver_agent_label,
                    next: "receipt recorded; processed is deferred".to_string(),
                },
            ),
            Err(err) => encode_error(id, err.code, err.message),
        }
    }

    pub(super) fn preflight_mach_receipt(
        &self,
        id: &str,
        params: &ZynkMessageReceivedParams,
    ) -> Option<String> {
        let receiver = self.authoritative_receiver_identity(&params.pane_id)?;
        // The worker validates the quoted IDs and sequence before append. Both
        // success outcomes echo these fields; already_received is the longer one.
        crate::api::authority::preflight_reply(
            id,
            ResponseResult::ZynkMessageReceived {
                message_id: params.message_id.clone(),
                conversation_id: params.conversation_id.clone(),
                conversation_seq: params.conversation_seq,
                receipt_status: crate::zynk::receipt::ReceiptStatus::AlreadyReceived
                    .as_str()
                    .into(),
                delivery_status: "received".into(),
                receiver_pane_id: receiver.pane_id,
                receiver_agent_label: receiver.agent_label,
                next: "receipt recorded; processed is deferred".into(),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::api::schema::{Method, Request, ZynkMessageReceivedParams};

    #[test]
    fn message_received_does_not_request_ui_changes() {
        let request = Request {
            id: "t".into(),
            method: Method::ZynkMessageReceived(ZynkMessageReceivedParams {
                pane_id: "w-1".into(),
                message_id: "msg".into(),
                conversation_id: "conv".into(),
                conversation_seq: 1,
                runtime_session_id: "rt".into(),
                socket_namespace: "sock".into(),
                receiver_seq: None,
                timestamp: None,
                status: None,
                receiver_agent_session: None,
            }),
        };
        assert!(!crate::api::request_changes_ui(&request));
    }

    #[test]
    fn mach_receipt_preflight_refuses_oversized_legacy_identity_without_mutation() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = crate::app::App::new(
            &crate::config::Config::default(),
            true,
            None,
            rx,
            crate::api::EventHub::default(),
        );
        let workspace = crate::workspace::Workspace::test_new("preflight");
        let pane = workspace.tabs[0].root_pane;
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        let public = app.public_pane_id(0, pane).unwrap();
        let terminal = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
        // Construct a legacy state view, not a fabricated authenticated caller.
        let limit = crate::api::authority::MAX_REPLY_BYTES;
        app.state
            .terminals
            .get_mut(&terminal)
            .unwrap()
            .set_hook_authority(
                "zynk:custom".into(),
                "a".repeat(limit),
                crate::detect::AgentState::Idle,
                None,
                Some(1),
            );
        let before = app.authoritative_receiver_identity(&public).unwrap();
        assert!(app.zynk_receipt_worker.is_none());
        let params: ZynkMessageReceivedParams = serde_json::from_value(serde_json::json!({
            "pane_id":public, "message_id":"msg", "conversation_id":"conv", "conversation_seq":1,
            "runtime_session_id":"rt", "socket_namespace":"socket"
        }))
        .unwrap();
        let refused = app
            .preflight_mach_receipt("id", &params)
            .expect("oversized receipt view");
        let refused: serde_json::Value = serde_json::from_str(&refused).unwrap();
        assert_eq!(refused["error"]["code"], "response_too_large");
        assert_eq!(refused["error"]["context"]["limit_bytes"], limit);
        assert!(
            refused["error"]["context"]["actual_bytes"]
                .as_u64()
                .unwrap()
                > limit as u64
        );
        let after = app.authoritative_receiver_identity(&public).unwrap();
        assert!(after.agent_label == before.agent_label);
        assert_eq!(after.agent_session, before.agent_session);
        assert_eq!(after.terminal_id, before.terminal_id);
        assert!(app.zynk_receipt_worker.is_none());
    }
}
