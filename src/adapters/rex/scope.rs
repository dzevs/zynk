//! Preserve proved identity changes across diagnostic and route mapping.
use crate::core::message::SendError;

#[derive(Clone, Debug)]
pub(super) enum ScopeError {
    Read(SendError),
    Changed(ProvedChange),
}

#[derive(Clone, Debug)]
pub(super) struct ProvedChange(SendError);

impl ScopeError {
    // Call only after positively comparing valid identity observations.
    pub(super) fn changed(error: SendError) -> Self {
        Self::Changed(ProvedChange(error))
    }

    pub(super) fn is_changed(&self) -> bool {
        matches!(self, Self::Changed(_))
    }

    pub(super) fn map(self, map: impl FnOnce(SendError) -> SendError) -> Self {
        match self {
            Self::Read(error) => Self::Read(map(error)),
            Self::Changed(ProvedChange(error)) => Self::changed(map(error)),
        }
    }
}

impl From<SendError> for ScopeError {
    fn from(error: SendError) -> Self {
        // SendError is the existing shared-attempt/public adapter boundary.
        // Only Zynk's positive identity comparisons write this custody fact;
        // backend text and transport error codes never create it.
        if error
            .context
            .as_ref()
            .is_some_and(|ctx| ctx["carrier_scope_changed"] == true)
        {
            Self::changed(error)
        } else {
            Self::Read(error)
        }
    }
}

impl From<ScopeError> for SendError {
    fn from(error: ScopeError) -> Self {
        match error {
            ScopeError::Read(error) => error,
            ScopeError::Changed(ProvedChange(mut error)) => {
                let context = error.context.get_or_insert_with(|| serde_json::json!({}));
                if !context.is_object() {
                    *context = serde_json::json!({});
                }
                if let Some(context) = context.as_object_mut() {
                    context.insert("carrier_scope_changed".into(), true.into());
                }
                error
            }
        }
    }
}
