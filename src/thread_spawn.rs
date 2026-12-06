// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Fallible worker spawning, with owned payload recovery when completion is required.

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

pub(crate) fn spawn_named_with<P, F>(
    name: &str,
    payload: P,
    work: F,
) -> Result<(), (P, std::io::Error)>
where
    P: Send + 'static,
    F: FnOnce(P) + Send + 'static,
{
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(payload)));
    let worker_slot = slot.clone();
    match spawn_named(name, move || {
        let payload = worker_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        // Never run user work while the recovery slot is locked.
        if let Some(payload) = payload {
            work(payload);
        }
    }) {
        Ok(_) => Ok(()),
        Err(err) => slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            .map_or(Ok(()), |payload| Err((payload, err))),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a2_payload_spawn_returns_owned_completion_on_refusal() {
        super::test_hook::fail_next_spawns(1);
        let (payload, error) =
            super::spawn_named_with("payload-refusal", vec![7], |_| panic!("refused worker ran"))
                .unwrap_err();
        assert_eq!(payload, vec![7]);
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        let (send, receive) = std::sync::mpsc::channel();
        super::spawn_named_with("payload-success", vec![8], move |payload| {
            send.send(payload).unwrap();
        })
        .unwrap();
        assert_eq!(receive.recv().unwrap(), vec![8]);
        assert!(receive.recv().is_err());
    }
}

#[cfg(test)]
pub(crate) mod test_hook {
    use std::cell::Cell;
    static PANICS: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

    pub(crate) fn panic_next_worker(root: &std::path::Path) {
        PANICS.lock().unwrap().push(root.canonicalize().unwrap());
    }

    pub(crate) fn panic_if_requested(root: &std::path::Path) {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let requested = {
            let mut paths = PANICS.lock().unwrap();
            paths
                .iter()
                .position(|path| path == &root)
                .map(|index| paths.remove(index))
                .is_some()
        };
        assert!(!requested, "injected owned worker panic");
    }
    thread_local! { static FAILURES: Cell<usize> = const { Cell::new(0) }; }
    thread_local! { static ALLOWED: Cell<usize> = const { Cell::new(0) }; }

    pub(crate) fn fail_next_spawns(count: usize) {
        fail_spawns_after(0, count);
    }

    pub(crate) fn fail_spawns_after(allowed: usize, count: usize) {
        ALLOWED.with(|cell| cell.set(allowed));
        FAILURES.with(|cell| cell.set(count));
    }

    pub(super) fn take_failure() -> bool {
        FAILURES.with(|cell| {
            let count = cell.get();
            if count == 0 {
                return false;
            }
            if ALLOWED.with(|allowed| {
                let count = allowed.get();
                allowed.set(count.saturating_sub(1));
                count > 0
            }) {
                return false;
            }
            cell.set(count.saturating_sub(1));
            count > 0
        })
    }
}
