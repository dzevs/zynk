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
    let first = hint(0);
    checked.submit(&first, Some("pi"));
    tokio::time::advance(Duration::from_millis(1)).await;
    for n in 1..=MAX_PANES {
        checked.submit(&hint(n), Some("agy"));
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
            assert!(view.hint(&newest.block).is_none());
            assert!(view.kind(&newest.block).is_none());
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
    old.submit(&pane, Some("pi"));
    old.roster(&roster(&pane));
    assert_eq!(
        cache.view(&peer.host_id, |view| view.entries.len()),
        Some(0)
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
    assert!(cache.view(&peer.host_id, |_| ()).is_none());
    assert_eq!(cache.last_host().as_deref(), Some(peer.host_id.as_str()));
    let pending = cache.observe();
    cache.retire();
    assert!(pending.checked(&peer, &carrier).is_none());
    assert_eq!(cache.last_host().as_deref(), Some(peer.host_id.as_str()));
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
    assert!(checked.reserve_refresh());
    checked.roster(&Roster::default());
    assert_eq!(
        cache.view(&peer.host_id, |view| view.hint(&pane.block).is_some()),
        Some(false)
    );
}
