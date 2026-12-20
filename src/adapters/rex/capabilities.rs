use super::{
    cli::Cli,
    control::Control,
    link::{RegisteredLabel, ServerStamp},
    wire::{unavailable, unsupported, Epoch},
    LiveServer,
};
use crate::{authority::native::Snapshot, core::message::SendError};
use serde_json::Value;
use std::{borrow::Cow, path::PathBuf};
use tokio::{
    sync::Mutex,
    time::{timeout_at, Instant},
};

pub(super) const HELP: &str = "help.all";
pub(super) const HELP_BYTES: usize = 4 * 1024 * 1024;
pub(super) const HELP_OVERFLOW: &str = "Rex help.all exceeds the 4194304-byte response limit";
const SCHEMA_VISIT_LIMIT: usize = 4096;
const SCHEMA_DEPTH_LIMIT: usize = 64;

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
            let path = field_path(field);
            let mut remaining = SCHEMA_VISIT_LIMIT;
            match project(root, root, &path, kind, &mut remaining, SCHEMA_DEPTH_LIMIT) {
                Projection::Missing => {
                    return Err(unsupported(&format!(
                        "Rex method {} lacks {direction} field {field}",
                        self.name
                    )))
                }
                Projection::Incompatible => {
                    return Err(unsupported(&format!(
                        "Rex method {} has incompatible {direction} field {field}; expected {kind}",
                        self.name
                    )))
                }
                Projection::Indeterminate => {
                    tracing::debug!(target: "zynk::rex_capabilities", method = self.name,
                        direction, field, "Rex schema projection left to runtime checks");
                }
                Projection::Compatible => {}
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Step<'a> {
    Property(&'a str),
    Item,
}

fn field_path(field: &str) -> Vec<Step<'_>> {
    let mut path = Vec::new();
    for name in field.split('.') {
        if let Some(name) = name.strip_suffix("[]") {
            path.push(Step::Property(name));
            path.push(Step::Item);
        } else {
            path.push(Step::Property(name));
        }
    }
    path
}

// Admission asks whether any branch can supply a field of the expected kind.
// An unknown branch takes precedence over a negative result.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Projection {
    Missing,
    Incompatible,
    Indeterminate,
    Compatible,
}

fn project(
    root: &Value,
    schema: &Value,
    path: &[Step<'_>],
    expected: &str,
    remaining: &mut usize,
    depth: usize,
) -> Projection {
    use Projection::*;
    if depth == 0 || *remaining == 0 {
        return Indeterminate;
    }
    *remaining -= 1;
    let mut descend =
        |node: &Value, rest: &[Step<'_>]| project(root, node, rest, expected, remaining, depth - 1);
    let direct = match path {
        [] if expected.is_empty() => return Compatible,
        [] => schema
            .get("type")
            .map(|kind| type_projection(kind, expected)),
        [Step::Property(name), rest @ ..] => {
            match schema.get("properties").and_then(Value::as_object) {
                Some(fields) => Some(
                    fields
                        .get(*name)
                        .map_or(Missing, |node| descend(node, rest)),
                ),
                None if excludes_type(schema, "object") => Some(Missing),
                None => None,
            }
        }
        [Step::Item, rest @ ..] => match schema.get("items") {
            Some(node) => Some(descend(node, rest)),
            None if excludes_type(schema, "array") => Some(Missing),
            None => None,
        },
    };
    if direct == Some(Compatible) {
        return Compatible;
    }
    let mut result = direct;
    if let Some(reference) = schema.get("$ref") {
        let target = reference
            .as_str()
            .and_then(|name| local_ref(root, name, remaining));
        let verdict = target.map_or(Indeterminate, |node| {
            project(root, node, path, expected, remaining, depth - 1)
        });
        result = result.max(Some(verdict));
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if result == Some(Compatible) {
            break;
        }
        if let Some(alternatives) = schema.get(key) {
            match alternatives.as_array().filter(|values| !values.is_empty()) {
                Some(values) => {
                    for alternative in values {
                        if *remaining == 0 {
                            result = result.max(Some(Indeterminate));
                            break;
                        }
                        let verdict =
                            project(root, alternative, path, expected, remaining, depth - 1);
                        result = result.max(Some(verdict));
                        if verdict == Compatible {
                            break;
                        }
                    }
                }
                None => result = result.max(Some(Indeterminate)),
            }
        }
    }
    result.unwrap_or(Indeterminate)
}

fn excludes_type(schema: &Value, kind: &str) -> bool {
    type_projection(&schema["type"], kind) == Projection::Incompatible
}

fn type_projection(kind: &Value, expected: &str) -> Projection {
    let compare = |kind: &Value| match kind.as_str() {
        Some(actual) if actual == expected || (actual == "number" && expected == "integer") => {
            Projection::Compatible
        }
        Some("array" | "object" | "string" | "integer" | "number" | "boolean" | "null") => {
            Projection::Incompatible
        }
        _ => Projection::Indeterminate,
    };
    match kind.as_array() {
        Some(kinds) => kinds
            .iter()
            .map(compare)
            .max()
            .unwrap_or(Projection::Indeterminate),
        None => compare(kind),
    }
}

fn local_ref<'a>(root: &'a Value, reference: &str, remaining: &mut usize) -> Option<&'a Value> {
    let fragment = decode_fragment(reference.strip_prefix('#')?)?;
    if fragment.is_empty() || fragment.starts_with('/') {
        return root.pointer(&fragment);
    }
    let mut pending = vec![root];
    let mut found = None;
    while let Some(node) = pending.pop() {
        *remaining = remaining.checked_sub(1)?;
        if node["$anchor"].as_str() == Some(&fragment)
            || node["$id"].as_str().and_then(|id| id.strip_prefix('#')) == Some(&fragment)
        {
            if found.is_some() {
                return None;
            }
            found = Some(node);
        }
        match node {
            Value::Object(children) => {
                if pending.len() + children.len() > *remaining {
                    return None;
                }
                pending.extend(children.values());
            }
            Value::Array(children) => {
                if pending.len() + children.len() > *remaining {
                    return None;
                }
                pending.extend(children);
            }
            _ => {}
        }
    }
    found
}

fn decode_fragment(fragment: &str) -> Option<Cow<'_, str>> {
    if !fragment.contains('%') {
        return Some(Cow::Borrowed(fragment));
    }
    let mut input = fragment.bytes();
    let mut decoded = Vec::with_capacity(fragment.len());
    while let Some(byte) = input.next() {
        let byte = if byte == b'%' {
            let first = char::from(input.next()?).to_digit(16)?;
            let second = char::from(input.next()?).to_digit(16)?;
            (first * 16 + second) as u8
        } else {
            byte
        };
        decoded.push(byte);
    }
    String::from_utf8(decoded).ok().map(Cow::Owned)
}
