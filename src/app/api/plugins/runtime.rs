// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use std::io::Read;
use std::process::Stdio;
use std::time::Duration;

use super::manifest::{effective_platforms, ensure_platform_supported};
use super::plugin_manifest_available;
use crate::api::schema::{
    InstalledPluginInfo, PluginCommandLogInfo, PluginCommandStatus, PluginInvocationContext,
};
use crate::app::App;

const PLUGIN_COMMAND_OUTPUT_MAX_BYTES: usize = 64 * 1024;
pub(super) const MAX_PLUGIN_COMMANDS_IN_FLIGHT: usize = 32;
const PLUGIN_COMMAND_LOG_LIMIT: usize = 200;
const PLUGIN_STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

impl App {
    pub(super) fn start_plugin_command(
        &mut self,
        plugin: &InstalledPluginInfo,
        action_id: Option<String>,
        event: Option<String>,
        command: Vec<String>,
        context: &PluginInvocationContext,
        event_json: Option<String>,
    ) -> Result<PluginCommandLogInfo, (&'static str, String)> {
        let Some(program) = command.first().cloned() else {
            return Err((
                "invalid_plugin_command",
                "command must not be empty".to_string(),
            ));
        };
        let is_startup = event.as_deref() == Some("startup");
        let logged_command = if is_startup {
            vec!["<startup command redacted>".to_string()]
        } else {
            command.clone()
        };
        let args = command.iter().skip(1).cloned().collect::<Vec<_>>();
        let context_json = serde_json::to_string(context)
            .map_err(|err| ("invalid_plugin_context", err.to_string()))?;
        super::env::ensure_plugin_user_dirs(plugin)
            .map_err(|err| ("plugin_user_dir_create_failed", err.to_string()))?;
        let log_id = format!("plugin-log-{}", self.state.next_plugin_command_log_id);
        self.state.next_plugin_command_log_id += 1;
        let started_unix_ms = current_unix_ms();
        let mut env = super::env::plugin_path_env(plugin);
        env.extend([
            (
                crate::api::SOCKET_PATH_ENV_VAR.to_string(),
                crate::api::socket_path().display().to_string(),
            ),
            ("ZYNK_ENV".to_string(), "1".to_string()),
            ("ZYNK_PLUGIN_ID".to_string(), plugin.plugin_id.clone()),
            ("ZYNK_PLUGIN_CONTEXT_JSON".to_string(), context_json),
        ]);
        if let Ok(current_exe) = std::env::current_exe() {
            env.push((
                "ZYNK_BIN_PATH".to_string(),
                current_exe.display().to_string(),
            ));
        }
        if let Some(action_id) = action_id.as_ref() {
            env.push(("ZYNK_PLUGIN_ACTION_ID".to_string(), action_id.clone()));
        }
        if let Some(event) = event.as_ref() {
            env.push(("ZYNK_PLUGIN_EVENT".to_string(), event.clone()));
        }
        if let Some(event_json) = event_json {
            env.push(("ZYNK_PLUGIN_EVENT_JSON".to_string(), event_json));
        }
        if let Some(workspace_id) = context.workspace_id.as_ref() {
            env.push(("ZYNK_WORKSPACE_ID".to_string(), workspace_id.clone()));
        }
        if let Some(tab_id) = context.tab_id.as_ref() {
            env.push(("ZYNK_TAB_ID".to_string(), tab_id.clone()));
        }
        if let Some(pane_id) = context.focused_pane_id.as_ref() {
            env.push(("ZYNK_PANE_ID".to_string(), pane_id.clone()));
        }
        if let Some(clicked_url) = context.clicked_url.as_ref() {
            env.push(("ZYNK_PLUGIN_CLICKED_URL".to_string(), clicked_url.clone()));
        }
        if let Some(link_handler_id) = context.link_handler_id.as_ref() {
            env.push((
                "ZYNK_PLUGIN_LINK_HANDLER_ID".to_string(),
                link_handler_id.clone(),
            ));
        }
        if self.state.plugin_commands_in_flight >= MAX_PLUGIN_COMMANDS_IN_FLIGHT {
            let message = format!(
                "maximum concurrent plugin commands reached ({MAX_PLUGIN_COMMANDS_IN_FLIGHT})"
            );
            let log = PluginCommandLogInfo {
                log_id,
                plugin_id: plugin.plugin_id.clone(),
                action_id,
                event,
                command: logged_command,
                status: PluginCommandStatus::Failed,
                started_unix_ms,
                finished_unix_ms: Some(started_unix_ms),
                exit_code: None,
                stdout: Some(String::new()),
                stderr: Some(String::new()),
                error: Some(message.clone()),
            };
            self.push_plugin_command_log(log);
            return Err(("plugin_command_limit_reached", message));
        }
        let plugin_root = std::path::PathBuf::from(&plugin.plugin_root);
        let log = PluginCommandLogInfo {
            log_id: log_id.clone(),
            plugin_id: plugin.plugin_id.clone(),
            action_id,
            event,
            command: logged_command,
            status: PluginCommandStatus::Running,
            started_unix_ms,
            finished_unix_ms: None,
            exit_code: None,
            stdout: None,
            stderr: None,
            error: None,
        };
        let event_tx = self.event_tx.clone();
        let spawned = crate::thread_spawn::spawn_named("zynk-plugin-command", move || {
            let output = std::panic::catch_unwind(|| {
                #[cfg(test)]
                crate::thread_spawn::test_hook::panic_if_requested(&plugin_root);
                let mut command =
                    crate::plugin_command::command_for_argv_in_dir(&program, &args, &plugin_root);
                if is_startup {
                    use std::os::unix::process::CommandExt as _;
                    command.process_group(0);
                }
                let child = command
                    .envs(env)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn();
                match child {
                    Ok(mut child) if is_startup => {
                        let output = crate::platform::wait_for_plugin_startup(
                            &mut child,
                            PLUGIN_STARTUP_TIMEOUT,
                            PLUGIN_COMMAND_OUTPUT_MAX_BYTES,
                        );
                        (
                            output.status,
                            format_startup_output(&output.stdout),
                            format_startup_output(&output.stderr),
                            current_unix_ms(),
                        )
                    }
                    Ok(child) => finish_ordinary_plugin_child(child),
                    Err(err) => (Err(err), String::new(), String::new(), current_unix_ms()),
                }
            });
            let (status, stdout, stderr, finished_unix_ms) = output.unwrap_or_else(|_| {
                (
                    Err(std::io::Error::other("plugin command worker panicked")),
                    String::new(),
                    String::new(),
                    current_unix_ms(),
                )
            });
            let finished = crate::events::AppEvent::PluginCommandFinished {
                log_id,
                finished_unix_ms,
                exit_code: status.as_ref().ok().and_then(|status| status.code()),
                stdout,
                stderr,
                error: status.err().map(|err| err.to_string()),
            };
            let _ = event_tx.blocking_send(finished);
        });
        let log = match spawned {
            Ok(_) => {
                self.state.plugin_commands_in_flight += 1;
                log
            }
            Err(err) => {
                tracing::warn!(%err, "failed to spawn plugin command worker");
                PluginCommandLogInfo {
                    status: PluginCommandStatus::Failed,
                    finished_unix_ms: Some(current_unix_ms()),
                    stdout: Some(String::new()),
                    stderr: Some(String::new()),
                    error: Some(format!("could not start plugin command: {err}")),
                    ..log
                }
            }
        };
        self.push_plugin_command_log(log.clone());
        Ok(log)
    }

