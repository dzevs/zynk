use super::{integrations, Action, UsageError};
use crate::{
    core::{
        config::Config,
        header::{display_label, escape_metadata, format_local_party},
        message::{Party, SendError, SendOutcome, TargetResolution},
        protocol::Method,
        MAX_REQUEST_BYTES,
    },
    store::{db::DbError, retrieval::QueryResponse},
};
use std::{io::Read, path::PathBuf};

macro_rules! send_reply_usage {
    () => {
        concat!(
            "  send TARGET [--type T] [--trace ID|inherit] [--request-id ID] [--force] [--] TEXT\n",
            "  reply TARGET [--type T] [--trace ID|inherit] [--request-id ID] [--force] [--] TEXT\n",
            "    TARGET: block:<uuid>, bare <uuid>, pane label, or >=6-char hex suffix (remote: LABEL::SELECTOR or HOST/rex/ENDPOINT).\n",
            "  send|reply --retry-request ID\n",
            "    Put options before TEXT. Unknown leading options are refused. Put -- before text that starts with -.\n",
        )
    };
}

pub const HELP: &str = concat!(
    "Zynk message service\n\nUsage: zynk <command> [options]\n\n",
    send_reply_usage!(),
    "  thread ID [--json]\n  inbox [--agent LABEL] [--limit N] [--json]\n  trace ID [--json]\n  query TEXT [--mode auto|fts|vector|hybrid] [--exact|--fts-syntax] [filters] [--json]\n    Plain text by default; --exact matches a phrase; --fts-syntax passes raw FTS5.\n    Both flags use BM25 in auto/fts and are invalid in vector/hybrid.\n    Filters: --workspace --conversation --agent --since --type --branch --cwd --trace --limit\n  whoami [--json]\n  who [--linked] [--json]\n    List local panes. Add --linked to include the configured Rex peer.\n  pane list [--workspace SESSION] [--json]\n  pane get ID [--json]\n  pane read ID [--source visible|recent|recent-unwrapped|detection] [--lines N] [--format text|ansi]\n    detection maps to visible.\n  pane run ID [--] COMMAND...\n  pane split ID [--direction right|down] [--cwd DIR] [--json] [-- COMMAND...]\n  pane send-text ID [--] TEXT...\n  pane send-keys ID [--] KEY...\n  pane close ID\n  wait output ID (--match S | --regex R) [--source visible|recent|recent-unwrapped|detection] [--lines N] [--timeout MS] [--raw]\n  wait agent-status ID --status idle|working|blocked|done|unknown [--timeout MS]\n  request-id [--json]\n  status [--json]\n  server run [--instance NAME]\n  server stop\n  config check\n  db status [--json]\n  db backup [--json]\n    Online snapshot of the native v4 store into <state>/backups/.\n  db adopt [--json]\n    Move a foreign store bundle aside non-destructively and start an empty v4 store (no import).\n  db backfill-embeddings [--json]\n  skill install AGENT\n  skill status [--json]\n  integration install|uninstall AGENT\n  integration uninstall codex pi\n  integration status [--json]\n    AGENT: claude, codex, pi, agy\n  completion SHELL\n  --skill, --default-config, --version, --help\n\n`pane` and `wait` wrap `rex` on PATH client-side using Rex block IDs, bare UUIDs, pane labels, or unique hex suffixes (6+ chars). Session names are not selectors; v3 pane IDs no longer exist; V3 and v4 do not route to each other.\n",
);

const SEND_HELP: &str = concat!(
    "Usage: zynk <send|reply> [options]\n\n",
    send_reply_usage!()
);

#[derive(Clone, Debug)]
pub struct Locations {
    pub config: PathBuf,
    pub state: PathBuf,
    pub socket: Result<PathBuf, String>,
}

#[derive(Debug)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn run(args: &[String]) -> Output {
    match super::parse(args) {
        Ok(
            action @ (Action::ConfigCheck
            | Action::ServerRun { .. }
            | Action::Rpc { .. }
            | Action::Integration { .. }),
        ) => match Locations::discover() {
            Ok(locations) => run_with(args, &locations),
            Err(error) => failure(&action, error),
        },
        _ => run_with(
            args,
            &Locations {
                config: PathBuf::new(),
                state: PathBuf::new(),
                socket: Err("static command has no socket".into()),
            },
        ),
    }
}

