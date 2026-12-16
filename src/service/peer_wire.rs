use super::presentation_cache::{Checked, Observation};
use super::Engine;
use crate::{
    adapters::{rex::link::CarrierSocket, LocalBackend},
    bridge::{
        channel::{mismatch, Announcement, Context},
        wire::{self, CheckedHello, Phase, Receipt, Request, Response},
    },
    core::{endpoint::ResolvedTarget, message::SendError},
    store::db::DbError,
};
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

struct ExchangeAction<'a> {
    origin: CheckedHello,
    anchor: Instant,
    retained: Option<ResolvedTarget>,
    request: Request,
    presentation: Option<Checked<'a>>,
}

impl<A: LocalBackend> Engine<A> {
    #[cfg(test)]
    pub async fn serve_peer(
        &self,
        socket: CarrierSocket,
        context: Context,
        deadline: Instant,
    ) -> Result<Announcement, SendError> {
        self.serve_peer_observed(socket, context, deadline, None)
            .await
    }

    pub(crate) async fn serve_peer_observed(
        &self,
        mut socket: CarrierSocket,
        context: Context,
        deadline: Instant,
        observation: Option<Observation<'_>>,
    ) -> Result<Announcement, SendError> {
        if socket.carrier() != &context.carrier {
            return Err(mismatch());
        }
        match self
            .serve_checked(&mut socket, &context, deadline, observation)
            .await
        {
            Ok(announcement) => Ok(announcement),
            Err(error) => {
                // No check or write can grant authority to a declined socket.
                // After possible dispatch retain unknown, not a refusal.
                if error.code != "delivery_unknown" && error.code != "peer_zynk_unavailable" {
                    let mut refusal = error.clone();
                    let mut context = refusal
                        .context
                        .take()
                        .and_then(|value| value.as_object().cloned())
                        .unwrap_or_default();
                    context.insert("effect".into(), "not_submitted".into());
                    refusal.context = Some(serde_json::Value::Object(context));
                    let _ = socket
                        .write_response(&Response::Refused(refusal), deadline)
                        .await;
                }
                Err(error)
            }
        }
    }

    async fn serve_checked(
        &self,
        socket: &mut CarrierSocket,
        context: &Context,
        deadline: Instant,
        observation: Option<Observation<'_>>,
    ) -> Result<Announcement, SendError> {
        let request = socket.read_request(deadline).await?;
        let phase = Phase::First.advance(&request)?;
        let Request::Hello(hello) = request else {
            return Err(mismatch());
        };
        let origin = context.observe_hello(socket, hello)?;
        let announcement = context.announcement(&origin);
        let initial = Instant::now();
        socket
            .write_response(
                &Response::Hello(context.hello_to(origin.peer().clone())),
                deadline,
            )
            .await?;
        let presentation =
            observation.and_then(|seen| seen.checked(origin.peer(), &context.carrier));
        let request = match socket
            .read_request(deadline.min(initial + crate::core::TARGET_SLOT_LIMIT))
            .await
        {
            // A peer can probe readiness with only Hello, never a record.
            Err(error) if error.code == "peer_zynk_unavailable" => return Ok(announcement),
            other => other?,
        };
        let phase = phase.advance(&request)?;
        let (anchor, retained, action) = if let Request::Resolve { selector } = request {
            let target = self
                .resolve_peer_target(&selector, context, deadline)
                .await?;
            let anchor = Instant::now();
            socket
                .write_response(
                    &Response::Resolved {
                        key: target.key().clone(),
                        party: Box::new(target.party().clone()),
                    },
                    deadline,
                )
                .await?;
            let action = socket
                .read_resolved_action(deadline.min(anchor + crate::core::TARGET_SLOT_LIMIT))
                .await?;
            phase.advance(&action)?;
            (anchor, Some(target), action)
        } else {
            (initial, None, request)
        };
        self.dispatch_peer(
            socket,
            context,
            ExchangeAction {
                origin,
                anchor,
                retained,
                request: action,
                presentation,
            },
            deadline,
        )
        .await?;
        Ok(announcement)
    }

    async fn resolve_peer_target(
        &self,
        selector: &str,
        context: &Context,
        deadline: Instant,
    ) -> Result<ResolvedTarget, SendError> {
        let target = timeout_at(deadline, self.adapter.resolve(selector))
            .await
            .map_err(|_| deadline_error())??;
        if target.key().backend_host_id != context.local.host_id
            || target.key().backend_instance_id != context.local.rex_instance_id
            || target.key().backend != "rex"
        {
            return Err(SendError {
                code: "target_not_found".into(),
                message: "target is not in the Rex instance established by this stream".into(),
                context: None,
            });
        }
        Ok(target)
    }

