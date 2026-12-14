use super::*;
use futures_util::task::{waker, ArcWake};

struct ObservedWake {
    observed: tokio::sync::watch::Sender<usize>,
    original: std::task::Waker,
}
impl ArcWake for ObservedWake {
    fn wake_by_ref(this: &Arc<Self>) {
        this.observed.send_modify(|n| *n += 1);
        this.original.wake_by_ref();
    }
}

// Observe the actual IO driver's wake, independently of the timeout waker.
// This changes scheduling visibility only; the real Unix read is unchanged.
pub(in crate::adapters::rex::control) fn poll_observed(
    stream: &mut UnixStream,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
    observed: tokio::sync::watch::Sender<usize>,
) -> Poll<io::Result<()>> {
    let observed = waker(Arc::new(ObservedWake {
        observed,
        original: cx.waker().clone(),
    }));
    Pin::new(stream).poll_read(&mut Context::from_waker(&observed), buf)
}
