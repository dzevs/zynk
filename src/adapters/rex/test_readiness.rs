use futures_util::task::{waker, ArcWake};
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    net::UnixStream,
};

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
pub(super) fn poll_observed(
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

pub(super) struct Reader<'a> {
    pub(super) stream: &'a mut UnixStream,
    pub(super) wakes: Option<tokio::sync::watch::Sender<usize>>,
}

impl AsyncRead for Reader<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Some(wakes) = self.wakes.clone() {
            return poll_observed(self.stream, cx, buf, wakes);
        }
        Pin::new(&mut *self.stream).poll_read(cx, buf)
    }
}
// Keep paused time fixed while the real IO driver wakes the read task.
pub(super) async fn wait_for_readable(
    wakes: &tokio::sync::watch::Receiver<usize>,
    previous: usize,
) {
    std::future::poll_fn(|cx| {
        if *wakes.borrow() > previous {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}
