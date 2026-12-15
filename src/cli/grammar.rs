use super::{integrations, Action, UsageError};
use crate::{
    core::{
        message::{parse_type_trace_and_text, validate_trace_id, SendCommand, TraceSpec},
        protocol::{Method, SubmitParams},
        request_id::RequestId,
    },
    store::retrieval::{QueryFilters, QueryMode},
};
use clap::{Arg, ArgAction, ArgMatches, Command};

fn command(name: &'static str) -> Command {
    Command::new(name)
        .disable_help_flag(true)
        .disable_help_subcommand(true)
        .disable_version_flag(true)
}
fn flag(name: &'static str) -> Arg {
    Arg::new(name).long(name).action(ArgAction::SetTrue)
}
fn value(name: &'static str) -> Arg {
    Arg::new(name).long(name)
}
fn read(name: &'static str) -> Command {
    command(name).arg(flag("json"))
}
fn query_command() -> Command {
    let mut cmd = read("query")
        .arg(Arg::new("text").num_args(1..).required(true))
        .arg(
            value("mode")
                .value_parser(["auto", "fts", "vector", "hybrid"])
                .default_value("auto"),
        )
        .arg(flag("exact"))
        .arg(flag("fts-syntax"));
    for name in [
        "workspace",
        "conversation",
        "agent",
        "since",
        "type",
        "branch",
        "cwd",
        "trace",
        "limit",
    ] {
        cmd = cmd.arg(value(name));
    }
    cmd
}

#[derive(Clone)]
struct AgentParser;
impl clap::builder::TypedValueParser for AgentParser {
    type Value = integrations::Agent;
    fn parse_ref(
        &self,
        command: &Command,
        arg: Option<&Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        // Preserve the existing parser and error text; expose only metadata.
        let parser: fn(&str) -> Result<integrations::Agent, String> = integrations::Agent::parse;
        parser.parse_ref(command, arg, value)
    }
    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(integrations::Agent::ALL.into_iter().map(
            |agent| clap::builder::PossibleValue::new(agent.name()),
        )))
    }
}

fn managed_command(name: &'static str) -> Command {
    let edit = |verb| command(verb).arg(Arg::new("agent").value_parser(AgentParser).required(true));
    let mut cmd = command(name)
        .subcommand_required(true)
        .subcommand(read("status"))
        .subcommand(edit("install"));
    if name == "integration" {
        cmd = cmd.subcommand(edit("uninstall"));
    }
    cmd
}

pub(super) fn surface() -> Command {
    let mut root = command("zynk")
        .arg(flag("help").short('h'))
        .arg(flag("version").short('V').exclusive(true))
        .arg(flag("default-config").exclusive(true))
        .arg(flag("skill").exclusive(true))
        .subcommand(read("thread").arg(Arg::new("selector").required(true)))
        .subcommand(read("inbox").arg(value("agent")).arg(value("limit")))
        .subcommand(read("trace").arg(Arg::new("trace_id").required(true)))
        .subcommand(query_command())
        .subcommand(
            command("zynk")
                .subcommand_required(true)
                .subcommand(query_command()),
        )
        .subcommand(read("whoami"))
        .subcommand(read("who"))
        .subcommand(read("status"))
        .subcommand(read("request-id"))
        .subcommand(managed_command("skill"))
        .subcommand(managed_command("integration"))
        .subcommand(
            command("server")
                .subcommand_required(true)
                .subcommand(command("run").arg(value("instance")))
                .subcommand(read("stop")),
        )
        .subcommand(
            command("config")
                .subcommand_required(true)
                .subcommand(command("check")),
        )
        .subcommand(
            command("completion").alias("completions").arg(
                Arg::new("shell")
                    .value_parser(["bash", "zsh", "fish", "powershell", "elvish"])
                    .required(true),
            ),
        );
    let mut db = command("db").subcommand_required(true);
    for name in ["status", "backup", "adopt", "backfill-embeddings"] {
        db = db.subcommand(read(name));
    }
    root = root.subcommand(db);
    // This declaration also feeds shell completion. Execution uses the carried
    // leading-option parser so literal flags inside a send body stay literal.
    for name in ["send", "reply"] {
        root = root.subcommand(
            command(name)
                .arg(Arg::new("target"))
                .arg(Arg::new("text").num_args(0..).trailing_var_arg(true))
                .arg(value("type"))
                .arg(value("trace"))
                .arg(value("request-id"))
                .arg(value("retry-request"))
                .arg(flag("force")),
        );
    }
    root
}