    async fn dispatch_peer(
        &self,
        socket: &mut CarrierSocket,
        context: &Context,
        action: ExchangeAction<'_>,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let ExchangeAction {
            origin,
            anchor,
            retained,
            request,
            presentation: display,
        } = action;
        match request {
            Request::Submit {
                remaining_ms,
                fingerprint,
                copy,
                presentation,
            } => {
                let effect_end = wire::destination_deadline(
                    anchor,
                    Instant::now(),
                    Duration::from_millis(u64::from(remaining_ms)),
                )
                .ok_or_else(deadline_error)?
                .min(deadline);
                let key = wire::check_submit(&copy, &fingerprint, origin.peer(), &context.local)?;
                // A recorded result describes historical input, not the
                // target currently behind the address (or this Resolve).
                let recorded = timeout_at(effect_end, self.writer.peer_submit_result(key.clone()))
                    .await
                    .map_err(|_| lost_outcome())?
                    .map_err(|error| match error.code {
                        "request_conflict" => db_error(error),
                        _ => lost_outcome(),
                    })?;
                let result = if let Some(result) = recorded {
                    result
                } else {
                    let target = match retained {
                        Some(target) => target,
                        None => {
                            self.resolve_peer_target(&copy.target.address(), context, effect_end)
                                .await?
                        }
                    };
                    if target.key() != &copy.target {
                        return Err(SendError {
                            code: "target_not_found".into(),
                            message: "destination generation differs from the resolved target"
                                .into(),
                            context: None,
                        });
                    }
                    let presentation =
                        presentation.filter(|hint| hint.valid_for(&copy.source.endpoint_id));
                    if let (Some(display), Some(hint)) = (display, &presentation) {
                        display.submit(hint, copy.from.agent.as_deref());
                    }
                    let mut admitted = context.admit_copy(socket, &origin, target, *copy);
                    admitted.presentation = presentation;
                    self.receive_peer_until(admitted, effect_end)
                        .await
                        .map_err(db_error)?
                };
                let frame = Response::Outcome(Receipt { key, result });
                // If the ACK cannot be sent, a sender may only reconcile.
                socket
                    .write_response(&frame, effect_end)
                    .await
                    .map_err(|_| lost_outcome())
            }
            Request::Query { key } => {
                wire::check_query(&key, origin.peer(), &context.local)?;
                let recorded = timeout_at(deadline, self.writer.peer_result(key.clone()))
                    .await
                    .map_err(|_| lost_outcome())?
                    .map_err(db_error)?;
                let response = match recorded {
                    Some(result)
                        if result["command"] == key.command.as_str()
                            && result["body_hash"] == key.body_hash =>
                    {
                        Response::Outcome(Receipt { key, result })
                    }
                    Some(_) => {
                        return Err(SendError {
                            code: "request_conflict".into(),
                            message: "peer query conflicts with the recorded command or body"
                                .into(),
                            context: None,
                        })
                    }
                    None => Response::NotRecorded { key },
                };
                socket.write_response(&response, deadline).await
            }
            Request::Roster { blocks } => {
                let cutoff = deadline.min(crate::adapters::rex::RexAdapter::deadline());
                let local = Box::pin(self.adapter.presentation_roster(
                    blocks.as_deref(),
                    Some(&context.local),
                    false,
                    cutoff,
                ))
                .await?;
                if Instant::now() >= cutoff
                    || !local
                        .roster
                        .valid_for(&context.local.host_id, blocks.as_deref())
                {
                    return Err(SendError {
                        code: "backend_unavailable".into(),
                        message: "Rex did not provide a bounded current pane roster".into(),
                        context: None,
                    });
                }
                socket
                    .write_roster_response(&Response::Roster(local.roster), cutoff)
                    .await
            }
            _ => Err(mismatch()),
        }
    }
}

fn deadline_error() -> SendError {
    db_error(crate::store::writer::peer::deadline_elapsed())
}

fn db_error(error: DbError) -> SendError {
    SendError {
        code: error.code.into(),
        message: error.message,
        context: None,
    }
}

fn lost_outcome() -> SendError {
    SendError {
        code: "delivery_unknown".into(),
        message: "destination outcome was not confirmed on this exchange".into(),
        context: None,
    }
}
