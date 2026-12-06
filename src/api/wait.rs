// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use regex::Regex;

use crate::api::schema::{
    ErrorBody, ErrorResponse, EventData, EventEnvelope, EventKind, EventMatch, EventsWaitParams,
    Method, Request, ResponseResult, Subscription, SubscriptionEventData,
    SubscriptionEventEnvelope, SubscriptionEventKind, SuccessResponse,
};
use crate::api::server::{
    dispatch_to_app_with_timeout, should_stop_connection, APP_RESPONSE_TIMEOUT,
    CONNECTION_POLL_INTERVAL,
};
use crate::api::subscriptions::{match_output, output_match_read_source, ActiveSubscription};
use crate::api::{ApiRequestSender, EventHub};
use crate::ipc::LocalStream;

const AGENT_PROMPT_EFFECT_TIMEOUT_MS: u64 = 5_000;

pub(super) fn wait_for_output(
    request_id: String,
    params: crate::api::schema::PaneWaitForOutputParams,
    stream: &mut LocalStream,
    api_tx: &ApiRequestSender,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<String>> {
    crate::logging::api_wait_started(&request_id, &params.pane_id, params.timeout_ms);
    let deadline = params
        .timeout_ms
        .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms));

    let regex = match &params.r#match {
        crate::api::schema::OutputMatch::Regex { value } => match Regex::new(value) {
            Ok(regex) => Some(regex),
            Err(err) => {
                return Ok(Some(
                    serde_json::to_string(&ErrorResponse {
                        id: request_id,
                        error: ErrorBody {
                            code: "invalid_regex".into(),
                            message: err.to_string(),
                        },
                    })
                    .unwrap(),
                ));
            }
        },
        crate::api::schema::OutputMatch::Substring { .. } => None,
    };

    loop {
        if should_stop_connection(stream, running)? {
            crate::logging::api_wait_completed(&request_id, &params.pane_id, "client_disconnected");
            return Ok(None);
        }

        let read_request = Request {
            id: format!("{request_id}:read"),
            method: Method::PaneRead(crate::api::schema::PaneReadParams {
                pane_id: params.pane_id.clone(),
                source: output_match_read_source(&params.source),
                lines: params.lines,
                format: crate::api::schema::ReadFormat::Text,
                strip_ansi: params.strip_ansi,
                intent: crate::api::schema::ReadIntent::Passive,
            }),
        };
        let response = dispatch_to_app_with_timeout(
            read_request,
            api_tx,
            Some(APP_RESPONSE_TIMEOUT),
            // ADR 0014: this re-dispatch only ever carries a READ method
            // (`pane.read` / `pane.get`), never a pane-bound one, so the
            // fail-closed default caller is correct and deliberate.
            crate::api::ApiCaller::default(),
        );
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&response) else {
            return Ok(Some(response));
        };
        if value.get("error").is_some() {
            let mut value = value;
            value["id"] = serde_json::Value::String(request_id.clone());
            return Ok(Some(serde_json::to_string(&value).unwrap()));
        }

        let read_value = value["result"]["read"].clone();
        let Ok(read) = serde_json::from_value::<crate::api::schema::PaneReadResult>(read_value)
        else {
            return Ok(Some(
                serde_json::to_string(&ErrorResponse {
                    id: request_id,
                    error: ErrorBody {
                        code: "internal_error".into(),
                        message: "failed to decode pane read result".into(),
                    },
                })
                .unwrap(),
            ));
        };

        let matched_line = match_output(&read.text, &params.r#match, regex.as_ref());
        if matched_line.is_some() {
            let revision = read.revision;
            crate::logging::api_wait_completed(&request_id, &params.pane_id, "matched");
            return Ok(Some(
                serde_json::to_string(&SuccessResponse {
                    id: request_id,
                    result: ResponseResult::OutputMatched {
                        pane_id: read.pane_id.clone(),
                        revision,
                        matched_line,
                        read,
                    },
                })
                .unwrap(),
            ));
        }

        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            crate::logging::api_wait_timed_out(&request_id, &params.pane_id);
            return Ok(Some(
                serde_json::to_string(&ErrorResponse {
                    id: request_id,
                    error: ErrorBody {
                        code: "timeout".into(),
                        message: "timed out waiting for output match".into(),
                    },
                })
                .unwrap(),
            ));
        }

        std::thread::sleep(CONNECTION_POLL_INTERVAL);
    }
}