    pub(crate) fn run_plugin_startup_hooks(&mut self) {
        if self.state.plugin_startup_hooks_started {
            return;
        }
        self.state.plugin_startup_hooks_started = true;
        if let Err(err) = self.refresh_installed_plugins() {
            tracing::warn!(err = %err, "failed to refresh plugin registry before startup hooks");
            return;
        }

        let mut context = self.current_plugin_context("plugin.startup");
        context.invocation_source = Some("startup".to_string());
        let mut plugins = self
            .state
            .installed_plugins
            .values()
            .filter(|plugin| {
                plugin.enabled && plugin_manifest_available(plugin) && !plugin.startup.is_empty()
            })
            .cloned()
            .collect::<Vec<_>>();
        plugins.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
        for plugin in plugins {
            for startup in plugin.startup.clone() {
                if ensure_platform_supported(
                    &effective_platforms(&startup.platforms, &plugin.platforms).clone(),
                    "startup",
                )
                .is_err()
                {
                    continue;
                }
                let _ = self.start_plugin_command(
                    &plugin,
                    None,
                    Some("startup".to_string()),
                    startup.command,
                    &context,
                    None,
                );
            }
        }
    }

    pub(crate) fn run_plugin_event_hooks(&mut self, event: &crate::api::schema::EventEnvelope) {
        let event_name = event.event.dot_name();
        if !crate::api::schema::PLUGIN_HOOK_EVENT_KINDS.contains(&event.event) {
            return;
        }
        if let Err(err) = self.refresh_installed_plugins() {
            tracing::warn!(err = %err, "failed to refresh plugin registry before event hooks");
            return;
        }
        let plugins = self
            .state
            .installed_plugins
            .values()
            .filter(|plugin| {
                plugin.enabled
                    && plugin_manifest_available(plugin)
                    && plugin.events.iter().any(|hook| hook.on == event_name)
            })
            .cloned()
            .collect::<Vec<_>>();
        if plugins.is_empty() {
            return;
        }
        let event_json = serde_json::to_string(event).ok();
        let context = self.plugin_context_for_event(event, event_name);
        for plugin in plugins {
            for hook in plugin.events.clone() {
                if hook.on != event_name {
                    continue;
                }
                if ensure_platform_supported(
                    &effective_platforms(&hook.platforms, &plugin.platforms).clone(),
                    event_name,
                )
                .is_err()
                {
                    continue;
                }
                let _ = self.start_plugin_command(
                    &plugin,
                    None,
                    Some(event_name.to_string()),
                    hook.command.clone(),
                    &context,
                    event_json.clone(),
                );
            }
        }
    }

