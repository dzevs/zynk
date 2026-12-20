use super::*;
use serde_json::{json, Value};

const SESSION: &str = "session:00000000-0000-0000-0000-000000000001";
const DIAL: &str = "block:00000000-0000-0000-0000-000000000001";
const LISTEN: &str = "block:00000000-0000-0000-0000-000000000002";
const OWNER: &str = "client:00000000-0000-0000-0000-000000000001";
const A_OUT: &str = "/fixture-a/out.sock";
const A_IN: &str = "/fixture-a/in.sock";
const B_OUT: &str = "/fixture-b/out.sock";
const B_IN: &str = "/fixture-b/in.sock";

fn paths() -> PairPaths {
    PairPaths {
        dial_listen: A_OUT.into(),
        dial_target: B_IN.into(),
        reverse_listen: B_OUT.into(),
        reverse_target: A_IN.into(),
    }
}

fn inventory() -> Value {
    json!({"forwards":[
        {"session_id":SESSION,"block_id":DIAL,"state":"active","direction":"local",
         "client":OWNER,"listen":A_OUT,"connect":B_IN,"connections":0},
        {"session_id":SESSION,"block_id":LISTEN,"state":"active","direction":"remote",
         "client":OWNER,"listen":B_OUT,"connect":A_IN,"connections":0},
    ]})
}