impl Locations {
    pub fn discover() -> Result<Self, DbError> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let selected = |name: &str, default: PathBuf| {
            std::env::var_os(name).map(PathBuf::from).unwrap_or(default)
        };
        let config = selected(
            "ZYNK_CONFIG",
            selected("XDG_CONFIG_HOME", home.join(".config")).join("zynk/config.toml"),
        );
        let state = selected(
            "ZYNK_STATE",
            selected("XDG_STATE_HOME", home.join(".local/state")).join("zynk"),
        );
        let socket = std::env::var_os("ZYNK_SOCKET")
            .map(PathBuf::from)
            .map(Ok)
            .unwrap_or_else(default_socket);
        if !config.is_absolute() || !state.is_absolute() {
            return Err(DbError::new("config_invalid","v4 config and state paths must be absolute; set HOME/XDG or explicit ZYNK_CONFIG/ZYNK_STATE"));
        }
        Ok(Self {
            config,
            state,
            socket,
        })
    }
}

fn default_socket() -> Result<PathBuf, String> {
    #[cfg(target_os = "macos")]
    {
        temporary_socket(&std::env::temp_dir())
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(|root| PathBuf::from(root).join("zynk/api.sock"))
            .ok_or_else(|| {
                "XDG_RUNTIME_DIR is absent; set ZYNK_SOCKET to an absolute private v4 socket path"
                    .into()
            })
    }
}

#[cfg(any(test, target_os = "macos"))]
fn temporary_socket(root: &std::path::Path) -> Result<PathBuf, String> {
    root.canonicalize()
        .map(|root|root.join("zynk/api.sock"))
        .map_err(|error|format!("cannot resolve the private OS temporary directory: {error}; set ZYNK_SOCKET to a private canonical path"))
}

pub(super) fn load_config(locations: &Locations) -> Result<Config, DbError> {
    let file = match std::fs::File::open(&locations.config) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => {
            return Err(DbError::new(
                "config_invalid",
                format!("read {}: {e}", locations.config.display()),
            ))
        }
    };
    let mut bytes = Vec::new();
    file.take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| DbError::new("config_invalid", e.to_string()))?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(DbError::new("config_invalid", "config exceeds 1 MiB"));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| DbError::new("config_invalid", "config is not UTF-8"))?;
    Config::parse(text).map_err(|e| DbError::new(e.code, e.message))
}

