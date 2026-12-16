use super::*;

#[test]
fn m3_peer_addressing_local_and_canonical_take_precedence_and_peer_is_reserved() {
    assert_eq!(
        parse("block:terminal", "local").unwrap(),
        Address::Local("block:terminal")
    );
    assert_eq!(parse("pi", "local").unwrap(), Address::Local("pi"));
    let address = "local/rex/block:terminal";
    assert_eq!(parse(address, "local").unwrap(), Address::Local(address));
    let non_uuid = "mac/rex/block:terminal";
    assert_eq!(
        parse(non_uuid, "local").unwrap(),
        Address::Remote {
            qualifier: Qualifier::CanonicalHost("mac"),
            selector: non_uuid,
        }
    );
    let dash_host = "-host/rex/block:terminal";
    assert_eq!(
        parse(dash_host, "local").unwrap(),
        Address::Remote {
            qualifier: Qualifier::CanonicalHost("-host"),
            selector: dash_host,
        }
    );
    let host = "22222222-2222-4222-8222-222222222222";
    let remote = format!("{host}/rex/block:terminal");
    assert_eq!(
        parse(&remote, "local").unwrap(),
        Address::Remote {
            qualifier: Qualifier::CanonicalHost(host),
            selector: &remote
        }
    );
    assert_eq!(
        parse("macmini::pi", "local").unwrap(),
        Address::Remote {
            qualifier: Qualifier::Name("macmini"),
            selector: "pi"
        }
    );
    assert_eq!(
        parse("PeEr::team::pi", "local").unwrap(),
        Address::Remote {
            qualifier: Qualifier::Peer,
            selector: "team::pi"
        }
    );
    assert!(parse("peer::", "local").is_err());
    assert!(parse("::pi", "local").is_err());
}

#[test]
fn crosshost_canonical_host_wins_over_another_peers_instance_name() {
    let Address::Remote { qualifier, .. } = parse("mac/rex/block:X", "local").unwrap() else {
        panic!("remote Rex path");
    };
    let routes = [
        Candidate {
            host_id: "actual-peer".into(),
            registered_label: None,
            peer_instance: "mac".into(),
            value: "alias",
        },
        Candidate {
            host_id: "mac".into(),
            registered_label: None,
            peer_instance: "other-store".into(),
            value: "canonical",
        },
    ];
    assert_eq!(
        *select_channel(qualifier, false, true, &routes).unwrap(),
        "canonical"
    );
    assert_eq!(
        select_channel(qualifier, false, false, &routes[..1])
            .unwrap_err()
            .code,
        "backend_host_unregistered",
        "a strict canonical lookup cannot select the alias, including for Query"
    );
}

#[test]
fn crosshost_named_selectors_are_distinct_from_canonical_rex_paths() {
    let block = "block:00000000-0000-4000-8000-000000301fae";
    for (local, peer) in [("mac-host", "void"), ("void-host", "macmini")] {
        for selector in ["301fae", block] {
            let named = Address::Remote {
                qualifier: Qualifier::Name(peer),
                selector,
            };
            assert_eq!(parse(&format!("{peer}::{selector}"), local).unwrap(), named);
            let path = format!("{peer}/rex/{selector}");
            let Address::Remote {
                qualifier,
                selector: rex_path,
            } = parse(&path, local).unwrap()
            else {
                panic!("a Rex path is remote");
            };
            assert_eq!(rex_path, path);
            assert_eq!(qualifier, Qualifier::CanonicalHost(peer));
            let holder_route = Candidate {
                host_id: "remote-host".into(),
                registered_label: Some(peer.into()),
                peer_instance: "other-store".into(),
                value: (),
            };
            let attached_route = Candidate {
                host_id: "remote-host".into(),
                registered_label: None,
                peer_instance: peer.into(),
                value: (),
            };
            for (holder, route) in [(true, holder_route), (false, attached_route)] {
                let routes = [route];
                assert!(select_channel(Qualifier::Name(peer), holder, true, &routes).is_ok());
                assert_eq!(
                    select_channel(qualifier, holder, false, &routes)
                        .unwrap_err()
                        .code,
                    "backend_host_unregistered"
                );
            }
        }
    }
    assert!(parse("void/rex/bad\nselector", "mac-host").is_err());
}