fn blocks() -> Value {
    json!({"blocks":[
        {"block_id":DIAL,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.dial","owner":OWNER},
        {"block_id":LISTEN,"creator_name":"com.superlogical.tunnel","flavor":"com.superlogical.tunnel.listen","owner":OWNER},
    ]})
}

fn clients(state: &str) -> Clients {
    serde_json::from_value(json!({"clients":[{"client_id":OWNER,"connection_state":state}]}))
        .unwrap()
}

fn dial() -> TunnelInfo {
    serde_json::from_value(json!({"flavor":"dial","target":B_IN,"client_address":A_OUT,"last_owner":OWNER,"connections":0})).unwrap()
}

fn reverse() -> TunnelInfo {
    serde_json::from_value(json!({"flavor":"listen","address":B_OUT,"client_target":A_IN,"last_owner":OWNER,"connections":0})).unwrap()
}

#[test]
fn m3_carrier_lifecycle_will_not_create_over_an_unowned_or_orphaned_pair() {
    let fresh: Inventory = serde_json::from_value(json!({"forwards":[]})).unwrap();
    assert!(fresh.require_cold_pair(&paths()).is_ok());
    let raw = inventory();
    let active: Inventory = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(
        active.require_cold_pair(&paths()).unwrap_err().code,
        "backend_host_unreachable"
    );
    let mut old = raw;
    old["forwards"][0]["state"] = "orphaned".into();
    old["forwards"][0]["client"] = Value::Null;
    old["forwards"][1]["state"] = "orphaned".into();
    old["forwards"][1]["client"] = Value::Null;
    assert!(
        serde_json::from_value::<Inventory>(old)
            .unwrap()
            .require_cold_pair(&paths())
            .is_err(),
        "a cold start cannot adopt an old forward by a matching path or UI label"
    );
}

#[test]
fn m3_carrier_facts_requires_unique_active_pair_and_exact_owned_session() {
    let raw = inventory();
    let good: Inventory = serde_json::from_value(raw.clone()).unwrap();
    let pair = good.select(&paths(), Some(SESSION)).unwrap();
    assert_eq!(
        pair.ids(),
        &CarrierIds {
            session: SESSION.into(),
            dial: DIAL.into(),
            listen: LISTEN.into(),
            owner: OWNER.into()
        }
    );
    assert!(good.select(&paths(), Some("session:unowned")).is_err());
    for field in ["client", "state", "connect"] {
        let mut bad = raw.clone();
        bad["forwards"][1][field] = "other".into();
        let parsed: Inventory = serde_json::from_value(bad).unwrap();
        assert_eq!(
            parsed.select(&paths(), None).unwrap_err().code,
            "backend_host_unreachable"
        );
    }
    let mut dup = raw;
    let foreign = dup["forwards"][0].clone();
    dup["forwards"].as_array_mut().unwrap().push(foreign);
    assert!(serde_json::from_value::<Inventory>(dup)
        .unwrap()
        .select(&paths(), None)
        .is_err());
}

#[test]
fn m3_carrier_facts_current_owner_and_client_state_must_match_both_tunnel_readbacks() {
    let inv: Inventory = serde_json::from_value(inventory()).unwrap();
    let original = blocks();
    let check = |json: Value, client: &Clients, dial: &TunnelInfo, reverse: &TunnelInfo| {
        inv.select(&paths(), None).unwrap().confirm(
            &serde_json::from_value(json).unwrap(),
            client,
            dial,
            reverse,
        )
    };
    let active = clients("connected");
    assert!(check(original.clone(), &active, &dial(), &reverse()).is_ok());
    assert!(check(original.clone(), &clients("lost"), &dial(), &reverse()).is_err());
    let mut wrong_owner = original.clone();
    wrong_owner["blocks"][0]["owner"] = serde_json::Value::Null;
    assert!(
        check(wrong_owner, &active, &dial(), &reverse()).is_err(),
        "last_owner retained in tunnel.info cannot grant current custody"
    );
    let mut swapped = reverse();
    swapped.client_target = Some("/different-owner/in.sock".into());
    assert!(check(original, &active, &dial(), &swapped).is_err());
}

#[test]
fn m3_carrier_readback_refuses_rotation_during_observation() {
    let stamp = ServerStamp {
        host_id: "mac-host".into(),
        instance_id: "rex-run".into(),
        pid: 200,
        api: ApiRange {
            api_revision: 31,
            api_min_revision: 0,
        },
    };
    let raw = inventory();
    let select = |raw: Value| {
        serde_json::from_value::<Inventory>(raw)
            .unwrap()
            .select(&paths(), Some(SESSION))
            .unwrap()
    };
    let pair = select(raw.clone());
    let ids = pair.ids().clone();
    assert_eq!(
        confirm_unchanged(&stamp, &stamp, ids.clone(), &pair).unwrap(),
        ids,
    );
    let rotated = ServerStamp {
        instance_id: "new-rex-run".into(),
        ..stamp.clone()
    };
    assert_eq!(
        confirm_unchanged(&stamp, &rotated, ids.clone(), &pair)
            .unwrap_err()
            .code,
        "backend_host_unreachable",
    );
    let mut changed = raw;
    changed["forwards"][0]["client"] = "different-owner".into();
    changed["forwards"][1]["client"] = "different-owner".into();
    assert_eq!(
        confirm_unchanged(&stamp, &stamp, ids, &select(changed))
            .unwrap_err()
            .code,
        "backend_host_unreachable",
    );
}

#[test]
fn m3_carrier_registry_only_issues_an_exact_reported_label() {
    let value = json!({"hosts":[{"from":"home","held":false,"host":{"label":"macmini"}}],
        "warnings":[]});
    let registry: Registry = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(registry.exact("macmini").unwrap().as_str(), "macmini");
    for bad in [
        "missing",
        "MACMINI",
        "ssh://macmini",
        "unix:///fixture.sock",
    ] {
        assert_eq!(
            registry.exact(bad).unwrap_err().code,
            "backend_host_unregistered"
        );
    }
    let mut held = value.clone();
    held["hosts"][0]["held"] = true.into();
    assert_eq!(
        serde_json::from_value::<Registry>(held)
            .unwrap()
            .exact("macmini")
            .unwrap_err()
            .code,
        "backend_host_unreachable"
    );
    let mut partial = value;
    partial["warnings"] = json!(["partial home"]);
    assert_eq!(
        serde_json::from_value::<Registry>(partial)
            .unwrap()
            .exact("macmini")
            .unwrap_err()
            .code,
        "backend_host_unreachable",
        "partial list cannot establish definite absence or reachability"
    );
}

#[test]
fn m3_carrier_registry_reachability_needs_its_exact_row_not_just_a_successful_command() {
    let label = RegisteredLabel("macmini".into());
    let output = |label, status, detail| {
        serde_json::from_value::<Reachability>(
            json!({"hosts":[{"label":label,"status":status,"detail":detail}]}),
        )
        .unwrap()
    };
    assert!(output("macmini", "reachable", None::<&str>)
        .require(&label)
        .is_ok());
    assert!(output("macmini", "down", None::<&str>)
        .require(&label)
        .is_err());
    assert!(output("other", "reachable", None::<&str>)
        .require(&label)
        .is_err());
    assert!(output("macmini", "reachable", Some("identity mismatch"))
        .require(&label)
        .is_err());
}
