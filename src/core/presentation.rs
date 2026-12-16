//! Ephemeral Rex presentation. These values carry no sender or input authority.
use super::{
    endpoint::valid_route_name,
    header::checked_named_reply_address,
    message::Party,
    selector::{block_uuid_hex, is_short_hex_id, matches_local_block, unique_suffix},
};
use crate::adapters::UnavailableTerminal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

pub(crate) const MAX_PANES: usize = 1024;
pub(crate) const MAX_FILTER: usize = 256;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanePresentation {
    pub block: String,
    pub label: Option<String>,
    pub suffix: Option<String>,
}

impl PanePresentation {
    pub(crate) fn valid_for(&self, block: &str) -> bool {
        self.block == block
            && valid_block(block)
            && self
                .label
                .as_ref()
                .is_none_or(|label| label.len() <= 256 && !label.chars().any(char::is_control))
            && self.suffix.as_deref().is_none_or(|suffix| {
                is_short_hex_id(suffix)
                    && block_uuid_hex(block).is_some_and(|hex| hex.ends_with(suffix))
            })
    }

    pub(crate) fn remote_token(
        &self,
        host: &str,
        name: &str,
        free: impl FnOnce(&str) -> bool,
    ) -> String {
        self.suffix
            .as_deref()
            .and_then(|suffix| checked_named_reply_address(name, suffix))
            .filter(|token| free(token))
            .unwrap_or_else(|| canonical(host, &self.block))
    }
}

pub(crate) fn canonical(host: &str, block: &str) -> String {
    format!("{host}/rex/{block}")
}

pub(crate) fn human_peer_token(
    name: &str,
    block: &str,
    proved: Option<&str>,
    cached: Option<&str>,
    free: impl Fn(&str) -> bool,
) -> Option<String> {
    if !valid_route_name(name) || name.eq_ignore_ascii_case("peer") {
        return None;
    }
    let hex = block_uuid_hex(block)?;
    let short = &hex[hex.len() - 6..];
    for suffix in [proved, cached, Some(short)].into_iter().flatten() {
        let token = format!("{name}::{suffix}");
        if free(&token) {
            return Some(token);
        }
    }
    None
}

fn valid_block(block: &str) -> bool {
    block.len() <= 128
        && block.strip_prefix("block:").is_some_and(|id| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        })
}

pub(crate) fn valid_filter(filter: Option<&[String]>) -> bool {
    filter.is_none_or(|blocks| {
        blocks.len() <= MAX_FILTER
            && !blocks.is_empty()
            && blocks.iter().all(|block| valid_block(block))
            && blocks.iter().collect::<HashSet<_>>().len() == blocks.len()
    })
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RosterPane {
    pub pane: PanePresentation,
    pub kind: String,
}

pub(crate) fn kind(party: &Party) -> &str {
    if party.identity_verification.as_deref() == Some("unverified") {
        "unverified"
    } else {
        party.agent.as_deref().unwrap_or("plain")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Roster {
    pub(crate) panes: Vec<RosterPane>,
    pub(crate) unavailable: Vec<UnavailableTerminal>,
}

impl Roster {
    pub(crate) fn from_topology(topology: crate::adapters::Topology) -> Self {
        let panes = topology
            .participants
            .into_iter()
            .filter_map(|party| {
                let kind = kind(&party).to_owned();
                Some(RosterPane {
                    pane: PanePresentation {
                        block: party.endpoint?,
                        label: None,
                        suffix: None,
                    },
                    kind,
                })
            })
            .collect();
        Self {
            panes,
            unavailable: topology.unavailable,
        }
    }

    pub(crate) fn valid_for(&self, host: &str, filter: Option<&[String]>) -> bool {
        if self.panes.len().saturating_add(self.unavailable.len()) > MAX_PANES {
            return false;
        }
        let mut seen = HashSet::new();
        let mut accepted = |block: &String| {
            seen.insert(block.clone()) && filter.is_none_or(|ids| ids.contains(block))
        };
        self.panes.iter().all(|row| {
            row.pane.valid_for(&row.pane.block)
                && matches!(
                    row.kind.as_str(),
                    "claude" | "codex" | "pi" | "agy" | "plain" | "unverified"
                )
                && accepted(&row.pane.block)
        }) && self.unavailable.iter().all(|row| {
            valid_block(&row.endpoint)
                && row.pane == canonical(host, &row.endpoint)
                && accepted(&row.endpoint)
        })
    }

    /// For a full peer roster, labels of all competing routes are known only
    /// when the target is the sole unavailable pane.
    pub(crate) fn sole_unavailable_suffix(&self) -> Option<String> {
        let [row] = self.unavailable.as_slice() else {
            return None;
        };
        unique_suffix(&row.endpoint, |token| {
            self.panes.iter().any(|other| {
                matches_local_block(
                    &other.pane.block,
                    other.pane.label.as_deref().unwrap_or(""),
                    token,
                )
            })
        })
    }
}

pub struct LocalRoster {
    pub(crate) roster: Roster,
    pub(crate) catalog_literals: Option<HashSet<String>>,
    pub(crate) live_shadows: HashSet<String>,
    pub(crate) unavailable: HashMap<String, UnavailablePane>,
}

pub(crate) struct UnavailablePane {
    pub(crate) suffix: Option<String>,
    pub(crate) kind: Option<&'static str>,
}

pub(crate) fn roster_section(
    name: &str,
    host: &str,
    roster: &Roster,
    token: impl Fn(&PanePresentation) -> String,
) -> Value {
    let panes: Vec<_> = roster
        .panes
        .iter()
        .map(|row| {
            json!({
                "host": host,
                "address": canonical(host, &row.pane.block),
                "kind": row.kind,
                "pane": token(&row.pane),
                "label": row.pane.label,
            })
        })
        .collect();
    let unavailable: Vec<_> = roster.unavailable.iter().map(|row| json!({
        "host": host, "address": row.pane, "pane": row.pane, "endpoint": row.endpoint, "reason": row.reason,
    })).collect();
    json!({"name": name, "panes": panes, "unavailable": unavailable})
}

#[cfg(test)]
#[test]
fn history_named_w2_peer_suffix_needs_the_competing_labels() {
    use crate::adapters::UnavailableReason;

    let block = "block:00000000-0000-0000-0000-000000afe7cc";
    let missing = |id: &str| UnavailableTerminal {
        endpoint: id.into(),
        pane: canonical("peer", id),
        reason: UnavailableReason::OwnerUnverified,
    };
    let mut roster = Roster {
        panes: vec![RosterPane {
            kind: "pi".into(),
            pane: PanePresentation {
                block: "block:00000000-0000-0000-0000-000000301fae".into(),
                label: Some("afe7cc".into()),
                suffix: Some("301fae".into()),
            },
        }],
        unavailable: vec![missing(block)],
    };
    assert_eq!(roster.sole_unavailable_suffix().as_deref(), Some("0afe7cc"));
    assert!(roster.valid_for("peer", None));
    roster.unavailable.push(missing("block:other"));
    assert!(roster.sole_unavailable_suffix().is_none());
}
