//! One operation's read connection. No shared stream, cached endpoint facts or replay.
use super::{
    capabilities::LocalProfile,
    catalog::{blocks, sessions, Catalog, Route},
    cli::{read_context as cli_context, Cli, LinkRead, Read},
    control::Control,
    pin_reported_root, pin_root, reported_root,
    wire::{server, unavailable, Server},
    LiveServer, RexAdapter, RootObservation,
};
use crate::{
    authority::native::{self, Snapshot},
    core::message::SendError,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeMap;
use tokio::{sync::watch, time::Instant};

// A prerequisite owns its attribution; an outer read must not relabel it
// as a later RPC that never started.
pub(super) fn read_context(
    operation: &str,
    label: Option<&super::link::RegisteredLabel>,
    error: SendError,
) -> SendError {
    if error
        .context
        .as_ref()
        .is_some_and(|context| context.get("rex_operation").is_some())
    {
        error
    } else {
        cli_context(operation, label, error)
    }
}

pub(super) struct ForegroundRead(watch::Sender<usize>);

impl ForegroundRead {
    pub(super) fn enter(sender: &watch::Sender<usize>) -> Self {
        sender.send_modify(|n| *n += 1);
        Self(sender.clone())
    }
}

impl Drop for ForegroundRead {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

enum Transport {
    Control(Box<Control>),
    // Existing shell/time fixtures retain their read-data seam. Production
    // has no per-read CLI fallback; direct-path tests use RexAdapter::new().
    #[cfg(test)]
    Fixture,
}

pub(crate) struct ReadScope<'a> {
    adapter: &'a RexAdapter,
    cli: Cli,
    transport: Transport,
    pinned: Option<LiveServer>,
    who: Option<Value>,
    deadline: Instant,
    failed: bool,
    foreground: Option<ForegroundRead>,
    process_metadata: Option<(String, Value)>,
}

impl RexAdapter {
    pub(crate) async fn read_scope(&self, deadline: Instant) -> Result<ReadScope<'_>, SendError> {
        self.read_scope_with(self.cli(deadline).await?, deadline)
            .await
    }

    pub(super) async fn read_scope_with(
        &self,
        cli: Cli,
        deadline: Instant,
    ) -> Result<ReadScope<'_>, SendError> {
        Box::pin(self.open_read_scope(cli, deadline)).await
    }

    async fn open_read_scope(
        &self,
        cli: Cli,
        deadline: Instant,
    ) -> Result<ReadScope<'_>, SendError> {
        if Instant::now() >= deadline {
            return Err(read_context(
                "control.open",
                None,
                unavailable("Rex read deadline elapsed"),
            ));
        }
        let foreground = (!cli.is_probe()).then(|| ForegroundRead::enter(&self.foreground));
        cli.probe_yield()?;
        #[cfg(test)]
        if self.fixture_reads {
            return Ok(ReadScope {
                adapter: self,
                cli,
                transport: Transport::Fixture,
                pinned: None,
                who: None,
                deadline,
                failed: false,
                foreground,
                process_metadata: None,
            });
        }
        let cached = self
            .locator
            .lock()
            .map_err(|_| unavailable("Rex locator lock failed"))?
            .clone();
        let (live, dialed) = match cached {
            Some(live) => match Control::dial(&cli, &live, deadline).await {
                Ok(dialed) => (live, dialed),
                Err(error) => {
                    if Instant::now() >= deadline || error.code == "overloaded" {
                        return Err(read_context("control.open", None, error));
                    }
                    // No RPC/proof read has started. Rediscover once, using
                    // the original absolute deadline; never retry a read.
                    let live = self
                        .observe_server_with(&cli, deadline)
                        .await
                        .map_err(|error| read_context("control.open", None, error))?;
                    let dialed = Control::dial(&cli, &live, deadline)
                        .await
                        .map_err(|e| read_context("control.open", None, e))?;
                    (live, dialed)
                }
            },
            None => {
                let live = self
                    .observe_server_with(&cli, deadline)
                    .await
                    .map_err(|error| read_context("control.open", None, error))?;
                let dialed = Control::dial(&cli, &live, deadline)
                    .await
                    .map_err(|e| read_context("control.open", None, e))?;
                (live, dialed)
            }
        };
        let control = Control::handshake(live.clone(), dialed, deadline, cli.probe_receiver())
            .await
            .map_err(|e| read_context("control.open", None, e))?;
        // An idle connection owns no capacity. Its next RPC takes one
        // operation lease; dependent CLI work takes its own, never nested.
        let mut scope = ReadScope {
            adapter: self,
            cli,
            transport: Transport::Control(Box::new(control)),
            pinned: Some(live),
            who: None,
            deadline,
            failed: false,
            foreground,
            process_metadata: None,
        };
        let current = scope
            .observe_server(deadline)
            .await
            .map_err(|e| read_context("control.open", None, e))?;
        if let Err(error) = scope
            .require_capabilities(&current, LocalProfile::Messaging)
            .await
        {
            scope.close().await;
            return Err(error);
        }
        *self
            .locator
            .lock()
            .map_err(|_| unavailable("Rex locator lock failed"))? = Some(current);
        Ok(scope)
    }
}

