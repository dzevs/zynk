use super::wire::{id, text, unavailable, Server};
use crate::core::{
    message::SendError,
    presentation::{PanePresentation, MAX_PANES},
    selector::{block_uuid_hex, matches_local_block},
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const TERMINAL: &str = "com.superlogical.terminal";
const MAX_ITEMS: usize = MAX_PANES;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub session: String,
    pub block: String,
    pub label: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Catalog {
    pub server: Server,
    routes: Vec<Route>,
    sessions: BTreeMap<String, String>,
}

type RoutesBySession = BTreeMap<String, Vec<Route>>;

fn incomplete() -> SendError {
    unavailable("Rex did not supply one complete unambiguous local terminal inventory")
}

fn page<'a, T: Deserialize<'a>>(value: &'a Value, field: &str) -> Result<Vec<T>, SendError> {
    let rows = value.get(field).ok_or_else(incomplete)?;
    if let Some(items) = rows.as_array() {
        if items.len() > MAX_ITEMS {
            return Err(incomplete());
        }
    }
    // API31 sends explicit null, as well as an empty array, for an empty list.
    // A missing member does not prove that the list is empty.
    Option::<Vec<T>>::deserialize(rows)
        .map(Option::unwrap_or_default)
        .map_err(|_| incomplete())
}

#[derive(Deserialize)]
struct Session {
    session_id: String,
    label: String,
}

pub(in crate::adapters) fn sessions(value: &Value) -> Result<BTreeMap<String, String>, SendError> {
    let mut out = BTreeMap::new();
    for row in page::<Session>(value, "sessions")? {
        if !row.session_id.starts_with("session:")
            || !id(&row.session_id)
            || !text(&row.label, 256)
            || out.insert(row.session_id, row.label).is_some()
        {
            return Err(incomplete());
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
struct Block {
    block_id: Option<String>,
    creator_name: Option<String>,
    host_id: Option<String>,
    label: String,
}

pub(in crate::adapters) fn blocks(
    value: &Value,
    session: &str,
    host: &str,
) -> Result<Vec<Route>, SendError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in page::<Block>(value, "blocks")? {
        let creator = row.creator_name.as_deref().ok_or_else(incomplete)?;
        let block = row
            .block_id
            .filter(|id_| id_.starts_with("block:") && id(id_))
            .ok_or_else(incomplete)?;
        if !seen.insert(block.clone()) || !text(&row.label, 256) {
            return Err(incomplete());
        }
        if creator != TERMINAL || row.host_id.as_deref().ok_or_else(incomplete)? != host {
            continue;
        }
        out.push(Route {
            session: session.to_owned(),
            block,
            label: row.label,
        });
    }
    out.sort_by(|a, b| a.block.cmp(&b.block));
    Ok(out)
}

impl Catalog {
    #[cfg(test)]
    pub(crate) fn fixture(server: Server, routes: Vec<Route>) -> Self {
        Self {
            server,
            routes,
            sessions: BTreeMap::new(),
        }
    }

    pub(in crate::adapters) fn complete(
        server: Server,
        sessions: BTreeMap<String, String>,
        pages: RoutesBySession,
    ) -> Result<Self, SendError> {
        if sessions.len() != server.session_count || pages.keys().ne(sessions.keys()) {
            return Err(incomplete());
        }
        let mut seen = BTreeSet::new();
        let mut routes = Vec::new();
        for (session, page) in pages {
            for route in page {
                if route.session != session
                    || !seen.insert(route.block.clone())
                    || routes.len() >= MAX_ITEMS
                {
                    return Err(incomplete());
                }
                routes.push(route);
            }
        }
        Ok(Self {
            server,
            routes,
            sessions,
        })
    }

    pub(crate) fn routes(&self) -> &[Route] {
        &self.routes
    }

    pub(crate) fn presentation(&self, route: &Route) -> PanePresentation {
        let suffix = block_uuid_hex(&route.block).and_then(|hex| {
            (6..=hex.len())
                .map(|len| &hex[hex.len() - len..])
                .find(|token| {
                    !self.routes.iter().any(|other| {
                        other.block != route.block
                            && matches_local_block(&other.block, &other.label, token)
                    })
                })
                .map(str::to_owned)
        });
        PanePresentation {
            block: route.block.clone(),
            label: (!route.label.is_empty()).then(|| route.label.clone()),
            suffix,
        }
    }

    pub(crate) fn session_label(&self, session_id: &str) -> &str {
        self.sessions
            .get(session_id)
            .map(String::as_str)
            .unwrap_or("")
    }
}

#[cfg(test)]
#[test]
fn presentation_d3_catalog_checks_uuid_suffixes_and_literal_labels_together() {
    let route = |block: &str, label: &str| Route {
        session: "session:fixture".into(),
        block: block.into(),
        label: label.into(),
    };
    let source = route("block:00000000-0000-0000-0000-111111abcdef", "reviewer");
    let other = route("block:00000000-0000-0000-0000-222222abcdef", "1abcdef");
    let catalog = Catalog::fixture(
        Server {
            epoch: super::wire::Epoch {
                host_id: "host".into(),
                instance_id: "instance".into(),
            },
            pid: 1,
            socket: "/unpolled".into(),
            session_count: 1,
        },
        vec![source.clone(), other.clone()],
    );
    assert!(matches_local_block(&other.block, &other.label, "abcdef"));
    assert!(matches_local_block(&other.block, &other.label, "1abcdef"));
    let view = catalog.presentation(&source);
    assert_eq!(view.suffix.as_deref(), Some("11abcdef"));
    assert!(matches_local_block(
        &source.block,
        &source.label,
        "11abcdef"
    ));
    assert!(!matches_local_block(&other.block, &other.label, "11abcdef"));
}
