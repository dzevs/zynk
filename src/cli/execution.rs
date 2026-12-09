use super::{Action, UsageError};
use crate::{
    core::{
        config::Config,
        message::{new_message_id, Party, SendError, SendOutcome, TargetResolution},
        protocol::Method,
        MAX_REQUEST_BYTES,
    },
    store::db::DbError,
};
use std::{io::Read, path::PathBuf};

pub const HELP: &str = "Zynk message service\n\nUsage: zynk <command> [options]\n\n  send TARGET [--type T] [--trace ID|inherit] [--request-id ID] [--force] -- TEXT\n  reply TARGET [--type T] [--trace ID|inherit] [--request-id ID] [--force] -- TEXT\n  send|reply --retry-request ID\n  thread ID [--json]\n  inbox [--agent LABEL] [--limit N] [--json]\n  trace ID [--json]\n  query TEXT [--mode auto|fts|vector|hybrid] [--exact] [filters] [--json]\n    Filters: --workspace --conversation --agent --since --type --branch --cwd --trace --limit\n  whoami [--json]\n  who [--json]\n  request-id [--json]\n  status [--json]\n  server run [--instance NAME]\n  server stop\n  config check\n  db status|backup|adopt|import [--json]\n  db backfill-embeddings [--json]\n  completion SHELL\n  --default-config, --version, --help\n\nUse the backend CLI for terminals and sessions. V3 and v4 do not route to each other.\n";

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
        Ok(action @ (Action::ConfigCheck | Action::ServerRun { .. } | Action::Rpc { .. })) => {
            match Locations::discover() {
                Ok(locations) => run_with(args, &locations),
                Err(error) => failure(&action, error),
            }
        }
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
            "ZYNK_V4_CONFIG",
            selected("XDG_CONFIG_HOME", home.join(".config")).join("zynk-v4/config.toml"),
        );
        let state = selected(
            "ZYNK_V4_STATE",
            selected("XDG_STATE_HOME", home.join(".local/state")).join("zynk-v4"),
        );
        let socket = std::env::var_os("ZYNK_V4_SOCKET")
            .map(PathBuf::from)
            .map(Ok)
            .unwrap_or_else(default_socket);
        if !config.is_absolute() || !state.is_absolute() {
            return Err(DbError::new("config_invalid","v4 config and state paths must be absolute; set HOME/XDG or explicit ZYNK_V4_CONFIG/ZYNK_V4_STATE"));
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
        std::env::var_os("XDG_RUNTIME_DIR").map(|root|PathBuf::from(root).join("zynk-v4/api.sock"))
        .ok_or_else(||"XDG_RUNTIME_DIR is absent; set ZYNK_V4_SOCKET to an absolute private v4 socket path".into())
    }
}

#[cfg(any(test, target_os = "macos"))]
fn temporary_socket(root: &std::path::Path) -> Result<PathBuf, String> {
    root.canonicalize()
        .map(|root|root.join("zynk-v4/api.sock"))
        .map_err(|error|format!("cannot resolve the private OS temporary directory: {error}; set ZYNK_V4_SOCKET to a private canonical path"))
}