impl ReadScope<'_> {
    pub(super) async fn require_capabilities(
        &self,
        live: &LiveServer,
        profile: LocalProfile,
    ) -> Result<(), SendError> {
        self.ready()?;
        #[cfg(test)]
        if self.cli.legacy_fixture {
            return Ok(());
        }
        Box::pin(
            self.cli
                .capabilities
                .require_local(&self.cli, live, profile, self.deadline),
        )
        .await
        .map_err(|error| read_context(super::capabilities::HELP, None, error))
    }

    fn ready(&self) -> Result<(), SendError> {
        if self.failed {
            return Err(unavailable("Rex read scope already failed"));
        }
        self.cli.probe_yield()?;
        if Instant::now() >= self.deadline {
            return Err(unavailable("Rex read deadline elapsed"));
        }
        Ok(())
    }

    pub(super) async fn read(&mut self, read: Read<'_>) -> Result<Value, SendError> {
        let operation = read.request().0;
        self.ready().map_err(|e| read_context(operation, None, e))?;
        let result = match &mut self.transport {
            Transport::Control(control) => {
                async {
                    let _permit = self.cli.read_permit(self.deadline).await?;
                    control.read(read).await
                }
                .await
            }
            #[cfg(test)]
            Transport::Fixture => self.cli.read(read, self.deadline).await,
        };
        // A correlated application refusal consumed its complete response.
        // The roster may omit that closed block and continue on this stream;
        // transport/proof failures still invalidate the scope.
        if result
            .as_ref()
            .is_err_and(|error| !is_missing_block_read(operation, error))
        {
            self.failed = true;
        }
        let result = result.map_err(|e| read_context(operation, None, e))?;
        self.ready().map_err(|e| read_context(operation, None, e))?;
        Ok(result)
    }

    pub(super) async fn link_read<D: DeserializeOwned>(
        &mut self,
        read: LinkRead<'_>,
    ) -> Result<D, SendError> {
        let operation = read.request().map(|(name, _)| name).unwrap_or("forward ls");
        self.ready().map_err(|e| read_context(operation, None, e))?;
        let value = match &mut self.transport {
            Transport::Control(control) if read.request().is_some() => {
                let result = async {
                    let _permit = self.cli.read_permit(self.deadline).await?;
                    control.read_link(read).await
                }
                .await;
                if result.is_err() {
                    self.failed = true;
                }
                result.map_err(|e| read_context(operation, None, e))?
            }
            _ => return self.cli.read_link(None, read, self.deadline).await,
        };
        self.ready().map_err(|e| read_context(operation, None, e))?;
        serde_json::from_value(value)
            .map_err(|_| read_context(operation, None, unavailable("invalid response")))
    }

    pub(crate) async fn close(&mut self) {
        match &mut self.transport {
            Transport::Control(control) => control.close().await,
            #[cfg(test)]
            Transport::Fixture => {}
        }
        self.failed = true;
        self.foreground.take();
    }

    pub(super) async fn link_details(
        &mut self,
        session: &str,
        dial: &str,
        listen: &str,
    ) -> (
        Result<super::link::Blocks, SendError>,
        Result<super::link::Clients, SendError>,
        Result<super::link::TunnelInfo, SendError>,
        Result<super::link::TunnelInfo, SendError>,
    ) {
        #[cfg(test)]
        if matches!(self.transport, Transport::Fixture) {
            return tokio::join!(
                self.cli
                    .read_link(None, LinkRead::Blocks(session), self.deadline),
                self.cli.read_link(None, LinkRead::Clients, self.deadline),
                self.cli
                    .read_link(None, LinkRead::Tunnel(session, dial), self.deadline),
                self.cli
                    .read_link(None, LinkRead::Tunnel(session, listen), self.deadline),
            );
        }
        // One connection, sequential RPCs. Linked CLI requests retain their
        // existing independent waves; no read multiplexing is introduced.
        let blocks = self.link_read(LinkRead::Blocks(session)).await;
        let clients = self.link_read(LinkRead::Clients).await;
        let dial = self.link_read(LinkRead::Tunnel(session, dial)).await;
        let listen = self.link_read(LinkRead::Tunnel(session, listen)).await;
        (blocks, clients, dial, listen)
    }

    pub(super) async fn link_final_status(
        &mut self,
    ) -> (
        Result<super::link::ServerStamp, SendError>,
        Result<Value, SendError>,
    ) {
        #[cfg(test)]
        if matches!(self.transport, Transport::Fixture) {
            return tokio::join!(
                self.cli.read_link(None, LinkRead::Status, self.deadline),
                self.cli.read(Read::Status, self.deadline)
            );
        }
        let after = self.link_read(LinkRead::Status).await;
        let last = self.read(Read::Status).await;
        (after, last)
    }

    pub(crate) fn pins(&self) -> &crate::authority::PinStorage {
        &self.adapter.pins
    }

    pub(crate) async fn observe_server(
        &mut self,
        _deadline: Instant,
    ) -> Result<LiveServer, SendError> {
        #[cfg(test)]
        if matches!(self.transport, Transport::Fixture) {
            return self
                .adapter
                .observe_server_with(&self.cli, self.deadline)
                .await;
        }
        let first = self.read(Read::Status).await?;
        let who = match &self.who {
            Some(who) => who.clone(),
            None => {
                let who = self.read(Read::Whoami).await?;
                self.who = Some(who.clone());
                who
            }
        };
        let uid = unsafe { libc::geteuid() };
        let record = server(&first, &who, uid)?;
        let pinned = self
            .pinned
            .as_ref()
            .ok_or_else(|| unavailable("Rex read scope has no native peer"))?;
        if self
            .adapter
            .bound_host
            .get()
            .is_some_and(|host| *host != record.epoch.host_id)
            || record.epoch != pinned.record.epoch
            || record.pid != pinned.record.pid
            || record.socket != pinned.record.socket
            || native::snapshot(record.pid) != Some(pinned.native)
        {
            return Err(unavailable("the Rex read connection's server changed"));
        }
        let native = pinned.native;
        let last = self.read(Read::Status).await?;
        if server(&last, &who, uid)? != record || native::snapshot(record.pid) != Some(native) {
            return Err(unavailable(
                "the Rex server changed during local authentication",
            ));
        }
        Ok(LiveServer { record, native })
    }

    pub(crate) async fn inventory(
        &mut self,
        deadline: Instant,
    ) -> Result<(LiveServer, Catalog), SendError> {
        let first = self.observe_server(deadline).await?;
        let catalog = self.read_catalog(&first.record).await?;
        let repeated = self.read_catalog(&first.record).await?;
        let last = self.observe_server(deadline).await?;
        if first != last || catalog != repeated {
            return Err(unavailable("Rex inventory changed during the local read"));
        }
        Ok((last, catalog))
    }

    pub(super) async fn read_catalog(&mut self, server: &Server) -> Result<Catalog, SendError> {
        let selected = sessions(&self.read(Read::Sessions).await?)?;
        let mut pages = BTreeMap::new();
        for session in selected.keys() {
            let value = self.read(Read::Blocks(session)).await?;
            pages.insert(
                session.clone(),
                blocks(&value, session, &server.epoch.host_id)?,
            );
        }
        Catalog::complete(server.clone(), selected, pages)
    }

    pub(crate) async fn root(
        &mut self,
        route: &Route,
        server: &LiveServer,
        _deadline: Instant,
    ) -> Result<Option<Snapshot>, SendError> {
        let read = self.read(Read::Process(route)).await?;
        let root = pin_root(&read, server)?;
        self.process_metadata = Some((route.block.clone(), read));
        Ok(root)
    }

    pub(crate) async fn observe_root(
        &mut self,
        route: &Route,
        server: &LiveServer,
        _deadline: Instant,
    ) -> Result<RootObservation, SendError> {
        let read = self.read(Read::Process(route)).await?;
        self.process_metadata = Some((route.block.clone(), read.clone()));
        let Some(root) = reported_root(&read)? else {
            return Ok(RootObservation::NoChild);
        };
        let pid = root.pid;
        Ok(match pin_reported_root(root, server) {
            Ok(fact) => RootObservation::Proven(fact),
            Err(_) => RootObservation::Unproven(pid),
        })
    }

    pub(crate) fn cwd(&self, route: &Route, caller_pid: Option<u32>) -> Option<String> {
        let (block, process) = self.process_metadata.as_ref()?;
        if block != &route.block {
            return None;
        }
        ["foreground", "child"]
            .into_iter()
            .find_map(|kind| super::metadata::reported_cwd(process, kind))
            .or_else(|| match caller_pid {
                Some(pid) => super::metadata::native_cwd(pid),
                None => super::metadata::foreground_child_cwd(process),
            })
    }

    pub(crate) async fn program_status(
        &mut self,
        route: &Route,
        _deadline: Instant,
    ) -> Result<Value, SendError> {
        self.read(Read::ProgramStatus(route)).await
    }
}

fn is_missing_block_read(outer_operation: &str, error: &SendError) -> bool {
    let operation = error
        .context
        .as_ref()
        .and_then(|context| context.get("rex_operation"))
        .and_then(Value::as_str)
        .unwrap_or(outer_operation);
    super::missing_block(operation, error)
}

#[cfg(test)]
mod missing_block_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn g3_af5_missing_block_uses_error_rex_operation_when_present() {
        let block_not_found = SendError {
            code: "backend_unavailable".into(),
            message: "gone".into(),
            context: Some(json!({
                "rex_operation": "block.method",
                "rex_api_code": "not_found",
            })),
        };
        assert!(is_missing_block_read("block.method", &block_not_found));

        let prereq_not_found = SendError {
            code: "backend_unavailable".into(),
            message: "gone".into(),
            context: Some(json!({
                "rex_operation": "control.open",
                "rex_api_code": "not_found",
            })),
        };
        assert!(!is_missing_block_read("block.method", &prereq_not_found));

        let unattributed = SendError {
            code: "backend_unavailable".into(),
            message: "gone".into(),
            context: Some(json!({ "rex_api_code": "not_found" })),
        };
        assert!(is_missing_block_read("block.method", &unattributed));
    }
}