pub fn run_with(args: &[String], locations: &Locations) -> Output {
    let action = match super::parse(args) {
        Ok(action) => action,
        Err(UsageError::Syntax(message)) => {
            return Output {
                code: 2,
                stdout: String::new(),
                stderr: format!("{message}\n\n{HELP}"),
            }
        }
        Err(UsageError::QueryFilter(message)) => {
            return query_usage_failure(args, "invalid_filter", message);
        }
        Err(UsageError::QueryEmpty(message)) => {
            return query_usage_failure(args, "invalid_query", message);
        }
        Err(UsageError::LexicalFilter(error)) => {
            return query_refusal_output(args, error.into_response());
        }
    };
    match action {
        Action::Help => text(0, HELP.into()),
        Action::SendHelp => text(0, SEND_HELP.into()),
        Action::Version => text(0, format!("zynk {}\n", env!("CARGO_PKG_VERSION"))),
        Action::SkillGuide => match integrations::guide() {
            Ok(guide) => text(0, guide),
            Err(error) => read_failure("zynk --skill", error),
        },
        Action::Pane { command } => super::pane::run_pane(command),
        Action::Wait { command } => super::pane::run_wait(command),
        Action::Integration { command } => {
            let assets = match integrations::Assets::discover(locations) {
                Ok(assets) => assets,
                Err(error) => return read_failure(command.command(), error),
            };
            match command {
                integrations::Action::Status { json, skill_only } => {
                    let rows = assets.status(skill_only);
                    if json {
                        json_output(serde_json::json!({
                            "result":"ok","command":command.command(),"integrations":rows,
                        }))
                    } else {
                        text(0, integrations::human_status(&rows))
                    }
                }
                _ => match assets.change(&command) {
                    Ok(result) => json_output(result),
                    Err(error) => read_failure(command.command(), error),
                },
            }
        }
        Action::DefaultConfig => match toml::to_string_pretty(&Config::default()) {
            Ok(config) => text(0, config),
            Err(error) => read_failure(
                "zynk --default-config",
                DbError::new("config_invalid", error.to_string()),
            ),
        },
        Action::Completion { shell } => {
            let shell = match shell.parse::<clap_complete::Shell>() {
                Ok(shell) => shell,
                Err(error) => {
                    return read_failure("zynk completion", DbError::new("invalid_shell", error))
                }
            };
            let mut command = super::grammar::surface();
            let mut output = Vec::new();
            clap_complete::generate(shell, &mut command, "zynk", &mut output);
            match String::from_utf8(output) {
                Ok(output) => text(0, output),
                Err(error) => read_failure(
                    "zynk completion",
                    DbError::new("completion_failed", error.to_string()),
                ),
            }
        }
        action => {
            let command = match &action {
                Action::Rpc { method, .. } => method.command(),
                Action::ConfigCheck => "zynk config check",
                _ => "zynk server run",
            };
            let config = match load_config(locations) {
                Ok(config) => config,
                Err(error)
                    if matches!(
                        action,
                        Action::Rpc {
                            method: Method::Status,
                            ..
                        }
                    ) =>
                {
                    return render_status(
                        read_error_value(command, &error.into()),
                        matches!(action, Action::Rpc { json: true, .. }),
                        locations,
                    );
                }
                Err(error) => return failure(&action, error),
            };
            match action {
                Action::ConfigCheck => json_output(
                    serde_json::json!({"result":"ok","command":command,"type":"zynk_config_result","instance":config.instance,"next":"v4 config is valid"}),
                ),
                Action::ServerRun { instance } => {
                    if let Err(error) = config.assert_instance(instance.as_deref()) {
                        return read_failure(command, DbError::new(error.code, error.message));
                    }
                    let socket = match &locations.socket {
                        Ok(path) => path.clone(),
                        Err(message) => {
                            return read_failure(command, DbError::new("config_invalid", message))
                        }
                    };
                    match crate::service::daemon::run_rex_foreground(
                        socket,
                        locations.state.join("messages.db"),
                        config,
                        locations.state.clone(),
                    ) {
                        Ok(()) => text(0, String::new()),
                        Err(error) => read_failure(command, error),
                    }
                }
                Action::Rpc { mut method, json } => {
                    let error = match super::client::call(&mut method, &config, locations) {
                        Ok(mut value) => {
                            if matches!(method, Method::Status) {
                                if value["result"] == "failed" {
                                    value["running"] = true.into();
                                    value["ready"] = false.into();
                                }
                                return render_status(value, json, locations);
                            }
                            return render(&method, value, json);
                        }
                        Err(error) => error,
                    };
                    if matches!(method, Method::Status) {
                        let mut value = read_error_value(method.command(), &error);
                        if error.reached {
                            value["running"] = true.into();
                        } else if error.absent {
                            value["running"] = false.into();
                        }
                        value["ready"] = false.into();
                        value["instance"] = config.instance.into();
                        if let Ok(path) = &locations.socket {
                            value["socket_namespace"] = path.display().to_string().into();
                        }
                        return render_status(value, json, locations);
                    }
                    failure(&Action::Rpc { method, json }, error)
                }
                _ => read_failure(
                    command,
                    DbError::new("invalid_command", "unexpected local command"),
                ),
            }
        }
    }
}

fn query_usage_failure(args: &[String], code: &str, message: String) -> Output {
    let mut response = QueryResponse::invalid_filter(message, serde_json::json!({}));
    response.code = Some(code.into());
    query_refusal_output(args, response)
}

fn query_refusal_output(args: &[String], response: QueryResponse) -> Output {
    if args.iter().any(|arg| arg == "--json") {
        match serde_json::to_value(response) {
            Ok(value) => json_output(value),
            Err(error) => read_failure(
                "zynk query",
                DbError::new("invalid_response", error.to_string()),
            ),
        }
    } else {
        text(1, format!("{}\n", response.to_human()))
    }
}

fn text(code: i32, stdout: String) -> Output {
    Output {
        code,
        stdout,
        stderr: String::new(),
    }
}
fn json_output(value: serde_json::Value) -> Output {
    let code = if value["result"] == "ok" { 0 } else { 1 };
    text(code, format!("{}\n", value))
}
fn read_error_value(command: &str, error: &super::client::CallError) -> serde_json::Value {
    let (context, next) = if let Some(transport) = error.approval_transport {
        (
            serde_json::json!({"approval_required":true,"transport":transport}),
            approval_hint(transport),
        )
    } else {
        (
            serde_json::json!({}),
            "check the v4 config/service; no v3 fallback or automatic resend occurs",
        )
    };
    serde_json::json!({"result":"failed","command":command,"code":error.code,"message":error.message,"context":context,"next":next})
}