pub(super) fn parse(args: &[String]) -> Result<Action, UsageError> {
    if args
        .iter()
        .try_fold(0usize, |n, s| n.checked_add(s.len()))
        .is_none_or(|n| n > crate::core::MAX_REQUEST_BYTES)
    {
        return Err(UsageError::Syntax(
            "arguments exceed the 1 MiB request limit".into(),
        ));
    }
    if args.is_empty() {
        return Ok(Action::Help);
    }
    if args == ["--version"] || args == ["-V"] {
        return Ok(Action::Version);
    }
    if args == ["--default-config"] {
        return Ok(Action::DefaultConfig);
    }
    if args == ["--skill"] {
        return Ok(Action::SkillGuide);
    }
    if matches!(args[0].as_str(), "send" | "reply") {
        if args
            .get(1)
            .is_some_and(|v| matches!(v.as_str(), "--help" | "-h"))
        {
            return Ok(Action::Help);
        }
        return parse_send(args);
    }
    if args
        .iter()
        .take_while(|s| s.as_str() != "--")
        .any(|s| matches!(s.as_str(), "--help" | "-h"))
        || args == ["help"]
    {
        return Ok(Action::Help);
    }
    if args.first().map(String::as_str) == Some("db")
        && args.get(1).map(String::as_str) == Some("import")
    {
        return Err(UsageError::Syntax(
            "unknown command `db import`: v4 has no history import command; adopt moves a foreign file aside and starts an empty store".into(),
        ));
    }
    let matches = surface()
        .try_get_matches_from(std::iter::once("zynk".to_owned()).chain(args.iter().cloned()))
        .map_err(|error| {
            if args[0] == "query"
                || (args[0] == "zynk" && args.get(1).is_some_and(|s| s == "query"))
            {
                if error.kind() == clap::error::ErrorKind::MissingRequiredArgument {
                    UsageError::QueryEmpty(error.to_string())
                } else {
                    UsageError::QueryFilter(error.to_string())
                }
            } else {
                UsageError::Syntax(error.to_string())
            }
        })?;
    let (name, params) = matches
        .subcommand()
        .ok_or_else(|| UsageError::Syntax("a command is required".into()))?;
    let json = params
        .try_get_one::<bool>("json")
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false);
    let method =
        match name {
            "thread" => Method::Thread {
                selector: required(params, "selector")?,
            },
            "inbox" => Method::Inbox {
                agent: optional(params, "agent"),
                limit: limit(params)?,
            },
            "trace" => Method::Trace {
                trace_id: valid_trace(&required(params, "trace_id")?)?,
            },
            "query" => return parse_query(params),
            "zynk" => {
                return parse_query(params.subcommand_matches("query").ok_or_else(|| {
                    UsageError::Syntax("a zynk query command is required".into())
                })?)
            }
            "whoami" => Method::Whoami,
            "who" => Method::Who,
            "status" => Method::Status,
            "request-id" => Method::IssueId,
            "skill" | "integration" => {
                let skill_only = name == "skill";
                let (verb, values) = params
                    .subcommand()
                    .ok_or_else(|| UsageError::Syntax(format!("{name} needs a subcommand")))?;
                let agent = || {
                    values
                        .get_one::<integrations::Agent>("agent")
                        .copied()
                        .ok_or_else(|| UsageError::Syntax("an agent is required".into()))
                };
                let command = match verb {
                    "status" => integrations::Action::Status {
                        json: values.get_flag("json"),
                        skill_only,
                    },
                    "install" => integrations::Action::Install {
                        agent: agent()?,
                        skill_only,
                    },
                    "uninstall" => integrations::Action::Uninstall { agent: agent()? },
                    _ => return Err(UsageError::Syntax("unknown integration command".into())),
                };
                return Ok(Action::Integration { command });
            }
            "server" => match params.subcommand() {
                Some(("run", values)) => {
                    return Ok(Action::ServerRun {
                        instance: optional(values, "instance"),
                    })
                }
                Some(("stop", _)) => Method::Stop,
                _ => return Err(UsageError::Syntax("unknown server command".into())),
            },
            "config" => return Ok(Action::ConfigCheck),
            "completion" => {
                return Ok(Action::Completion {
                    shell: required(params, "shell")?,
                })
            }
            "db" => match params.subcommand_name() {
                Some("status") => Method::DbStatus,
                Some("backup") => Method::Backup,
                Some("adopt") => Method::Adopt,
                Some("backfill-embeddings") => Method::Backfill,
                _ => return Err(UsageError::Syntax("unknown DB command".into())),
            },
            _ => return Err(UsageError::Syntax("unsupported command".into())),
        };
    let json = if name == "db" || name == "server" {
        params
            .subcommand()
            .ok_or_else(|| UsageError::Syntax(format!("{name} command is required")))?
            .1
            .get_flag("json")
    } else {
        json || matches!(method, Method::Who | Method::Whoami)
    };
    Ok(Action::Rpc { method, json })
}

