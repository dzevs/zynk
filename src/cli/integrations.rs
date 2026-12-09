use super::execution::{load_config, Locations};
use crate::{core::header::escape_metadata, store::db::DbError};
use files::{conflict, Image};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

mod files;

const HOOK: &str = "__internal codex-session-start";
const TRUST_FIX: &str = "Open Codex /hooks, approve the zynk-v4 entry, then start a new session.";

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Agent {
    Claude,
    Codex,
    Pi,
}

impl Agent {
    const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Pi];

    pub(super) fn parse(value: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|agent| agent.name() == value)
            .ok_or_else(|| "agent must be claude, codex or pi".into())
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    fn skill_dir(self) -> &'static str {
        match self {
            Self::Claude => ".claude/skills",
            Self::Codex => ".agents/skills",
            Self::Pi => ".pi/agent/skills",
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum Action {
    Install { agent: Agent, skill_only: bool },
    Uninstall { agent: Agent },
    Status { json: bool, skill_only: bool },
}

impl Action {
    pub(super) fn command(&self) -> &'static str {
        match self {
            Self::Install {
                skill_only: true, ..
            } => "zynk skill install",
            Self::Install { .. } => "zynk integration install",
            Self::Uninstall { .. } => "zynk integration uninstall",
            Self::Status {
                skill_only: true, ..
            } => "zynk skill status",
            Self::Status { .. } => "zynk integration status",
        }
    }
}

fn quoted(path: &Path) -> Result<String, DbError> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .filter(|_| path.is_absolute())
        .ok_or_else(|| {
            conflict("integration commands require absolute UTF-8 paths without controls")
        })?;
    Ok(shell_word(text))
}

fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

fn invocation() -> Result<String, DbError> {
    let binary = std::env::current_exe()
        .map_err(|error| DbError::new("integration_io", format!("current executable: {error}")))?;
    quoted(&binary)
}

pub(super) fn guide() -> Result<String, DbError> {
    let binary = invocation()?;
    Ok(format!(
        "# Zynk v4 message guide ({})\n\n\
         Use {binary} wherever `zynk` appears below, not a v3 binary on PATH.\n\
         For a non-default installation use the v4 service's configured namespace.\n\n\
         - `zynk who` lists current Rex message targets; `zynk whoami` proves your sender.\n\
         - `zynk send TARGET [--type TYPE] [--trace ID] -- TEXT` starts or continues a conversation.\n\
         - `zynk reply TARGET [--type TYPE] -- TEXT` replies in that conversation.\n\
         - `zynk inbox`, `zynk thread ID` and `zynk trace ID` read history.\n\
         - A blocked target needs its operator to answer the dialog. Ordinary sends refuse without typing.\n\
         - For `delivery_unknown`, keep the request ID and reconcile with `--retry-request ID`.\n\
         - On Linux and macOS, run Codex without its shared daemon: `codex --no-daemon` for this session, or `daemon_auto_start = false` in the `[features]` table. Approve the zynk-v4 SessionStart entry in `/hooks` and start a new session.\n\
         - Codex needs an approval policy that permits on-request approval for local zynk access: Unix socket on Linux, Mach lookup on macOS. Approve the specific command once, or use a saved approval limited to the exact zynk command prefix. Keep the sandbox enabled.\n\
         - Use Rex for terminal/session management. This binary cannot reach v3 panes.\n",
        env!("CARGO_PKG_VERSION")
    ))
}

pub(super) struct Assets<'a> {
    locations: &'a Locations,
    home: PathBuf,
    binary: String,
    stub: String,
}

impl<'a> Assets<'a> {
    pub(super) fn discover(locations: &'a Locations) -> Result<Self, DbError> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
            .ok_or_else(|| conflict("integration commands require an absolute HOME"))?;
        let binary = invocation()?;
        let stub = format!(
            "---\nname: zynk-v4\ndescription: Send, reply to, and read Zynk v4 messages.\n---\n\n\
             Run the installed binary's guide:\n\n```sh\n{binary} --skill\n```\n"
        );
        Ok(Self {
            locations,
            home,
            binary,
            stub,
        })
    }

