use super::*;
use std::sync::Mutex;
use tracing::{field::Visit, Event, Subscriber};
use tracing_subscriber::{layer::Context, prelude::*, Layer};

#[derive(Clone, Debug, Default, serde::Serialize)]
struct Sample {
    phase: String,
    elapsed_us: u64,
    budget_us: u64,
}

impl Visit for Sample {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "phase" {
            self.phase = value.into();
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        match field.name() {
            "elapsed_us" => self.elapsed_us = value,
            "budget_us" => self.budget_us = value,
            _ => {}
        }
    }

    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

struct Capture(Arc<Mutex<Vec<Sample>>>);
impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut sample = Sample::default();
        event.record(&mut sample);
        if !sample.phase.is_empty() {
            self.0.lock().unwrap().push(sample);
        }
    }
}

#[tokio::test]
async fn auto_recovery_background_phases_have_twofold_latency_margin() {
    let samples = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(Capture(samples.clone()));
    let _guard = tracing::subscriber::set_default(subscriber);
    socket_case("stale", false).await;
    let samples = samples.lock().unwrap();
    eprintln!(
        "background phase timings: {}",
        serde_json::to_string(&*samples).unwrap()
    );
    let phases: Vec<_> = samples.iter().map(|sample| sample.phase.as_str()).collect();
    assert_eq!(phases, ["proof", "retirement", "creation", "launch"]);
    for sample in &*samples {
        assert_eq!(sample.budget_us, 10_000_000);
        assert!(sample.elapsed_us * 2 < sample.budget_us, "{sample:?}");
    }
}

impl Runtime {
    pub(in crate::service) async fn fixture_slow_recorded_recovery() -> (Arc<Self>, TestTempDir) {
        let f = Fixture::new().await;
        f.boot().await;
        f.inspect().await.unwrap();
        drop(forget_holder(&f).await);
        f.mark("budget-latency");
        (f.runtime, f.temp)
    }

    pub(in crate::service) async fn fixture_local_read_during_recovery(&self) {
        self.rex
            .observe_server(RexAdapter::deadline())
            .await
            .unwrap();
    }
}
