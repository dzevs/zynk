use super::{
    cli::Cli,
    control::Control,
    link::{RegisteredLabel, ServerStamp},
    scope::ScopeError,
    wire::{unavailable, unsupported, Epoch},
    LiveServer,
};
use crate::{authority::native::Snapshot, core::message::SendError};
use attempt::{Access, Attempts};
use serde_json::Value;
use std::{borrow::Cow, collections::BTreeSet, path::PathBuf};
use tokio::time::Instant;
mod attempt;

mod help_json;
pub(super) use help_json::HelpJson;

pub(super) const HELP: &str = "help.all";
pub(super) const HELP_BYTES: usize = 4 * 1024 * 1024;
const SCHEMA_VISIT_LIMIT: usize = 4096;
const SCHEMA_DEPTH_LIMIT: usize = 64;

pub(super) enum HelpDocument {
    Inventory(Value),
    Unusable(&'static str),
}

pub(super) fn unusable_help(cause: &'static str) -> SendError {
    SendError {
        code: "rex_help_unusable".into(),
        message: cause.into(),
        context: Some(serde_json::json!({"rex_help_cause":cause})),
    }
}

impl HelpDocument {
    pub(super) fn read(result: Result<Value, SendError>) -> Result<Self, SendError> {
        match result {
            Ok(document) => Ok(match validate_inventory(&document) {
                Ok(()) => Self::Inventory(document),
                Err(cause) => Self::Unusable(cause),
            }),
            Err(error) if error.code == "rex_help_unusable" => {
                let cause = error
                    .context
                    .as_ref()
                    .and_then(|c| c["rex_help_cause"].as_str());
                Ok(Self::Unusable(match cause {
                    Some("missing") => "missing",
                    Some("too_large") => "too_large",
                    Some("ambiguous") => "ambiguous",
                    _ => "malformed",
                }))
            }
            Err(error) => Err(error),
        }
    }

    fn help(&self) -> Option<Help<'_>> {
        match self {
            Self::Inventory(document) => Some(Help(document)),
            Self::Unusable(_) => None,
        }
    }

    fn warn_if_unusable(&self, scope: &'static str) {
        if let Self::Unusable(cause) = self {
            tracing::warn!(target: "zynk::rex_capabilities", scope,
                "Rex help.all unusable ({cause}); capability admission left to runtime checks");
        }
    }
}

fn named_rows<'a>(value: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    let rows = value.as_array()?;
    let mut seen = BTreeSet::new();
    for row in rows {
        let name = row[key].as_str().filter(|name| !name.is_empty())?;
        if !seen.insert(name) {
            return None;
        }
    }
    Some(rows)
}