    fn push_plugin_command_log(&mut self, log: PluginCommandLogInfo) {
        self.state.plugin_command_logs.push(log);
        if self.state.plugin_command_logs.len() > PLUGIN_COMMAND_LOG_LIMIT {
            let extra = self.state.plugin_command_logs.len() - PLUGIN_COMMAND_LOG_LIMIT;
            self.state.plugin_command_logs.drain(0..extra);
        }
    }
}

type PluginOutputReader = std::thread::JoinHandle<String>;
type PluginCommandOutput = (
    std::io::Result<std::process::ExitStatus>,
    String,
    String,
    u64,
);

fn finish_ordinary_plugin_child(mut child: std::process::Child) -> PluginCommandOutput {
    let (stdout_reader, stderr_reader) = match spawn_plugin_output_readers(
        child.stdout.take(),
        child.stderr.take(),
    ) {
        Ok(readers) => readers,
        Err(err) => {
            let cancel = std::sync::atomic::AtomicBool::new(true);
            if let Err(cleanup_error) = crate::platform::wait_for_bounded_child(
                &mut child,
                crate::platform::BoundedChildWaitOptions {
                    timeout: None,
                    terminate_process_group: false,
                    cancel: Some(&cancel),
                },
            ) {
                tracing::warn!(%cleanup_error, "failed to clean up plugin after reader launch refusal");
            }
            return (
                Err(std::io::Error::new(
                    err.kind(),
                    format!("could not start output reader: {err}"),
                )),
                String::new(),
                String::new(),
                current_unix_ms(),
            );
        }
    };
    let status = crate::platform::wait_for_bounded_child(
        &mut child,
        crate::platform::BoundedChildWaitOptions {
            timeout: None,
            terminate_process_group: false,
            cancel: None,
        },
    )
    .map(|outcome| match outcome {
        crate::platform::BoundedChildWait::Exited(status)
        | crate::platform::BoundedChildWait::TimedOut(status)
        | crate::platform::BoundedChildWait::Cancelled(status) => status,
    });
    // Ordinary actions report process completion, not pipe EOF.
    let finished_unix_ms = current_unix_ms();
    (
        status,
        stdout_reader
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default(),
        stderr_reader
            .and_then(|reader| reader.join().ok())
            .unwrap_or_default(),
        finished_unix_ms,
    )
}

fn spawn_plugin_output_readers<R, E>(
    stdout: Option<R>,
    stderr: Option<E>,
) -> std::io::Result<(Option<PluginOutputReader>, Option<PluginOutputReader>)>
where
    R: Read + Send + 'static,
    E: Read + Send + 'static,
{
    let stdout_pending = stdout
        .as_ref()
        .map(|_| prepare_plugin_output_reader::<R>("zynk-plugin-stdout"))
        .transpose()?;
    let stderr_pending = match stderr
        .as_ref()
        .map(|_| prepare_plugin_output_reader::<E>("zynk-plugin-stderr"))
        .transpose()
    {
        Ok(reader) => reader,
        Err(err) => {
            if let Some((handoff, reader)) = stdout_pending {
                drop(handoff);
                let _ = reader.join();
            }
            return Err(err);
        }
    };
    // Neither reader can own a pipe until both launches have succeeded.
    let stdout_reader = stdout_pending.map(|(handoff, reader)| {
        if let Some(stdout) = stdout {
            let _ = handoff.send(stdout);
        }
        reader
    });
    let stderr_reader = stderr_pending.map(|(handoff, reader)| {
        if let Some(stderr) = stderr {
            let _ = handoff.send(stderr);
        }
        reader
    });
    Ok((stdout_reader, stderr_reader))
}