pub(super) fn wait_for_agent(
    request_id: String,
    params: crate::api::schema::AgentWaitParams,
    stream: &mut LocalStream,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<String>> {
    let initial_sequence = event_hub.current_sequence();
    let initial = match agent_get(&request_id, &params.target, api_tx) {
        Ok(agent) => agent,
        Err(response) => return encode_agent_response(response).map(Some),
    };
    let until = agent_wait_statuses(params.until);
    if agent_wait_matches(&initial, &until, None) {
        return agent_wait_success(request_id, initial).map(Some);
    }

    match wait_for_resolved_agent(
        request_id.clone(),
        ResolvedAgentWait {
            target: params.target,
            until,
            deadline: agent_wait_deadline(params.timeout_ms, std::time::Instant::now()),
            probe_at_deadline: true,
            initial,
            initial_sequence,
            after_state_change_seq: None,
            accept_transient_status: true,
            timeout_kind: AgentWaitTimeoutKind::Status,
        },
        stream,
        api_tx,
        event_hub,
        running,
    )? {
        Some(AgentWaitOutcome::Matched(agent)) => agent_wait_success(request_id, *agent).map(Some),
        Some(AgentWaitOutcome::Response(response)) => Ok(Some(response)),
        None => Ok(None),
    }
}

pub(super) fn prompt_agent(
    request_id: String,
    params: crate::api::schema::AgentPromptParams,
    stream: &mut LocalStream,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
    caller: crate::api::ApiCaller,
) -> std::io::Result<Option<String>> {
    let Some(wait) = params.wait.clone() else {
        return Ok(Some(dispatch_to_app_with_timeout(
            Request {
                id: request_id,
                method: Method::AgentPrompt(params),
            },
            api_tx,
            None,
            caller,
        )));
    };

    let initial_sequence = event_hub.current_sequence();
    let before_prompt = match agent_get(&request_id, &params.target, api_tx) {
        Ok(agent) => agent,
        Err(response) => return encode_agent_response(response).map(Some),
    };
    let target = params.target.clone();
    let wait_started = std::time::Instant::now();
    let wait_deadline = agent_wait_deadline(wait.timeout_ms, wait_started);
    let prompt_response = dispatch_to_app_with_timeout(
        Request {
            id: request_id.clone(),
            method: Method::AgentPrompt(params),
        },
        api_tx,
        None,
        caller,
    );
    let Ok((prompted, prompt_state_change_seq)) =
        prompted_agent_from_response(&request_id, &prompt_response)
    else {
        return Ok(Some(prompt_response));
    };
    if !agent_wait_identity_matches(
        &prompted,
        &before_prompt.terminal_id,
        before_prompt.name.as_deref().filter(|name| *name == target),
        before_prompt.agent.as_deref(),
    ) {
        return agent_wait_not_running(request_id).map(Some);
    }

    let until = agent_wait_statuses(wait.until);
    let mut initial = prompted;
    let mut after_state_change_seq = Some(prompt_state_change_seq);
    if initial.agent_status != crate::api::schema::AgentStatus::Working {
        let remaining_ms = remaining_timeout_ms(wait.timeout_ms, wait_started);
        let effect_timeout_ms = remaining_ms.map_or(AGENT_PROMPT_EFFECT_TIMEOUT_MS, |timeout_ms| {
            timeout_ms.min(AGENT_PROMPT_EFFECT_TIMEOUT_MS)
        });
        let timeout_kind = if remaining_ms
            .is_some_and(|timeout_ms| timeout_ms <= AGENT_PROMPT_EFFECT_TIMEOUT_MS)
        {
            AgentWaitTimeoutKind::Status
        } else {
            AgentWaitTimeoutKind::PromptStalled {
                baseline: prompt_state_change_seq,
                timeout_ms: effect_timeout_ms,
            }
        };
        let Some(outcome) = wait_for_resolved_agent(
            request_id.clone(),
            ResolvedAgentWait {
                target: target.clone(),
                until: all_agent_statuses(),
                deadline: agent_wait_deadline(Some(effect_timeout_ms), std::time::Instant::now())
                    .map(|effect| wait_deadline.map_or(effect, |total| total.min(effect))),
                probe_at_deadline: false,
                initial,
                initial_sequence,
                after_state_change_seq,
                accept_transient_status: false,
                timeout_kind,
            },
            stream,
            api_tx,
            event_hub,
            running,
        )?
        else {
            return Ok(None);
        };
        initial = match outcome {
            AgentWaitOutcome::Matched(agent) => *agent,
            AgentWaitOutcome::Response(response) => return Ok(Some(response)),
        };
        if wait_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return agent_wait_timeout(request_id, AgentWaitTimeoutKind::Status, &initial)
                .map(Some);
        }
        after_state_change_seq = None;
        if agent_wait_matches(&initial, &until, None) {
            return agent_prompt_success(request_id, initial, prompt_state_change_seq).map(Some);
        }
    }

    let Some(outcome) = wait_for_resolved_agent(
        request_id.clone(),
        ResolvedAgentWait {
            target,
            until,
            deadline: wait_deadline,
            probe_at_deadline: false,
            initial,
            initial_sequence,
            after_state_change_seq,
            accept_transient_status: false,
            timeout_kind: AgentWaitTimeoutKind::Status,
        },
        stream,
        api_tx,
        event_hub,
        running,
    )?
    else {
        return Ok(None);
    };
    match outcome {
        AgentWaitOutcome::Matched(agent) => {
            agent_prompt_success(request_id, *agent, prompt_state_change_seq).map(Some)
        }
        AgentWaitOutcome::Response(response) => Ok(Some(response)),
    }
}