fn validate_inventory(document: &Value) -> Result<(), &'static str> {
    let Some(methods) = named_rows(&document["methods"], "name") else {
        return Err("malformed");
    };
    let Some(blocks) = named_rows(&document["block_types"], "creator") else {
        return Err("malformed");
    };
    if !blocks
        .iter()
        .all(|row| named_rows(&row["methods"], "name").is_some())
    {
        return Err("malformed");
    }
    if !methods.iter().any(|row| row["name"] == HELP) {
        return Err("missing");
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum LocalProfile {
    Messaging,
    Holder,
    Attached,
}

#[derive(Clone, PartialEq, Eq)]
struct LocalKey {
    epoch: Epoch,
    native: Snapshot,
    socket: PathBuf,
}

#[derive(Default)]
pub(super) struct Cache {
    // Each cache belongs to one executable identity. Only the current local
    // and registered backend scopes occupy memory.
    local: Attempts<LocalKey, LocalCapabilities>,
    linked: Attempts<LinkedKey, Admission>,
}

#[derive(Clone, PartialEq, Eq)]
struct LinkedKey {
    label: String,
    stamp: ServerStamp,
}

#[derive(Clone)]
struct LocalCapabilities {
    admission: Admission,
    messaging: Result<(), SendError>,
    holder: Result<(), SendError>,
    attached: Result<(), SendError>,
}

#[derive(Clone)]
enum Admission {
    Verified,
    Indeterminate(&'static str),
}

impl Admission {
    fn from_document(document: &HelpDocument) -> Self {
        match document {
            HelpDocument::Inventory(_) => Self::Verified,
            HelpDocument::Unusable(cause) => Self::Indeterminate(cause),
        }
    }

    fn status(&self) -> Value {
        match self {
            Self::Verified => serde_json::json!({"state":"verified"}),
            Self::Indeterminate(cause) => {
                serde_json::json!({"state":"indeterminate","cause":cause})
            }
        }
    }

    fn result_status(&self, result: &Result<(), SendError>) -> Value {
        match result {
            Ok(()) => self.status(),
            Err(error) => unsupported_status(error),
        }
    }
}

fn unsupported_status(error: &SendError) -> Value {
    if error.code == "backend_unsupported" {
        serde_json::json!({"state":"unsupported","code":error.code,"message":error.message})
    } else {
        Value::Null
    }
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
        cli.probe_yield()?;
        if Instant::now() >= deadline {
            return Err(unavailable("Rex capability check deadline elapsed"));
        }
        let leader = match self.local.enter(key)? {
            Access::Known(result) => return result.require(profile),
            Access::Waiting(flight) => {
                return attempt::wait(flight, deadline).await?.require(profile)
            }
            Access::Leading(leader) => leader,
        };
        let result = self.check_local(cli, live, deadline).await;
        leader.finish(result, true)?.require(profile)
    }

    async fn check_local(
        &self,
        cli: &Cli,
        live: &LiveServer,
        deadline: Instant,
    ) -> Result<LocalCapabilities, SendError> {
        // Once admitted, finish this single fetch and its identity bracket.
        // Foreground arrival must not discard the document a waiter needs.
        let checking = cli.without_probe();
        let document = Control::describe(&checking, live.clone(), deadline).await?;
        cli.check_file()?;
        document.warn_if_unusable("local");
        let help = document.help();
        let result = LocalCapabilities {
            admission: Admission::from_document(&document),
            messaging: help.as_ref().map_or(Ok(()), Help::messaging),
            holder: help.as_ref().map_or(Ok(()), Help::holder),
            attached: help.as_ref().map_or(Ok(()), Help::carrier),
        };
        if Instant::now() >= deadline {
            return Err(unavailable("Rex capability check deadline elapsed"));
        }
        tracing::debug!(target: "zynk::rex_capabilities", scope = "local",
                        supported = result.messaging.is_ok(), "Rex help.all checked");
        Ok(result)
    }

    pub(super) async fn require_linked(
        &self,
        cli: &Cli,
        label: &RegisteredLabel,
        before: &ServerStamp,
        deadline: Instant,
    ) -> Result<(), ScopeError> {
        cli.probe_yield()?;
        if Instant::now() >= deadline {
            return Err(unavailable("Rex capability check deadline elapsed").into());
        }
        let key = LinkedKey {
            label: label.as_str().into(),
            stamp: before.clone(),
        };
        let leader = match self.linked.enter(key)? {
            Access::Known(_) => return Ok(()),
            Access::Waiting(flight) => {
                return attempt::wait(flight, deadline)
                    .await
                    .map(|_| ())
                    .map_err(ScopeError::from)
            }
            Access::Leading(leader) => leader,
        };
        let result = self.check_linked(cli, label, before, deadline).await;
        let cache = result.is_ok();
        leader
            .finish(result.map_err(SendError::from), cache)
            .map(|_| ())
            .map_err(ScopeError::from)
    }

    async fn check_linked(
        &self,
        cli: &Cli,
        label: &RegisteredLabel,
        before: &ServerStamp,
        deadline: Instant,
    ) -> Result<Admission, ScopeError> {
        use super::cli::LinkRead;
        before.validate()?;
        let checking = cli.without_probe();
        let (version, document) = tokio::join!(
            checking.read_link(Some(label), LinkRead::Version, deadline),
            checking.read_link(Some(label), LinkRead::Help, deadline),
        );
        before.confirm_version(&version?)?;
        let document = HelpDocument::read(document)?;
        let result = document.help().map_or(Ok(()), |help| help.peer());
        let after: ServerStamp = checking
            .read_link(Some(label), LinkRead::Status, deadline)
            .await?;
        after.validate()?;
        if &after != before {
            return Err(ScopeError::changed(unavailable(
                "registered Rex scope changed during the capability check",
            )));
        }
        cli.check_file()?;
        document.warn_if_unusable("linked");
        tracing::debug!(target: "zynk::rex_capabilities", scope = "linked",
                        supported = result.is_ok(), "Rex help.all checked");
        result?;
        Ok(Admission::from_document(&document))
    }

    pub(super) fn status(&self) -> Value {
        let local = self.local.last().map(|(key, result)| {
            let mut status = match result {
                Ok(result) => {
                    let mut status = result.admission.result_status(&result.messaging);
                    status["profiles"] = serde_json::json!({
                        "messaging":result.admission.result_status(&result.messaging),
                        "holder":result.admission.result_status(&result.holder),
                        "attached":result.admission.result_status(&result.attached),
                    });
                    status
                }
                Err(error) => unsupported_status(&error),
            };
            if status.is_object() {
                status["host_id"] = key.epoch.host_id.into();
                status["instance_id"] = key.epoch.instance_id.into();
            }
            status
        });
        let linked = self.linked.last().map(|(key, result)| {
            let mut status = match result {
                Ok(admission) => admission.status(),
                Err(error) => unsupported_status(&error),
            };
            if status.is_object() {
                status["registered_label"] = key.label.into();
                status["host_id"] = key.stamp.host_id.into();
                status["instance_id"] = key.stamp.instance_id.into();
            }
            status
        });
        serde_json::json!({"local":local,"linked":linked})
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
        let input = self.method("block.event")?;
        input.input(&[
            ("session_id", "string"),
            ("block_id", "string"),
            ("event.type", "string"),
            ("event.payload", ""),
        ])?;
        input.literal("event.type", "paste")?;
        input.literal("event.type", "key")?;
        self.block("com.superlogical.terminal.process")?
            .output(&[("last_exit", "")])?;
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
    fn literal(&self, field: &str, value: &'static str) -> Result<(), SendError> {
        let root = &self.schema["input_schema"];
        let path = field_path(field);
        let mut remaining = SCHEMA_VISIT_LIMIT;
        let result = project(
            SchemaScope::root(root),
            root,
            &path,
            Expected::Literal(value),
            &mut remaining,
            SCHEMA_DEPTH_LIMIT,
        );
        if result == Projection::Incompatible {
            return Err(unsupported(&format!(
                "Rex method {} excludes required input {field} value {value}",
                self.name
            )));
        }
        Ok(())
    }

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
            match project(
                SchemaScope::root(root),
                root,
                &path,
                Expected::Kind(kind),
                &mut remaining,
                SCHEMA_DEPTH_LIMIT,
            ) {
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

#[derive(Clone, Copy)]
enum Expected<'a> {
    Kind(&'a str),
    Literal(&'a str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Unspecified,
    Legacy,
    Applied,
    Unsupported,
}

#[derive(Clone, Copy)]
struct SchemaScope<'a> {
    resource: &'a Value,
    dialect: Dialect,
}

impl<'a> SchemaScope<'a> {
    fn root(resource: &'a Value) -> Self {
        Self {
            resource,
            dialect: Dialect::Unspecified,
        }
        .at(resource)
    }

    fn at(mut self, schema: &'a Value) -> Self {
        if schema["$id"]
            .as_str()
            .is_some_and(|id| !id.starts_with('#'))
        {
            self.resource = schema;
        }
        if let Some(dialect) = schema.get("$schema") {
            self.dialect = match dialect.as_str().map(|s| s.trim_end_matches('#')) {
                Some(
                    "https://json-schema.org/draft/2020-12/schema"
                    | "https://json-schema.org/draft/2019-09/schema",
                ) => Dialect::Applied,
                Some(
                    "http://json-schema.org/draft-07/schema"
                    | "https://json-schema.org/draft-07/schema",
                ) => Dialect::Legacy,
                _ => Dialect::Unsupported,
            };
        }
        self
    }
}

fn ref_has_siblings(schema: &Value) -> bool {
    schema.as_object().is_some_and(|fields| {
        fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "$ref"
                    | "$id"
                    | "$schema"
                    | "$anchor"
                    | "$defs"
                    | "definitions"
                    | "$comment"
                    | "title"
                    | "description"
                    | "examples"
                    | "default"
                    | "deprecated"
                    | "readOnly"
                    | "writeOnly"
            )
        })
    })
}

fn project<'a>(
    scope: SchemaScope<'a>,
    schema: &'a Value,
    path: &[Step<'_>],
    expected: Expected<'_>,
    remaining: &mut usize,
    depth: usize,
) -> Projection {
    use Projection::*;
    if depth == 0 || *remaining == 0 {
        return Indeterminate;
    }
    *remaining -= 1;
    let scope = scope.at(schema);
    if scope.dialect == Dialect::Unsupported
        || schema.get("enum").is_some_and(|values| !values.is_array())
        || schema.get("$dynamicRef").is_some()
        || schema.get("$recursiveRef").is_some()
        || schema.get("$ref").is_some_and(|reference| {
            !reference
                .as_str()
                .is_some_and(|reference| reference.starts_with('#'))
                || (ref_has_siblings(schema) && scope.dialect != Dialect::Applied)
        })
    {
        return Indeterminate;
    }
    let mut descend =
        |node, rest: &[Step<'_>]| project(scope, node, rest, expected, remaining, depth - 1);
    let direct = match path {
        [] => match expected {
            Expected::Kind("") => return Compatible,
            Expected::Kind(kind) => schema.get("type").map(|types| type_projection(types, kind)),
            Expected::Literal(value) => literal_projection(schema, value),
        },
        [Step::Property(name), rest @ ..] => {
            match schema.get("properties").and_then(Value::as_object) {
                Some(fields) => fields
                    .get(*name)
                    .map(|node| descend(node, rest))
                    .or_else(|| {
                        Some(if closed_object(schema) {
                            Missing
                        } else {
                            Indeterminate
                        })
                    }),
                None if excludes_type(schema, "object") || closed_object(schema) => Some(Missing),
                None => None,
            }
        }
        [Step::Item, ..] if schema.get("prefixItems").is_some() => Some(Indeterminate),
        [Step::Item, rest @ ..] => match schema.get("items") {
            Some(node) => Some(descend(node, rest)),
            None if excludes_type(schema, "array") => Some(Missing),
            None => None,
        },
    };
    let literal = matches!(expected, Expected::Literal(_));
    if literal && direct == Some(Incompatible) {
        return Incompatible;
    }
    if !literal && direct == Some(Compatible) {
        return Compatible;
    }
    let mut result = direct;
    if let Some(reference) = schema.get("$ref") {
        let target = reference
            .as_str()
            .and_then(|name| local_ref(scope, name, remaining));
        let verdict = target.map_or(Indeterminate, |(scope, node)| {
            project(scope, node, path, expected, remaining, depth - 1)
        });
        if literal && verdict == Incompatible {
            return Incompatible;
        }
        result = result.max(Some(verdict));
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if !literal && result == Some(Compatible) {
            break;
        }
        if let Some(alternatives) = schema.get(key) {
            let mut branches = None;
            match alternatives.as_array().filter(|values| !values.is_empty()) {
                Some(values) => {
                    for alternative in values {
                        if *remaining == 0 {
                            branches = branches.max(Some(Indeterminate));
                            break;
                        }
                        let verdict =
                            project(scope, alternative, path, expected, remaining, depth - 1);
                        // Every allOf member and a referenced schema must
                        // accept a required literal. Union branches offer
                        // alternatives and retain indeterminate outcomes.
                        if literal && key == "allOf" && verdict == Incompatible {
                            return Incompatible;
                        }
                        branches = branches.max(Some(verdict));
                        if verdict == Compatible && !(literal && key == "allOf") {
                            break;
                        }
                    }
                }
                None => branches = Some(Indeterminate),
            }
            if literal && branches == Some(Incompatible) {
                return Incompatible;
            }
            result = result.max(branches);
        }
    }
    result.unwrap_or(Indeterminate)
}

fn closed_object(schema: &Value) -> bool {
    schema["additionalProperties"] == false
        && schema.get("patternProperties").is_none()
        && schema.get("unevaluatedProperties").is_none()
}

fn literal_projection(schema: &Value, expected: &str) -> Option<Projection> {
    if let Some(value) = schema.get("const") {
        return Some(if value == expected {
            Projection::Compatible
        } else {
            Projection::Incompatible
        });
    }
    if let Some(values) = schema.get("enum") {
        return Some(match values.as_array() {
            Some(values) if values.iter().any(|value| value == expected) => Projection::Compatible,
            Some(_) => Projection::Incompatible,
            None => Projection::Indeterminate,
        });
    }
    if excludes_type(schema, "string") {
        return Some(Projection::Incompatible);
    }
    None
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

fn local_ref<'a>(
    scope: SchemaScope<'a>,
    reference: &str,
    remaining: &mut usize,
) -> Option<(SchemaScope<'a>, &'a Value)> {
    let fragment = decode_fragment(reference.strip_prefix('#')?)?;
    if fragment.is_empty() {
        return Some((scope, scope.resource));
    }
    if let Some(pointer) = fragment.strip_prefix('/') {
        let mut target_scope = scope;
        let mut target = scope.resource;
        let mut prefix = String::new();
        for token in pointer.split('/') {
            *remaining = remaining.checked_sub(1)?;
            prefix.push('/');
            prefix.push_str(token);
            target = scope.resource.pointer(&prefix)?;
            target_scope = target_scope.at(target);
        }
        return Some((target_scope, target));
    }
    let mut pending = vec![(scope, scope.resource)];
    let mut found = None;
    while let Some((parent, node)) = pending.pop() {
        *remaining = remaining.checked_sub(1)?;
        let current = parent.at(node);
        // Anchors belong to this resource; an embedded resource owns its own.
        if !std::ptr::eq(current.resource, scope.resource) {
            continue;
        }
        if node["$anchor"].as_str() == Some(&fragment)
            || node["$id"].as_str().and_then(|id| id.strip_prefix('#')) == Some(&fragment)
        {
            if found.is_some() {
                return None;
            }
            found = Some((current, node));
        }
        match node {
            Value::Object(children) => {
                if pending.len() + children.len() > *remaining {
                    return None;
                }
                pending.extend(children.values().map(|child| (current, child)));
            }
            Value::Array(children) => {
                if pending.len() + children.len() > *remaining {
                    return None;
                }
                pending.extend(children.iter().map(|child| (current, child)));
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