fn optional(params: &ArgMatches, name: &str) -> Option<String> {
    params.get_one::<String>(name).cloned()
}
fn required(params: &ArgMatches, name: &str) -> Result<String, UsageError> {
    optional(params, name).ok_or_else(|| UsageError::Syntax(format!("{name} is required")))
}
fn limit(params: &ArgMatches) -> Result<usize, UsageError> {
    optional(params, "limit")
        .map(|v| {
            v.parse::<usize>()
                .map_err(|_| UsageError::Syntax("--limit must be a non-negative integer".into()))
        })
        .transpose()
        .map(|n| n.unwrap_or(20))
}
fn valid_trace(value: &str) -> Result<String, UsageError> {
    validate_trace_id(value).map_err(|(_, message)| UsageError::Syntax(message))
}

fn parse_query(params: &ArgMatches) -> Result<Action, UsageError> {
    let mode = match required(params, "mode")?.as_str() {
        "auto" => QueryMode::Auto,
        "fts" => QueryMode::Fts,
        "vector" => QueryMode::Vector,
        "hybrid" => QueryMode::Hybrid,
        _ => return Err(UsageError::Syntax("unknown query mode".into())),
    };
    let filters = QueryFilters {
        workspace: optional(params, "workspace"),
        conversation: optional(params, "conversation"),
        agent: optional(params, "agent"),
        since: optional(params, "since"),
        message_type: optional(params, "type"),
        branch: optional(params, "branch"),
        cwd: optional(params, "cwd"),
        trace_id: optional(params, "trace")
            .map(|v| valid_trace(&v).map_err(query_filter))
            .transpose()?,
        limit: limit(params).map_err(query_filter)?,
        exact: params.get_flag("exact"),
        fts_syntax: params.get_flag("fts-syntax"),
    };
    if filters
        .since
        .as_ref()
        .is_some_and(|value| !looks_like_since(value))
    {
        return Err(UsageError::QueryFilter(
            "--since must start with a valid YYYY-MM-DD date".into(),
        ));
    }
    if filters.exact && matches!(mode, QueryMode::Vector) {
        return Err(UsageError::Syntax(
            "--exact cannot be combined with --mode vector".into(),
        ));
    }
    if filters.fts_syntax && filters.exact {
        return Err(UsageError::Syntax(
            "--fts-syntax cannot be combined with --exact".into(),
        ));
    }
    if filters.fts_syntax && matches!(mode, QueryMode::Vector) {
        return Err(UsageError::Syntax(
            "--fts-syntax cannot be combined with --mode vector".into(),
        ));
    }
    let text = params
        .get_many::<String>("text")
        .ok_or_else(|| UsageError::QueryEmpty("query text is empty".into()))?
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    if text.trim().is_empty() {
        return Err(UsageError::QueryEmpty("query text is empty".into()));
    }
    Ok(Action::Rpc {
        method: Method::Query {
            text,
            filters: Box::new(filters),
            mode,
        },
        json: params.get_flag("json"),
    })
}

