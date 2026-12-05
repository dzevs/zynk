// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Fallible transport-worker spawning; a refused spawn drops only its owned work.

pub(crate) fn spawn_named<F, T>(name: &str, work: F) -> std::io::Result<std::thread::JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    #[cfg(test)]
    if test_hook::take_failure() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "injected thread spawn failure",
        ));
    }
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(work)
}

#[cfg(test)]
pub(crate) mod test_hook {
    use std::cell::Cell;
    thread_local! { static FAILURES: Cell<usize> = const { Cell::new(0) }; }

    pub(crate) fn fail_next_spawns(count: usize) {
        FAILURES.with(|cell| cell.set(count));
    }

    pub(super) fn take_failure() -> bool {
        FAILURES.with(|cell| {
            let count = cell.get();
            cell.set(count.saturating_sub(1));
            count > 0
        })
    }
}