fn agent_wait_deadline(
    timeout_ms: Option<u64>,
    started: std::time::Instant,
) -> Option<std::time::Instant> {
    timeout_ms.and_then(|ms| started.checked_add(std::time::Duration::from_millis(ms)))
}

fn remaining_timeout_ms(total_ms: Option<u64>, started: std::time::Instant) -> Option<u64> {
    total_ms.map(|total_ms| {
        let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        total_ms.saturating_sub(elapsed_ms)
    })
}

fn all_agent_statuses() -> Vec<crate::api::schema::AgentStatus> {
    vec![
        crate::api::schema::AgentStatus::Idle,
        crate::api::schema::AgentStatus::Working,
        crate::api::schema::AgentStatus::Blocked,
        crate::api::schema::AgentStatus::Done,
        crate::api::schema::AgentStatus::Unknown,
    ]
}

fn agent_wait_statuses(
    until: Vec<crate::api::schema::AgentStatus>,
) -> Vec<crate::api::schema::AgentStatus> {
    if until.is_empty() {
        vec![
            crate::api::schema::AgentStatus::Idle,
            crate::api::schema::AgentStatus::Done,
            crate::api::schema::AgentStatus::Blocked,
        ]
    } else {
        until
    }
}

struct ResolvedAgentWait {
    target: String,
    until: Vec<crate::api::schema::AgentStatus>,
    deadline: Option<std::time::Instant>,
    probe_at_deadline: bool,
    initial: crate::api::schema::AgentInfo,
    initial_sequence: u64,
    after_state_change_seq: Option<u64>,
    accept_transient_status: bool,
    timeout_kind: AgentWaitTimeoutKind,
}

#[derive(Clone, Copy)]
enum AgentWaitTimeoutKind {
    Status,
    PromptStalled { baseline: u64, timeout_ms: u64 },
}

enum AgentWaitOutcome {
    Matched(Box<crate::api::schema::AgentInfo>),
    Response(String),
}

