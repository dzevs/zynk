use super::*;
use crate::core::presentation::RosterPane;

fn peer() -> Scope {
    Scope {
        host_id: "peer-host".into(),
        rex_instance_id: "rex-a".into(),
        zynk_instance_id: "peer".into(),
    }
}

fn carrier() -> CarrierIds {
    CarrierIds {
        session: "session:a".into(),
        dial: "block:a".into(),
        listen: "block:b".into(),
        owner: "client:a".into(),
    }
}

fn hint(n: usize) -> PanePresentation {
    PanePresentation {
        block: format!("block:00000000-0000-0000-0000-{n:012x}"),
        label: Some(format!("label {n}")),
        suffix: Some(format!("{n:06x}")),
    }
}

fn roster(pane: &PanePresentation) -> Roster {
    Roster {
        panes: vec![RosterPane {
            pane: pane.clone(),
            kind: "pi".into(),
        }],
        unavailable: vec![],
    }
}

#[tokio::test(start_paused = true)]
async fn history_named_h1_capacity_and_exact_expiry() {
    let cache = PresentationCache::default();
    let peer = peer();
    let checked = cache.observe().checked(&peer, &carrier()).unwrap();
    let first = hint(MAX_PANES + 7);
    checked.submit(&first, Some("pi"));
    tokio::time::advance(Duration::from_millis(1)).await;
    let later = cache.observe().checked(&peer, &carrier()).unwrap();
    for n in 1..=MAX_PANES {
        later.submit(&hint(n), Some("agy"));
    }
    let newest = hint(MAX_PANES);
    cache
        .view(&peer.host_id, |view| {
            assert_eq!(view.entries.len(), MAX_PANES);
            assert!(view.hint(&first.block).is_none());
            assert_eq!(view.hint(&newest.block).unwrap().label, newest.label);
            assert_eq!(view.kind(&newest.block), Some("agy"));
        })
        .unwrap();
    tokio::time::advance(TTL).await;
    cache
        .view(&peer.host_id, |view| {
            assert_eq!(view.hint(&newest.block).unwrap().label, newest.label);
            assert_eq!(view.kind(&newest.block), Some("agy"));
            assert!(view.known_suffix(&newest.block).is_none());
        })
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn history_named_h1_retired_carrier_and_peer_results_cannot_refill_the_cache() {
    let cache = PresentationCache::default();
    let mut peer = peer();
    assert!(cache.last_host().is_none());
    let mut carrier = carrier();
    let pane = hint(1);
    let old = cache.observe().checked(&peer, &carrier).unwrap();
    old.submit(&pane, Some("pi"));
    let pending = cache.observe();
    let first_carrier = carrier.clone();
    carrier.owner = "client:b".into();
    let new = cache.observe().checked(&peer, &carrier).unwrap();
    assert!(pending.checked(&peer, &first_carrier).is_none());
    let mut superseded = pane.clone();
    superseded.label = Some("retired carrier".into());
    old.submit(&superseded, Some("agy"));
    old.roster(&roster(&superseded));
    assert_eq!(
        cache.view(&peer.host_id, |view| view
            .hint(&pane.block)
            .unwrap()
            .label
            .clone()),
        Some(pane.label.clone())
    );

    new.submit(&pane, Some("pi"));
    peer.rex_instance_id = "rex-b".into();
    let restarted = cache.observe().checked(&peer, &carrier).unwrap();
    new.submit(&pane, Some("pi"));
    assert_eq!(
        cache.view(&peer.host_id, |view| view.entries.len()),
        Some(0)
    );
    restarted.submit(&pane, Some("pi"));
    cache.observe().failed();
    assert_eq!(
        cache.view(&peer.host_id, |view| {
            assert!(view.known_suffix(&pane.block).is_none());
            view.hint(&pane.block).unwrap().label.clone()
        }),
        Some(pane.label.clone())
    );
    assert_eq!(cache.last_host().as_deref(), Some(peer.host_id.as_str()));
    let pending = cache.observe();
    cache.retire();
    assert!(pending.checked(&peer, &carrier).is_none());
    assert_eq!(cache.last_host().as_deref(), Some(peer.host_id.as_str()));
    assert_eq!(
        cache.view(&peer.host_id, |view| view
            .kind(&pane.block)
            .map(str::to_owned)),
        Some(Some("pi".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn v8_available_rows_replace_labels_and_unavailable_rows_keep_their_last_kind() {
    use crate::adapters::{UnavailableReason, UnavailableTerminal};

    let cache = PresentationCache::default();
    let scope = peer();
    let carrier = carrier();
    let first = hint(1);
    let dropped = hint(2);
    let never_seen = hint(3);
    let checked = cache.observe().checked(&scope, &carrier).unwrap();
    checked.submit(&first, Some("agy"));
    checked.submit(&dropped, Some("pi"));
    tokio::time::advance(TTL).await;

    let unavailable = |pane: &PanePresentation| UnavailableTerminal {
        pane: format!("{}/rex/{}", scope.host_id, pane.block),
        endpoint: pane.block.clone(),
        reason: UnavailableReason::NoLiveProcess,
    };
    let checked = cache.observe().checked(&scope, &carrier).unwrap();
    checked.roster(&Roster {
        panes: Vec::new(),
        unavailable: vec![unavailable(&first), unavailable(&never_seen)],
    });
    cache
        .view(&scope.host_id, |view| {
            assert_eq!(view.kind(&first.block), Some("agy"));
            assert_eq!(view.hint(&first.block).unwrap().label, first.label);
            assert!(view.kind(&never_seen.block).is_none());
            assert!(view.hint(&dropped.block).is_none());
        })
        .unwrap();

    let renamed = PanePresentation {
        label: None,
        ..first.clone()
    };
    cache
        .observe()
        .checked(&scope, &carrier)
        .unwrap()
        .roster(&roster(&renamed));
    cache
        .view(&scope.host_id, |view| {
            assert_eq!(view.hint(&first.block).unwrap().label, None);
            assert_eq!(view.kind(&first.block), Some("pi"));
        })
        .unwrap();
    cache
        .observe()
        .checked(&scope, &carrier)
        .unwrap()
        .roster(&Roster::default());
    assert_eq!(
        cache.view(&scope.host_id, |view| view.hint(&first.block).is_none()),
        Some(true)
    );
}

#[tokio::test]
async fn v8_older_checked_roster_cannot_prune_a_newer_hint_or_restore_a_gone_block() {
    let cache = PresentationCache::default();
    let scope = peer();
    let carrier = carrier();
    let older = cache.observe().checked(&scope, &carrier).unwrap();
    let pane = hint(1);
    cache
        .observe()
        .checked(&scope, &carrier)
        .unwrap()
        .submit(&pane, Some("agy"));
    older.roster(&Roster::default());
    assert_eq!(
        cache.view(&scope.host_id, |view| view
            .kind(&pane.block)
            .map(str::to_owned)),
        Some(Some("agy".into()))
    );

    cache
        .observe()
        .checked(&scope, &carrier)
        .unwrap()
        .roster(&Roster::default());
    older.submit(&pane, Some("pi"));
    assert_eq!(
        cache.view(&scope.host_id, |view| view.hint(&pane.block).is_none()),
        Some(true)
    );
}

#[tokio::test(start_paused = true)]
async fn history_named_h1_roster_refresh_requires_recent_demand_and_keeps_its_rate_limit() {
    let cache = PresentationCache::default();
    let peer = peer();
    let checked = cache.observe().checked(&peer, &carrier()).unwrap();
    assert!(!checked.reserve_refresh());
    cache.demand();
    assert!(checked.reserve_refresh());
    assert!(!checked.reserve_refresh());
    tokio::time::advance(REFRESH_INTERVAL - Duration::from_millis(1)).await;
    assert!(!checked.reserve_refresh());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(checked.reserve_refresh());
    let pane = hint(1);
    checked.roster(&roster(&pane));
    assert_eq!(
        cache.view(&peer.host_id, |view| view.hint(&pane.block).is_some()),
        Some(true)
    );
    tokio::time::advance(DEMAND_WINDOW - REFRESH_INTERVAL).await;
    assert!(!checked.reserve_refresh());
    cache.demand();
    let checked = cache.observe().checked(&peer, &carrier()).unwrap();
    assert!(checked.reserve_refresh());
    checked.roster(&Roster::default());
    assert_eq!(
        cache.view(&peer.host_id, |view| view.hint(&pane.block).is_some()),
        Some(false)
    );
}
