use super::ServiceOptions;
use crate::{
    authority::darwin::{MachCall, MachInbox, Registration},
    core::{frame::encode_json, protocol::Response, MAX_REPLY_BYTES},
    store::db::DbError,
};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

pub(super) type Admission = (MachCall, OwnedSemaphorePermit);
const WRITE_LIMIT: Duration = Duration::from_millis(25);

pub(super) struct Authority {
    registry: Registration,
    stopping: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Admission>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Authority {
    pub(super) fn start(
        options: &ServiceOptions,
        registry: Registration,
        inbox: MachInbox,
        permits: Arc<Semaphore>,
    ) -> Result<Self, DbError> {
        let stopping = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel(super::MAX_CONNECTIONS);
        let overload = encode_json(
            &Response::for_exchange(
                &options.config.instance,
                &options.socket.to_string_lossy(),
                super::read_failure(
                    "zynk protocol",
                    DbError::new(
                        "overloaded",
                        "v4 authority connection limit reached; nothing was dispatched",
                    )
                    .into(),
                ),
            ),
            MAX_REPLY_BYTES,
        )
        .map_err(|error| DbError::new("daemon_unavailable", error.to_string()))?;
        let halt = stopping.clone();
        let reader = std::thread::Builder::new()
            .name("zynk-mach-inbox".into())
            .spawn(move || {
                while !halt.load(Ordering::Acquire) {
                    match inbox.receive(Duration::from_millis(50)) {
                        Ok(call) => {
                            if let Ok(permit) = permits.clone().try_acquire_owned() {
                                if sender.try_send((call, permit)).is_err() {
                                    break;
                                }
                            } else {
                                let _ = call.reply(&overload, WRITE_LIMIT);
                            }
                        }
                        Err(error) if MachInbox::custody_failed(&error) => {
                            tracing::error!(%error, "Mach receive right custody uncertain");
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                        Err(error) => {
                            tracing::debug!(%error, "Mach request refused before dispatch")
                        }
                    }
                }
            })?;
        Ok(Self {
            registry,
            stopping,
            receiver,
            reader: Some(reader),
        })
    }

    pub(super) async fn next(&mut self) -> Option<Admission> {
        self.receiver.recv().await
    }

    pub(super) fn stop_admission(&mut self) {
        self.receiver.close();
        self.stopping.store(true, Ordering::Release);
    }

    pub(super) fn close(&mut self) -> Result<(), DbError> {
        self.stop_admission();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        self.registry.close().map_err(|error| {
            DbError::new(
                "daemon_unavailable",
                format!("Mach authority teardown: {error}"),
            )
        })
    }
}

impl Drop for Authority {
    fn drop(&mut self) {
        self.stop_admission();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

pub(super) fn reply(call: MachCall, bytes: &[u8], remaining: Duration) {
    if !remaining.is_zero() {
        let _ = call.reply(bytes, remaining.min(WRITE_LIMIT));
    }
}
