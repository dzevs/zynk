use super::*;

async fn owned_check(
    case: impl for<'a> FnOnce(&'a OwnedRex) -> futures_util::future::LocalBoxFuture<'a, ()>,
) {
    let bin = PathBuf::from(std::env::var_os("ZYNK_M2_TEST_REX").expect("path to pinned Rex CLI"));
    assert!(bin.is_absolute());
    let mut rex = OwnedRex::run(bin, false).await;
    let captured =
        futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(case(&rex))).await;
    rex.stop().await;
    if let Err(error) = captured {
        std::panic::resume_unwind(error);
    }
}

async fn owned_target(rex: &OwnedRex, route: &Route) -> (Control, PinnedTerminal) {
    let live = rex.wait_for_live().await;
    let mut control = Control::open_fixture(live.clone(), Instant::now() + Duration::from_secs(12))
        .await
        .unwrap();
    let process = control.block(route, "process").await.unwrap();
    let root = pin_root(&process, &live).unwrap().unwrap();
    (
        control,
        PinnedTerminal {
            route: route.clone(),
            root,
            owner: Classification::Plain,
        },
    )
}

#[tokio::test]
#[ignore = "requires Rex and Pi pins; owns and resumes the only stopped process"]
async fn g2_m1_stopped_native_owner_does_not_prove_foreground_input() {
    owned_check(|rex| Box::pin(async move {
        let pi=std::env::var("ZYNK_M2_TEST_PI").expect("path to pinned Pi");
        let route=rex.new_terminal("gate2-foreground",&[
            "/bin/zsh", "-fic", "setopt monitor; \"$1\" --no-session --offline --no-tools --no-mcp --no-approve; /bin/sleep 15", "owned", &pi
        ]).await;
        let (mut control, mut target)=owned_target(rex,&route).await;
        target.owner=timeout(Duration::from_secs(6),async {
            loop {
                let status=control.block(&route,"program_status").await.unwrap();
                let owner=classify(None,target.root,control.live.native.uid,&status,native::snapshot).unwrap();
                if let Classification::Agent(_) = owner { break owner; }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }).await.unwrap();
        control.validate(&target,None,None).await.unwrap();
        let Classification::Agent(owner)=&target.owner else { panic!("owned Pi missing") };
        let original=owner.native;
        assert_eq!(native::snapshot(original.principal.pid),Some(original));
        let pid=i32::try_from(original.principal.pid).unwrap();
        assert_eq!(unsafe {libc::kill(pid,libc::SIGSTOP)},0);
        struct Resume(i32);
        impl Drop for Resume {
            fn drop(&mut self) { unsafe {libc::kill(self.0,libc::SIGCONT)}; }
        }
        let resume=Resume(pid);
        timeout(Duration::from_secs(4),async {
            loop {
                let process=control.block(&route,"process").await.unwrap();
                if process["foreground"]["pid"].as_u64().is_some_and(|p|p!=pid as u64) {break;}
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }).await.unwrap();
        assert_eq!(native::snapshot(original.principal.pid),Some(original));
        let result=control.validate(&target,None,None).await;
        drop(resume);
        assert!(result.is_err(),"stopped owner still proved foreground input");
        rex.destroy(&route).await;
    })).await;
}

#[tokio::test]
#[ignore = "requires pinned Rex; only types into owned cat fixtures"]
async fn g2_m2_multiline_native_paste_requires_bracketed_mode() {
    owned_check(|rex| {
        Box::pin(async move {
            let route = rex.new_terminal("gate2-mode-off", &["/bin/cat"]).await;
            let (mut control, target) = owned_target(rex, &route).await;
            assert!(!wire::paste_mode(&control.block(&route, "modes").await.unwrap()).unwrap());
            let effect = InputEffect::default();
            let mut attempt = Attempt::fixture(control, &target);
            let result = attempt
                .paste("G2_LINE_ONE\nG2_LINE_TWO".into(), &effect)
                .await;
            assert!(
                matches!(result,Err(fence::PasteError::Native(ref error)) if error.code=="target_bracketed_paste_required")
                    && !effect.has_written(),
                "multiline mode-off paste reached the native input path"
            );
            assert!(matches!(result, Err(fence::PasteError::Native(error)) if error.message.contains("target program must enable bracketed paste")),
                "mode-off advice must apply to rendered agent headers"
            );
            rex.destroy(&route).await;
            let route = rex
                .new_terminal(
                    "gate2-mode-on",
                    &["/bin/sh", "-c", "printf '\\033[?2004h'; exec /bin/cat"],
                )
                .await;
            let (mut control, target) = owned_target(rex, &route).await;
            timeout(Duration::from_secs(3), async {
                while !wire::paste_mode(&control.block(&route, "modes").await.unwrap()).unwrap() {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            })
            .await
            .unwrap();
            let mut attempt = Attempt::fixture(control, &target);
            let completed = fence::complete(
                attempt.control.deadline,
                &mut attempt,
                "G2_LINE_ONE\nG2_LINE_TWO".into(),
                &InputEffect::default(),
            )
            .await;
            assert!(matches!(completed, InputResult::Accepted(_)));
            rex.destroy(&route).await;
        })
    })
    .await;
}

#[tokio::test]
#[ignore = "requires pinned Rex; checks an owned cat session"]
async fn g2_m4_lost_target_proof_is_not_a_sender_refusal() {
    owned_check(|rex| {
        Box::pin(async move {
            let route = rex.new_terminal("gate2-lost-target", &["/bin/cat"]).await;
            let (mut control, mut target) = owned_target(rex, &route).await;
            control.validate(&target, None, None).await.unwrap();
            target.root.principal.start_time += 1;
            let error = control.validate(&target, None, None).await.unwrap_err();
            assert_eq!(
                error.code, "target_not_found",
                "a changed target root was not reported as target loss"
            );
            rex.destroy(&route).await;
        })
    })
    .await;
}

#[tokio::test]
#[ignore = "requires pinned Rex; checks an owned cat session"]
async fn g2_m5_local_input_does_not_attach_a_presentation_client() {
    owned_check(|rex| {
        Box::pin(async move {
            let route = rex.new_terminal("gate2-no-client", &["/bin/cat"]).await;
            let list = json!({"session_id":route.session}).to_string();
            let before = rex
                .read(&["api", "call", "session.list_clients", &list])
                .await;
            let (control, target) = owned_target(rex, &route).await;
            let mut attempt = Attempt::fixture(control, &target);
            assert!(matches!(
                fence::complete(
                    attempt.control.deadline,
                    &mut attempt,
                    "G2_NO_CLIENT".into(),
                    &InputEffect::default()
                )
                .await,
                InputResult::Accepted(_)
            ));
            let during = rex
                .read(&["api", "call", "session.list_clients", &list])
                .await;
            let ours = |view: &Value| {
                view["clients"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|client| client["info"]["name"] == "zynk")
                    .count()
            };
            assert_eq!(ours(&before), 0);
            assert_eq!(
                ours(&during),
                0,
                "delivery opened an attached Rex session client"
            );
            attempt.close().await;
            assert!(attempt.control.closed);
            rex.destroy(&route).await;
        })
    })
    .await;
}
