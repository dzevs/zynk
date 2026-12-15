#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcessPrincipal {
    pub pid: u32,
    pub start_time: u64,
}

/// Where a caller sits relative to a pane's process tree (ADR 0014).
///
/// Every variant but `Inside` is a refusal; they are kept apart so the F4
/// message can say WHY, which is the difference between "you are in the wrong
/// pane" and "the pane you named is gone".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TreePlacement {
    /// The caller is the pane's root process or a descendant of it, and both
    /// principals still hold the start times they were captured with.
    Inside,
    /// The pid the caller connected with is gone, or now belongs to a different
    /// process: nothing found at that pid can be attributed to the connection.
    CallerReplaced,
    /// The pane's root process is gone from `/proc`. No caller can be inside a
    /// tree whose root no longer exists.
    PaneRootGone,
    /// The pane's root pid is alive but holds a different process than the one
    /// the pane started: the pid was reused.
    PaneRootReplaced,
    /// A real, live process, outside this pane's tree.
    Outside,
}

/// The longest ancestry chain `process_is_descendant_of` walks before giving up.
/// A pane's own tree is a handful of hops (shell -> agent -> hook -> python), so
/// the bound only exists so a `/proc` cycle or a pathological tree cannot spin.
pub(crate) const MAX_ANCESTRY_HOPS: usize = 64;

/// Place `caller` relative to the tree rooted at `pane_root`, following
/// `ancestry_of` upward from the caller.
///
/// Both ends are PRINCIPALS, not pids (ADR 0014, ARCH-E8-ADR14-PID-REUSE-001).
/// The pane's root must still be the process the pane started, and the caller's
/// pid must still hold the process that connected; a pid whose start time no
/// longer matches has changed hands and is refused, as is a pane root that has
/// been reaped. Only then is the ancestry walked.
///
/// The walk stops at PID 1 (init), at an unreadable process, at a self-parent,
/// and after `MAX_ANCESTRY_HOPS`; every stop is a refusal, so it fails closed.
/// Each hop's parent link is maintained by the kernel — a process whose parent
/// exits is reparented, so a `ppid` never points at a reaped pid — which is what
/// makes the pinned endpoints enough. The lookup is injected rather than called
/// directly so the rule can be unit-tested against a synthetic process table.
pub(crate) fn place_process_in_tree(
    caller: ProcessPrincipal,
    pane_root: ProcessPrincipal,
    mut ancestry_of: impl FnMut(u32) -> Option<(u32, u64)>,
) -> TreePlacement {
    if caller.pid == 0 || pane_root.pid == 0 {
        return TreePlacement::Outside;
    }

    // The pane's root has to still BE the process the pane started. Without this
    // an unrelated process that inherited a reaped pane root's pid would carry
    // the pane's whole subtree of trust with it.
    match ancestry_of(pane_root.pid) {
        None => return TreePlacement::PaneRootGone,
        Some((_, start_time)) if start_time != pane_root.start_time => {
            return TreePlacement::PaneRootReplaced
        }
        Some(_) => {}
    }

    // And the pid the kernel reported at accept has to still hold that peer.
    match ancestry_of(caller.pid) {
        None => return TreePlacement::CallerReplaced,
        Some((_, start_time)) if start_time != caller.start_time => {
            return TreePlacement::CallerReplaced
        }
        Some(_) => {}
    }

    let mut current = caller.pid;
    for _ in 0..MAX_ANCESTRY_HOPS {
        if current == pane_root.pid {
            return TreePlacement::Inside;
        }
        // PID 1 has no parent inside any pane: a process reparented to init has
        // left the tree it was spawned in and can no longer be placed.
        if current <= 1 {
            return TreePlacement::Outside;
        }
        match ancestry_of(current) {
            Some((parent, _)) if parent != current => current = parent,
            _ => return TreePlacement::Outside,
        }
    }
    TreePlacement::Outside
}
