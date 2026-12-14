use super::*;

struct OwnedDescendant(Snapshot);
impl Drop for OwnedDescendant {
    fn drop(&mut self) {
        if native::snapshot(self.0.principal.pid) == Some(self.0) {
            unsafe {
                libc::kill(self.0.principal.pid as i32, libc::SIGKILL);
            }
        }
    }
}

#[tokio::test]
async fn rrc2_04_held_pin_same_kind_owner_changes_within_one_native_tree() {
    tokio::task::LocalSet::new().run_until(async {
        let mut fixture=Fixture::configured(2,"host",true).await;
        let marker=fixture.temp.path().join("owner-pid");
        let root=tokio::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 60 & owner=$!; printf '%s\n' \"$owner\" > \"$1.tmp\" && /bin/mv \"$1.tmp\" \"$1\"; wait", "owned-chain"])
            .arg(&marker).kill_on_drop(true).spawn().unwrap();
        let root_snapshot=native::snapshot(root.id().unwrap()).unwrap();
        timeout_at(Instant::now()+Duration::from_secs(2),async {
            while !marker.exists() {tokio::task::yield_now().await;}
        }).await.unwrap();
        let owner_pid=fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
        let child=OwnedDescendant(native::snapshot(owner_pid).unwrap());
        assert_eq!(child.0.parent,root_snapshot.principal.pid);
        assert!(crate::authority::placement::is_native_descendant(child.0,root_snapshot));
        assert_eq!(child.0.uid,root_snapshot.uid);
        assert_ne!(child.0.principal,root_snapshot.principal);
        fixture.children.push(root);
        fixture.roots[0]=root_snapshot;
        let source="block:00000000-0000-0000-0000-000000000010";
        {
            let mut model=fixture.model.lock().unwrap();
            model["processes"][source]["child"]["pid"]=root_snapshot.principal.pid.into();
            model["processes"][source]["foreground"]["pid"]=root_snapshot.principal.pid.into();
            model["statuses"][source]["records"][0]["owner"]["pid"]=root_snapshot.principal.pid.into();
        }
        fixture.publish_model();
        let service=ServiceRun::start(&mut fixture).await;
        let (entered,release)=service.writer.fixture_hold_owner_pin();
        let mut call=Box::pin(service.call(service.submit()));
        tokio::select! {
            reached=entered=>reached.unwrap(),
            result=&mut call=>panic!("Submit missed the real pin write: {result}"),
        }
        let before=fixture.model.lock().unwrap()["statuses"][source].clone();
        fixture.model.lock().unwrap()["statuses"][source]["records"][0]["owner"]["pid"]=child.0.principal.pid.into();
        let after=fixture.model.lock().unwrap()["statuses"][source].clone();
        let classify=|status:&Value|crate::authority::fixture_classify(None,root_snapshot,root_snapshot.uid,status,native::snapshot).unwrap();
        let old=classify(&before);
        let new=classify(&after);
        assert_ne!(old,new);
        let Classification::Agent(old_owner)=old else {panic!("old owner is not an agent")};
        let Classification::Agent(new_owner)=new else {panic!("new owner is not an agent")};
        assert_eq!(old_owner.agent,new_owner.agent);
        fixture.publish_model();
        release.send(()).unwrap();
        let result=call.as_mut().await;
        drop(call);
        assert_eq!(result["error"]["code"],"sender_identity_unverified","{result}");
        assert_eq!(result["error"]["context"]["effect"],"not_submitted");
        assert_eq!(counts(&fixture).await,(0,0,0));
        assert_eq!(events(&fixture),0);
        let mut conn=crate::store::db::open_query_readonly_at(&service.options.db).await.unwrap();
        let pinned:i64=sqlx::query_scalar("SELECT count(*) FROM v4_rex_owner_pins").fetch_one(&mut conn).await.unwrap();
        assert!(pinned>0);
        use sqlx::Connection;
        conn.close().await.unwrap();
        service.close(&mut fixture).await;
        drop(child);
        fixture.close().await;
    }).await;
}