fn approval_hint(transport: &str) -> &'static str {
    if transport == "unix_socket" {
        "Request one-time approval for this zynk command to reach its local Unix socket, or check socket permissions; this call did not submit input"
    } else {
        "Request one-time approval for this zynk command to reach its local Mach service; this call did not submit input"
    }
}
fn read_failure(command: &str, error: impl Into<super::client::CallError>) -> Output {
    json_output(read_error_value(command, &error.into()))
}
fn render_status(mut value: serde_json::Value, json: bool, locations: &Locations) -> Output {
    let info = match integrations::Assets::discover(locations) {
        Ok(assets) => {
            let rows = assets.status(false);
            let human = (!json).then(|| integrations::human_status(&rows));
            value["integrations"] = rows;
            human
        }
        Err(error) => {
            let human = (!json).then(|| {
                format!(
                    "integrations: {}\n",
                    crate::core::header::escape_metadata(&error.message)
                )
            });
            value["integration_error"] =
                serde_json::json!({"code": error.code, "message": error.message});
            human
        }
    };
    let links = (!json).then(|| {
        value["rex_links"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|link| {
                let safe = |data: &serde_json::Value| {
                    crate::core::header::escape_metadata(data.as_str().unwrap_or("?"))
                };
                let scope = if link["available"] == true {
                    let basis = if link["peer_rex_independently_observed"] == true {
                        "verified"
                    } else {
                        "announced"
                    };
                    format!("{} ({basis})", safe(&link["peer"]["host_id"]))
                } else {
                    format!(
                        "{} [{}]: {} (outbound: {})",
                        safe(&link["state"]).replace('_', "-"),
                        safe(&link["code"]),
                        safe(&link["message"]),
                        safe(&link["outbound_path"])
                    )
                };
                format!("Rex link ({}): {scope}\n", safe(&link["role"]))
            })
            .collect::<String>()
    });
    let migration =
        if json {
            None
        } else {
            value["db"]["migration_version"]
                .as_u64()
                .zip(value["db"]["migration_checksum"].as_str().filter(|sum| {
                    sum.len() == 96 && sum.bytes().all(|byte| byte.is_ascii_hexdigit())
                }))
                .map(|(version, sum)| format!("DB migration: {version} (SHA384 {sum})\n"))
        };
    let mut output = render(&Method::Status, value, json);
    if let Some(migration) = migration {
        output.stdout.push_str(&migration);
    }
    if let Some(links) = links {
        output.stdout.push_str(&links);
    }
    if let Some(info) = info {
        output.stdout.push_str(&info);
    }
    output
}
fn render(method: &Method, value: serde_json::Value, json: bool) -> Output {
    if json || matches!(method, Method::Submit(_) | Method::Reconcile { .. }) {
        return json_output(value);
    }
    let ok = value["result"] == "ok";
    let code = if ok { 0 } else { 1 };
    let string = |key: &str| value[key].as_str().unwrap_or("");
    if !ok && (value["code"] == "store_unavailable" || method.identity_view()) {
        if matches!(method, Method::Status) && value["running"] == true {
            return text(
                1,
                format!(
                    "daemon: running, not ready\nstore: {}\npath: {}\n{}\n",
                    crate::core::header::escape_metadata(
                        value["db"]["state"].as_str().unwrap_or("unavailable")
                    ),
                    crate::core::header::escape_metadata(
                        value["db"]["path"].as_str().unwrap_or("?")
                    ),
                    crate::core::header::escape_metadata(string("next"))
                ),
            );
        }
        return text(
            1,
            format!(
                "[{}] {}\n{}\n",
                escape_metadata(string("code")),
                escape_metadata(string("message")),
                escape_metadata(string("next"))
            ),
        );
    }
    if !ok && matches!(method, Method::Status) {
        let state = match value["running"].as_bool() {
            Some(true) => "running, not ready",
            Some(false) => "not running",
            None => "unknown",
        };
        return text(
            1,
            format!(
                "daemon: {state} [{}]\ninstance: {}\n{}\n",
                crate::core::header::escape_metadata(string("code")),
                crate::core::header::escape_metadata(string("instance")),
                crate::core::header::escape_metadata(string("message")),
            ),
        );
    }
    if !ok && value["code"] == "reply_too_large" {
        return text(
            1,
            format!(
                "[reply_too_large] {}\n{}\n",
                string("message"),
                string("next")
            ),
        );
    }
    match method {
        Method::IssueId if ok => text(0, format!("{}\n", string("request_id"))),
        Method::Status if ok => {
            let safe = |value: &serde_json::Value| {
                crate::core::header::escape_metadata(value.as_str().unwrap_or("?"))
            };
            let adapter = if value["adapter"]["available"] == false {
                format!("unavailable [{}]", safe(&value["adapter"]["code"]))
            } else {
                format!("{} (available)", safe(&value["adapter"]["name"]))
            };
            let model = if value["model"]["stalled"] == true {
                "stalled"
            } else if value["model"]["busy"] == true {
                "busy"
            } else {
                "idle"
            };
            text(0,format!("daemon: running\ninstance: {}\nsocket: {}\nDB: {} / {} / {}\nrequest epoch: {}\nadapter: {}\nmodel: {} ({})\n",
                safe(&value["instance"]),safe(&value["socket_namespace"]),safe(&value["db"]["format"]),safe(&value["db"]["journal_mode"]),safe(&value["db"]["synchronous"]),safe(&value["request_epoch"]),adapter,safe(&value["model"]["provider"]),model))
        }
        Method::WhoView { .. } => text(code, render_who(&value)),
        Method::WhoamiView => text(code, render_whoami(&value)),
        Method::Query { .. } => {
            match serde_json::from_value::<crate::store::retrieval::QueryResponse>(value) {
                Ok(response) => text(code, format!("{}\n", response.to_human())),
                Err(error) => read_failure(
                    method.command(),
                    DbError::new("invalid_response", error.to_string()),
                ),
            }
        }
        Method::Thread { .. } | Method::ThreadView { .. } => {
            match serde_json::from_value::<crate::store::history::ThreadResponse>(value) {
                Ok(response) => text(code, format!("{}\n", response.to_human())),
                Err(error) => read_failure(
                    method.command(),
                    DbError::new("invalid_response", error.to_string()),
                ),
            }
        }
        Method::Inbox { .. } | Method::InboxView { .. } => {
            match serde_json::from_value::<crate::store::history::InboxResponse>(value) {
                Ok(response) => text(code, format!("{}\n", response.to_human())),
                Err(error) => read_failure(
                    method.command(),
                    DbError::new("invalid_response", error.to_string()),
                ),
            }
        }
        Method::Trace { .. } => {
            match serde_json::from_value::<crate::store::history::TraceResponse>(value) {
                Ok(response) => text(code, format!("{}\n", response.to_human())),
                Err(error) => read_failure(
                    method.command(),
                    DbError::new("invalid_response", error.to_string()),
                ),
            }
        }
        _ => match serde_json::to_string_pretty(&value) {
            Ok(value) => text(code, format!("{value}\n")),
            Err(error) => read_failure(
                method.command(),
                DbError::new("invalid_response", error.to_string()),
            ),
        },
    }
}