fn load_config(locations: &Locations) -> Result<Config, DbError> {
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
        Err(error) => {
            let (code, message) = match error {
                UsageError::QueryFilter(message) => ("invalid_filter", message),
                UsageError::QueryEmpty(message) => ("invalid_query", message),
                UsageError::Syntax(_) => unreachable!(),
            };
            let mut response = crate::store::retrieval::QueryResponse::invalid_filter(
                message,
                serde_json::json!({}),
            );
            response.code = Some(code.into());
            return if args.iter().any(|arg| arg == "--json") {
                json_output(serde_json::to_value(response).unwrap())
            } else {
                text(1, format!("{}\n", response.to_human()))
            };
        }
    };
    match action {
        Action::Help => text(0, HELP.into()),
        Action::Version => text(0, format!("zynk {}\n", env!("CARGO_PKG_VERSION"))),
        Action::DefaultConfig => match toml::to_string_pretty(&Config::default()) {
            Ok(config) => text(0, config),
            Err(error) => read_failure(
                "zynk --default-config",
                DbError::new("config_invalid", error.to_string()),
            ),
        },
        Action::Completion { shell } => {
            let shell = shell.parse::<clap_complete::Shell>().unwrap();
            let mut command = super::grammar::surface();
            let mut output = Vec::new();
            clap_complete::generate(shell, &mut command, "zynk", &mut output);
            text(0, String::from_utf8(output).unwrap())
        }
        action => {
            let command = match &action {
                Action::Rpc { method, .. } => method.command(),
                Action::ConfigCheck => "zynk config check",
                _ => "zynk server run",
            };
            let config = match load_config(locations) {
                Ok(config) => config,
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
                    read_failure(command,DbError::new("backend_unsupported","the real Rex adapter/authority is M2; this M1 artifact has no release fake adapter and cannot invent a backend host identity"))
                }
                Action::Rpc { mut method, json } => {
                    let error = match super::client::call(&mut method, &config, locations) {
                        Ok(value) => return render(&method, value, json),
                        Err(error) => error,
                    };
                    if matches!(method, Method::Status) {
                        if json {
                            let mut value = read_error_value(method.command(), &error);
                            value["running"] = false.into();
                            value["instance"] = config.instance.into();
                            value["socket_namespace"] = locations
                                .socket
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                                .into();
                            return json_output(value);
                        }
                        return text(
                            1,
                            format!(
                                "daemon: not running [{}]\ninstance: {}\n{}\n",
                                error.code, config.instance, error.message
                            ),
                        );
                    }
                    failure(&Action::Rpc { method, json }, error)
                }
                _ => unreachable!(),
            }
        }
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
fn read_error_value(command: &str, error: &DbError) -> serde_json::Value {
    serde_json::json!({"result":"failed","command":command,"code":error.code,"message":error.message,"context":{},"next":"check the v4 config/service; no v3 fallback or automatic resend occurs"})
}
fn read_failure(command: &str, error: DbError) -> Output {
    json_output(read_error_value(command, &error))
}
fn render(method: &Method, value: serde_json::Value, json: bool) -> Output {
    if json
        || matches!(
            method,
            Method::Submit(_) | Method::Reconcile { .. } | Method::Who | Method::Whoami
        )
    {
        return json_output(value);
    }
    let ok = value["result"] == "ok";
    let code = if ok { 0 } else { 1 };
    let string = |key: &str| value[key].as_str().unwrap_or("");
    if !ok && value["code"] == "store_unavailable" {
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
                crate::core::header::escape_metadata(string("code")),
                crate::core::header::escape_metadata(string("message")),
                crate::core::header::escape_metadata(string("next"))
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
        Method::Query { .. } => {
            match serde_json::from_value::<crate::store::retrieval::QueryResponse>(value) {
                Ok(response) => text(code, format!("{}\n", response.to_human())),
                Err(error) => read_failure(
                    method.command(),
                    DbError::new("invalid_response", error.to_string()),
                ),
            }
        }
        Method::Thread { .. } => {
            match serde_json::from_value::<crate::store::history::ThreadResponse>(value) {
                Ok(response) => text(code, format!("{}\n", response.to_human())),
                Err(error) => read_failure(
                    method.command(),
                    DbError::new("invalid_response", error.to_string()),
                ),
            }
        }
        Method::Inbox { .. } => {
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
        _ => text(
            code,
            format!("{}\n", serde_json::to_string_pretty(&value).unwrap()),
        ),
    }
}
fn failure(action: &Action, error: DbError) -> Output {
    if let Action::Rpc { method, .. } = action {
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
            let mut outcome = SendOutcome::failed(
                command,
                new_message_id(),
                Party::default(),
                Party::default(),
                TargetResolution::Unknown,
                message_type,
                SendError {
                    code: error.code.into(),
                    message: error.message,
                    context: Some(
                        serde_json::json!({"effect":if error.code=="delivery_unknown"||matches!(method,Method::Reconcile {..}) {"unknown"} else {"not_submitted"}}),
                    ),
                },
            );
            outcome.request_id = request_id;
            return json_output(serde_json::to_value(outcome).unwrap());
        }
        return read_failure(method.command(), error);
    }
    read_failure(
        if matches!(action, Action::ConfigCheck) {
            "zynk config check"
        } else {
            "zynk server run"
        },
        error,
    )
}

#[cfg(test)]
mod isolation_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod transport_tests;
