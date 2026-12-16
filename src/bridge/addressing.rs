//! Peer addressing is a selector, never a connect address.
use crate::core::{
    endpoint::{valid_peer_host_id, valid_route_name},
    message::SendError,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Qualifier<'a> {
    Peer,
    Name(&'a str),
    CanonicalHost(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Address<'a> {
    Local(&'a str),
    Remote {
        qualifier: Qualifier<'a>,
        selector: &'a str,
    },
}

pub fn parse<'a>(raw: &'a str, local_host: &str) -> Result<Address<'a>, SendError> {
    let mut parts = raw.splitn(3, '/');
    if let (Some(host), Some("rex"), Some(endpoint)) = (parts.next(), parts.next(), parts.next()) {
        if !endpoint.is_empty() && !endpoint.contains('/') {
            if host == local_host {
                return Ok(Address::Local(raw));
            }
            if valid_peer_host_id(host) {
                validate_selector(endpoint)?;
                return Ok(Address::Remote {
                    qualifier: Qualifier::CanonicalHost(host),
                    selector: raw,
                });
            }
        }
    }
    let Some((name, selector)) = raw.split_once("::") else {
        return Ok(Address::Local(raw));
    };
    let qualifier = if name.eq_ignore_ascii_case("peer") {
        Qualifier::Peer
    } else {
        Qualifier::Name(name)
    };
    qualified(name, qualifier, selector)
}

fn qualified<'a>(
    name: &str,
    qualifier: Qualifier<'a>,
    selector: &'a str,
) -> Result<Address<'a>, SendError> {
    if !valid_route_name(name) {
        return Err(error("invalid_params", "invalid qualified Rex selector"));
    }
    validate_selector(selector)?;
    Ok(Address::Remote {
        qualifier,
        selector,
    })
}

fn validate_selector(selector: &str) -> Result<(), SendError> {
    if selector.is_empty() || selector.len() > 4096 || selector.chars().any(char::is_control) {
        return Err(error("invalid_params", "invalid qualified Rex selector"));
    }
    Ok(())
}

fn error(code: &'static str, message: &'static str) -> SendError {
    SendError {
        code: code.into(),
        message: message.into(),
        context: None,
    }
}

pub fn check_literal_collision(
    address: Address<'_>,
    local_addresses: &[String],
) -> Result<(), SendError> {
    if matches!(
        address,
        Address::Remote {
            qualifier: Qualifier::Peer | Qualifier::Name(_),
            ..
        }
    ) {
        return reject_literal_collision(local_addresses);
    }
    Ok(())
}

pub(crate) fn reject_literal_collision(local_addresses: &[String]) -> Result<(), SendError> {
    if !local_addresses.is_empty() {
        let mut error = error("target_ambiguous", "qualified selector is also a literal local label; use a canonical host/rex/endpoint address");
        error.context = Some(
            serde_json::json!({"local_addresses":&local_addresses[..local_addresses.len().min(32)]}),
        );
        return Err(error);
    }
    Ok(())
}

pub struct Candidate<T> {
    pub host_id: String,
    pub registered_label: Option<String>,
    pub peer_instance: String,
    pub value: T,
}

/// Only a new submission can fall back to a configured name. Reconciliation
/// keeps the recorded canonical host even when its spelling is now an alias.
pub fn submission_qualifier<'a, T>(
    qualifier: Qualifier<'a>,
    holder: bool,
    live: &[Candidate<T>],
) -> Qualifier<'a> {
    if let Qualifier::CanonicalHost(host) = qualifier {
        if valid_route_name(host)
            && !host.eq_ignore_ascii_case("peer")
            && !live.iter().any(|route| route.host_id == host)
            && live.iter().any(|route| {
                route.peer_instance == host
                    || (holder && route.registered_label.as_deref() == Some(host))
            })
        {
            return Qualifier::Name(host);
        }
    }
    qualifier
}

pub fn select_channel<'a, T>(
    qualifier: Qualifier<'_>,
    holder: bool,
    known_link: bool,
    live: &'a [Candidate<T>],
) -> Result<&'a T, SendError> {
    let reserved = (matches!(qualifier, Qualifier::Peer) && holder)
        || matches!(qualifier, Qualifier::Name(name) if name.eq_ignore_ascii_case("peer"));
    let mut found = live.iter().filter(|candidate| {
        !reserved
            && match qualifier {
                Qualifier::Peer => !holder,
                Qualifier::CanonicalHost(id) => candidate.host_id == id,
                Qualifier::Name(name) => {
                    candidate.host_id == name
                        || candidate.peer_instance == name
                        || (holder && candidate.registered_label.as_deref() == Some(name))
                }
            }
    });
    let Some(first) = found.next() else {
        return Err(if known_link && !reserved {
            error(
                "backend_host_unreachable",
                "the known Rex link has no currently admitted channel",
            )
        } else {
            error(
                "backend_host_unregistered",
                "there is no registered label or admitted Rex channel for that selector",
            )
        });
    };
    if found.next().is_some() {
        return Err(error(
            "target_ambiguous",
            "more than one checked Rex channel matches",
        ));
    }
    Ok(&first.value)
}

#[cfg(test)]
mod tests;