fn wait_for_resolved_agent(
    request_id: String,
    wait: ResolvedAgentWait,
    stream: &mut LocalStream,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<AgentWaitOutcome>> {
    let deadline = wait.deadline;
    let expected_terminal_id = wait.initial.terminal_id.clone();
    let expected_name = wait
        .initial
        .name
        .as_ref()
        .filter(|name| name.as_str() == wait.target)
        .cloned();
    let expected_agent = wait.initial.agent.clone();
    let pane_id = wait.initial.pane_id.clone();
    let mut last_event_sequence = wait.initial_sequence;
    let strict_deadline =
        !wait.probe_at_deadline && matches!(wait.timeout_kind, AgentWaitTimeoutKind::Status);

    loop {
        if should_stop_connection(stream, running)? {
            return Ok(None);
        }
        if strict_deadline && deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return agent_wait_timeout(request_id, wait.timeout_kind, &wait.initial)
                .map(AgentWaitOutcome::Response)
                .map(Some);
        }

        let mut should_probe = false;
        let mut matched_event_status = None;
        for (sequence, event) in event_hub.events_after(last_event_sequence) {
            last_event_sequence = sequence;
            match event.data {
                EventData::PaneAgentDetected {
                    pane_id: event_pane,
                    agent,
                    released,
                    final_status,
                    ..
                } if event_pane == pane_id => {
                    if released {
                        if let Some(status) =
                            matching_release_status(&wait.until, final_status, matched_event_status)
                        {
                            let mut matched = wait.initial.clone();
                            matched.agent_status = status;
                            return Ok(Some(AgentWaitOutcome::Matched(Box::new(matched))));
                        }
                        return agent_wait_not_running(request_id)
                            .map(AgentWaitOutcome::Response)
                            .map(Some);
                    }
                    if agent.is_some() && expected_agent.is_some() && agent != expected_agent {
                        return agent_wait_not_running(request_id)
                            .map(AgentWaitOutcome::Response)
                            .map(Some);
                    }
                    should_probe = true;
                }
                EventData::PaneAgentStatusChanged {
                    pane_id: event_pane,
                    agent_status,
                    ..
                } if event_pane == pane_id => {
                    if wait.accept_transient_status && wait.until.contains(&agent_status) {
                        matched_event_status = Some(agent_status);
                    }
                    should_probe = true;
                }
                EventData::PaneUpdated { pane } if pane.pane_id == pane_id => should_probe = true,
                EventData::PaneMoved {
                    previous_pane_id, ..
                } if previous_pane_id == pane_id => {
                    return agent_wait_not_running(request_id)
                        .map(AgentWaitOutcome::Response)
                        .map(Some);
                }
                EventData::PaneClosed {
                    pane_id: event_pane,
                    ..
                }
                | EventData::PaneExited {
                    pane_id: event_pane,
                    ..
                } if event_pane == pane_id => {
                    return agent_wait_not_running(request_id)
                        .map(AgentWaitOutcome::Response)
                        .map(Some);
                }
                _ => {}
            }
        }

        if should_probe {
            let current = match agent_get(&request_id, &wait.target, api_tx) {
                Ok(agent) => agent,
                Err(response) => {
                    return agent_wait_probe_error(response)
                        .map(AgentWaitOutcome::Response)
                        .map(Some)
                }
            };
            if strict_deadline
                && deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                return agent_wait_timeout(request_id, wait.timeout_kind, &current)
                    .map(AgentWaitOutcome::Response)
                    .map(Some);
            }
            if !agent_wait_identity_matches(
                &current,
                &expected_terminal_id,
                expected_name.as_deref(),
                expected_agent.as_deref(),
            ) {
                return agent_wait_not_running(request_id)
                    .map(AgentWaitOutcome::Response)
                    .map(Some);
            }
            if let Some(status) = matched_event_status {
                let mut matched = current;
                matched.agent_status = status;
                return Ok(Some(AgentWaitOutcome::Matched(Box::new(matched))));
            }
            if agent_wait_matches(&current, &wait.until, wait.after_state_change_seq) {
                return Ok(Some(AgentWaitOutcome::Matched(Box::new(current))));
            }
        }

        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            if !wait.probe_at_deadline {
                return agent_wait_timeout(request_id, wait.timeout_kind, &wait.initial)
                    .map(AgentWaitOutcome::Response)
                    .map(Some);
            }
            let current = match agent_get(&request_id, &wait.target, api_tx) {
                Ok(agent) => agent,
                Err(response) => {
                    return agent_wait_probe_error(response)
                        .map(AgentWaitOutcome::Response)
                        .map(Some)
                }
            };
            if !agent_wait_identity_matches(
                &current,
                &expected_terminal_id,
                expected_name.as_deref(),
                expected_agent.as_deref(),
            ) {
                return agent_wait_not_running(request_id)
                    .map(AgentWaitOutcome::Response)
                    .map(Some);
            }
            if agent_wait_matches(&current, &wait.until, wait.after_state_change_seq) {
                return Ok(Some(AgentWaitOutcome::Matched(Box::new(current))));
            }
            return agent_wait_timeout(request_id, wait.timeout_kind, &current)
                .map(AgentWaitOutcome::Response)
                .map(Some);
        }
        let pause = if wait.probe_at_deadline {
            CONNECTION_POLL_INTERVAL
        } else {
            deadline.map_or(CONNECTION_POLL_INTERVAL, |deadline| {
                deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(CONNECTION_POLL_INTERVAL)
            })
        };
        std::thread::sleep(pause);
    }
}

