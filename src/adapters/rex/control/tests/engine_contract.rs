//! Run the writer and bounded worker around measured input on an owned Rex.
use super::*;
use crate::{
    adapters::{DeliveryBackend, InputPolicy},
    authority::fixture_sender_from_key,
    core::{
        header_config::HeaderConfig,
        message::SendCommand,
        submission::{BoundSend, Submission},
    },
    service::Engine,
    store::{writer::Writer, StoreIdentity},
};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::Semaphore;

struct OwnedInput {
    live: LiveServer,
    hold_after_paste: AtomicBool,
    entered: AtomicUsize,
    started: Semaphore,
}

impl DeliveryBackend for OwnedInput {
    async fn revalidate(&self, _: &VerifiedSender, _: &ResolvedTarget) -> Result<(), SendError> {
        Ok(())
    }

    async fn attempt(
        &self,
        _: Option<&VerifiedSender>,
        target: &ResolvedTarget,
        text: String,
        policy: &impl InputPolicy,
        deadline: Instant,
    ) -> InputResult {
        let target = target.rex_pin().unwrap();
        let prepared = async {
            let mut control = Control::open(self.live.clone(), deadline).await?;
            control.attach(&target.route).await?;
            let status = control.validate(target, None, Some(policy)).await?;
            assert!(
                records(&status)?.is_empty(),
                "owned cat unexpectedly reported an agent"
            );
            let effect = policy.before_paste(None)?;
            Ok::<_, SendError>((Attempt { control, target }, effect))
        }
        .await;
        let (mut input, effect) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return InputResult::BeforeInput(error),
        };
        self.entered.fetch_add(1, Ordering::AcqRel);
        if self.hold_after_paste.swap(false, Ordering::AcqRel) {
            input.paste(text, &effect).await.unwrap();
            assert!(effect.has_written());
            self.started.add_permits(1);
            // Lose completion at the adapter boundary after real native paste.
            // The original connection never receives an Enter or a retry.
            std::future::pending().await
        } else {
            fence::complete(&mut input, text, &effect).await
        }
    }
}

async fn target(live: &LiveServer, route: &Route) -> ResolvedTarget {
    let mut control = Control::open(live.clone(), RexAdapter::deadline())
        .await
        .unwrap();
    control.attach(route).await.unwrap();
    let root = pin_root(&control.block(route, "process").await.unwrap(), live)
        .unwrap()
        .unwrap();
    let key = endpoint_key(&live.record.epoch, route, root);
    ResolvedTarget::from_rex(crate::adapters::rex::RexTargetProof {
        party: key.party(None),
        key,
        terminal: PinnedTerminal {
            route: route.clone(),
            root,
            owner: Classification::Plain,
        },
    })
    .unwrap()
}

