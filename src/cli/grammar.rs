use super::{integrations, pane, Action, UsageError};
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
        cmd = cmd.subcommand(
            command("uninstall")
                .arg(
                    Arg::new("agent")
                        .value_parser(AgentParser)
                        .required(true)
                        .num_args(1..=2),
                )
                .after_help("Use zynk integration uninstall codex pi to remove the shared skill."),
        );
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
        .subcommand(read("who").arg(flag("linked")))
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
    root = root.subcommand(pane_surface()).subcommand(wait_surface());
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
        return parse_send(args);
    }
    if args[0] == "pane" {
        return parse_pane(&args[1..]);
    }
    if args[0] == "wait" {
        return parse_wait(&args[1..]);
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
            "thread" if json => Method::Thread {
                selector: required(params, "selector")?,
            },
            "thread" => Method::ThreadView {
                selector: required(params, "selector")?,
            },
            "inbox" if json => Method::Inbox {
                agent: optional(params, "agent"),
                limit: limit(params)?,
            },
            "inbox" => Method::InboxView {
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
            "whoami" if json => Method::Whoami,
            "whoami" => Method::WhoamiView,
            "who" if json && !params.get_flag("linked") => Method::Who,
            "who" => Method::WhoView {
                linked: params.get_flag("linked"),
                human: !json,
            },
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
                    "uninstall" => {
                        let mut agents = values
                            .get_many::<integrations::Agent>("agent")
                            .into_iter()
                            .flatten()
                            .copied();
                        let agent = agents
                            .next()
                            .ok_or_else(|| UsageError::Syntax("an agent is required".into()))?;
                        match agents.next() {
                            None => integrations::Action::Uninstall { agent },
                            Some(other) if agent.shared_with() == Some(other) => {
                                integrations::Action::UninstallShared
                            }
                            Some(_) => {
                                return Err(UsageError::Syntax(
                                    "only Codex and Pi can be uninstalled together".into(),
                                ));
                            }
                        }
                    }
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
        json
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
    if let Some(error) = filters.validation_error(mode) {
        return Err(UsageError::LexicalFilter(error));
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
    if matches!(args.get(1).map(String::as_str), Some("--help" | "-h")) {
        return Ok(Action::SendHelp);
    }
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
            "--help" | "-h" => return Ok(Action::SendHelp),
            "--retry-request" => return Err(UsageError::Syntax(
                "--retry-request takes no target or body; put it after -- only for literal text"
                    .into(),
            )),
            "--force" => {
                force = true;
                index += 1;
            }
            "--request-id" => {
                let id = send_option_value(args, index)?;
                RequestId::parse(id).map_err(|e| UsageError::Syntax(e.into()))?;
                request_id = Some(id.clone());
                index += 2;
            }
            "--type" | "--trace" => {
                let value = send_option_value(args, index)?;
                legacy.extend([args[index].clone(), value.clone()]);
                index += 2;
            }
            token if is_send_option(token) => {
                if let Some((option @ ("--type" | "--trace" | "--request-id"), _)) =
                    token.split_once('=')
                {
                    return Err(UsageError::Syntax(format!(
                        "{option} requires a separate value. Use {option} VALUE."
                    )));
                }
                return Err(UsageError::Syntax(format!(
                    "unknown {} option {}. Put -- before text that starts with -.",
                    args[0],
                    crate::core::header::escape_metadata(token)
                )));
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

fn send_option_value(args: &[String], index: usize) -> Result<&String, UsageError> {
    args.get(index + 1)
        .filter(|value| value.as_str() != "--" && !is_send_option(value))
        .ok_or_else(|| UsageError::Syntax(format!("{} needs a value", args[index])))
}

fn is_send_option(token: &str) -> bool {
    if token.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(long) = token.strip_prefix("--") {
        let name = long.split_once('=').map_or(long, |(name, _)| name);
        return name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    }
    matches!(token.as_bytes(), [b'-', first, ..] if first.is_ascii_alphabetic())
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

fn pane_surface() -> Command {
    let source =
        || value("source").value_parser(["visible", "recent", "recent-unwrapped", "detection"]);
    command("pane")
        .subcommand_required(true)
        .subcommand(read("list").arg(value("workspace")))
        .subcommand(read("get").arg(Arg::new("id").required(true)))
        .subcommand(
            command("read")
                .arg(Arg::new("id").required(true))
                .arg(source())
                .arg(value("lines"))
                .arg(value("format").value_parser(["text", "ansi"]))
                .arg(flag("ansi"))
                .arg(flag("raw")),
        )
        .subcommand(
            command("run")
                .arg(Arg::new("id").required(true))
                .arg(Arg::new("command").num_args(1..).trailing_var_arg(true)),
        )
        .subcommand(
            command("split")
                .arg(Arg::new("id").required(true))
                .arg(value("direction").value_parser(["right", "down"]))
                .arg(value("cwd"))
                .arg(flag("json"))
                .arg(Arg::new("command").num_args(0..).trailing_var_arg(true)),
        )
        .subcommand(
            command("send-text")
                .arg(Arg::new("id").required(true))
                .arg(Arg::new("text").num_args(1..).trailing_var_arg(true)),
        )
        .subcommand(
            command("send-keys")
                .arg(Arg::new("id").required(true))
                .arg(Arg::new("key").num_args(1..).trailing_var_arg(true)),
        )
        .subcommand(command("close").arg(Arg::new("id").required(true)))
}

fn wait_surface() -> Command {
    command("wait")
        .subcommand_required(true)
        .subcommand(
            command("output")
                .arg(Arg::new("id").required(true))
                .arg(value("match"))
                .arg(value("regex"))
                .arg(value("source").value_parser([
                    "visible",
                    "recent",
                    "recent-unwrapped",
                    "detection",
                ]))
                .arg(value("lines"))
                .arg(value("timeout"))
                .arg(flag("raw")),
        )
        .subcommand(
            command("agent-status")
                .arg(Arg::new("id").required(true))
                .arg(
                    value("status")
                        .value_parser(["idle", "working", "blocked", "done", "unknown"])
                        .required(true),
                )
                .arg(value("timeout")),
        )
}

fn expand_equals(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut after_barrier = false;
    for arg in args {
        if !after_barrier && arg == "--" {
            after_barrier = true;
            out.push(arg.clone());
            continue;
        }
        if !after_barrier {
            if let Some((flag, val)) = arg.split_once('=') {
                if value_flags.contains(&flag) {
                    out.push(flag.to_owned());
                    out.push(val.to_owned());
                    continue;
                }
            }
        }
        out.push(arg.clone());
    }
    out
}

fn has_help_before_barrier(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| matches!(a.as_str(), "--help" | "-h"))
}

fn parse_pane(args: &[String]) -> Result<Action, UsageError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(UsageError::Syntax(
            "pane requires a subcommand (list, get, read, run, split, send-text, send-keys, close)"
                .into(),
        ));
    };
    if matches!(sub, "--help" | "-h" | "help") {
        return Ok(Action::Help);
    }
    let rest = &args[1..];
    if rest.len() == 1 && matches!(rest[0].as_str(), "--help" | "-h") {
        return Ok(Action::Help);
    }
    let command = match sub {
        "list" => {
            if has_help_before_barrier(rest) {
                return Ok(Action::Help);
            }
            let expanded = expand_equals(rest, &["--workspace"]);
            let mut json = false;
            let mut workspace = None;
            let mut i = 0;
            while i < expanded.len() {
                match expanded[i].as_str() {
                    "--json" => {
                        json = true;
                        i += 1;
                    }
                    "--workspace" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --workspace".into())
                        })?;
                        workspace = Some(val.clone());
                        i += 2;
                    }
                    other => {
                        return Err(UsageError::Syntax(format!(
                            "unknown argument for pane list: {other}"
                        )))
                    }
                }
            }
            pane::PaneCommand::List { json, workspace }
        }
        "get" => {
            if has_help_before_barrier(rest) {
                return Ok(Action::Help);
            }
            let mut id = None;
            let mut json = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json = true,
                    other if other.starts_with('-') => {
                        return Err(UsageError::Syntax(format!(
                            "unknown option for pane get: {other}"
                        )))
                    }
                    positional => {
                        if id.replace(positional.to_owned()).is_some() {
                            return Err(UsageError::Syntax(format!(
                                "unexpected argument for pane get: {positional}"
                            )));
                        }
                    }
                }
            }
            let id = id.ok_or_else(|| UsageError::Syntax("usage: zynk pane get <id>".into()))?;
            pane::PaneCommand::Get { id, json }
        }
        "read" => {
            if has_help_before_barrier(rest) {
                return Ok(Action::Help);
            }
            let expanded = expand_equals(rest, &["--source", "--lines", "--format"]);
            let mut id = None;
            let mut source = pane::ReadSource::Recent;
            let mut lines = None;
            let mut format = pane::ReadFormat::Text;
            let mut i = 0;
            while i < expanded.len() {
                match expanded[i].as_str() {
                    "--source" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --source".into())
                        })?;
                        source = pane::ReadSource::parse(val).map_err(UsageError::Syntax)?;
                        i += 2;
                    }
                    "--lines" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --lines".into())
                        })?;
                        let parsed = val.parse::<usize>().map_err(|_| {
                            UsageError::Syntax("--lines must be a non-negative integer".into())
                        })?;
                        lines = Some(parsed);
                        i += 2;
                    }
                    "--format" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --format".into())
                        })?;
                        format = pane::ReadFormat::parse(val).map_err(UsageError::Syntax)?;
                        i += 2;
                    }
                    "--ansi" | "--raw" => {
                        format = pane::ReadFormat::Ansi;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(UsageError::Syntax(format!(
                            "unknown option for pane read: {other}"
                        )))
                    }
                    positional => {
                        if id.replace(positional.to_owned()).is_some() {
                            return Err(UsageError::Syntax(format!(
                                "unexpected argument for pane read: {positional}"
                            )));
                        }
                        i += 1;
                    }
                }
            }
            let id = id.ok_or_else(|| {
                UsageError::Syntax(
                    "usage: zynk pane read <id> [--source visible|recent|recent-unwrapped|detection] [--lines N] [--format text|ansi]"
                        .into(),
                )
            })?;
            pane::PaneCommand::Read {
                id,
                source,
                lines,
                format,
            }
        }
        "run" => {
            let (id, payload) =
                parse_id_and_payload(rest, "usage: zynk pane run <id> <command...>")?;
            pane::PaneCommand::Run {
                id,
                command: payload.join(" "),
            }
        }
        "split" => {
            if has_help_before_barrier(rest) {
                return Ok(Action::Help);
            }
            let expanded = expand_equals(rest, &["--direction", "--cwd"]);
            let mut id = None;
            let mut direction = pane::SplitDirection::Right;
            let mut cwd = None;
            let mut json = false;
            let mut command = Vec::new();
            let mut i = 0;
            while i < expanded.len() {
                match expanded[i].as_str() {
                    "--" => {
                        command.extend_from_slice(&expanded[i + 1..]);
                        break;
                    }
                    "--direction" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --direction".into())
                        })?;
                        direction = pane::SplitDirection::parse(val).map_err(UsageError::Syntax)?;
                        i += 2;
                    }
                    "--cwd" => {
                        let val = expanded
                            .get(i + 1)
                            .ok_or_else(|| UsageError::Syntax("missing value for --cwd".into()))?;
                        cwd = Some(val.clone());
                        i += 2;
                    }
                    "--json" => {
                        json = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(UsageError::Syntax(format!(
                            "unknown option for pane split: {other}"
                        )))
                    }
                    positional => {
                        if id.replace(positional.to_owned()).is_some() {
                            return Err(UsageError::Syntax(format!(
                                "unexpected argument for pane split: {positional} (pass commands after --)"
                            )));
                        }
                        i += 1;
                    }
                }
            }
            let id = id.ok_or_else(|| {
                UsageError::Syntax(
                    "usage: zynk pane split <id> [--direction right|down] [--cwd DIR] [-- command...]"
                        .into(),
                )
            })?;
            pane::PaneCommand::Split {
                id,
                direction,
                cwd,
                command,
                json,
            }
        }
        "send-text" => {
            let (id, payload) =
                parse_id_and_payload(rest, "usage: zynk pane send-text <id> <text>")?;
            pane::PaneCommand::SendText {
                id,
                text: payload.join(" "),
            }
        }
        "send-keys" => {
            let (id, keys) =
                parse_id_and_payload(rest, "usage: zynk pane send-keys <id> <key...>")?;
            pane::PaneCommand::SendKeys { id, keys }
        }
        "close" => {
            if has_help_before_barrier(rest) {
                return Ok(Action::Help);
            }
            let [id] = rest else {
                return Err(UsageError::Syntax("usage: zynk pane close <id>".into()));
            };
            if id.starts_with('-') {
                return Err(UsageError::Syntax(format!(
                    "unknown option for pane close: {id}"
                )));
            }
            pane::PaneCommand::Close { id: id.clone() }
        }
        other => {
            return Err(UsageError::Syntax(format!(
                "unrecognized pane subcommand '{other}'"
            )))
        }
    };
    Ok(Action::Pane { command })
}