fn matching_release_status(
    until: &[crate::api::schema::AgentStatus],
    final_status: Option<crate::api::schema::AgentStatus>,
    matched_event_status: Option<crate::api::schema::AgentStatus>,
) -> Option<crate::api::schema::AgentStatus> {
    final_status
        .filter(|status| until.contains(status))
        .or(matched_event_status)
}

fn agent_wait_identity_matches(
    agent: &crate::api::schema::AgentInfo,
    expected_terminal_id: &str,
    expected_name: Option<&str>,
    expected_agent: Option<&str>,
) -> bool {
    agent.terminal_id == expected_terminal_id
        && expected_name.is_none_or(|name| agent.name.as_deref() == Some(name))
        && match (expected_agent, agent.agent.as_deref()) {
            (Some(expected), Some(current)) => expected == current,
            (Some(_), None) => agent.name.is_some(),
            (None, _) => true,
        }
}

fn agent_wait_matches(
    agent: &crate::api::schema::AgentInfo,
    until: &[crate::api::schema::AgentStatus],
    after_state_change_seq: Option<u64>,
) -> bool {
    until.contains(&agent.agent_status)
        && after_state_change_seq.is_none_or(|baseline| agent.state_change_seq > baseline)
}

fn agent_get(
    request_id: &str,
    target: &str,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::AgentInfo, ErrorResponse> {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: format!("{request_id}:agent"),
            method: Method::AgentGet(crate::api::schema::AgentTarget {
                target: target.to_string(),
            }),
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
        crate::api::ApiCaller::default(),
    );
    agent_from_response(request_id, &response)
}

fn agent_from_response(
    request_id: &str,
    response: &str,
) -> Result<crate::api::schema::AgentInfo, ErrorResponse> {
    let value = decode_agent_response(request_id, response)?;
    serde_json::from_value(value["result"]["agent"].clone()).map_err(|_| ErrorResponse {
        id: request_id.into(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode agent result".into(),
        },
    })
}

fn prompted_agent_from_response(
    request_id: &str,
    response: &str,
) -> Result<(crate::api::schema::AgentInfo, u64), ErrorResponse> {
    let value = decode_agent_response(request_id, response)?;
    let agent =
        serde_json::from_value(value["result"]["agent"].clone()).map_err(|_| ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode prompted agent".into(),
            },
        })?;
    let baseline = value["result"]["baseline_state_change_seq"]
        .as_u64()
        .ok_or_else(|| ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode prompt baseline".into(),
            },
        })?;
    Ok((agent, baseline))
}

