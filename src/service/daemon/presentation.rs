use super::{link, LocalBackend, LocalIngress, Service, HISTORY_RESPONSE_RESERVE};
use crate::{
    adapters::rex::RexAdapter,
    core::{
        message::SendError,
        presentation::{canonical, roster_section, MAX_FILTER},
    },
    store::history::{present_peer_targets, ThreadMessage},
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};
use tokio::time::{timeout_at, Instant};

impl<A: LocalBackend, I: LocalIngress> Service<A, I> {
    pub(super) async fn present_roster(
        &self,
        namespace: &str,
        linked: bool,
        deadline: Instant,
    ) -> Result<Value, SendError> {
        let cutoff = RexAdapter::deadline().min(deadline);
        let local = Box::pin(self.backend.presentation_roster(None, None, cutoff)).await?;
        if Instant::now() >= cutoff {
            return Err(SendError {
                code: "backend_unavailable".into(),
                message: "Rex pane roster deadline elapsed".into(),
                context: None,
            });
        }
        let host = &self.options.identity.backend_host_id;
        let name = &self.options.config.instance;
        let mut result = json!({
            "result": "ok", "command": "zynk who", "type": "zynk_who_roster_result",
            "socket_namespace": namespace,
            "local": roster_section(name, host, local.roster, |pane| {
                pane.suffix.clone().unwrap_or_else(|| canonical(host, &pane.block))
            })
        });
        if linked {
            result["remote"] = match &self.link {
                Some(link) => {
                    let name = link.peer_name();
                    let cutoff =
                        (RexAdapter::deadline() + link::PEER_TRANSPORT_MARGIN).min(deadline);
                    match Box::pin(link.roster(None, cutoff)).await {
                        Ok((host, roster)) => {
                            let mut result = roster_section(name, &host, roster, |pane| {
                                pane.remote_token(&host, name, |token| {
                                    local
                                        .labels
                                        .as_ref()
                                        .is_some_and(|labels| !labels.contains(token))
                                })
                            });
                            result["available"] = true.into();
                            result
                        }
                        Err(error) => json!({
                            "name": name, "available": false, "code": error.code, "message": error.message
                        }),
                    }
                }
                None => json!({
                    "available": false, "code": "backend_host_unregistered",
                    "message": "no Rex peer link is configured"
                }),
            };
        }
        Ok(result)
    }

    pub(super) async fn present_history_peer(
        &self,
        messages: &mut [ThreadMessage],
        literal_labels: &HashSet<&str>,
        deadline: Instant,
    ) {
        let Some(link) = &self.link else { return };
        let Some((host, name)) = link.history_peer() else {
            return;
        };
        let now = Instant::now();
        if deadline.saturating_duration_since(now) <= HISTORY_RESPONSE_RESERVE {
            return;
        }
        let cutoff = deadline - HISTORY_RESPONSE_RESERVE;
        let mut blocks = BTreeSet::new();
        for target in messages.iter_mut().flat_map(ThreadMessage::targets_mut) {
            if target.host == host {
                blocks.insert(target.block.clone());
                if blocks.len() == MAX_FILTER {
                    break;
                }
            }
        }
        if blocks.is_empty() {
            return;
        }
        let result = timeout_at(
            cutoff,
            Box::pin(link.roster(Some(blocks.into_iter().collect()), cutoff)),
        )
        .await;
        let Ok(Ok((observed_host, roster))) = result else {
            return;
        };
        if Instant::now() >= cutoff || observed_host != host {
            return;
        }
        present_peer_targets(messages, &host, name, literal_labels, &roster);
    }
}
