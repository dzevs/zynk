use super::*;
use crate::store::embed::{fake::FakeEmbedder, EmbedError, Embedder};

struct HeldModel {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    wait: Arc<dyn Fn() + Send + Sync>,
    inner: FakeEmbedder,
}
impl Embedder for HeldModel {
    fn dim(&self) -> usize {
        self.inner.dim()
    }
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }
    fn embed(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>, EmbedError> {
        self.entered.send(()).unwrap();
        (self.wait)();
        self.inner.embed(texts)
    }
}

#[test]
fn rrc_d01_daemon_writer_model_and_held_links_leave_local_execution() {
    let runtime = crate::service::daemon::runtime().unwrap();
    let outcome = runtime.block_on(async {
        let fixture = Fixture::new(1).await;
        let (writer, writer_task) = crate::store::writer::Writer::start(
            &fixture.temp.path().join("messages.db"),
            crate::store::StoreIdentity {
                backend_host_id: "host".into(),
                zynk_instance_id: "d01".into(),
            },
            "d01".into(),
        )
        .await
        .unwrap();
        writer.ready().await.unwrap();
        let held_model = HeldWork::new();
        let held_links = HeldWork::new();
        let (entered, mut model_entered) = tokio::sync::mpsc::unbounded_channel();
        let model = Arc::new(crate::service::embedding::ModelExecutor::fixture(
            Box::new(HeldModel {
                entered,
                wait: held_model.blocker(),
                inner: FakeEmbedder::new(),
            }),
            Duration::from_secs(60),
        ));
        let compute = tokio::spawn({
            let model = model.clone();
            async move { model.compute(vec!["held model".into()]).await }
        });
        model_entered.recv().await.unwrap();
        let scans = tokio::sync::watch::channel(0).0;
        let entered = scans.clone();
        let wait = held_links.blocker();
        let cli = fixture
            .adapter
            .cli(RexAdapter::deadline())
            .await
            .unwrap()
            .clone()
            .fixture_scan(Arc::new(move || {
                entered.send_modify(|n| *n += 1);
                wait();
                Ok(())
            }))
            .for_link(None);
        let mut links = Vec::new();
        let deadline = RexAdapter::deadline();
        for _ in 0..8 {
            let adapter = fixture.adapter.clone();
            let cli = cli.clone();
            links.push(tokio::spawn(async move {
                adapter.read_scope_with(cli, deadline).await.map(|_| ())
            }));
        }
        let mut started = scans.subscribe();
        let all_held = timeout_at(deadline, started.wait_for(|n| *n == 8))
            .await
            .is_ok();
        let local = fixture.adapter.inventory(RexAdapter::deadline()).await;
        let within_deadline = local.is_ok();
        for job in &links {
            job.abort();
        }
        for job in links {
            let _ = job.await;
        }
        held_links.release();
        held_model.release();
        compute.await.unwrap().unwrap();
        drop(model);
        drop(writer);
        writer_task.join().await.unwrap();
        fixture.close().await;
        (all_held, within_deadline, local.err())
    });
    runtime.shutdown_timeout(Duration::from_secs(10));
    assert!(
        outcome.1,
        "foreground proof starved behind writer/model/link scans: {outcome:?}"
    );
    assert!(
        outcome.0,
        "eight link scans could not begin with writer/model active"
    );
}