#[test]
fn crosshost_uuid_named_instance_requires_explicit_qualification() {
    let name = "22222222-2222-4222-8222-222222222222";
    let route = [Candidate {
        host_id: "actual-peer".into(),
        registered_label: Some("peer".into()),
        peer_instance: name.into(),
        value: (),
    }];
    assert!(select_channel(Qualifier::Name(name), true, true, &route).is_ok());
    for canonical in [name, "peer"] {
        assert_eq!(
            select_channel(Qualifier::CanonicalHost(canonical), true, false, &route)
                .unwrap_err()
                .code,
            "backend_host_unregistered"
        );
    }
}

#[test]
fn m3_peer_addressing_literal_collision_is_explicit_and_labels_never_fall_through() {
    let address = parse("peer::pi", "local").unwrap();
    let locals = vec!["local/rex/block:literal".to_owned()];
    let refused = check_literal_collision(address, &locals).unwrap_err();
    assert_eq!(refused.code, "target_ambiguous");
    assert_eq!(
        refused.context.unwrap()["local_addresses"],
        serde_json::json!(locals)
    );
    assert!(check_literal_collision(parse(&locals[0], "local").unwrap(), &locals).is_ok());
    let route = [Candidate {
        host_id: "remote".into(),
        registered_label: Some("peer".into()),
        peer_instance: "PeEr".into(),
        value: 7,
    }];
    assert!(select_channel(Qualifier::Peer, true, true, &route).is_err());
    let reserved = select_channel(Qualifier::Name("PEER"), true, true, &route).unwrap_err();
    assert_eq!(reserved.code, "backend_host_unregistered");
    assert_eq!(
        *select_channel(Qualifier::CanonicalHost("remote"), true, true, &route).unwrap(),
        7
    );
}

#[test]
fn m3_peer_addressing_label_less_peer_distinguishes_no_link_single_and_ambiguous() {
    assert_eq!(
        select_channel::<()>(Qualifier::Peer, false, false, &[])
            .unwrap_err()
            .code,
        "backend_host_unregistered"
    );
    assert_eq!(
        select_channel::<()>(Qualifier::Peer, false, true, &[])
            .unwrap_err()
            .code,
        "backend_host_unreachable"
    );
    let routes = [
        Candidate {
            host_id: "remote".into(),
            registered_label: None,
            peer_instance: "void".into(),
            value: 1,
        },
        Candidate {
            host_id: "other".into(),
            registered_label: None,
            peer_instance: "other-store".into(),
            value: 2,
        },
    ];
    assert_eq!(
        *select_channel(Qualifier::Peer, false, true, &routes[..1]).unwrap(),
        1
    );
    assert_eq!(
        select_channel(Qualifier::Peer, false, true, &routes)
            .unwrap_err()
            .code,
        "target_ambiguous"
    );
    assert_eq!(
        *select_channel(Qualifier::Name("other"), false, true, &routes).unwrap(),
        2
    );
}

#[test]
fn crosshost_named_channel_accepts_peer_instance_and_holder_label() {
    let routes = [Candidate {
        host_id: "holder-id".into(),
        registered_label: Some("macmini".into()),
        peer_instance: "mac-store".into(),
        value: 7,
    }];
    assert_eq!(
        *select_channel(Qualifier::Name("mac-store"), true, true, &routes).unwrap(),
        7
    );
    assert_eq!(
        *select_channel(Qualifier::Name("macmini"), true, true, &routes).unwrap(),
        7
    );
    assert_eq!(
        *select_channel(Qualifier::Name("mac-store"), false, true, &routes).unwrap(),
        7
    );
    let unknown = select_channel(Qualifier::Name("missing"), false, false, &routes).unwrap_err();
    assert_eq!(unknown.code, "backend_host_unregistered");
}
