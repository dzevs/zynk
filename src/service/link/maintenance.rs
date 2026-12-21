use super::{
    holder_retry_delay, unreachable_link, Context, Holder, HolderReadiness, Runtime,
    READINESS_INTERVAL,
};
use crate::{
    adapters::rex::{link::events::Event, RexAdapter},
    bridge::channel::OriginExchange,
    core::{config::RexLinkRole, message::SendError},
};
use std::time::Duration;
use tokio::{
    sync::watch,
    time::{sleep, timeout_at, Instant},
};

const PULSE_INTERVAL: Duration = Duration::from_secs(60);
const AUDIT_INTERVAL: Duration = Duration::from_secs(300);
const WATCH_BACKOFF_LIMIT: Duration = Duration::from_secs(60);

struct Verified {
    context: Context,
    pulse_at: Instant,
    audit_at: Instant,
}

impl Runtime {
    pub(super) async fn maintain_ready(
        &self,
        mut stop: watch::Receiver<bool>,
        mut changes: watch::Receiver<()>,
    ) {
        let holder = self.config.role == RexLinkRole::Holder;
        let mut verified = None;
        let mut invalidated = false;
        let mut failures = 0u32;
        let mut check_failures = 0u32;
        let mut retry_check_at: Option<Instant> = None;
        while !*stop.borrow() {
            invalidated |= changes.has_changed().unwrap_or(false);
            changes.borrow_and_update();
            // The bounded lifecycle action owns any created session until it
            // can publish the new child or a refusal. Do not cancel midway.
            let readiness = if holder {
                self.refresh_holder(&stop).await
            } else {
                HolderReadiness::Ready
            };
            if readiness != HolderReadiness::Ready
                || (retry_check_at.is_some() && self.display.live_host().is_some())
            {
                // Start fresh on a child transition or after a concurrent
                // full foreground check verifies the link again.
                verified = None;
                retry_check_at = None;
                check_failures = 0;
            }
            let delayed = !invalidated && retry_check_at.is_some_and(|at| Instant::now() < at);
            let ready = readiness.is_ready();
            if ready && !delayed && !*stop.borrow() && *self.foreground.borrow() == 0 {
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = Box::pin(async {
                        if holder {
                            self.maintain_verified(&mut verified, invalidated).await;
                            if verified.is_some() {
                                retry_check_at = None;
                                check_failures = 0;
                            } else {
                                let delay = check_retry_delay(check_failures);
                                retry_check_at = Some(Instant::now() + delay);
                                check_failures = check_failures.saturating_add(1);
                                tracing::debug!(target:"zynk::rex_link", delay_s=delay.as_secs(), "Rex background full check backoff");
                            }
                        } else {
                            self.probe_presentation(false, invalidated).await;
                        }
                    }) => {}
                }
                invalidated = false;
            }
            let delay = if ready {
                failures = 0;
                let next = verified
                    .as_ref()
                    .map(|seen| seen.pulse_at.min(seen.audit_at))
                    .or(retry_check_at);
                next.map_or(READINESS_INTERVAL, |next| {
                    let remaining = next.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        // A foreground read may have deferred an overdue check.
                        READINESS_INTERVAL
                    } else {
                        READINESS_INTERVAL.min(remaining)
                    }
                })
            } else {
                let delay = if readiness == HolderReadiness::RecoveryPending {
                    check_retry_delay(failures)
                } else {
                    holder_retry_delay(failures)
                };
                failures = failures.saturating_add(1);
                delay
            };
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                result = changes.changed(), if changes.has_changed().is_ok() => {
                    invalidated |= result.is_ok();
                }
                _ = self.presentation_wake.notified(), if !holder => {}
                _ = sleep(delay) => {}
            }
        }
    }

    async fn maintain_verified(&self, verified: &mut Option<Verified>, invalidated: bool) {
        let now = Instant::now();
        if let Some(seen) = verified.as_mut().filter(|seen| {
            !invalidated
                && now < seen.audit_at
                && self.display.live_host().is_some()
                && !self.display.refresh_due()
        }) {
            if now < seen.pulse_at {
                return;
            }
            let observation = self.display.observe();
            let result = self
                .pulse_hello(&seen.context, RexAdapter::deadline())
                .await;
            tracing::debug!(target:"zynk::rex_link", ok=result.is_ok(), "Rex Hello pulse");
            if result.is_ok() {
                seen.pulse_at = Instant::now() + PULSE_INTERVAL;
                return;
            }
            observation.failed();
        }
        *verified = self.probe_presentation(true, false).await.map(|context| {
            let now = Instant::now();
            Verified {
                context,
                pulse_at: now + PULSE_INTERVAL,
                audit_at: now + AUDIT_INTERVAL,
            }
        });
    }

    async fn pulse_hello(&self, context: &Context, deadline: Instant) -> Result<(), SendError> {
        let stale = || unreachable_link("the checked Rex liveness binding changed");
        let (_, peer_rex) = context
            .independently_observed_rex
            .as_ref()
            .ok_or_else(stale)?;
        let pin = {
            let mut guard = timeout_at(deadline, self.holder.lock())
                .await
                .map_err(|_| stale())?;
            let Holder::Held(held, None) = &mut *guard else {
                return Err(stale());
            };
            held.pulse_pin(&context.carrier, peer_rex)
                .ok_or_else(stale)?
        };
        let socket = pin.dial(deadline).await?;
        // Discard the exchange here. The origin pulse cannot update custody,
        // fetch a roster, or authorize a request. The receiver publishes the
        // inbound checked Hello; the origin publishes no checked observation.
        OriginExchange::open(socket, context.clone(), None, deadline).await?;
        let mut guard = timeout_at(deadline, self.holder.lock())
            .await
            .map_err(|_| stale())?;
        if let Holder::Held(held, None) = &mut *guard {
            if held.pulse_is_current(&pin) && Instant::now() < deadline {
                return Ok(());
            }
        }
        Err(stale())
    }

    pub(super) async fn watch_carrier(
        &self,
        mut stop: watch::Receiver<bool>,
        invalidated: watch::Sender<()>,
    ) {
        let mut failures = 0u32;
        while !*stop.borrow() {
            let opened = tokio::select! {
                biased;
                _ = stop.changed() => break,
                result = self.rex.link_events(self.config.label.as_deref(), RexAdapter::deadline()) => result,
            };
            if let Ok(mut events) = opened {
                let connected = Instant::now();
                tracing::debug!(target:"zynk::rex_link", reconnect=failures != 0, "Rex session event reader started");
                if failures != 0 {
                    self.invalidate_watch(&invalidated);
                }
                let stopped = tokio::select! {
                    biased;
                    _ = stop.changed() => true,
                    _ = async {
                        while let Ok(event) = events.next().await {
                            let observation = self.display.observe();
                            if self.carrier_event(event).await {
                                observation.failed();
                                invalidated.send_replace(());
                                tracing::debug!(target:"zynk::rex_link", "Rex carrier event requested a fresh check");
                            }
                        }
                    } => false,
                };
                events.stop().await;
                if stopped {
                    break;
                }
                if connected.elapsed() >= WATCH_BACKOFF_LIMIT {
                    failures = 0;
                }
            }
            if failures == 0 {
                self.invalidate_watch(&invalidated);
            }
            let backoff = Duration::from_secs(1 << failures.min(6)).min(WATCH_BACKOFF_LIMIT);
            tracing::debug!(target:"zynk::rex_link", delay_s=backoff.as_secs(), "Rex session event reader backoff");
            failures = failures.saturating_add(1);
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = sleep(backoff) => {}
            }
        }
    }

    fn invalidate_watch(&self, invalidated: &watch::Sender<()>) {
        self.display.retire();
        invalidated.send_replace(());
    }

    async fn carrier_event(&self, event: Event) -> bool {
        let (session, block) = match event {
            Event::Unrelated => return false,
            Event::Gap => return true,
            Event::Carrier { session, block } => (session, block),
        };
        let matches_block = |ids: &crate::bridge::wire::CarrierIds| {
            ids.session == session
                && block
                    .as_ref()
                    .is_none_or(|block| block == &ids.dial || block == &ids.listen)
        };
        if self.config.role == RexLinkRole::Holder {
            let guard = self.holder.lock().await;
            if block.is_none() {
                guard.session() == Some(session.as_str())
            } else {
                matches!(&*guard, Holder::Held(held, _)
                    if held.observed_carrier().is_some_and(matches_block))
            }
        } else {
            self.announced.lock().is_ok_and(|value| {
                value
                    .as_ref()
                    .is_some_and(|seen| matches_block(seen.carrier()))
            })
        }
    }
}

fn check_retry_delay(failures: u32) -> Duration {
    (READINESS_INTERVAL * (1 << failures.min(5))).min(PULSE_INTERVAL)
}

#[cfg(test)]
#[test]
fn idle_link_full_check_backoff_doubles_and_caps() {
    let delays = [0, 1, 2, 3, 4, 5, 6, u32::MAX].map(|n| check_retry_delay(n).as_secs());
    assert_eq!(delays, [3, 6, 12, 24, 48, 60, 60, 60]);
}
