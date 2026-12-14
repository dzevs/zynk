use super::*;

mod admission;
mod attribution;
mod deadlines;
mod execution;
mod queued;
mod service;

pub(super) struct HeldWork(Arc<(Mutex<bool>, std::sync::Condvar)>);
impl HeldWork {
    pub(super) fn new() -> Self {
        Self(Arc::new((Mutex::new(false), std::sync::Condvar::new())))
    }
    pub(super) fn blocker(&self) -> Arc<dyn Fn() + Send + Sync> {
        let state = self.0.clone();
        Arc::new(move || {
            let (lock, wake) = &*state;
            drop(
                wake.wait_while(lock.lock().unwrap(), |released| !*released)
                    .unwrap(),
            );
        })
    }
    pub(super) fn release(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }
}
impl Drop for HeldWork {
    fn drop(&mut self) {
        self.release();
    }
}
