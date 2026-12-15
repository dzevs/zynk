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
    let remote = "mac/rex/block:terminal";
    assert_eq!(
        parse(remote, "local").unwrap(),
        Address::Remote {
            qualifier: Qualifier::CanonicalHost("mac"),
            selector: remote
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
            value: 1,
        },
        Candidate {
            host_id: "other".into(),
            registered_label: None,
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
