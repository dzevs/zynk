use super::{
    cli::Cli,
    control::Control,
    link::{RegisteredLabel, ServerStamp},
    wire::{unavailable, unsupported, Epoch},
    LiveServer,
};
use crate::{authority::native::Snapshot, core::message::SendError};
use serde_json::Value;
use std::path::PathBuf;
use tokio::{
    sync::Mutex,
    time::{timeout_at, Instant},
};

pub(super) const HELP: &str = "help.all";
pub(super) const HELP_BYTES: usize = 4 * 1024 * 1024;
pub(super) const HELP_OVERFLOW: &str = "Rex help.all exceeds the 4194304-byte response limit";

#[derive(Clone, Copy)]
pub(super) enum LocalProfile {
    Messaging,
    Holder,
    Attached,
}

#[derive(PartialEq, Eq)]
struct LocalKey {
    epoch: Epoch,
    native: Snapshot,
    socket: PathBuf,
}

#[derive(Default)]
pub(super) struct Cache {
    // Each cache belongs to one executable identity. Only the current local
    // and registered backend scopes occupy memory.
    local: Mutex<Option<(LocalKey, LocalCapabilities)>>,
    linked: Mutex<Option<LinkedCapabilities>>,
}

struct LinkedCapabilities {
    label: String,
    stamp: ServerStamp,
    verdict: Result<(), SendError>,
}

struct LocalCapabilities {
    messaging: Result<(), SendError>,
    holder: Result<(), SendError>,
    attached: Result<(), SendError>,
}

impl LocalCapabilities {
    fn require(&self, profile: LocalProfile) -> Result<(), SendError> {
        self.messaging.clone()?;
        match profile {
            LocalProfile::Messaging => Ok(()),
            LocalProfile::Holder => self.holder.clone(),
            LocalProfile::Attached => self.attached.clone(),
        }
    }
}

impl Cache {
    pub(super) async fn require_local(
        &self,
        cli: &Cli,
        live: &LiveServer,
        profile: LocalProfile,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let key = LocalKey {
            epoch: live.record.epoch.clone(),
            native: live.native,
            socket: live.record.socket.clone(),
        };
        let mut cache = timeout_at(deadline, self.local.lock())
            .await
            .map_err(|_| unavailable("Rex capability check deadline elapsed"))?;
        cli.probe_yield()?;
        if Instant::now() >= deadline {
            return Err(unavailable("Rex capability check deadline elapsed"));
        }
        if let Some((_, result)) = cache.as_ref().filter(|(previous, _)| previous == &key) {
            return result.require(profile);
        }
        let document = Control::describe(cli, live.clone(), deadline).await?;
        cli.check_file()?;
        let help = Help(&document);
        let result = LocalCapabilities {
            messaging: help.messaging(),
            holder: help.holder(),
            attached: help.carrier(),
        };
        cli.probe_yield()?;
        if Instant::now() >= deadline {
            return Err(unavailable("Rex capability check deadline elapsed"));
        }
        tracing::debug!(target: "zynk::rex_capabilities", scope = "local",
                        supported = result.messaging.is_ok(), "Rex help.all checked");
        let verdict = result.require(profile);
        *cache = Some((key, result));
        verdict
    }

    pub(super) async fn require_linked(
        &self,
        cli: &Cli,
        label: &RegisteredLabel,
        before: &ServerStamp,
        deadline: Instant,
    ) -> Result<(), SendError> {
        let mut cache = timeout_at(deadline, self.linked.lock())
            .await
            .map_err(|_| unavailable("Rex capability check deadline elapsed"))?;
        cli.probe_yield()?;
        if Instant::now() >= deadline {
            return Err(unavailable("Rex capability check deadline elapsed"));
        }
        if let Some(cached) = cache
            .as_ref()
            .filter(|cached| cached.label == label.as_str() && &cached.stamp == before)
        {
            return cached.verdict.clone();
        }
        use super::cli::LinkRead;
        let (version, document) = tokio::join!(
            cli.read_link(Some(label), LinkRead::Version, deadline),
            cli.read_link(Some(label), LinkRead::Help, deadline),
        );
        before.confirm_version(&version?)?;
        let help = document.map(|doc: Value| Help(&doc).peer());
        let result = match help {
            Ok(result) => result,
            Err(error) if error.code == "backend_unsupported" => Err(error),
            Err(error) => return Err(error),
        };
        let after: ServerStamp = cli
            .read_link(Some(label), LinkRead::Status, deadline)
            .await?;
        if &after != before {
            return Err(unavailable(
                "registered Rex scope changed during the capability check",
            ));
        }
        cli.check_file()?;
        tracing::debug!(target: "zynk::rex_capabilities", scope = "linked",
                        supported = result.is_ok(), "Rex help.all checked");
        *cache = Some(LinkedCapabilities {
            label: label.as_str().into(),
            stamp: after,
            verdict: result.clone(),
        });
        result
    }
}

struct Help<'a>(&'a Value);