fn render_who(value: &serde_json::Value) -> String {
    let mut output = String::new();
    render_roster_section(&value["local"], &mut output);
    if let Some(remote) = value.get("remote") {
        output.push('\n');
        if remote["available"] == true {
            render_roster_section(remote, &mut output);
        } else {
            if let Some(name) = remote["name"].as_str() {
                output.push_str(&format!("{}\n", escape_metadata(name)));
            }
            output.push_str(&format!(
                "Remote panes unavailable [{}] {}\n",
                escape_metadata(remote["code"].as_str().unwrap_or("unknown")),
                escape_metadata(remote["message"].as_str().unwrap_or(""))
            ));
        }
    }
    output
}

fn render_roster_section(value: &serde_json::Value, output: &mut String) {
    let participants = value["panes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if let Some(name) = value["name"].as_str() {
        output.push_str(&format!("{}\n", escape_metadata(name)));
    }
    if participants.is_empty() {
        output.push_str("No live participants.\n");
    } else {
        let mut rows = vec![["Kind".into(), "Pane".into(), "Label".into()]];
        rows.extend(participants.iter().map(|party| {
            [
                escape_metadata(party["kind"].as_str().unwrap_or("?")),
                escape_metadata(party["pane"].as_str().unwrap_or("?")),
                escape_metadata(display_label(party["label"].as_str()).unwrap_or("-")),
            ]
        }));
        append_roster_rows(output, &rows);
    }
    if let Some(unavailable) = value["unavailable"]
        .as_array()
        .filter(|rows| !rows.is_empty())
    {
        output.push_str("\nUnavailable panes\n");
        let rows = unavailable
            .iter()
            .map(|pane| {
                [
                    "-".into(),
                    escape_metadata(
                        pane["display_pane"]
                            .as_str()
                            .or_else(|| pane["pane"].as_str())
                            .unwrap_or("?"),
                    ),
                    escape_metadata(
                        &pane["reason"]
                            .as_str()
                            .unwrap_or("unknown")
                            .replace('_', " "),
                    ),
                ]
            })
            .collect::<Vec<_>>();
        append_roster_rows(output, &rows);
    }
}

