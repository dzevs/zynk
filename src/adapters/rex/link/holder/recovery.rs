use super::*;
use crate::adapters::rex::link::custody::Receipt;

/// Only background lifecycle work uses this budget. Foreground reads keep READ_LIMIT.
pub(super) struct Phase {
    name: &'static str,
    started: Instant,
    deadline: Instant,
}

impl Phase {
    pub(super) fn new(name: &'static str) -> Self {
        let started = Instant::now();
        Self {
            name,
            started,
            deadline: started + std::time::Duration::from_secs(10),
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        tracing::debug!(target:"zynk::rex_link", phase=self.name,
            elapsed_us=self.started.elapsed().as_micros() as u64,
            budget_us=self.deadline.duration_since(self.started).as_micros() as u64,
            "Rex background lifecycle phase");
    }
}

pub(super) fn blocks(mut value: serde_json::Value) -> Result<Blocks, SendError> {
    match value.get_mut("blocks") {
        Some(field @ serde_json::Value::Null) => *field = serde_json::json!([]),
        Some(serde_json::Value::Array(_)) => {}
        _ => return Err(uncertain("the carrier block list is missing or malformed")),
    }
    serde_json::from_value(value).map_err(|_| uncertain("the carrier block list is malformed"))
}

impl RexAdapter {
    #[cfg(test)]
    pub(crate) fn fixture_background_phase_budget() -> std::time::Duration {
        // Query the actual budget without emitting a fake phase timing event.
        let phase = std::mem::ManuallyDrop::new(Phase::new("fixture-budget"));
        phase.deadline.duration_since(phase.started)
    }