fn decode_agent_response(
    request_id: &str,
    response: &str,
) -> Result<serde_json::Value, ErrorResponse> {
    let value: serde_json::Value = serde_json::from_str(response).map_err(|_| ErrorResponse {
        id: request_id.into(),
        error: ErrorBody {
            code: "internal_error".into(),
            message: "failed to decode agent response".into(),
        },
    })?;
    if value.get("error").is_some() {
        let error = serde_json::from_value(value["error"].clone()).map_err(|_| ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode agent error".into(),
            },
        })?;
        return Err(ErrorResponse {
            id: request_id.into(),
            error,
        });
    }
    Ok(value)
}

fn agent_wait_success(
    request_id: String,
    agent: crate::api::schema::AgentInfo,
) -> std::io::Result<String> {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::AgentInfo { agent },
    })
    .map_err(std::io::Error::other)
}

fn agent_prompt_success(
    request_id: String,
    agent: crate::api::schema::AgentInfo,
    baseline_state_change_seq: u64,
) -> std::io::Result<String> {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::AgentPrompted {
            agent,
            baseline_state_change_seq,
        },
    })
    .map_err(std::io::Error::other)
}

fn agent_wait_timeout(
    request_id: String,
    kind: AgentWaitTimeoutKind,
    current: &crate::api::schema::AgentInfo,
) -> std::io::Result<String> {
    let (code, message) = match kind {
        AgentWaitTimeoutKind::Status => {
            ("timeout", "timed out waiting for agent status".to_string())
        }
        AgentWaitTimeoutKind::PromptStalled {
            baseline,
            timeout_ms,
        } => {
            let status = format!("{:?}", current.agent_status).to_ascii_lowercase();
            (
                "agent_prompt_stalled",
                format!(
                    "agent prompt produced no observed state change within {timeout_ms} ms; status is {status} and state_change_seq remained {baseline}"
                ),
            )
        }
    };
    encode_agent_response(ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: code.into(),
            message,
        },
    })
}

fn agent_wait_not_running(request_id: String) -> std::io::Result<String> {
    encode_agent_response(ErrorResponse {
        id: request_id,
        error: ErrorBody {
            code: "agent_not_running".into(),
            message: "agent is no longer running in the target pane".into(),
        },
    })
}

fn agent_wait_probe_error(response: ErrorResponse) -> std::io::Result<String> {
    if response.error.code == "agent_not_found" {
        return agent_wait_not_running(response.id);
    }
    encode_agent_response(response)
}

fn encode_agent_response(response: ErrorResponse) -> std::io::Result<String> {
    serde_json::to_string(&response).map_err(std::io::Error::other)
}

pub(super) fn wait_for_event(
    request_id: String,
    params: EventsWaitParams,
    stream: &mut LocalStream,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> std::io::Result<Option<String>> {
    let started = std::time::Instant::now();
    let subscription = match event_match_subscription(&request_id, params.match_event) {
        Ok(subscription) => subscription,
        Err(response) => {
            return serde_json::to_string(&response)
                .map(Some)
                .map_err(std::io::Error::other);
        }
    };
    let mut active = match ActiveSubscription::new(subscription, &request_id, 0, api_tx, event_hub)
    {
        Ok(active) => active,
        Err(mut response) => {
            response.id = request_id;
            return serde_json::to_string(&response)
                .map(Some)
                .map_err(std::io::Error::other);
        }
    };

    loop {
        if should_stop_connection(stream, running)? {
            return Ok(None);
        }
        match active.poll_for_wait(api_tx, event_hub) {
            Ok(Some(event)) => return wait_matched_response(&request_id, event).map(Some),
            Ok(None) => {}
            Err(mut response) if response.error.code == "pane_not_found" => {
                response.id = request_id;
                return serde_json::to_string(&response)
                    .map(Some)
                    .map_err(std::io::Error::other);
            }
            Err(_) => {}
        }
        if params
            .timeout_ms
            .is_some_and(|ms| started.elapsed() >= std::time::Duration::from_millis(ms))
        {
            return serde_json::to_string(&ErrorResponse {
                id: request_id,
                error: ErrorBody {
                    code: "timeout".into(),
                    message: "timed out waiting for event match".into(),
                },
            })
            .map(Some)
            .map_err(std::io::Error::other);
        }
        std::thread::sleep(CONNECTION_POLL_INTERVAL);
    }
}

fn event_match_subscription(
    request_id: &str,
    match_event: EventMatch,
) -> Result<Subscription, ErrorResponse> {
    match match_event {
        EventMatch::PaneAgentStatusChanged {
            pane_id,
            agent_status,
        } => Ok(Subscription::PaneAgentStatusChanged {
            pane_id,
            agent_status: Some(agent_status),
        }),
        _ => Err(ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "unsupported_event_wait_match".into(),
                message: "events.wait currently supports pane agent status matches".into(),
            },
        }),
    }
}

