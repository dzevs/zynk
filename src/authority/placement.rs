use super::{
    native::Snapshot,
    principal::{place_process_in_tree, TreePlacement},
};
use crate::core::message::SendError;
use std::collections::BTreeMap;

#[derive(Clone, Debug, serde::Deserialize)]
pub(crate) struct ReportedRoot {
    pub pid: u32,
    pub user_id: u32,
    pub path: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) struct Candidate {
    pub index: usize,
    pub fact: Snapshot,
}

pub(crate) fn unverified() -> SendError {
    SendError {
        code: "sender_identity_unverified".into(),
        message: "the local caller, Rex block root or agent owner could not be proven".into(),
        context: None,
    }
}

pub(super) fn checked_tree(
    caller: Snapshot,
    root: Snapshot,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<TreePlacement, SendError> {
    let mut observations = BTreeMap::new();
    let mut stable = true;
    let mut last_parent = None;
    let placement = place_process_in_tree(caller.principal, root.principal, |pid| {
        let fact = inspect(pid);
        if let Some(fact) = fact {
            if fact.principal.pid != pid
                || observations
                    .insert(pid, fact)
                    .is_some_and(|first| first != fact)
            {
                stable = false;
            }
            last_parent = Some(fact.parent);
        } else {
            stable = false;
        }
        fact.map(|value| (value.parent, value.principal.start_time))
    });
    // A reparented intermediate can leave both endpoints unchanged. Reread
    // all observed links before treating the walk as evidence.
    if !stable
        || observations.get(&caller.principal.pid) != Some(&caller)
        || observations.get(&root.principal.pid) != Some(&root)
        || observations
            .into_iter()
            .any(|(pid, old)| inspect(pid) != Some(old))
        || placement == TreePlacement::Outside && !last_parent.is_some_and(|pid| pid <= 1)
    {
        return Err(unverified());
    }
    Ok(placement)
}

pub(crate) fn is_native_descendant(caller: Snapshot, root: Snapshot) -> bool {
    checked_tree(caller, root, super::native::snapshot).ok() == Some(TreePlacement::Inside)
}

pub(super) fn excludes_unproven_root(
    caller: Snapshot,
    root_pid: u32,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> bool {
    let mut seen = Vec::new();
    let mut next = caller.principal.pid;
    for _ in 0..64 {
        if next == root_pid {
            return false;
        }
        if next == 1 {
            return seen
                .into_iter()
                .all(|fact: Snapshot| inspect(fact.principal.pid) == Some(fact));
        }
        let Some(fact) = inspect(next).filter(|fact| fact.principal.pid == next) else {
            return false;
        };
        if (seen.is_empty() && fact != caller) || seen.contains(&fact) {
            return false;
        }
        seen.push(fact);
        next = fact.parent;
    }
    false
}

fn system_root_matches(
    root: Snapshot,
    reported: &ReportedRoot,
    server: Snapshot,
    image: Option<&str>,
    uid: u32,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> bool {
    if root.uid != 0
        || server.uid != uid
        || root.principal == server.principal
        || reported.pid != root.principal.pid
        || reported.user_id != 0
        || image.is_none()
        || reported.path.as_deref() != image
        || inspect(root.principal.pid) != Some(root)
        || inspect(server.principal.pid) != Some(server)
    {
        return false;
    }
    checked_tree(root, server, &mut inspect).ok() == Some(TreePlacement::Inside)
        && inspect(root.principal.pid) == Some(root)
        && inspect(server.principal.pid) == Some(server)
}

pub(crate) fn pin_root(
    reported: &ReportedRoot,
    server: Snapshot,
    uid: u32,
    allow_system_root: bool,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
    mut image: impl FnMut(u32) -> Option<String>,
) -> Result<Snapshot, SendError> {
    let root = inspect(reported.pid)
        .filter(|root| root.principal.pid == reported.pid && root.uid == reported.user_id)
        .ok_or_else(unverified)?;
    if uid == 0 || server.uid != uid || root.principal == server.principal {
        return Err(unverified());
    }
    if root.uid == uid {
        return (inspect(root.principal.pid) == Some(root))
            .then_some(root)
            .ok_or_else(unverified);
    }
    (allow_system_root
        && system_root_matches(
            root,
            reported,
            server,
            image(root.principal.pid).as_deref(),
            uid,
            inspect,
        ))
    .then_some(root)
    .ok_or_else(unverified)
}

pub(super) fn select_root(
    caller: Snapshot,
    roots: &[Candidate],
    uid: u32,
    mut inspect: impl FnMut(u32) -> Option<Snapshot>,
) -> Result<usize, SendError> {
    if uid == 0 || caller.uid != uid || inspect(caller.principal.pid) != Some(caller) {
        return Err(unverified());
    }
    let mut selected = None;
    for candidate in roots {
        let root = candidate.fact;
        let placed = checked_tree(caller, root, &mut inspect)?;
        if inspect(root.principal.pid) != Some(root)
            || inspect(caller.principal.pid) != Some(caller)
        {
            return Err(unverified());
        }
        match placed {
            TreePlacement::Inside => {
                if selected.replace(candidate.index).is_some() {
                    return Err(unverified());
                }
            }
            TreePlacement::Outside => (),
            _ => return Err(unverified()),
        }
    }
    selected.ok_or_else(|| SendError {
        code: "caller_outside_backend".into(),
        message: "the local caller has no matching live Rex terminal; a shared Codex daemon cannot identify its pane, run Codex with --no-daemon or without its shared daemon".into(),
        context: None,
    })
}
