use super::rex::{
    catalog::{blocks, sessions, Catalog},
    wire::{cli_version, server},
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[test]
fn m2_rex_bracketed_paste_mode_uses_the_pinned_record_shape() {
    use super::rex::wire::paste_mode;
    let on = json!({"name":"bracketed_paste","number":2004,"set":true});
    let off = json!({"name":"bracketed_paste","number":2004,"set":false});
    assert_eq!(
        paste_mode(&json!({"screen":"alternate","modes":[on]})).ok(),
        Some(true)
    );
    assert_eq!(
        paste_mode(&json!({"screen":"primary","modes":[off]})).ok(),
        Some(false)
    );
    assert!(paste_mode(&json!({"modes":[on,off]})).is_err());
    assert!(paste_mode(&json!({"bracketed_paste":true})).is_err());
}

fn status() -> Value {
    json!({"host_id":"home", "instance_id":"run-a", "pid":100, "api_revision":31,
        "session_count":1, "listeners":[{"transport":"unix", "endpoint":"unix:///rex.sock",
        "addresses":["/rex.sock"], "admission":"peer_credentials", "primary":true}]})
}

fn who() -> Value {
    // The connection PID is the short-lived CLI, not the server or zynk caller.
    json!({"account":"me", "principal":{"kind":"peer","transport":"unix","uid":501,"pid":200}})
}

#[test]
fn rex_capability_cli_floor_and_local_peer_are_independent() {
    assert!(cli_version(br#"{"rex_version":"1.0.1","api_revision":31}"#).is_ok());
    assert!(
        cli_version(br#"{"rex_version":"1.1.0-preview.1","api_revision":57,"dirty":true}"#).is_ok()
    );
    assert!(cli_version(br#"{"api_revision":"31"}"#).is_err());
    assert_eq!(
        cli_version(br#"{"api_revision":30}"#).unwrap_err().message,
        "Rex CLI API revision is below required revision 31",
    );
    assert_eq!(server(&status(), &who(), 501).unwrap().pid, 100);
    assert!(server(&status(), &who(), 1000).is_err());
    let mut remote = who();
    remote["principal"]["transport"] = json!("ssh");
    assert!(server(&status(), &remote, 501).is_err());
    let mut stale = status();
    stale["api_revision"] = json!(32);
    assert!(server(&stale, &who(), 501).is_ok());
    stale["api_min_revision"] = json!(32);
    assert!(server(&stale, &who(), 501).is_err());
    let mut endpoint_changed = status();
    endpoint_changed["listeners"][0]["endpoint"] = json!("unix:///elsewhere.sock");
    assert!(server(&endpoint_changed, &who(), 501).is_err());
}

#[test]
fn m2_rex_catalog_cannot_hide_incomplete_or_duplicate_routes() {
    let s = server(&status(), &who(), 501).unwrap();
    let rows = sessions(&json!({"sessions":[{"session_id":"session:a","label":"probe"}]})).unwrap();
    assert!(sessions(&json!({})).is_err());
    assert!(sessions(&json!({"sessions":null})).unwrap().is_empty());
    let local = json!({"block_id":"block:a","creator_name":"com.superlogical.terminal",
        "label":"agent", "host_id":"home", "placement":"detached"});
    let remote = json!({"block_id":"block:b","creator_name":"com.superlogical.terminal",
        "label":"agent", "host_id":"elsewhere", "placement":"placed"});
    let data = json!({"blocks":[local,remote]});
    let seen = blocks(&data, "session:a", "home").unwrap();
    let snapshot = Catalog::complete(
        s.clone(),
        rows.clone(),
        BTreeMap::from([("session:a".into(), seen)]),
    )
    .unwrap();
    assert_eq!(snapshot.routes().len(), 1);
    assert_eq!(snapshot.routes()[0].block, "block:a");
    assert!(Catalog::complete(s.clone(), rows.clone(), BTreeMap::new()).is_err());
    assert!(Catalog::complete(s, BTreeMap::new(), BTreeMap::new()).is_err());
    assert!(blocks(&json!({}), "session:a", "home").is_err());
    assert!(blocks(&json!({"blocks":[local,local]}), "session:a", "home").is_err());
    let mut partial = local;
    partial.as_object_mut().unwrap().remove("host_id");
    assert!(blocks(&json!({"blocks":[partial]}), "session:a", "home").is_err());
}

#[tokio::test]
#[ignore = "requires an explicitly owned terminal on the pinned local Rex server"]
async fn m2_rex_live_read_contract_uses_the_owned_local_terminal() {
    let block = std::env::var("ZYNK_TEST_OWNED_REX_BLOCK").unwrap();
    let mut adapter = super::rex::RexAdapter::local().await.unwrap();
    adapter.pins = crate::authority::PinStorage::fixture_without_writer();
    let health = adapter.health().await.unwrap();
    assert_eq!(health["api_revision"], 31);
    assert!(adapter.local_terminal_count().await.unwrap() >= 1);
    let selected = adapter.resolve_local(&block).await.unwrap();
    assert_eq!(selected.key().endpoint_id, block);
    assert_eq!(
        selected.key().backend_host_id,
        health["host_id"].as_str().unwrap()
    );
    assert_eq!(
        selected.key().backend_instance_id,
        health["instance_id"].as_str().unwrap()
    );
    assert_eq!(
        selected.party().pane.as_deref(),
        Some(selected.key().address().as_str())
    );
    let mode = adapter.bracketed_paste(&selected).await.unwrap();
    assert_eq!(
        adapter
            .resolve_local("host-not-registered/rex/block:unavailable")
            .await
            .unwrap_err()
            .code,
        "target_not_found"
    );
    println!(
        "Rex API31 local terminal generation {}, bracketed_paste={mode}",
        selected.key().generation
    );
}
