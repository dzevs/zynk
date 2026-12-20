use super::*;

const CLOSING_RACE: &str = r#"if a[:2]==['forward','ls']:
 if linked and m.get('wd3_race'):
  count=m.get('wd3_forward_reads',0)+1
  m['wd3_forward_reads']=count
  if count==2:
   m['peer']=m['wd3_after']
  model=os.path.join(os.path.dirname(__file__),'model.json')
  temp=model+'.wd3-'+str(os.getpid())
  with open(temp,'w') as f:json.dump(m,f)
  os.replace(temp,model)
  if count==2:
   open(os.path.join(os.path.dirname(__file__),'wd3-forward-failed'),'w').close()
   print('(status=503 code=unavailable)',file=sys.stderr);sys.exit(3)
"#;

const CLOSING_STATUS: &str = r#"if op=='server.status':
 if linked and m.get('wd3_race'):
  count=m.get('wd3_status_reads',0)+1
  if count==4:
   import time
   until=time.monotonic()+2
   marker=os.path.join(os.path.dirname(__file__),'wd3-forward-failed')
   while not os.path.exists(marker) and time.monotonic()<until:time.sleep(.002)
   assert os.path.exists(marker),'missing concurrent inventory failure'
   m=json.load(open(os.path.join(os.path.dirname(__file__),'model.json')))
   open(os.path.join(os.path.dirname(__file__),'wd3-after-status'),'w').write(json.dumps(m['peer']))
   if m.get('wd3_expired'):time.sleep(5)
   if m.get('wd3_unavailable'):
    print('(status=504 code=timeout)',file=sys.stderr);sys.exit(3)
  m['wd3_status_reads']=count
  model=os.path.join(os.path.dirname(__file__),'model.json')
  temp=model+'.wd3-'+str(os.getpid())
  with open(temp,'w') as f:json.dump(m,f)
  os.replace(temp,model)
"#;

async fn final_join(case: &str, terminal: bool) {
    let (fixture, mut pending) = fixture().await;
    pending
        .proof()
        .reprove(&fixture.adapter, true, RexAdapter::deadline())
        .await
        .unwrap();
    let dir = root(&pending);
    let original = fs::read(dir.join("model.json")).unwrap();
    let executable = dir.join("read-rex");
    let script = fs::read_to_string(&executable)
        .unwrap()
        .replace("if a[:2]==['forward','ls']:\n", CLOSING_RACE)
        .replace("if op=='server.status':\n", CLOSING_STATUS);
    fs::write(executable, script).unwrap();
    write_model(&pending, |m| {
        let mut after = m["peer"].clone();
        after["instance_id"] = "changed-peer-epoch".into();
        after["pid"] = 124.into();
        match case {
            "unchanged" => after = m["peer"].clone(),
            "malformed" => after = json!({"instance_id":"changed-peer-epoch"}),
            "invalid" => after["pid"] = 0.into(),
            "expired" => m["wd3_expired"] = true.into(),
            "unavailable" => m["wd3_unavailable"] = true.into(),
            "changed" => {}
            _ => panic!("unexpected case"),
        }
        m["wd3_race"] = true.into();
        m["wd3_after"] = after;
    });
    let child = Command::new("/bin/sleep")
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false)
        .spawn()
        .unwrap();
    let pin = native::snapshot(child.id().unwrap()).unwrap();
    let guard = ChildCleanup(pin);
    let session = pending.session.clone();
    pending.child = Some((child, pin));
    let stop = watch::channel(false).1;
    let result = pending
        .resume(&fixture.adapter, RexAdapter::deadline(), &stop)
        .await;
    let (error, pending) = match result {
        Err(error) => (error, None),
        Ok(HolderStart::Pending(pending, error)) => (error, Some(pending)),
        Ok(HolderStart::Held(mut held)) => {
            stop_unconfirmed_child(&mut held.child).await;
            panic!("the failed inventory cannot publish a carrier");
        }
    };
    let after: Value =
        serde_json::from_slice(&fs::read(dir.join("wd3-after-status")).unwrap()).unwrap();
    if terminal {
        let after: ServerStamp = serde_json::from_value(after).unwrap();
        after.validate().unwrap();
    }
    fs::write(dir.join("model.json"), original).unwrap();
    let mut published = false;
    if let Some(pending) = pending {
        match pending
            .resume(&fixture.adapter, RexAdapter::deadline(), &stop)
            .await
            .unwrap()
        {
            HolderStart::Held(mut held) => {
                assert_eq!(held.native, pin);
                published = true;
                stop_unconfirmed_child(&mut held.child).await;
            }
            HolderStart::Pending(mut pending, _) => {
                if let Some((child, _)) = pending.child.as_mut() {
                    stop_unconfirmed_child(child).await;
                }
            }
        }
    }
    let calls = fs::read_to_string(dir.join("cli-reads")).unwrap();
    assert!(!calls.contains("session.create") && !calls.contains("forward new"));
    drop(guard);
    fixture.close().await;
    let context = error.context.as_ref().unwrap();
    assert_eq!(
        context["carrier_scope_changed"] == true,
        terminal,
        "{case}: {error:?}"
    );
    assert_eq!(context["possible_owned_session"], session);
    assert_eq!(
        published, !terminal,
        "{case}: restored A must not undo proved change"
    );
}

#[tokio::test]
async fn rex_pending_wd3_final_changed_status_beats_failed_inventory() {
    final_join("changed", true).await;
}

#[tokio::test]
async fn rex_pending_wd3_final_unchanged_status_keeps_inventory_retryable() {
    final_join("unchanged", false).await;
}

#[tokio::test]
async fn rex_pending_wd3_final_malformed_invalid_unavailable_expired_stay_read() {
    for case in ["malformed", "invalid", "unavailable", "expired"] {
        final_join(case, false).await;
    }
}

#[tokio::test]
async fn rex_pending_wd3_initial_changed_middle_beats_local_error() {
    let (fixture, pending) = fixture().await;
    fixture.update_pending_model(|model| {
        model["welcome_policy"] = true.into();
        let mut changed = model["peer"].clone();
        changed["instance_id"] = "changed-during-help".into();
        changed["pid"] = 124.into();
        model["peer_after_help"] = json!([changed, model["help"].clone()]);
    });
    let error = fixture
        .adapter
        .inspect_link(
            LinkSide::Holder {
                label: pending.registered.as_str(),
                owned_session: &pending.session,
            },
            &pending.paths,
            RexAdapter::deadline(),
            None,
        )
        .await
        .err()
        .expect("local read and middle change both fail");
    let stop = watch::channel(false).1;
    let result = pending.failed(error.into()).await;
    let terminal = result.is_err();
    if let Ok(HolderStart::Pending(pending, _)) = result {
        drop(pending);
    }
    drop(stop);
    fixture.close().await;
    assert!(
        terminal,
        "a typed middle change must precede the sibling local error"
    );
}