impl Help<'_> {
    fn method(&self, name: &'static str) -> Result<Method<'_>, SendError> {
        find(self.0.get("methods"), "name", name)
            .map(|schema| Method { name, schema })
            .ok_or_else(|| unsupported(&format!("Rex method {name} is missing")))
    }

    fn block(&self, method: &'static str) -> Result<Method<'_>, SendError> {
        let Some((creator, name)) = method.rsplit_once('.') else {
            return Err(unsupported(&format!("Rex method {method} is missing")));
        };
        find(self.0.get("block_types"), "creator", creator)
            .and_then(|block| find(block.get("methods"), "name", name))
            .map(|schema| Method {
                name: method,
                schema,
            })
            .ok_or_else(|| unsupported(&format!("Rex method {method} is missing")))
    }

    fn status(&self) -> Result<Method<'_>, SendError> {
        let status = self.method("server.status")?;
        status.output(&[
            ("host_id", "string"),
            ("instance_id", "string"),
            ("pid", "integer"),
            ("api_revision", "integer"),
        ])?;
        Ok(status)
    }

    fn version(&self) -> Result<(), SendError> {
        self.method("server.version")?
            .output(&[("api_revision", "integer")])
    }

    fn catalog(&self) -> Result<Method<'_>, SendError> {
        self.method("session.list")?.output(&[
            ("sessions[].session_id", "string"),
            ("sessions[].label", "string"),
        ])?;
        self.method("session.attach_all")?
            .input(&[("event_scope", "string")])?;
        let blocks = self.method("session.list_blocks")?;
        blocks.input(&[("session_id", "string")])?;
        blocks.output(&[
            ("blocks[].block_id", "string"),
            ("blocks[].creator_name", "string"),
        ])?;
        Ok(blocks)
    }

    fn messaging(&self) -> Result<(), SendError> {
        self.method(HELP)?;
        self.version()?;
        self.status()?.output(&[
            ("session_count", "integer"),
            ("listeners[].primary", "boolean"),
            ("listeners[].endpoint", "string"),
            ("listeners[].transport", "string"),
            ("listeners[].admission", "string"),
            ("listeners[].addresses[]", "string"),
        ])?;
        self.method("server.whoami")?.output(&[
            ("principal.kind", "string"),
            ("principal.transport", "string"),
            ("principal.uid", "integer"),
        ])?;
        self.catalog()?
            .output(&[("blocks[].host_id", "string"), ("blocks[].label", "string")])?;
        self.method("block.method")?.input(&[
            ("session_id", "string"),
            ("block_id", "string"),
            ("method", "string"),
            ("args", ""),
        ])?;
        self.method("block.event")?.input(&[
            ("session_id", "string"),
            ("block_id", "string"),
            ("event.type", "string"),
            ("event.payload", ""),
        ])?;
        self.block("com.superlogical.terminal.process")?
            .output(&[("last_exit", "object")])?;
        self.block("com.superlogical.terminal.program_status")?
            .output(&[("records", "array"), ("records[].state", "string")])?;
        self.block("com.superlogical.terminal.modes")?.output(&[
            ("modes[].name", "string"),
            ("modes[].number", "integer"),
            ("modes[].set", "boolean"),
        ])
    }

    fn holder(&self) -> Result<(), SendError> {
        self.method("hosts.list")?
            .output(&[("hosts[].label", "string")])
    }

    fn carrier(&self) -> Result<(), SendError> {
        self.catalog()?.output(&[("blocks[].flavor", "string")])?;
        self.method("client.list")?
            .output(&[("clients[].client_id", "string")])?;
        self.block("com.superlogical.tunnel.info")?
            .output(&[("flavor", "string")])
    }

    fn peer(&self) -> Result<(), SendError> {
        self.method(HELP)?;
        self.version()?;
        self.status()?;
        self.carrier()?;
        let create = self.method("session.create")?;
        create.input(&[("label", "string")])?;
        create.output(&[("session_id", "string")])?;
        self.method("session.destroy")?
            .input(&[("session_id", "string")])
    }
}

fn find<'a>(rows: Option<&'a Value>, key: &str, name: &str) -> Option<&'a Value> {
    let mut matched = rows?
        .as_array()?
        .iter()
        .filter(|value| value[key].as_str() == Some(name));
    let first = matched.next()?;
    matched.next().is_none().then_some(first)
}

struct Method<'a> {
    name: &'static str,
    schema: &'a Value,
}

impl Method<'_> {
    fn input(&self, fields: &[(&str, &str)]) -> Result<(), SendError> {
        self.fields("input", fields)
    }

    fn output(&self, fields: &[(&str, &str)]) -> Result<(), SendError> {
        self.fields("output", fields)
    }

    // Required projections only. Optional fields used by live proofs (for
    // example child/owner and the direction-specific tunnel addresses) are
    // validated when relevant to that operation, not by their schema presence.
    fn fields(&self, direction: &str, fields: &[(&str, &str)]) -> Result<(), SendError> {
        let root = &self.schema[if direction == "input" {
            "input_schema"
        } else {
            "output_schema"
        }];
        for &(field, kind) in fields {
            let Some(schema) = property(root, field) else {
                return Err(unsupported(&format!(
                    "Rex method {} lacks {direction} field {field}",
                    self.name
                )));
            };
            if !kind.is_empty() && !has_type(schema, kind) {
                return Err(unsupported(&format!(
                    "Rex method {} has incompatible {direction} field {field}; expected {kind}",
                    self.name
                )));
            }
        }
        Ok(())
    }
}

fn property<'a>(mut schema: &'a Value, path: &str) -> Option<&'a Value> {
    for name in path.split('.') {
        if let Some(name) = name.strip_suffix("[]") {
            let array = schema.get("properties")?.get(name)?;
            schema = array.get("items").filter(|_| has_type(array, "array"))?;
        } else {
            schema = schema.get("properties")?.get(name)?;
        }
    }
    Some(schema)
}

fn has_type(schema: &Value, expected: &str) -> bool {
    let kind = &schema["type"];
    kind == expected
        || kind
            .as_array()
            .is_some_and(|types| types.iter().any(|kind| kind == expected))
}