fn prepare_plugin_output_reader<R>(
    name: &str,
) -> std::io::Result<(std::sync::mpsc::Sender<R>, PluginOutputReader)>
where
    R: Read + Send + 'static,
{
    let (handoff, pending) = std::sync::mpsc::channel::<R>();
    let reader = crate::thread_spawn::spawn_named(name, move || {
        pending
            .recv()
            .map(|pipe| read_capped_plugin_output(pipe, PLUGIN_COMMAND_OUTPUT_MAX_BYTES))
            .unwrap_or_default()
    })?;
    Ok((handoff, reader))
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

pub(super) fn read_capped_plugin_output(mut reader: impl Read, cap: usize) -> String {
    let mut kept = Vec::with_capacity(cap.min(8192));
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = cap.saturating_sub(kept.len());
                if remaining > 0 {
                    kept.extend_from_slice(&buf[..n.min(remaining)]);
                }
                if n > remaining {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    format_plugin_output(&kept, cap, truncated)
}

fn format_startup_output(bytes: &[u8]) -> String {
    let cap = PLUGIN_COMMAND_OUTPUT_MAX_BYTES;
    format_plugin_output(&bytes[..bytes.len().min(cap)], cap, bytes.len() > cap)
}

fn format_plugin_output(bytes: &[u8], cap: usize, truncated: bool) -> String {
    let mut output = String::from_utf8_lossy(bytes).into_owned();
    if truncated {
        output.push_str(&format!(
            "\n[zynk truncated plugin output after {cap} bytes]"
        ));
    }
    output
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct OutputProbe {
        reads: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Read for OutputProbe {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(0)
        }
    }

    impl Drop for OutputProbe {
        fn drop(&mut self) {
            self.drops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn a2_plugin_reader_refusal(allowed: usize) {
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe = || OutputProbe {
            reads: reads.clone(),
            drops: drops.clone(),
        };
        crate::thread_spawn::test_hook::fail_spawns_after(allowed, 1);
        let outcome = spawn_plugin_output_readers(Some(probe()), Some(probe()));
        crate::thread_spawn::test_hook::fail_next_spawns(0);
        let refused = outcome.is_err();
        match outcome {
            Ok((stdout, stderr)) => {
                for reader in [stdout, stderr].into_iter().flatten() {
                    reader.join().unwrap();
                }
            }
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock),
        }
        assert!(refused, "reader launch refusal was ignored");
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(drops.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn a2_plugin_first_reader_spawn_failure_never_hands_off_output() {
        a2_plugin_reader_refusal(0);
    }

    #[test]
    fn a2_plugin_second_reader_spawn_failure_never_hands_off_output() {
        a2_plugin_reader_refusal(1);
    }

    fn a2_plugin_reader_failure_reaps_child(allowed: usize) {
        use std::os::unix::process::CommandExt as _;
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "printf r; read line"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0; 1];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut ready)
            .unwrap();
        assert_eq!(ready, [b'r']);
        let stdin = child.stdin.take().unwrap();
        let pid = child.id();
        let (completed_tx, completed_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            crate::thread_spawn::test_hook::fail_spawns_after(allowed, 1);
            let result = finish_ordinary_plugin_child(child);
            completed_tx.send(()).unwrap();
            result
        });
        let completed = completed_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        // Always release the owned old-path child before joining a red run.
        drop(stdin);
        let (status, stdout, stderr, _) = worker.join().unwrap();
        assert!(completed, "reader refusal did not stop the owned child");
        assert!(status
            .unwrap_err()
            .to_string()
            .starts_with("could not start output reader:"));
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn a2_plugin_first_reader_refusal_reaps_the_owned_child() {
        a2_plugin_reader_failure_reaps_child(0);
    }

    #[test]
    fn a2_plugin_second_reader_refusal_reaps_the_owned_child() {
        a2_plugin_reader_failure_reaps_child(1);
    }

    #[test]
    fn shared_wait_preserves_normal_plugin_exit_and_output_behavior() {
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "printf stdout; printf stderr >&2; exit 7"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let outcome = crate::platform::wait_for_bounded_child(
            &mut child,
            crate::platform::BoundedChildWaitOptions {
                timeout: None,
                terminate_process_group: false,
                cancel: None,
            },
        )
        .unwrap();
        let crate::platform::BoundedChildWait::Exited(status) = outcome else {
            panic!("ordinary plugin command did not exit normally");
        };
        assert_eq!(status.code(), Some(7));
        assert_eq!(read_capped_plugin_output(stdout, 64), "stdout");
        assert_eq!(read_capped_plugin_output(stderr, 64), "stderr");
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn plugin_output_cap_remains_lossy_and_marked() {
        assert_eq!(
            read_capped_plugin_output(std::io::Cursor::new(b"abcdef"), 4),
            "abcd\n[zynk truncated plugin output after 4 bytes]"
        );
    }

    #[test]
    fn m844_startup_wait_kills_a_command_at_the_runtime_bound() {
        use std::os::unix::process::CommandExt as _;

        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "sleep 5 & wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let started = std::time::Instant::now();
        let output =
            crate::platform::wait_for_plugin_startup(&mut child, Duration::from_millis(30), 64);
        assert_eq!(
            output.status.unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(output.stdout.is_empty());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(child.try_wait().unwrap().is_some());
    }
}