pub(super) async fn check(fixture: &OwnedRex) {
    let live = fixture.wait_for_live().await;
    let from = fixture
        .new_terminal("m2-engine-source", &["/bin/cat"])
        .await;
    let to = fixture
        .new_terminal("m2-engine-target", &["/bin/cat"])
        .await;
    let independent = fixture
        .new_terminal("m2-engine-independent", &["/bin/cat"])
        .await;
    let sender = fixture_sender_from_key(target(&live, &from).await.key().clone(), None, None);
    let destination = target(&live, &to).await;
    let other = target(&live, &independent).await;
    let store = fixture._temp.path().join("engine-m2-native.db");
    let identity = StoreIdentity {
        backend_host_id: live.record.epoch.host_id.clone(),
        zynk_instance_id: "owned-native-engine".into(),
    };
    let (writer, task) = Writer::start(&store, identity.clone(), "native".into())
        .await
        .unwrap();
    let backend = Arc::new(OwnedInput {
        live,
        hold_after_paste: false.into(),
        entered: 0.into(),
        started: Semaphore::new(0),
    });
    let engine = Arc::new(Engine::new(
        writer,
        backend.clone(),
        HeaderConfig::default(),
    ));
    let send = |engine: &Engine<OwnedInput>, to: &ResolvedTarget, body: &str| BoundSend {
        source: sender.clone(),
        target: to.clone(),
        input: Submission {
            command: SendCommand::ZynkSend,
            request_id: engine.writer.epoch().issue().unwrap(),
            body: body.into(),
            message_type: None,
            trace: None,
            force: false,
            retry_only: false,
            hints: Default::default(),
        },
    };
    let capture = |route: &Route| {
        let route = route.clone();
        async move {
            let r = fixture
                .cli(&[
                    "capture",
                    "-s",
                    &route.session,
                    "-b",
                    &route.block,
                    "--trim",
                ])
                .await;
            assert!(r.status.success());
            String::from_utf8(r.stdout).unwrap()
        }
    };
    engine.writer.fixture_sql("CREATE TEMP TRIGGER m2_fail_admit BEFORE INSERT ON main.v4_attempts BEGIN SELECT RAISE(ABORT,'owned initial fault'); END").await.unwrap();
    assert!(engine
        .submit(send(&engine, &destination, "M2_PRE_INPUT"))
        .await
        .is_err());
    assert_eq!(backend.entered.load(Ordering::Acquire), 0);
    assert!(!capture(&to).await.contains("M2_PRE_INPUT"));
    engine
        .writer
        .fixture_sql("DROP TRIGGER m2_fail_admit")
        .await
        .unwrap();

    backend.hold_after_paste.store(true, Ordering::Release);
    let primary = send(&engine, &destination, "M2_NATIVE_PASTED_ONCE");
    let begin = Instant::now();
    let pending = tokio::spawn({
        let engine = engine.clone();
        let primary = primary.clone();
        async move { engine.submit(primary).await.unwrap() }
    });
    timeout(Duration::from_secs(3), backend.started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    assert!(capture(&to).await.contains("M2_NATIVE_PASTED_ONCE"));
    let competing = engine
        .submit(send(&engine, &destination, "M2_MUST_NOT_INTERLEAVE"))
        .await
        .unwrap();
    assert_eq!(competing["error"]["code"], "overloaded", "{competing}");
    assert_eq!(competing["error"]["context"]["target_busy"], true);
    let parallel = engine
        .submit(send(&engine, &other, "M2_OTHER_TARGET"))
        .await
        .unwrap();
    assert_eq!(parallel["delivery_status"], "submitted");
    assert!(!pending.is_finished());
    assert!(capture(&independent).await.contains("M2_OTHER_TARGET"));
    let old = timeout(Duration::from_secs(6), pending)
        .await
        .unwrap()
        .unwrap();
    let elapsed = begin.elapsed();
    assert!(
        elapsed <= Duration::from_millis(5750),
        "native elapsed {elapsed:?}"
    );
    assert_eq!(old["error"]["code"], "delivery_unknown");
    assert_eq!(backend.entered.load(Ordering::Acquire), 2);
    let previous = capture(&to).await;
    assert!(!previous.contains("M2_MUST_NOT_INTERLEAVE"));
    let same = engine
        .reconcile(sender.clone(), primary.input.request_id.clone())
        .await
        .unwrap();
    assert_eq!(same["error"]["code"], "delivery_unknown");
    assert_eq!(capture(&to).await, previous);
    let clear = fixture
        .cli(&[
            "block",
            "send-key",
            "-s",
            &to.session,
            "-b",
            &to.block,
            "ctrl+u",
        ])
        .await;
    assert!(clear.status.success());
    let fresh = engine
        .submit(send(&engine, &destination, "M2_FRESH_SAME_ROOT"))
        .await
        .unwrap();
    assert_eq!(fresh["delivery_status"], "submitted", "{fresh}");
    assert!(capture(&to).await.contains("M2_FRESH_SAME_ROOT"));

    engine.writer.fixture_sql("CREATE TEMP TRIGGER m2_fail_complete BEFORE UPDATE OF state ON main.v4_attempts BEGIN SELECT RAISE(ABORT,'owned outcome fault'); END").await.unwrap();
    let final_fault = send(&engine, &destination, "M2_NATIVE_OUTCOME_FAILURE");
    let recorded = engine.submit(final_fault.clone()).await.unwrap();
    assert_eq!(recorded["error"]["code"], "delivery_unknown");
    assert!(recorded.get("proof").is_none());
    let after_effect = capture(&to).await;
    assert!(after_effect.contains("M2_NATIVE_OUTCOME_FAILURE"));
    assert_eq!(backend.entered.load(Ordering::Acquire), 4);
    drop(engine);
    task.join().await.unwrap();
    let (writer, task) = Writer::start(&store, identity, "native-reopened".into())
        .await
        .unwrap();
    let reopened = Engine::new(writer, backend.clone(), HeaderConfig::default());
    let recovered = reopened
        .reconcile(sender, final_fault.input.request_id)
        .await
        .unwrap();
    assert_eq!(recovered["error"]["code"], "delivery_unknown");
    assert_eq!(backend.entered.load(Ordering::Acquire), 4);
    assert_eq!(capture(&to).await, after_effect);
    println!("native engine: initial fault zero input; real paste completion lost at {elapsed:?}; independent and same-root fresh requests submitted; native accepted input plus failed outcome recovered as unknown without replay");
    drop(reopened);
    task.join().await.unwrap();
    for route in [&from, &to, &independent] {
        fixture.destroy(route).await;
    }
}