fn parse_id_and_payload(rest: &[String], usage: &str) -> Result<(String, Vec<String>), UsageError> {
    let Some(id) = rest.first() else {
        return Err(UsageError::Syntax(usage.into()));
    };
    if id.starts_with('-') {
        return Err(UsageError::Syntax(usage.into()));
    }
    let tail = &rest[1..];
    let payload = if tail.first().is_some_and(|a| a == "--") {
        &tail[1..]
    } else {
        tail
    };
    if payload.is_empty() {
        return Err(UsageError::Syntax(usage.into()));
    }
    Ok((id.clone(), payload.to_vec()))
}

fn wait_output_has_match(expanded: &[String]) -> bool {
    let mut i = 0;
    while i < expanded.len() {
        match expanded[i].as_str() {
            "--match" => return true,
            "--source" | "--lines" | "--timeout" => i += 2,
            _ => i += 1,
        }
    }
    false
}

fn parse_wait(args: &[String]) -> Result<Action, UsageError> {
    let Some(sub) = args.first().map(String::as_str) else {
        return Err(UsageError::Syntax(
            "wait requires a subcommand (output, agent-status)".into(),
        ));
    };
    if matches!(sub, "--help" | "-h" | "help") {
        return Ok(Action::Help);
    }
    let rest = &args[1..];
    if has_help_before_barrier(rest) {
        return Ok(Action::Help);
    }
    let command = match sub {
        "output" => {
            let expanded = expand_equals(rest, &["--match", "--source", "--lines", "--timeout"]);
            let has_match = wait_output_has_match(&expanded);
            let mut id = None;
            let mut match_value: Option<String> = None;
            let mut regex_value: Option<String> = None;
            let mut regex_flag = false;
            let mut source = pane::ReadSource::Recent;
            let mut lines = None;
            let mut raw = false;
            let mut timeout_ms = None;
            let mut i = 0;
            while i < expanded.len() {
                let token = expanded[i].as_str();
                if let Some(val) = token.strip_prefix("--regex=") {
                    if regex_value.is_some() || regex_flag {
                        return Err(UsageError::Syntax(
                            "--regex specified more than once".into(),
                        ));
                    }
                    regex_value = Some(val.to_owned());
                    i += 1;
                    continue;
                }
                match token {
                    "--match" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --match".into())
                        })?;
                        match_value = Some(val.clone());
                        i += 2;
                    }
                    "--regex" => {
                        if regex_value.is_some() || regex_flag {
                            return Err(UsageError::Syntax(
                                "--regex specified more than once".into(),
                            ));
                        }
                        if has_match {
                            regex_flag = true;
                            i += 1;
                        } else {
                            let val = expanded.get(i + 1).ok_or_else(|| {
                                UsageError::Syntax("missing value for --regex".into())
                            })?;
                            regex_value = Some(val.clone());
                            i += 2;
                        }
                    }
                    "--source" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --source".into())
                        })?;
                        source = pane::ReadSource::parse(val).map_err(UsageError::Syntax)?;
                        i += 2;
                    }
                    "--lines" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --lines".into())
                        })?;
                        lines = Some(val.parse::<usize>().map_err(|_| {
                            UsageError::Syntax("--lines must be a non-negative integer".into())
                        })?);
                        i += 2;
                    }
                    "--timeout" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --timeout".into())
                        })?;
                        timeout_ms = Some(val.parse::<u64>().map_err(|_| {
                            UsageError::Syntax("--timeout must be a non-negative integer".into())
                        })?);
                        i += 2;
                    }
                    "--raw" => {
                        raw = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(UsageError::Syntax(format!(
                            "unknown option for wait output: {other}"
                        )))
                    }
                    positional => {
                        if id.replace(positional.to_owned()).is_some() {
                            return Err(UsageError::Syntax(format!(
                                "unexpected argument for wait output: {positional}"
                            )));
                        }
                        i += 1;
                    }
                }
            }
            let id = id.ok_or_else(|| {
                UsageError::Syntax(
                    "usage: zynk wait output <id> (--match S | --regex R) [--source visible|recent|recent-unwrapped|detection] [--lines N] [--timeout MS] [--raw]"
                        .into(),
                )
            })?;
            let matcher = match (match_value, regex_value, regex_flag) {
                (Some(_), Some(_), _) => {
                    return Err(UsageError::Syntax(
                        "use either --match or --regex, not both".into(),
                    ))
                }
                (None, Some(pattern), _) => pane::OutputMatch::Regex(pattern),
                (Some(pattern), None, true) => pane::OutputMatch::Regex(pattern),
                (Some(needle), None, false) => pane::OutputMatch::Substring(needle),
                (None, None, _) => {
                    return Err(UsageError::Syntax(
                        "missing required --match or --regex".into(),
                    ))
                }
            };
            pane::WaitCommand::Output {
                id,
                matcher,
                source,
                lines,
                format: if raw {
                    pane::ReadFormat::Ansi
                } else {
                    pane::ReadFormat::Text
                },
                timeout_ms,
            }
        }
        "agent-status" => {
            let expanded = expand_equals(rest, &["--status", "--timeout"]);
            let mut id = None;
            let mut status = None;
            let mut timeout_ms = None;
            let mut i = 0;
            while i < expanded.len() {
                match expanded[i].as_str() {
                    "--status" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --status".into())
                        })?;
                        status = Some(pane::AgentStatus::parse(val).map_err(UsageError::Syntax)?);
                        i += 2;
                    }
                    "--timeout" => {
                        let val = expanded.get(i + 1).ok_or_else(|| {
                            UsageError::Syntax("missing value for --timeout".into())
                        })?;
                        timeout_ms = Some(val.parse::<u64>().map_err(|_| {
                            UsageError::Syntax("--timeout must be a non-negative integer".into())
                        })?);
                        i += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(UsageError::Syntax(format!(
                            "unknown option for wait agent-status: {other}"
                        )))
                    }
                    positional => {
                        if id.replace(positional.to_owned()).is_some() {
                            return Err(UsageError::Syntax(format!(
                                "unexpected argument for wait agent-status: {positional}"
                            )));
                        }
                        i += 1;
                    }
                }
            }
            let id = id.ok_or_else(|| {
                UsageError::Syntax(
                    "usage: zynk wait agent-status <id> --status idle|working|blocked|done|unknown [--timeout MS]"
                        .into(),
                )
            })?;
            let status =
                status.ok_or_else(|| UsageError::Syntax("missing required --status".into()))?;
            pane::WaitCommand::AgentStatus {
                id,
                status,
                timeout_ms,
            }
        }
        other => {
            return Err(UsageError::Syntax(format!(
                "unrecognized wait subcommand '{other}'"
            )))
        }
    };
    Ok(Action::Wait { command })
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
