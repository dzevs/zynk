use std::future::Future;
use tokio::{sync::watch, time::Instant};

#[derive(Clone)]
pub(super) struct Pacer {
    pub(super) held: watch::Sender<bool>,
    pub(super) deadline: watch::Sender<Option<Instant>>,
    pub(super) completed: watch::Sender<Option<&'static str>>,
}
pub(crate) struct PollControl {
    pub(crate) held: watch::Sender<bool>,
    pub(crate) deadline: watch::Receiver<Option<Instant>>,
    pub(crate) completed: watch::Receiver<Option<&'static str>>,
    pub(crate) active: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}
impl Default for Pacer {
    fn default() -> Self {
        Self {
            held: watch::channel(false).0,
            deadline: watch::channel(None).0,
            completed: watch::channel(None).0,
        }
    }
}
impl Pacer {
    // Simulate an unscheduled worker while the real IO driver receives its
    // reply. The timeout itself is retained, never replaced or extended.
    pub(super) async fn wait<T>(&self, future: impl Future<Output = T>, deadline: Instant) -> T {
        self.deadline.send_replace(Some(deadline));
        let mut held = self.held.subscribe();
        let future = tokio::task::unconstrained(future);
        tokio::pin!(future);
        loop {
            held.wait_for(|held| !*held).await.unwrap();
            tokio::select! {
                biased;
                _=held.wait_for(|held| *held)=>{},
                result=&mut future=>return result,
            }
        }
    }
}
