use super::{link, LocalBackend, LocalIngress, Service};
use crate::{
    adapters::rex::RexAdapter,
    core::{
        message::SendError,
        presentation::{canonical, human_peer_token, roster_section},
    },
    store::history::{present_peer_targets, ThreadMessage},
};
use serde_json::{json, Value};
use std::collections::HashSet;
use tokio::time::Instant;

impl<A: LocalBackend, I: LocalIngress> Service<A, I> {
    pub(super) async fn present_roster(
        &self,
        namespace: &str,
        linked: bool,
        human: bool,
        deadline: Instant,
    ) -> Result<Value, SendError> {
        let cutoff = RexAdapter::deadline().min(deadline);
        let local = Box::pin(self.backend.presentation_roster(None, None, human, cutoff)).await?;
        if Instant::now() >= cutoff {
            return Err(SendError {
                code: "backend_unavailable".into(),
                message: "Rex pane roster deadline elapsed".into(),
                context: None,
            });
        }
        let host = &self.options.identity.backend_host_id;
        let name = &self.options.config.instance;
        let mut local_section = roster_section(name, host, &local.roster, |pane| {
            pane.suffix
                .clone()
                .unwrap_or_else(|| canonical(host, &pane.block))
        });
        if human {
            unavailable_text(&mut local_section, |block| {
                let row = local.unavailable.get(block);
                (
                    row.and_then(|row| row.suffix.clone()),
                    row.and_then(|row| row.kind).map(str::to_owned),
                )
            });
        }
        let mut result = json!({
            "result": "ok", "command": "zynk who", "type": "zynk_who_roster_result",
            "socket_namespace": namespace,
            "local": local_section,
        });
        if linked {
            result["remote"] = match &self.link {
                Some(link) => {
                    let name = link.peer_name();
                    let cutoff =
                        (RexAdapter::deadline() + link::PEER_TRANSPORT_MARGIN).min(deadline);
                    match Box::pin(link.roster(cutoff)).await {
                        Ok((host, roster)) => {
                            let free = |token: &str| {
                                if human {
                                    !local.live_shadows.contains(token)
                                } else {
                                    local
                                        .catalog_literals
                                        .as_ref()
                                        .is_some_and(|labels| !labels.contains(token))
                                }
                            };
                            let mut result = roster_section(name, &host, &roster, |pane| {
                                if human {
                                    human_peer_token(
                                        name,
                                        &pane.block,
                                        pane.suffix.as_deref(),
                                        None,
                                        free,
                                    )
                                    .unwrap_or_else(|| canonical(&host, &pane.block))
                                } else {
                                    pane.remote_token(&host, name, free)
                                }
                            });
                            if human {
                                let proved = roster.sole_unavailable_suffix();
                                unavailable_text(&mut result, |block| {
                                    let project = |cached: Option<&str>, kind: Option<&str>| {
                                        let token = human_peer_token(
                                            name,
                                            block,
                                            proved.as_deref(),
                                            cached,
                                            free,
                                        );
                                        (token, kind.map(str::to_owned))
                                    };
                                    link.presentation(&host, |view| {
                                        project(view.known_suffix(block), view.kind(block))
                                    })
                                    .unwrap_or_else(|| project(None, None))
                                });
                            }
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

    pub(super) fn present_history_peer(
        &self,
        messages: &mut [ThreadMessage],
        literal_labels: &HashSet<&str>,
    ) {
        let Some(link) = &self.link else { return };
        let Some((host, name)) = link.last_presentation_peer() else {
            return;
        };
        let live = link
            .history_peer()
            .is_some_and(|(current, _)| current == host);
        link.presentation(&host, |view| {
            present_peer_targets(messages, &host, name, literal_labels, |block| {
                let label = view.hint(block).and_then(|pane| pane.label.as_deref());
                let suffix = live.then(|| view.known_suffix(block)).flatten();
                (label, suffix)
            });
        });
    }
}

fn unavailable_text(
    section: &mut Value,
    presentation: impl Fn(&str) -> (Option<String>, Option<String>),
) {
    if let Some(rows) = section["unavailable"].as_array_mut() {
        for row in rows {
            if let Some(block) = row["endpoint"].as_str() {
                let (token, kind) = presentation(block);
                if let Some(token) = token {
                    row["display_pane"] = token.into();
                }
                if let Some(kind) = kind {
                    row["kind"] = kind.into();
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn history_named_w2_peer_unavailable_uses_a_free_token() {
    const BLOCK: &str = "block:00000000-0000-0000-0000-000000afe7cc";
    let token = |name, proved, cached, shadowed: &[&str]| {
        human_peer_token(name, BLOCK, proved, cached, |token| {
            !shadowed.contains(&token)
        })
    };
    assert_eq!(
        token("macmini", Some("0afe7cc"), None, &[]).as_deref(),
        Some("macmini::0afe7cc")
    );
    assert_eq!(
        token("macmini", None, Some("0afe7cc"), &["macmini::0afe7cc"]).as_deref(),
        Some("macmini::afe7cc")
    );
    assert!(token(
        "macmini",
        None,
        Some("0afe7cc"),
        &["macmini::0afe7cc", "macmini::afe7cc"]
    )
    .is_none());
    assert!(token("peer", None, None, &[]).is_none());
    assert!(token("invalid/alias", None, None, &[]).is_none());
}