fn query_filter(error: UsageError) -> UsageError {
    match error {
        UsageError::Syntax(message) => UsageError::QueryFilter(message),
        error => error,
    }
}

fn parse_send(args: &[String]) -> Result<Action, UsageError> {
    let command = if args[0] == "send" {
        SendCommand::ZynkSend
    } else {
        SendCommand::ZynkReply
    };
    if args.get(1).is_some_and(|value| value == "--retry-request") {
        if args.len() != 3 {
            return Err(UsageError::Syntax(
                "reconciliation takes only --retry-request ID, never a new body or target".into(),
            ));
        }
        RequestId::parse(&args[2]).map_err(|e| UsageError::Syntax(e.into()))?;
        return Ok(Action::Rpc {
            method: Method::Reconcile {
                command,
                request_id: args[2].clone(),
            },
            json: true,
        });
    }
    let target = args
        .get(1)
        .filter(|v| !v.is_empty() && !v.starts_with('-'))
        .ok_or_else(|| UsageError::Syntax("a target and body are required".into()))?
        .clone();
    let mut legacy = Vec::new();
    let mut request_id = None;
    let mut force = false;
    let mut index = 2;
    while index < args.len() {
        match args[index].as_str() {
            "--retry-request" => return Err(UsageError::Syntax(
                "--retry-request takes no target or body; put it after -- only for literal text"
                    .into(),
            )),
            "--force" => {
                force = true;
                index += 1;
            }
            "--request-id" => {
                let id = args.get(index + 1).ok_or_else(|| {
                    UsageError::Syntax("--request-id needs a zynk-issued ID".into())
                })?;
                RequestId::parse(id).map_err(|e| UsageError::Syntax(e.into()))?;
                request_id = Some(id.clone());
                index += 2;
            }
            "--type" | "--trace" if index + 1 < args.len() => {
                legacy.extend_from_slice(&args[index..index + 2]);
                index += 2;
            }
            _ => {
                legacy.extend_from_slice(&args[index..]);
                break;
            }
        }
    }
    let (message_type, mut trace, body) = parse_type_trace_and_text(&legacy);
    if body.is_empty() {
        return Err(UsageError::Syntax("a message body is required".into()));
    }
    if let Some(TraceSpec::Explicit(value)) = &mut trace {
        *value = valid_trace(value)?;
    }
    Ok(Action::Rpc {
        method: Method::Submit(SubmitParams {
            command,
            target,
            body,
            message_type,
            trace,
            request_id,
            force,
        }),
        json: true,
    })
}

/// Lightweight RFC3339-prefix check for `--since` (avoids a date dependency); mirrors
/// the legacy `zynk query` validation.
fn looks_like_since(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 10
        || !b[0..4].iter().all(u8::is_ascii_digit)
        || b[4] != b'-'
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || b[7] != b'-'
        || !b[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let month = (b[5] - b'0') * 10 + (b[6] - b'0');
    let day = (b[8] - b'0') * 10 + (b[9] - b'0');
    (1..=12).contains(&month) && (1..=31).contains(&day)
}

#[cfg(test)]
mod agy_backend_tests {
    use super::*;

    #[test]
    fn agy_backend_completion_metadata_has_all_four_managed_agents() {
        let surface = surface();
        for group in ["skill", "integration"] {
            let install = surface
                .find_subcommand(group)
                .unwrap()
                .find_subcommand("install")
                .unwrap();
            let argument = install
                .get_arguments()
                .find(|argument| argument.get_id() == "agent")
                .unwrap();
            let values: Vec<_> = argument
                .get_value_parser()
                .possible_values()
                .unwrap()
                .map(|value| value.get_name().to_owned())
                .collect();
            assert_eq!(values, ["claude", "codex", "pi", "agy"]);
        }
    }
}