fn wait_matched_response(request_id: &str, event: serde_json::Value) -> std::io::Result<String> {
    let event = serde_json::from_value::<SubscriptionEventEnvelope>(event);
    let Ok(SubscriptionEventEnvelope {
        event: SubscriptionEventKind::PaneAgentStatusChanged,
        data: SubscriptionEventData::PaneAgentStatusChanged(data),
    }) = event
    else {
        return serde_json::to_string(&ErrorResponse {
            id: request_id.into(),
            error: ErrorBody {
                code: "internal_error".into(),
                message: "failed to decode matched agent status event".into(),
            },
        })
        .map_err(std::io::Error::other);
    };
    serde_json::to_string(&SuccessResponse {
        id: request_id.into(),
        result: ResponseResult::WaitMatched {
            event: EventEnvelope {
                event: EventKind::PaneAgentStatusChanged,
                data: EventData::PaneAgentStatusChanged {
                    pane_id: data.pane_id,
                    workspace_id: data.workspace_id,
                    agent_status: data.agent_status,
                    agent: data.agent,
                    title: data.title,
                    display_agent: data.display_agent,

                    state_labels: data.state_labels,
                },
            },
        },
    })
    .map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a2_prompt_effect_drains_queued_activity_before_declaring_stalled() {
        let (peer, socket) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut stream = LocalStream::UdSocket(socket.into());
        let (send, mut receive) =
            tokio::sync::mpsc::unbounded_channel::<crate::api::ApiRequestMessage>();
        let hub = EventHub::default();
        hub.push(EventEnvelope {
            event: EventKind::PaneAgentStatusChanged,
            data: EventData::PaneAgentStatusChanged {
                pane_id: "pane-1".into(),
                workspace_id: "workspace-1".into(),
                agent_status: crate::api::schema::AgentStatus::Idle,
                agent: Some("codex".into()),
                title: None,
                display_agent: None,
                state_labels: Default::default(),
            },
        });
        let responder = std::thread::spawn(move || {
            while let Some(request) = receive.blocking_recv() {
                request
                    .respond_to
                    .send(
                        serde_json::to_string(&SuccessResponse {
                            id: request.request.id,
                            result: ResponseResult::AgentInfo {
                                agent: agent(crate::api::schema::AgentStatus::Idle, 8),
                            },
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
        });
        let result = wait_for_resolved_agent(
            "effect-drain".into(),
            ResolvedAgentWait {
                target: "worker".into(),
                until: all_agent_statuses(),
                deadline: Some(std::time::Instant::now()),
                probe_at_deadline: false,
                initial: agent(crate::api::schema::AgentStatus::Idle, 7),
                initial_sequence: 0,
                after_state_change_seq: Some(7),
                accept_transient_status: false,
                timeout_kind: AgentWaitTimeoutKind::PromptStalled {
                    baseline: 7,
                    timeout_ms: 5_000,
                },
            },
            &mut stream,
            &send,
            &hub,
            &Arc::new(AtomicBool::new(true)),
        )
        .unwrap();
        drop(send);
        responder.join().unwrap();
        drop(peer);
        assert!(
            matches!(result, Some(AgentWaitOutcome::Matched(current)) if current.state_change_seq == 8)
        );
    }

    fn agent(
        status: crate::api::schema::AgentStatus,
        sequence: u64,
    ) -> crate::api::schema::AgentInfo {
        serde_json::from_value(serde_json::json!({
            "terminal_id": "term-1",
            "name": "worker",
            "agent": "codex",
            "agent_status": status,
            "state_change_seq": sequence,
            "workspace_id": "workspace-1",
            "tab_id": "tab-1",
            "pane_id": "pane-1",
            "focused": true,
            "revision": 0
        }))
        .unwrap()
    }

    #[test]
    fn m840_agent_wait_defaults_and_sequence_gate_are_explicit() {
        let defaults = agent_wait_statuses(Vec::new());
        assert_eq!(
            defaults,
            vec![
                crate::api::schema::AgentStatus::Idle,
                crate::api::schema::AgentStatus::Done,
                crate::api::schema::AgentStatus::Blocked,
            ]
        );
        assert!(agent_wait_matches(
            &agent(crate::api::schema::AgentStatus::Blocked, 7),
            &defaults,
            None,
        ));
        assert!(!agent_wait_matches(
            &agent(crate::api::schema::AgentStatus::Idle, 7),
            &defaults,
            Some(7),
        ));
        assert!(agent_wait_matches(
            &agent(crate::api::schema::AgentStatus::Idle, 8),
            &defaults,
            Some(7),
        ));
        assert!(!agent_wait_matches(
            &agent(crate::api::schema::AgentStatus::Unknown, 8),
            &defaults,
            None,
        ));
    }

    #[test]
    fn m840_agent_wait_pins_terminal_name_and_known_agent() {
        let current = agent(crate::api::schema::AgentStatus::Idle, 8);
        assert!(agent_wait_identity_matches(
            &current,
            "term-1",
            Some("worker"),
            Some("codex"),
        ));
        assert!(!agent_wait_identity_matches(
            &current,
            "term-2",
            Some("worker"),
            Some("codex"),
        ));
        assert!(!agent_wait_identity_matches(
            &current,
            "term-1",
            Some("replacement"),
            Some("codex"),
        ));
        assert!(!agent_wait_identity_matches(
            &current,
            "term-1",
            Some("worker"),
            Some("claude"),
        ));
    }

    #[test]
    fn m840_agent_wait_probe_only_translates_agent_disappearance() {
        let disappeared = agent_wait_probe_error(ErrorResponse {
            id: "wait".into(),
            error: ErrorBody {
                code: "agent_not_found".into(),
                message: "missing".into(),
            },
        })
        .unwrap();
        let disappeared: ErrorResponse = serde_json::from_str(&disappeared).unwrap();
        assert_eq!(disappeared.id, "wait");
        assert_eq!(disappeared.error.code, "agent_not_running");

        let unavailable = agent_wait_probe_error(ErrorResponse {
            id: "wait".into(),
            error: ErrorBody {
                code: "server_unavailable".into(),
                message: "timed out waiting for app response".into(),
            },
        })
        .unwrap();
        let unavailable: ErrorResponse = serde_json::from_str(&unavailable).unwrap();
        assert_eq!(unavailable.id, "wait");
        assert_eq!(unavailable.error.code, "server_unavailable");
    }

    #[test]
    fn m840_agent_release_only_matches_an_observed_requested_status() {
        use crate::api::schema::AgentStatus::{Blocked, Done, Idle, Working};

        assert_eq!(
            matching_release_status(&[Idle, Done], Some(Done), None),
            Some(Done)
        );
        assert_eq!(
            matching_release_status(&[Blocked], Some(Done), Some(Blocked)),
            Some(Blocked)
        );
        assert_eq!(matching_release_status(&[Working], Some(Done), None), None);
    }

    #[test]
    fn m811_matched_response_rejects_malformed_data_and_mismatched_kind() {
        for event in [
            serde_json::json!(null),
            serde_json::json!({"event": "pane.agent_status_changed", "data": {}}),
            serde_json::json!({
                "event": "pane.output_matched", "data": {
                    "pane_id": "p1", "workspace_id": "w1", "agent_status": "idle"
                }
            }),
        ] {
            let response: ErrorResponse =
                serde_json::from_str(&wait_matched_response("original", event).unwrap()).unwrap();
            assert_eq!(response.id, "original");
            assert_eq!(response.error.code, "internal_error");
        }
    }
}
