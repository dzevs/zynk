use super::*;
use crate::bridge::{
    channel::ResolvedExchange, AdmittedPeer, PeerClient, PeerFailure, PeerFuture, PeerMessage,
    PeerReconciliation, PeerReply,
};
use crate::core::{endpoint::ResolvedTarget, message::Party};

pub(super) struct PreparedClient(Mutex<Option<ResolvedExchange>>);

impl PreparedClient {
    pub(super) fn new(exchange: ResolvedExchange) -> Self {
        Self(Mutex::new(Some(exchange)))
    }
}

impl PeerClient for PreparedClient {
    fn deliver(&self, copy: PeerMessage, deadline: Instant, effect: InputEffect) -> PeerFuture<'_> {
        Box::pin(async move {
            let exchange = self.0.lock().ok().and_then(|mut own| own.take());
            let exchange = exchange.ok_or(PeerFailure::Unknown)?;
            let (query, result) = exchange.submit(copy, effect, deadline).await?;
            Ok(PeerReply {
                query,
                outcome: FinalOutcome::peer_receipt(result),
            })
        })
    }

    fn query(&self, _: PeerReconciliation) -> PeerFuture<'_> {
        // An already prepared terminal attempt is never a route for retry.
        Box::pin(async { Err(PeerFailure::Unknown) })
    }
}

pub(super) fn outcome(
    reply: Result<crate::bridge::PeerReply, crate::bridge::PeerFailure>,
    expected: &crate::bridge::PeerQuery,
) -> FinalOutcome {
    match reply {
        Ok(reply) if reply.query == *expected => reply.outcome,
        Err(PeerFailure::BeforeDispatch(error)) if error.code != "delivery_unknown" => {
            FinalOutcome::engine_refused(error)
        }
        Err(crate::bridge::PeerFailure::Refused(error)) if error.code != "delivery_unknown" => {
            FinalOutcome::refused(error)
        }
        _ => FinalOutcome::unknown(),
    }
}

pub(super) enum Work {
    Local(Arc<BoundSend>),
    Destination(Arc<AdmittedPeer>),
    Origin(
        Arc<crate::authority::VerifiedSender>,
        Arc<crate::bridge::PeerMessage>,
    ),
}

impl Work {
    pub(super) fn request_id(&self) -> &str {
        match self {
            Self::Local(send) => send.input.request_id.as_str(),
            Self::Destination(copy) => copy.message.request_id.as_str(),
            Self::Origin(_, copy) => copy.request_id.as_str(),
        }
    }
    pub(super) fn role(&self) -> &'static str {
        match self {
            Self::Local(_) => "local",
            Self::Destination(_) => "destination",
            Self::Origin(..) => "origin",
        }
    }
    pub(super) fn source(&self) -> Option<&crate::authority::VerifiedSender> {
        match self {
            Self::Local(send) => Some(&send.source),
            Self::Origin(source, _) => Some(source),
            Self::Destination(_) => None,
        }
    }

    pub(super) fn local_target(&self) -> Option<&ResolvedTarget> {
        match self {
            Self::Local(send) => Some(&send.target),
            Self::Destination(copy) => Some(&copy.target),
            Self::Origin(..) => None,
        }
    }

    pub(super) fn target_slot_key(&self) -> String {
        match self {
            Self::Local(send) => send.target.key().anchor_id(),
            Self::Destination(copy) => copy.target.key().anchor_id(),
            Self::Origin(_, copy) => copy.target.address(),
        }
    }

    pub(super) fn target_party(&self) -> &Party {
        match self {
            Self::Local(send) => send.target.party(),
            Self::Destination(copy) => copy.target.party(),
            Self::Origin(_, copy) => &copy.to,
        }
    }
    pub(super) fn from(&self) -> &Party {
        match self {
            Self::Local(send) => send.source.party(),
            Self::Origin(_, copy) => &copy.from,
            Self::Destination(copy) => &copy.message.from,
        }
    }
    pub(super) fn sender_label(&self) -> Option<&str> {
        if let Self::Destination(copy) = self {
            return copy.presentation.as_ref()?.label.as_deref();
        }
        self.source()
            .and_then(crate::authority::VerifiedSender::rex_pin)
            .map(|pin| pin.terminal.route.label.as_str())
    }
    pub(super) fn remote_address(&self, name: Option<&str>) -> Option<String> {
        let Self::Destination(copy) = self else {
            return None;
        };
        Some(
            copy.presentation
                .as_ref()?
                .remote_token(&copy.peer_host_id, name?, |address| {
                    copy.target.catalog_address_is_free(address)
                }),
        )
    }
    pub(super) fn destination_instance(&self) -> Option<&str> {
        let Self::Destination(copy) = self else {
            return None;
        };
        copy.message.destination_zynk_instance_id.as_deref()
    }
    pub(super) fn target_label(&self) -> Option<&str> {
        self.local_target()
            .and_then(ResolvedTarget::rex_pin)
            .map(|pin| pin.route.label.as_str())
    }
    pub(super) fn body(&self) -> &str {
        match self {
            Self::Local(send) => &send.input.body,
            Self::Origin(_, copy) => &copy.body,
            Self::Destination(copy) => &copy.message.body,
        }
    }
    pub(super) fn message_type(&self) -> Option<&str> {
        match self {
            Self::Local(send) => send.input.message_type.as_deref(),
            Self::Origin(_, copy) => copy.message_type.as_deref(),
            Self::Destination(copy) => copy.message.message_type.as_deref(),
        }
    }
    pub(super) fn force(&self) -> bool {
        match self {
            Self::Local(send) => send.input.force,
            Self::Origin(_, copy) => copy.force,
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
            Self::Origin(source, _) => adapter.revalidate_source(source).await,
        }
    }
}

impl<A: DeliveryBackend> Engine<A> {
    pub(super) fn set_reconciliation_peer(&mut self, peer: Arc<dyn PeerClient>) {
        self.peer = Some(peer);
    }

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
        let (Some(peer), Some(recorded)) = (&self.peer, record.peer) else {
            return Ok(record.value);
        };
        // A failure of this query says nothing about the original effect.
        let query = recorded.key.clone();
        let reply = match timeout_at(deadline, peer.query(recorded)).await {
            Ok(Ok(reply)) if reply.query == query => reply,
            _ => return Ok(record.value),
        };
        if Instant::now() >= deadline {
            return Ok(record.value);
        }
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
        self.receive_peer_until(copy, Instant::now() + TARGET_SLOT_LIMIT)
            .await
    }

    pub async fn receive_peer_until(
        &self,
        copy: AdmittedPeer,
        deadline: Instant,
    ) -> Result<serde_json::Value, DbError> {
        if !self.supervisor.lock().map_err(|_| internal())?.accepting {
            return Err(DbError::new(
                "shutting_down",
                "daemon is not admitting destination attempts",
            ));
        }
        let deadline = deadline.min(Instant::now() + TARGET_SLOT_LIMIT);
        if Instant::now() >= deadline {
            return Err(crate::store::writer::peer::deadline_elapsed());
        }
        let copy = Arc::new(copy);
        let admission = timeout_at(
            deadline,
            self.writer.import_before(copy.clone(), Some(deadline)),
        )
        .await
        .map_err(|_| {
            DbError::new(
                "delivery_unknown",
                "destination admission was not confirmed within the peer deadline",
            )
        })??;
        let record = match admission {
            Admission::New(record) => record,
            Admission::Existing(value) => return Ok(value),
        };
        self.execute_until(
            Work::Destination(copy),
            record,
            super::admission::Budget::peer(deadline),
            None,
        )
        .await
    }
}
