use super::*;
use crate::bridge::AdmittedPeer;
use crate::core::{endpoint::ResolvedTarget, message::Party};

pub(super) fn outcome(
    reply: Result<crate::bridge::PeerReply, crate::bridge::PeerFailure>,
    expected: &crate::bridge::PeerQuery,
) -> FinalOutcome {
    match reply {
        Ok(reply) if reply.query == *expected => reply.outcome,
        Err(crate::bridge::PeerFailure::Refused(error)) if error.code != "delivery_unknown" => {
            FinalOutcome::refused(error)
        }
        _ => FinalOutcome::unknown(),
    }
}

pub(super) enum Work {
    Local(Arc<BoundSend>),
    Destination(Arc<AdmittedPeer>),
    Origin(Arc<BoundSend>, Arc<crate::bridge::PeerMessage>),
}

impl Work {
    pub(super) fn source(&self) -> Option<&crate::authority::VerifiedSender> {
        match self {
            Self::Local(send) | Self::Origin(send, _) => Some(&send.source),
            Self::Destination(_) => None,
        }
    }

    pub(super) fn target(&self) -> &ResolvedTarget {
        match self {
            Self::Local(send) | Self::Origin(send, _) => &send.target,
            Self::Destination(copy) => &copy.target,
        }
    }
    pub(super) fn from(&self) -> &Party {
        match self {
            Self::Local(send) | Self::Origin(send, _) => send.source.party(),
            Self::Destination(copy) => &copy.message.from,
        }
    }
    pub(super) fn body(&self) -> &str {
        match self {
            Self::Local(send) | Self::Origin(send, _) => &send.input.body,
            Self::Destination(copy) => &copy.message.body,
        }
    }
    pub(super) fn message_type(&self) -> Option<&str> {
        match self {
            Self::Local(send) | Self::Origin(send, _) => send.input.message_type.as_deref(),
            Self::Destination(copy) => copy.message.message_type.as_deref(),
        }
    }
    pub(super) fn force(&self) -> bool {
        match self {
            Self::Local(send) | Self::Origin(send, _) => send.input.force,
            Self::Destination(copy) => copy.message.force,
        }
    }
    pub(super) async fn revalidate<A: DeliveryBackend>(
        &self,
        adapter: &A,
    ) -> Result<(), SendError> {
        match self {
            Self::Local(send) => adapter.revalidate(&send.source, &send.target).await,
            Self::Destination(copy) => adapter.revalidate_target(&copy.target).await,
            Self::Origin(send, _) => adapter.revalidate_source(&send.source).await,
        }
    }
}

impl<A: DeliveryBackend> Engine<A> {
    pub async fn reconcile(
        &self,
        source: crate::authority::VerifiedSender,
        request_id: crate::core::request_id::RequestId,
    ) -> Result<serde_json::Value, DbError> {
        let deadline = Instant::now() + TARGET_SLOT_LIMIT;
        let record = timeout_at(deadline, self.writer.reconciliation(source, request_id))
            .await
            .map_err(|_| {
                DbError::new(
                    "delivery_unknown",
                    "original result lookup exceeded its deadline; nothing replayed",
                )
            })??;
        if record.terminal {
            return Ok(record.value);
        }
        let (Some(peer), Some(query)) = (&self.peer, record.query) else {
            return Ok(record.value);
        };
        // A failure of this query says nothing about the original effect.
        let reply = match timeout_at(deadline, peer.query(query.clone())).await {
            Ok(Ok(reply)) if reply.query == query => reply,
            _ => return Ok(record.value),
        };
        match timeout_at(deadline, self.writer.complete(record.id, reply.outcome)).await {
            Ok(Ok(value)) => Ok(value),
            _ => Ok(record.value),
        }
    }
    #[cfg(test)]
    pub(crate) fn with_peer(mut self, peer: Arc<dyn crate::bridge::PeerClient>) -> Self {
        self.peer = Some(peer);
        self
    }
    pub async fn receive_peer(&self, copy: AdmittedPeer) -> Result<serde_json::Value, DbError> {
        if !self.supervisor.lock().map_err(|_| internal())?.accepting {
            return Err(DbError::new(
                "shutting_down",
                "daemon is not admitting destination attempts",
            ));
        }
        let copy = Arc::new(copy);
        let record = match self.writer.import(copy.clone()).await? {
            Admission::New(record) => record,
            Admission::Existing(value) => return Ok(value),
        };
        self.execute(Work::Destination(copy), record).await
    }
}