    fn skill(&self, agent: Agent) -> PathBuf {
        self.home.join(agent.skill_dir()).join("zynk-v4/SKILL.md")
    }

    fn hooks(&self) -> PathBuf {
        self.home.join(".codex/hooks.json")
    }

    fn hook(&self) -> Result<Value, DbError> {
        let socket = self
            .locations
            .socket
            .as_ref()
            .map_err(|error| conflict(error.clone()))?;
        let instance = load_config(self.locations)?.instance;
        Ok(json!({"hooks": [{
            "type": "command",
            "command": format!("{} {HOOK} {} {} >/dev/null 2>&1 || :",
                self.binary, quoted(socket)?, shell_word(&instance)),
            "timeout": 10
        }]}))
    }

    fn skill_state(&self, file: Option<&Image>) -> &'static str {
        match file {
            None => "missing",
            Some(image) if image.bytes == self.stub.as_bytes() => "installed",
            Some(_) => "modified",
        }
    }

    fn hook_state(&self) -> Result<&'static str, DbError> {
        let Some(file) = files::read(&self.hooks())? else {
            return Ok("missing");
        };
        let config = parse_hooks(Some(&file))?;
        let ours = managed_group(groups(&config)?)?;
        match ours {
            None => Ok("missing"),
            Some((_, installed)) if installed == &self.hook()? => Ok("installed"),
            Some(_) => Ok("modified"),
        }
    }

    pub(super) fn status(&self, skill_only: bool) -> Value {
        let mut rows = serde_json::Map::new();
        for agent in Agent::ALL {
            let path = self.skill(agent);
            let existing = files::read(&path);
            let skill = existing
                .as_ref()
                .map_or("modified", |image| self.skill_state(image.as_ref()));
            let mut row = json!({"skill":skill,"skill_path":path});
            if skill == "installed" {
                row["skill_sha256"] = hash(self.stub.as_bytes()).into();
            } else {
                row["skill_fix"] = format!("{} skill install {}", self.binary, agent.name()).into();
            }
            if !skill_only {
                if matches!(agent, Agent::Codex) {
                    let hook = self.hook_state().unwrap_or("modified");
                    row["hook"] = hook.into();
                    row["hook_path"] = json!(self.hooks());
                    row["trust"] = "unknown".into();
                    row["trust_fix"] = TRUST_FIX.into();
                    if hook != "installed" {
                        row["hook_fix"] =
                            format!("{} integration install codex", self.binary).into();
                    }
                } else {
                    row["hook"] = "not_required".into();
                }
            }
            rows.insert(agent.name().into(), row);
        }
        Value::Object(rows)
    }

    pub(super) fn change(&self, action: &Action) -> Result<Value, DbError> {
        let (agent, install, edit_hook) = match *action {
            Action::Install { agent, skill_only } => (agent, true, !skill_only),
            Action::Uninstall { agent } => (agent, false, true),
            Action::Status { .. } => return Err(conflict("status does not edit integrations")),
        };
        let path = self.skill(agent);
        let file = files::read(&path)?;
        if self.skill_state(file.as_ref()) == "modified" {
            return Err(conflict(format!(
                "{} has local changes; left alone",
                path.display()
            )));
        }
        let hook_change = if matches!(agent, Agent::Codex) && edit_hook {
            self.change_hook(install)?
        } else {
            None
        };
        match (install, file.as_ref()) {
            (true, None) => files::write(&path, None, self.stub.as_bytes())?,
            (false, Some(file)) => files::remove(&path, file)?,
            _ => {}
        }
        let mut result = json!({
            "result": "ok", "command": action.command(), "agent": agent.name(),
            "skill": if install {"installed"} else {"missing"}, "skill_path": path,
        });
        if let Some(change) = hook_change {
            result["hook_change"] = change;
        }
        if install && edit_hook && matches!(agent, Agent::Codex) {
            result["next"] = TRUST_FIX.into();
        }
        Ok(result)
    }

    fn change_hook(&self, install: bool) -> Result<Option<Value>, DbError> {
        let path = self.hooks();
        let before = files::read(&path)?;
        let mut config = parse_hooks(before.as_ref())?;
        let current = groups(&config)?;
        let found = managed_group(current)?;
        match (found, install) {
            (None, false) => return Ok(None),
            (Some((_, installed)), true) if installed == &self.hook()? => return Ok(None),
            (Some((index, installed)), false) if installed == &self.hook()? => {
                if index + 1 != current.len() {
                    return Err(conflict("a later Codex SessionStart group exists; removing ours would shift its trust index"));
                }
            }
            (None, true) => {}
            _ => {
                return Err(conflict(
                    "the managed Codex SessionStart group was modified; left alone",
                ))
            }
        }
        if install {
            let mut updated = current.to_vec();
            updated.push(self.hook()?);
            config["hooks"]["SessionStart"] = Value::Array(updated);
        } else {
            config["hooks"]["SessionStart"] = Value::Array(current[..current.len() - 1].to_vec());
        }
        let mut next = serde_json::to_vec_pretty(&config)
            .map_err(|error| conflict(format!("cannot encode hooks.json: {error}")))?;
        next.push(b'\n');
        let backup = before
            .as_ref()
            .map(|image| files::backup(&self.locations.state, &image.bytes))
            .transpose()?;
        files::write(&path, before.as_ref(), &next)?;
        Ok(Some(json!({
            "path": path,
            "backup": backup,
            "before_sha256": before.as_ref().map(|image| hash(&image.bytes)),
            "after_sha256": hash(&next),
        })))
    }
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn parse_hooks(image: Option<&Image>) -> Result<Value, DbError> {
    let value = match image {
        Some(file) => serde_json::from_slice(&file.bytes)
            .map_err(|error| conflict(format!("cannot parse Codex hooks.json: {error}")))?,
        None => json!({"hooks": {}}),
    };
    if !value.is_object() || value.get("hooks").is_some_and(|hooks| !hooks.is_object()) {
        return Err(conflict(
            "Codex hooks.json needs an object and an object-valued hooks field",
        ));
    }
    Ok(value)
}

