use super::DeliveryEventType;
use crate::{
    adapters::{InputProof, ProgramStatus},
    core::message::SendError,
};
use serde_json::{json, Value};

#[derive(Clone, Debug, Default)]
pub(crate) struct AttemptAudit {
    pub status_unavailable: bool,
    pub status_override: Option<ProgramStatus>,
}

impl AttemptAudit {
    pub(super) fn apply(&self, value: &mut Value) -> bool {
        let Some(object) = value.as_object_mut() else {
            return false;
        };
        let mut changed = false;
        if self.status_unavailable && !object.contains_key("context") {
            object.insert("context".into(), json!({"status_unavailable":true}));
            changed = true;
        }
        if let Some(status) = &self.status_override {
            if !object.contains_key("status_override") {
                // The bounded audit contains only strings and options. No
                // fallible serialization between effect and completion.
                let mut record = serde_json::Map::new();
                record.insert("state".into(), status.state.clone().into());
                if let Some(kind) = &status.kind {
                    record.insert("kind".into(), kind.clone().into());
                }
                if let Some(msg) = &status.msg {
                    record.insert("msg".into(), msg.clone().into());
                }
                object.insert("status_override".into(), Value::Object(record));
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn fits_forced_reply(
        &self,
        recovery: &Value,
        instance: &str,
        namespace: &str,
    ) -> bool {
        use crate::core::{frame::encode_json, protocol::Response, MAX_REPLY_BYTES};
        let mut projected = recovery.clone();
        self.apply(&mut projected);
        let mut response = Response::for_exchange(instance, namespace, projected);
        if encode_json(&response, MAX_REPLY_BYTES).is_err() {
            return false;
        }
        let Some(object) = response.data.as_object_mut() else {
            return false;
        };
        // Budget the complete success and unknown envelopes before input.
        render_submitted(
            object,
            &"x".repeat(crate::adapters::InputProof::MAX_OPERATION_BYTES),
            "9999-12-31T23:59:59Z",
        );
        encode_json(&response, MAX_REPLY_BYTES).is_ok()
    }
}

#[derive(Clone, Copy, Debug)]
enum Source {
    Engine,
    Adapter,
    Recovery,
}

#[derive(Clone, Debug)]
enum Disposition {
    Submitted(InputProof, String),
    PeerSubmitted(String),
    Failed(SendError),
    Unknown { enter_withheld: bool },
}

#[derive(Clone, Debug)]
pub struct FinalOutcome {
    disposition: Disposition,
    source: Source,
    pub(crate) audit: AttemptAudit,
}

impl FinalOutcome {
    #[cfg(test)]
    pub(crate) fn fixture_state(&self) -> &'static str {
        self.state()
    }
    fn new(disposition: Disposition, source: Source) -> Self {
        Self {
            disposition,
            source,
            audit: AttemptAudit::default(),
        }
    }

    pub fn submitted(proof: InputProof, submitted_at: String) -> Self {
        Self::new(Disposition::Submitted(proof, submitted_at), Source::Adapter)
    }
    pub(crate) fn peer_receipt(receipt: crate::bridge::channel::ReceivedEffect) -> Self {
        use crate::bridge::wire::PeerEffect;
        let disposition = match receipt.disposition {
            PeerEffect::Submitted { at } => Disposition::PeerSubmitted(at),
            PeerEffect::Refused(error) => Disposition::Failed(error),
            PeerEffect::Unknown => Disposition::Unknown {
                enter_withheld: receipt.enter_withheld,
            },
        };
        Self::new(disposition, Source::Adapter).with_audit(AttemptAudit {
            status_unavailable: receipt.status_unavailable,
            status_override: receipt.status_override,
        })
    }
    pub fn refused(error: SendError) -> Self {
        Self::new(Disposition::Failed(error), Source::Adapter)
    }
    pub fn unknown() -> Self {
        Self::new(
            Disposition::Unknown {
                enter_withheld: false,
            },
            Source::Adapter,
        )
    }
    pub(crate) fn unsubmitted_text() -> Self {
        Self::new(
            Disposition::Unknown {
                enter_withheld: true,
            },
            Source::Adapter,
        )
    }
    pub(crate) fn engine_refused(error: SendError) -> Self {
        Self::new(Disposition::Failed(error), Source::Engine)
    }
    pub(crate) fn engine_unknown() -> Self {
        Self::new(
            Disposition::Unknown {
                enter_withheld: false,
            },
            Source::Engine,
        )
    }
    pub(super) fn recovery() -> Self {
        Self::new(
            Disposition::Unknown {
                enter_withheld: false,
            },
            Source::Recovery,
        )
    }
    pub(crate) fn with_audit(mut self, audit: AttemptAudit) -> Self {
        self.audit = audit;
        self
    }
    pub(super) fn state(&self) -> &'static str {
        match self.disposition {
            Disposition::Submitted(..) | Disposition::PeerSubmitted(_) => "submitted",
            Disposition::Failed(_) => "failed",
            Disposition::Unknown { .. } => "unknown",
        }
    }
    pub(super) fn event(&self) -> (DeliveryEventType, &str) {
        match (&self.disposition, self.source) {
            (Disposition::Submitted(proof, _), _) => {
                (DeliveryEventType::Submitted, proof.operation())
            }
            (Disposition::PeerSubmitted(_), _) => {
                (DeliveryEventType::Submitted, InputProof::REX_SUBMISSION)
            }
            (Disposition::Failed(_), Source::Adapter) => {
                (DeliveryEventType::Failed, "adapter.refused")
            }
            (Disposition::Failed(_), _) => (DeliveryEventType::Failed, "engine.refused"),
            (Disposition::Unknown { .. }, Source::Adapter) => {
                (DeliveryEventType::Unknown, "adapter.unknown")
            }
            (Disposition::Unknown { .. }, Source::Engine) => {
                (DeliveryEventType::Unknown, "engine.unknown")
            }
            (Disposition::Unknown { .. }, Source::Recovery) => {
                (DeliveryEventType::Unknown, "system.recovery")
            }
        }
    }
    pub(crate) fn error_code(&self) -> Option<&str> {
        match &self.disposition {
            Disposition::Submitted(..) | Disposition::PeerSubmitted(_) => None,
            Disposition::Failed(error) => Some(&error.code),
            Disposition::Unknown { .. } => Some("delivery_unknown"),
        }
    }

    pub(super) fn render(&self, value: &mut Value) {
        self.audit.apply(value);
        let Some(object) = value.as_object_mut() else {
            return;
        };
        match &self.disposition {
            Disposition::Submitted(proof, submitted_at) => {
                render_submitted(object, proof.operation(), submitted_at);
            }
            Disposition::PeerSubmitted(submitted_at) => {
                render_submitted(object, InputProof::REX_SUBMISSION, submitted_at);
                object.insert(
                    "proof".into(),
                    json!({
                        "proof_source":InputProof::REX_SUBMISSION,
                        "destination_attested":true
                    }),
                );
            }
            Disposition::Failed(error) => {
                let mut context = error
                    .context
                    .as_ref()
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                context.insert("effect".into(), "not_submitted".into());
                let full = json!({"code":error.code,"message":error.message,"context":context});
                let error = if crate::core::frame::encode_json(&full, 16 * 1024).is_err() {
                    let code = if error.code.len() <= 128 {
                        error.code.as_str()
                    } else {
                        "reply_too_large"
                    };
                    let mut bounded = json!({"effect":"not_submitted","details_omitted":true});
                    if matches!(
                        context["peer_code"].as_str(),
                        Some("backend_unavailable" | "backend_unsupported")
                    ) {
                        bounded["peer_code"] = context["peer_code"].clone();
                    }
                    json!({"code":code,"message":"refusal detail exceeds its reply budget","context":bounded})
                } else {
                    full
                };
                object.insert("error".into(), error);
                object.insert(
                    "next".into(),
                    "resolve the refusal before making an explicit new attempt".into(),
                );
            }
            Disposition::Unknown {
                enter_withheld: true,
            } => {
                object.insert("error".into(), json!({"code":"delivery_unknown",
                    "message":"target could not be revalidated after paste; Enter was withheld and text may remain unsubmitted in the input line",
                    "context":{"effect":"unknown","enter_withheld":true}}));
            }
            Disposition::Unknown {
                enter_withheld: false,
            } => {}
        }
    }

    pub(crate) fn without_persistence(&self, mut recovery: Value) -> Value {
        // Definite no-effect stays definite. A submitted result is never
        // exposed unless the writer actually committed the completion.
        match self.disposition {
            Disposition::Failed(_) | Disposition::Unknown { .. } => self.render(&mut recovery),
            _ => {
                self.audit.apply(&mut recovery);
            }
        }
        recovery
    }
}

fn render_submitted(object: &mut serde_json::Map<String, Value>, operation: &str, at: &str) {
    object.insert("result".into(), "ok".into());
    object.remove("error");
    object.insert("delivery_status".into(), "submitted".into());
    object.insert("proof".into(), json!({"proof_source":operation}));
    object.insert("submitted_at".into(), at.into());
    object.insert("next".into(), "delivered (submitted); agent targets receive a visible Zynk header and can reply via `zynk reply`".into());
}