    /// A receipt is provenance, never live custody. Each background phase
    /// closes its own identity bracket before transferring exact authority.
    pub(crate) async fn recover_recorded_holder(
        &self,
        config: &RexLinkConfig,
        store: &StoreIdentity,
        receipt: &Receipt,
        stop: &watch::Receiver<bool>,
    ) -> Result<Option<StaleSocket>, SendError> {
        receipt.validate(config, store)?;
        // CLI discovery retains its original local bound and releases its
        // cache lock before any background linked phase begins.
        let cli = self
            .cli(RexAdapter::deadline())
            .await
            .map_err(|e| receipt.read_failure(e))?
            .for_link(None);
        let proof_phase = Phase::new("proof");
        let deadline = proof_phase.deadline();
        let (local, registered) = tokio::join!(
            observe_holder_server(self, &cli, deadline),
            check_registered_scope_expected(
                &cli,
                &receipt.registered_label,
                None,
                Some(&receipt.peer_stamp),
                deadline
            ),
        );
        if let Err(error) = &registered {
            if error.is_changed() {
                return Err(receipt.read_failure(error.clone().into()));
            }
        }
        let local = local.map_err(|e| receipt.read_failure(e))?;
        if local.record.epoch.host_id != receipt.holder.host_id {
            return Err(receipt.refusal("custody record belongs to a different holder host", true));
        }
        let (label, before) = registered.map_err(|e| receipt.read_failure(e.into()))?;
        let (catalog, inventory) = tokio::join!(
            cli.read_link::<serde_json::Value>(Some(&label), LinkRead::Sessions, deadline),
            cli.read_link::<Inventory>(Some(&label), LinkRead::Forwards, deadline),
        );
        let proof: Result<bool, SendError> = async {
            let catalog = catalog.map_err(|e| receipt.read_failure(e))?;
            let present = catalog::sessions(&catalog)
                .map(|sessions| sessions.contains_key(receipt.session()))
                .map_err(|e| receipt.read_failure(read_context("session.list", Some(&label), e)))?;
            let inventory = inventory.map_err(|e| receipt.read_failure(route_read_error(e)))?;
            if !present {
                inventory.require_cold_pair(&receipt.paths).map_err(|_| {
                    receipt.refusal("an unrecorded carrier occupies the configured paths", true)
                })?;
            } else {
                verify_orphan(&cli, &label, receipt, deadline).await?;
            }
            Ok(present)
        }
        .await;
        let closing = close_identity_bracket(self, &cli, &label, &local, &before, deadline).await;
        if let Err(error) = &closing {
            if ScopeError::from(error.clone()).is_changed() {
                return Err(receipt.read_failure(error.clone()));
            }
        }
        let remove = proof?;
        closing.map_err(|e| receipt.read_failure(e))?;
        drop(proof_phase);

        require_launch(stop).map_err(|e| receipt.read_failure(e))?;
        let retirement_phase = Phase::new("retirement");
        let deadline = retirement_phase.deadline();
        // Re-open the same local/registry/peer bracket at the new boundary.
        close_identity_bracket(self, &cli, &label, &local, &before, deadline)
            .await
            .map_err(|e| receipt.read_failure(e))?;
        let proof = async {
            if remove {
                verify_orphan(&cli, &label, receipt, deadline).await?;
            }
            if remove {
                StaleSocket::prove(&receipt.paths.dial_listen, local.native.uid, deadline)
                    .await
                    .map_err(|e| receipt.read_failure(e))
            } else {
                require_absent_leaf(&receipt.paths.dial_listen, local.native.uid)
                    .map(|()| None)
                    .map_err(|_| {
                        receipt.refusal(
                            "retained outbound without a recorded orphan pair; preserved",
                            true,
                        )
                    })
            }
        }
        .await;
        let closing = close_identity_bracket(self, &cli, &label, &local, &before, deadline).await;
        if let Err(error) = &closing {
            if ScopeError::from(error.clone()).is_changed() {
                return Err(receipt.read_failure(error.clone()));
            }
        }
        let stale = proof?;
        closing.map_err(|e| receipt.read_failure(e))?;
        stale::require_free_or_proved_stale(
            &receipt.paths.dial_listen,
            local.native.uid,
            stale.as_ref(),
        )
        .map_err(|e| receipt.read_failure(e))?;
        require_launch(stop).map_err(|e| receipt.read_failure(e))?;
        if remove {
            let result = cli
                .destroy_link_session(&label, receipt.session(), deadline)
                .await;
            let absent = session_absent(&cli, &label, &before, receipt.session(), deadline).await;
            match absent {
                Ok(true) => {}
                Ok(false) => {
                    return Err(receipt.read_failure(
                        result.err().map(route_read_error).unwrap_or_else(|| {
                            uncertain("recorded carrier removal was not confirmed")
                        }),
                    ))
                }
                Err(error) => return Err(receipt.read_failure(error)),
            }
            close_identity_bracket(self, &cli, &label, &local, &before, deadline)
                .await
                .map_err(|e| receipt.read_failure(e))?;
        }
        Ok(stale)
    }
}

async fn verify_orphan(
    cli: &Cli,
    label: &RegisteredLabel,
    receipt: &Receipt,
    deadline: Instant,
) -> Result<(), SendError> {
    let (inventory, page, clients, dial, listen) = tokio::join!(
        cli.read_link::<Inventory>(Some(label), LinkRead::Forwards, deadline),
        cli.read_link::<serde_json::Value>(
            Some(label),
            LinkRead::Blocks(receipt.session()),
            deadline
        ),
        cli.read_link::<Clients>(Some(label), LinkRead::Clients, deadline),
        cli.read_link::<TunnelInfo>(
            Some(label),
            LinkRead::Tunnel(receipt.session(), &receipt.dial_block_id),
            deadline
        ),
        cli.read_link::<TunnelInfo>(
            Some(label),
            LinkRead::Tunnel(receipt.session(), &receipt.listen_block_id),
            deadline
        ),
    );
    let inventory = inventory.map_err(|e| receipt.read_failure(route_read_error(e)))?;
    let page = page.map_err(|e| receipt.read_failure(route_read_error(e)))?;
    let blocks = blocks(page).map_err(|e| receipt.read_failure(e))?;
    let clients = clients.map_err(|e| receipt.read_failure(route_read_error(e)))?;
    let dial = dial.map_err(|e| receipt.read_failure(route_read_error(e)))?;
    let listen = listen.map_err(|e| receipt.read_failure(route_read_error(e)))?;
    if blocks.blocks.len() != 2
        || [
            (&receipt.dial_block_id, "com.superlogical.tunnel.dial"),
            (&receipt.listen_block_id, "com.superlogical.tunnel.listen"),
        ]
        .iter()
        .any(|(id, flavor)| {
            !blocks.blocks.iter().any(|block| {
                &block.block_id == *id
                    && block.creator_name == "com.superlogical.tunnel"
                    && block.flavor == *flavor
            })
        })
    {
        return Err(receipt.refusal(
            "recorded carrier has unknown, missing or extra blocks; preserved",
            true,
        ));
    }
    let (forward, reverse) = inventory.matching_pair(&receipt.paths).map_err(|_| {
        receipt.refusal(
            "recorded carrier paths are incomplete or conflicting; preserved",
            true,
        )
    })?;
    if forward.session_id != receipt.session_id
        || reverse.session_id != receipt.session_id
        || forward.block_id != receipt.dial_block_id
        || reverse.block_id != receipt.listen_block_id
    {
        return Err(receipt.refusal(
            "an unrecorded carrier occupies the configured paths; preserved",
            true,
        ));
    }
    for (actual, expected) in [
        (&dial.target, &receipt.paths.dial_target),
        (&dial.client_address, &receipt.paths.dial_listen),
        (&listen.address, &receipt.paths.reverse_listen),
        (&listen.client_target, &receipt.paths.reverse_target),
    ] {
        match actual {
            Some(actual) if actual != expected => {
                return Err(
                    receipt.refusal("recorded carrier tunnel paths changed; preserved", true)
                )
            }
            None => {
                return Err(receipt.refusal("recorded carrier tunnel paths are unavailable", false))
            }
            _ => {}
        }
    }
    if dial.flavor != "dial" || listen.flavor != "listen" {
        return Err(receipt.refusal("recorded carrier tunnel flavors changed; preserved", true));
    }
    if forward.state != "orphaned"
        || reverse.state != "orphaned"
        || [forward, reverse]
            .iter()
            .any(|row| row.client.as_ref().is_some_and(|owner| !owner.is_empty()))
        || blocks
            .blocks
            .iter()
            .any(|block| block.owner.as_ref().is_some_and(|owner| !owner.is_empty()))
        || dial.connections != Some(0)
        || listen.connections != Some(0)
    {
        return Err(receipt.refusal("recorded carrier is not yet a disconnected orphan", false));
    }
    for owner in [&dial.last_owner, &listen.last_owner] {
        let Some(owner) = owner.as_deref().filter(|owner| rex_id(owner, "client:")) else {
            return Err(receipt.refusal("recorded carrier last owner is unavailable", false));
        };
        if clients.clients.iter().any(|client| {
            client.client_id == owner && client.connection_state.as_deref() != Some("lost")
        }) {
            return Err(receipt.refusal(
                "recorded carrier owner is still connected or unknown",
                false,
            ));
        }
    }
    Ok(())
}