fn append_roster_rows(output: &mut String, rows: &[[String; 3]]) {
    use unicode_width::UnicodeWidthStr;

    let mut widths = [0, 0];
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    for row in rows {
        for (width, cell) in widths.iter().zip(row) {
            output.push_str(cell);
            output.extend(std::iter::repeat_n(' ', width - cell.width() + 2));
        }
        output.push_str(&row[2]);
        output.push('\n');
    }
}

fn render_whoami(value: &serde_json::Value) -> String {
    let heading = format_local_party(
        value["agent"].as_str().unwrap_or("plain"),
        value["selector"].as_str().unwrap_or("?"),
        value["label"].as_str(),
    );
    format!(
        "{}\nInstance: {}\nCwd: {}\n",
        escape_metadata(&heading),
        escape_metadata(value["instance"].as_str().unwrap_or("?")),
        escape_metadata(value["cwd"].as_str().unwrap_or("-"))
    )
}

fn failure(action: &Action, error: impl Into<super::client::CallError>) -> Output {
    let error = error.into();
    if let Action::Rpc { method, json } = action {
        if method.identity_view() {
            return render(method, read_error_value(method.command(), &error), *json);
        }
        let submit = match method {
            Method::Submit(params) => Some((
                params.command,
                params.message_type.clone(),
                params.request_id.clone(),
            )),
            Method::Reconcile {
                command,
                request_id,
            } => Some((*command, None, Some(request_id.clone()))),
            _ => None,
        };
        if let Some((command, message_type, request_id)) = submit {
            let reconciliation = matches!(method, Method::Reconcile { .. });
            let earlier_unverified = !reconciliation
                && !error.dispatched
                && !error.issued_request_id
                && request_id.is_some();
            let approval = error.code == "authority_approval_required";
            let effect = if reconciliation || error.dispatched || error.code == "delivery_unknown" {
                "unknown"
            } else {
                "not_submitted"
            };
            let mut context = serde_json::json!({"effect":effect});
            if earlier_unverified {
                context["earlier_attempt_unverified"] = true.into();
            }
            let transport = error.approval_transport.unwrap_or("darwin_mach");
            if approval {
                context["approval_required"] = true.into();
                context["transport"] = transport.into();
            }
            let mut outcome = SendOutcome::failed(
                command,
                None,
                Party::default(),
                Party::default(),
                TargetResolution::Unknown,
                message_type,
                SendError {
                    context: Some(context),
                    code: error.code.into_owned(),
                    message: error.message,
                },
            );
            outcome.request_id = request_id;
            if approval {
                outcome.next = approval_hint(transport).into();
            }
            if reconciliation || earlier_unverified {
                let reconcile =
                    "Reconcile the original request ID before making an explicit new attempt.";
                if approval {
                    outcome.next.push_str(". ");
                    outcome.next.push_str(reconcile);
                } else {
                    outcome.next = reconcile.into();
                }
            }
            return match serde_json::to_value(outcome) {
                Ok(value) => json_output(value),
                Err(error) => read_failure(
                    method.command(),
                    DbError::new("invalid_response", error.to_string()),
                ),
            };
        }
        return read_failure(method.command(), error);
    }
    let command = match action {
        Action::ConfigCheck => "zynk config check",
        Action::Integration { command } => command.command(),
        _ => "zynk server run",
    };
    read_failure(command, error)
}

#[cfg(test)]
mod isolation_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod transport_tests;