fn groups(config: &Value) -> Result<&[Value], DbError> {
    match config.pointer("/hooks/SessionStart") {
        Some(Value::Array(groups)) => Ok(groups),
        None => Ok(&[]),
        _ => Err(conflict(
            "Codex SessionStart must be an array; left unchanged",
        )),
    }
}

fn managed_group(groups: &[Value]) -> Result<Option<(usize, &Value)>, DbError> {
    let mut matches = groups.iter().enumerate().filter(|(_, group)| {
        group["hooks"].as_array().is_some_and(|hooks| {
            hooks.iter().any(|hook| {
                hook["command"]
                    .as_str()
                    .is_some_and(|command| command.contains(HOOK))
            })
        })
    });
    let group = matches.next();
    if matches.next().is_some() {
        return Err(conflict(
            "multiple managed Codex SessionStart groups; left unchanged",
        ));
    }
    Ok(group)
}

pub(super) fn human_status(rows: &Value) -> String {
    let mut output = String::new();
    for agent in Agent::ALL {
        let row = &rows[agent.name()];
        let string = |key: &str| escape_metadata(row[key].as_str().unwrap_or("unknown"));
        output.push_str(&format!("{}: skill {}", agent.name(), string("skill")));
        if let Some(hook) = row["hook"].as_str() {
            output.push_str(&format!(", hook {}", hook.replace('_', " ")));
        }
        if row.get("trust").is_some() {
            output.push_str(&format!(", trust {}", string("trust")));
        }
        output.push('\n');
        for key in ["skill_fix", "hook_fix", "trust_fix"] {
            if row.get(key).is_some() {
                output.push_str(&format!("  {}\n", string(key)));
            }
        }
    }
    output
}
