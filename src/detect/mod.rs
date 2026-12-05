// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
//! Agent state detection via terminal tail pattern matching.
//!
//! Each pane's live bottom-of-buffer text is read periodically and matched
//! against known agent output patterns to determine state.

pub mod manifest;
pub mod manifest_update;

/// The detected state of a terminal pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// Agent finished, prompt visible, nothing happening.
    Idle,
    /// Agent is actively working/processing.
    Working,
    /// Agent needs human input and is blocked on a response.
    Blocked,
    /// Plain shell or unrecognized program.
    Unknown,
}

/// Screen-derived agent state plus confidence metadata used for source arbitration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentDetection {
    pub state: AgentState,
    /// True when the current screen is an agent-owned viewer that shows
    /// transcript/history instead of the live prompt state.
    pub skip_state_update: bool,
    /// True when the current screen visibly shows live idle chrome.
    pub visible_idle: bool,
    /// True when the current screen visibly shows live UI chrome that needs
    /// human input. This is stronger than arbitrary prompt-like text in the
    /// scrollback and may override a non-blocked integration state.
    pub visible_blocker: bool,
    /// True when the current screen visibly shows live working chrome. PTY
    /// activity is the normal working authority; this remains diagnostic
    /// metadata and for non-PTY fallback paths.
    pub visible_working: bool,
}

/// Which agent we detected running in a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Pi,
    Claude,
    Codex,
    Gemini,
    Cursor,
    Devin,
    Antigravity,
    Cline,
    Mastracode,
    OpenCode,
    GithubCopilot,
    Kimi,
    Kiro,
    Droid,
    Amp,
    Grok,
    Hermes,
    Kilo,
    Qodercli,
    Qwen,
    Maki,
    Muse,
    Letta,
}

impl Agent {
    /// Every agent identity this build knows, whether or not it ships a screen
    /// manifest. Iterate this for identity work (labels, aliases, hook
    /// authority); iterate [`Agent::SCREEN_MANIFEST_AGENTS`] for manifest work.
    ///
    /// A member that is absent from `SCREEN_MANIFEST_AGENTS` is identity-only:
    /// its state comes from a hook, never from reading the screen.
    // Every production path here resolves a single label through
    // `parse_agent_label`; nothing enumerates the roster, so the manifest cache
    // moving to `SCREEN_MANIFEST_AGENTS` leaves this constant read only by the
    // identity tests -- the round-trip loop over every label, the subset check
    // against `SCREEN_MANIFEST_AGENTS`, and the mastracode test that pins
    // `Mastracode` as the member making this roster a strict superset.
    // Upstream's two production readers (the clap agent-kind value list and
    // `metadata_report_agent`) have no counterpart in this fork, so the allow
    // stays until a fork surface needs the roster.
    #[allow(dead_code)]
    pub const ALL: [Self; 23] = [
        Self::Pi,
        Self::Claude,
        Self::Codex,
        Self::Gemini,
        Self::Cursor,
        Self::Devin,
        Self::Antigravity,
        Self::Cline,
        Self::Mastracode,
        Self::OpenCode,
        Self::GithubCopilot,
        Self::Kimi,
        Self::Kiro,
        Self::Droid,
        Self::Amp,
        Self::Grok,
        Self::Hermes,
        Self::Kilo,
        Self::Qodercli,
        Self::Qwen,
        Self::Maki,
        Self::Muse,
        Self::Letta,
    ];

    /// The agents that ship a bundled screen manifest -- exactly the agents the
    /// manifest cache loads. Every member must have a `BUNDLED_MANIFESTS` entry;
    /// `all_bundled_manifests_parse_and_validate` enforces that, so a
    /// manifest-less agent listed here fails the suite instead of silently
    /// caching a `None` manifest nobody notices.
    ///
    /// A strict subset of [`Agent::ALL`]: every identity-only agent -- one
    /// whose state arrives from a hook rather than from the screen -- is in
    /// `ALL` and absent here.
    pub const SCREEN_MANIFEST_AGENTS: [Self; 22] = [
        Self::Pi,
        Self::Claude,
        Self::Codex,
        Self::Gemini,
        Self::Cursor,
        Self::Devin,
        Self::Antigravity,
        Self::Cline,
        Self::OpenCode,
        Self::GithubCopilot,
        Self::Kimi,
        Self::Kiro,
        Self::Droid,
        Self::Amp,
        Self::Grok,
        Self::Hermes,
        Self::Kilo,
        Self::Qodercli,
        Self::Qwen,
        Self::Maki,
        Self::Muse,
        Self::Letta,
    ];
}

pub fn agent_label(agent: Agent) -> &'static str {
    match agent {
        Agent::Pi => "pi",
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Gemini => "gemini",
        Agent::Cursor => "cursor",
        Agent::Devin => "devin",
        Agent::Antigravity => "agy",
        Agent::Cline => "cline",
        Agent::Mastracode => "mastracode",
        Agent::OpenCode => "opencode",
        Agent::GithubCopilot => "copilot",
        Agent::Kimi => "kimi",
        Agent::Kiro => "kiro",
        Agent::Droid => "droid",
        Agent::Amp => "amp",
        Agent::Grok => "grok",
        Agent::Hermes => "hermes",
        Agent::Kilo => "kilo",
        Agent::Qodercli => "qodercli",
        Agent::Qwen => "qwen",
        Agent::Maki => "maki",
        Agent::Muse => "muse",
        Agent::Letta => "letta",
    }
}

pub fn parse_agent_label(agent: &str) -> Option<Agent> {
    let name = normalized_agent_lookup_name(agent);
    parse_canonical_agent_label(&name).or_else(|| lookup_agent(&name))
}

pub(crate) fn interactive_agent_executable(agent: Agent) -> &'static str {
    match agent {
        Agent::Pi => "pi",
        Agent::Claude => "claude",
        Agent::Codex => "codex",
        Agent::Gemini => "gemini",
        Agent::Cursor => "cursor-agent",
        Agent::Devin => "devin",
        Agent::Antigravity => "agy",
        Agent::Cline => "cline",
        Agent::Mastracode => "mastracode",
        Agent::OpenCode => "opencode",
        Agent::GithubCopilot => "copilot",
        Agent::Kimi => "kimi",
        Agent::Kiro => "kiro-cli",
        Agent::Droid => "droid",
        Agent::Amp => "amp",
        Agent::Grok => "grok",
        Agent::Hermes => "hermes",
        Agent::Kilo => "kilo",
        Agent::Qodercli => "qodercli",
        Agent::Qwen => "qwen",
        Agent::Maki => "maki",
        Agent::Muse => "muse",
        Agent::Letta => "letta",
    }
}

/// Resolve a label that is exactly the agent's canonical [`agent_label`] --
/// no aliases, no case folding, no trimming, no executable suffixes.
pub(crate) fn parse_canonical_agent_label(label: &str) -> Option<Agent> {
    let agent = lookup_agent(label)?;
    (agent_label(agent) == label).then_some(agent)
}

/// The single label/alias table behind [`parse_agent_label`],
/// [`parse_canonical_agent_label`] and [`identify_agent`]. It matches exact
/// strings, so a caller wanting case or suffix tolerance normalizes first.
fn lookup_agent(name: &str) -> Option<Agent> {
    match name {
        "pi" => Some(Agent::Pi),
        "claude" | "claude-code" => Some(Agent::Claude),
        "codex" => Some(Agent::Codex),
        "gemini" => Some(Agent::Gemini),
        "cursor" | "cursor-agent" => Some(Agent::Cursor),
        "devin" | "devin-cli" | "devin cli" => Some(Agent::Devin),
        "agy" | "antigravity" | "antigravity-cli" => Some(Agent::Antigravity),
        "cline" | ".cline" => Some(Agent::Cline),
        "mastracode" | "mastra-code" | "mastra code" => Some(Agent::Mastracode),
        "opencode" | "opencode2" | "open-code" => Some(Agent::OpenCode),
        "copilot" | "github-copilot" | "ghcs" => Some(Agent::GithubCopilot),
        "kimi" | "kimi-code" | "kimi code" => Some(Agent::Kimi),
        "kiro" | "kiro-cli" => Some(Agent::Kiro),
        "droid" => Some(Agent::Droid),
        "amp" | "amp-local" => Some(Agent::Amp),
        "grok" | "grok-build" => Some(Agent::Grok),
        "hermes" | "hermes-agent" => Some(Agent::Hermes),
        "kilo" | "kilo-code" | "kilo code" => Some(Agent::Kilo),
        "qodercli" | "qoderclicn" | "qoder" | "qodercn" => Some(Agent::Qodercli),
        "qwen" | "qwen-code" | "qwen code" => Some(Agent::Qwen),
        "maki" => Some(Agent::Maki),
        "muse" | "muse-code" | "muse-cli" => Some(Agent::Muse),
        "letta" | "letta-code" | "letta code" => Some(Agent::Letta),
        _ if is_muse_versioned_binary(name) => Some(Agent::Muse),
        _ => None,
    }
}

fn is_muse_versioned_binary(name: &str) -> bool {
    path_basename(name)
        .strip_prefix("muse-bin-")
        .is_some_and(|version| version.starts_with(|ch: char| ch.is_ascii_digit()))
}

/// Identify which agent is running from the process name.
/// Returns `None` for plain shells or unrecognized programs.
pub fn identify_agent(process_name: &str) -> Option<Agent> {
    parse_agent_label(process_name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentSelection {
    agent: Agent,
    name: String,
    process_index: usize,
}

fn select_agent_in_job(job: &crate::platform::ForegroundJob) -> Option<AgentSelection> {
    if let Some((process_index, process)) = job
        .processes
        .iter()
        .enumerate()
        .find(|(_, process)| process.pid == job.process_group_id)
    {
        let candidate = normalized_process_name(process);
        if let Some(agent) = identify_agent(&candidate) {
            if agent != Agent::Letta || is_interactive_letta_process(process) {
                return Some(AgentSelection {
                    agent,
                    name: candidate,
                    process_index,
                });
            }
        }
    }

    let mut best: Option<(u8, AgentSelection)> = None;

    for (process_index, process) in job.processes.iter().enumerate() {
        let candidate = normalized_process_name(process);
        let Some(agent) = identify_agent(&candidate) else {
            continue;
        };
        if agent == Agent::Letta && !is_interactive_letta_process(process) {
            continue;
        }
        let score = process_priority(process, &candidate);

        match &best {
            Some((best_score, _)) if *best_score >= score => {}
            _ => {
                best = Some((
                    score,
                    AgentSelection {
                        agent,
                        name: candidate,
                        process_index,
                    },
                ))
            }
        }
    }

    best.map(|(_, selection)| selection)
}

pub fn identify_agent_in_job(job: &crate::platform::ForegroundJob) -> Option<(Agent, String)> {
    let selection = select_agent_in_job(job)?;
    Some((selection.agent, selection.name))
}

fn foreground_agent_argv_from_job(
    job: &crate::platform::ForegroundJob,
    expected_agent: &str,
) -> Option<Vec<String>> {
    let expected = parse_agent_label(expected_agent)?;
    let selection = select_agent_in_job(job)?;
    if selection.agent != expected {
        return None;
    }
    job.processes
        .get(selection.process_index)
        .and_then(|process| process.argv.clone())
}

/// Capture the argv of the foreground agent process behind a pane shell `child_pid`, but ONLY when the
/// foreground job's identified agent matches `expected_agent` (the hook-reported official agent label).
///
/// Returns the raw process argv (which the resume-flag sanitizer then default-deny-rewrites); returns
/// `None` when there is no foreground job, the identified agent does not match, or argv is unavailable.
/// Conservative by construction: a wrapped or mismatched launcher (e.g. `node …/claude.js`) will not
/// match the bare agent and yields `None`, so the caller keeps the canonical resume.
pub fn foreground_agent_argv(child_pid: u32, expected_agent: &str) -> Option<Vec<String>> {
    let job = foreground_job(child_pid)?;
    foreground_agent_argv_from_job(&job, expected_agent)
}

/// Handoff-only live witness for an ALREADY hook-authoritative owner. This does
/// not identify a session or grant authority from detection.
pub(crate) fn foreground_agent_inspection(
    child_pid: u32,
    expected_agent: &str,
) -> Option<crate::platform::ProcessInspection> {
    let job = foreground_job(child_pid)?;
    let selected = select_agent_in_job(&job)?;
    if Some(selected.agent) != parse_canonical_agent_label(expected_agent) {
        return None;
    }
    let process = job.processes.get(selected.process_index)?;
    let inspection = crate::platform::process_inspection(process.pid)?;
    (Some(&inspection.argv) == process.argv.as_ref()).then_some(inspection)
}

/// Detect the state of an agent from the live terminal tail snapshot.
/// If `agent` is `None`, returns `Unknown`.
#[cfg(test)]
pub fn detect_state(agent: Option<Agent>, screen_content: &str) -> AgentState {
    detect_agent(agent, screen_content).state
}

/// Detect state and whether a visible blocker is present on the current screen.
#[allow(dead_code)] // shim for existing callers; detect_agent_with_osc is the real path
pub fn detect_agent(agent: Option<Agent>, screen_content: &str) -> AgentDetection {
    detect_agent_with_osc(agent, screen_content, None, "", "")
}

/// Detect state using screen content plus OSC title/progress strings.
///
/// `unwrapped_tail` is the same bottom-of-buffer snapshot with soft wraps joined; pass `None` when
/// the caller has no terminal to ask and logical-line regions should fall back to physical rows.
pub fn detect_agent_with_osc(
    agent: Option<Agent>,
    screen_content: &str,
    unwrapped_tail: Option<&str>,
    osc_title: &str,
    osc_progress: &str,
) -> AgentDetection {
    let Some(agent) = agent else {
        return AgentDetection {
            state: AgentState::Unknown,
            skip_state_update: false,
            visible_idle: false,
            visible_blocker: false,
            visible_working: false,
        };
    };
    manifest::detect_with_osc(
        agent,
        manifest::DetectionInput {
            screen: screen_content,
            unwrapped_tail,
            osc_title,
            osc_progress,
        },
    )
}

pub fn should_skip_state_update(agent: Option<Agent>, screen_content: &str) -> bool {
    agent.is_some_and(|agent| manifest::should_skip_state_update(agent, screen_content))
}

pub(crate) fn full_lifecycle_hook_authority(source: &str, agent_label: &str) -> bool {
    matches!(
        (source, agent_label),
        ("zynk:pi", "pi")
            | ("zynk:omp", "omp")
            | ("zynk:mastracode", "mastracode")
            | ("zynk:opencode", "opencode")
            | ("zynk:kilo", "kilo")
            | ("zynk:kimi", "kimi")
    )
}

/// Integrations that report session identity only and leave lifecycle state to
/// screen detection. Their hook reports must never take hook authority.
pub(crate) fn session_identity_only_integration(source: &str, agent_label: &str) -> bool {
    matches!(
        (source, agent_label),
        ("zynk:hermes", "hermes") | ("zynk:qwen", "qwen") | ("zynk:antigravity_cli", "agy")
    )
}

// ---------------------------------------------------------------------------
// Process identification (platform-specific)
// ---------------------------------------------------------------------------

/// Get the foreground job for a given child PID.
/// Delegates to platform-specific implementation.
pub fn foreground_job(child_pid: u32) -> Option<crate::platform::ForegroundJob> {
    crate::platform::foreground_job(child_pid)
}

/// Get the foreground process group leader as a one-process job.
/// This is cheaper than collecting every process in the foreground job.
pub fn foreground_group_leader_job(
    process_group_id: u32,
) -> Option<crate::platform::ForegroundJob> {
    crate::platform::foreground_group_leader_job(process_group_id)
}

/// Get the foreground process group for a pane shell PID.
/// This is cheaper than collecting every process in the foreground job.
pub fn foreground_process_group_id(child_pid: u32) -> Option<u32> {
    crate::platform::foreground_process_group_id(child_pid)
}

fn normalized_process_name(process: &crate::platform::ForegroundProcess) -> String {
    let effective = process.argv0.as_deref().unwrap_or(&process.name);
    let lower_effective = effective.to_lowercase();

    if is_generic_runtime_or_shell(&lower_effective) {
        if let Some(wrapped_agent) =
            wrapped_agent_name_from_runtime_argv(&lower_effective, process.argv.as_deref())
        {
            return wrapped_agent;
        }
    }

    if identify_agent(effective).is_some() {
        return effective.to_string();
    }

    // These Node agents rename their main thread, so `argv0`/`name` is neither the
    // agent nor a recognizable runtime and the generic-runtime branch above
    // never fires. Its `argv[0]` still names the runtime, so re-read the
    // wrapped script from there. Narrowed to known launchers because trusting `argv[0]`
    // over the effective name for every agent would let a renamed process
    // claim an identity the earlier branches deliberately refused.
    if let Some(runtime) = process.argv.as_deref().and_then(|argv| argv.first()) {
        let runtime_name = normalized_agent_lookup_name(path_basename(runtime));
        if matches!(runtime_name.as_str(), "node" | "bun") {
            if let Some(wrapped_agent) =
                wrapped_agent_name_from_runtime_argv(runtime, process.argv.as_deref())
            {
                if matches!(
                    identify_agent(&wrapped_agent),
                    Some(Agent::Qwen | Agent::Cline | Agent::Letta)
                ) {
                    return wrapped_agent;
                }
            }
        }
    }

    if let Some(wrapped_agent) = argv0_agent_name(process.argv.as_deref())
        .or_else(|| cmdline_argv0_agent_name(process.cmdline.as_deref().unwrap_or_default()))
    {
        return wrapped_agent;
    }

    effective.to_string()
}

fn wrapped_agent_name_from_runtime_argv(runtime: &str, argv: Option<&[String]>) -> Option<String> {
    let argv = argv?;
    let runtime_name = normalized_agent_lookup_name(path_basename(runtime));

    match runtime_name.as_str() {
        "node" | "bun" => script_arg_agent_name(argv, &["-e", "--eval", "-p", "--print"], &[]),
        name if is_python_runtime(name) => hermes_installer_agent_name(argv)
            .or_else(|| script_arg_agent_name(argv, &["-c"], &["-m"])),
        "sh" | "bash" | "zsh" | "fish" => script_arg_agent_name(argv, &["-c"], &[]),
        "cmd" => windows_cmd_arg_agent_name(argv),
        "powershell" | "pwsh" => powershell_arg_agent_name(argv),
        "tmux" => None,
        _ => None,
    }
}

fn hermes_installer_agent_name(argv: &[String]) -> Option<String> {
    let [_, isolation, command, code, args @ ..] = argv else {
        return None;
    };
    if isolation != "-I"
        || command != "-c"
        || args
            .first()
            .is_some_and(|arg| matches!(arg.as_str(), "--run-module" | "--print-runtime-command"))
    {
        return None;
    }
    let code = code.strip_prefix("import os, re, sys\n")?;
    let (expanded, code) = if code.starts_with("import ") {
        (true, code.split_once('\n')?.1)
    } else {
        (false, code)
    };
    let rest = code.strip_prefix(HERMES_INSTALLER_PREFIX)?;
    let (root, rest) = rest.split_once("')\n")?;
    if root.is_empty() || root.contains(['\'', '\\', '\n', '\r']) {
        return None;
    }
    if expanded {
        // Recovery code varies; the captured bootstrap and interactive entry remain required.
        return (rest.ends_with(HERMES_INSTALLER_ENTRY)
            && rest.lines().any(|line| {
                matches!(
                    line,
                    "import hermes_bootstrap" | "    import hermes_bootstrap"
                )
            }))
        .then(|| agent_label(Agent::Hermes).to_string());
    }
    let rest = rest
        .strip_prefix(HERMES_INSTALLER_MIDDLE)?
        .strip_prefix(root)?;
    (rest == HERMES_INSTALLER_SUFFIX).then(|| agent_label(Agent::Hermes).to_string())
}

const HERMES_INSTALLER_ENTRY: &str = r"from hermes_cli.main import main
sys.argv[0] = re.sub(r'(-script\.pyw|\.exe)?$', '', sys.argv[0])
sys.exit(main())
";

// Short installer source captured upstream in #4910; only the root literal varies.
const HERMES_INSTALLER_PREFIX: &str = "os.environ.pop('PYTHONHOME', None)
os.environ.pop('PYTHONPATH', None)
sys.path.insert(0, '";
const HERMES_INSTALLER_MIDDLE: &str =
    "if sys.argv[1:2] == ['--print-runtime-command']: sys.dont_write_bytecode = True
from hermes_constants import get_default_hermes_root
os.environ['HERMES_HOME'] = os.environ.get('HERMES_HOME') or str(get_default_hermes_root())
if sys.argv[1:2] == ['--print-runtime-command']:
    from pathlib import Path
    from hermes_cli._launchers import print_runtime_command
    print_runtime_command(Path('";
const HERMES_INSTALLER_SUFFIX: &str = r"'), sys.argv[2:])
    sys.exit(0)
import hermes_bootstrap
if sys.argv[1:2] == ['--run-module']:
    import runpy
    if len(sys.argv) < 3: sys.exit('hermes: --run-module needs a module')
    module = sys.argv.pop(2)
    del sys.argv[1]
    runpy.run_module(module, run_name='__main__', alter_sys=True)
    sys.exit(0)
from hermes_cli.main import main
sys.argv[0] = re.sub(r'(-script\.pyw|\.exe)?$', '', sys.argv[0])
sys.exit(main())
";

fn windows_cmd_arg_agent_name(argv: &[String]) -> Option<String> {
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        let flag = arg.trim_matches('"').to_lowercase();
        match flag.as_str() {
            "/c" | "/k" => {
                return args
                    .next()
                    .and_then(|command| command_text_agent_name(command))
            }
            "/d" | "/s" | "/q" | "/a" | "/u" | "/e:on" | "/e:off" | "/f:on" | "/f:off"
            | "/v:on" | "/v:off" => continue,
            _ => {}
        }
    }
    None
}

fn powershell_arg_agent_name(argv: &[String]) -> Option<String> {
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        let flag = arg.trim_matches('"').to_lowercase();
        match flag.as_str() {
            "-file" | "-f" | "/file" => {
                return args
                    .next()
                    .and_then(|path| agent_name_from_path_token(path));
            }
            "-command" | "-c" | "/command" | "/c" => {
                return args
                    .next()
                    .and_then(|command| command_text_agent_name(command));
            }
            "-encodedcommand" | "-enc" | "/encodedcommand" | "/enc" => return None,
            "-configurationname" | "-executionpolicy" | "-outputformat" | "-psconsolefile"
            | "-version" | "-windowstyle" | "-workingdirectory" => {
                let _ = args.next();
            }
            _ if flag.starts_with('-') || flag.starts_with('/') => {}
            _ => return agent_name_from_path_token(arg),
        }
    }
    None
}

fn command_text_agent_name(command: &str) -> Option<String> {
    let mut rest = command;
    while let Some((token, next)) = command_text_token(rest) {
        let token = token.trim();
        if token.eq_ignore_ascii_case("&")
            || token.eq_ignore_ascii_case(".")
            || token.eq_ignore_ascii_case("call")
        {
            rest = next;
            continue;
        }
        return agent_name_from_path_token(token);
    }
    None
}

fn command_text_token(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start();
    let first = input.chars().next()?;
    if first == '"' || first == '\'' {
        let start = first.len_utf8();
        if let Some(end) = input[start..].find(first) {
            let end = start + end;
            return Some((&input[start..end], &input[end + first.len_utf8()..]));
        }
        return Some((&input[start..], ""));
    }

    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    Some((&input[..end], &input[end..]))
}

fn script_arg_agent_name(
    argv: &[String],
    eval_flags: &[&str],
    module_flags: &[&str],
) -> Option<String> {
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args
                .next()
                .and_then(|token| agent_name_from_path_token(token));
        }

        if flag_matches(arg, eval_flags) || flag_matches(arg, module_flags) {
            return None;
        }

        if arg.starts_with('-') {
            if option_takes_value(arg) {
                let _ = args.next();
            }
            continue;
        }

        return agent_name_from_path_token(arg);
    }

    None
}

fn flag_matches(arg: &str, flags: &[&str]) -> bool {
    flags
        .iter()
        .any(|flag| arg == *flag || short_flag_payload(arg, flag) || long_flag_value(arg, flag))
}

fn short_flag_payload(arg: &str, flag: &str) -> bool {
    flag.starts_with('-')
        && !flag.starts_with("--")
        && arg.starts_with(flag)
        && arg.len() > flag.len()
}

fn long_flag_value(arg: &str, flag: &str) -> bool {
    flag.starts_with("--")
        && arg
            .strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
}

fn option_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "-r" | "--require"
            | "--loader"
            | "--import"
            | "--experimental-loader"
            | "--inspect-port"
            | "-W"
            | "-X"
            | "-S"
            | "-L"
            | "-o"
    )
}

fn argv0_agent_name(argv: Option<&[String]>) -> Option<String> {
    agent_name_from_path_token(argv?.first()?)
}

fn cmdline_argv0_agent_name(cmdline: &str) -> Option<String> {
    agent_name_from_path_token(cmdline.split_whitespace().next()?)
}

fn agent_name_from_path_token(token: &str) -> Option<String> {
    let trimmed = token.trim_matches(|c| matches!(c, '"' | '\''));
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }

    agent_name_from_basename(path_basename(trimmed))
        .or_else(|| agent_name_from_known_package_path(trimmed))
        .or_else(|| resolved_agent_name_from_path_token(trimmed))
}

fn agent_name_from_known_package_path(path: &str) -> Option<String> {
    let components: Vec<String> = path
        .split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .map(normalized_agent_lookup_name)
        .collect();

    for window in components.windows(5) {
        if window
            == [
                "node_modules",
                "@earendil-works",
                "pi-coding-agent",
                "dist",
                "cli",
            ]
        {
            return Some(agent_label(Agent::Pi).to_string());
        }
        if window == ["node_modules", "@qwen-code", "qwen-code", "dist", "index"] {
            return Some(agent_label(Agent::Qwen).to_string());
        }
    }
    for window in components.windows(4) {
        if window == ["node_modules", "mastracode", "dist", "cli"] {
            return Some(agent_label(Agent::Mastracode).to_string());
        }
        if window == ["node_modules", "@letta-ai", "letta-code", "letta"] {
            return Some(agent_label(Agent::Letta).to_string());
        }
    }
    None
}

fn letta_entrypoint_index(argv: &[String]) -> Option<usize> {
    let is_letta =
        |arg: &str| agent_name_from_path_token(arg).as_deref() == Some(agent_label(Agent::Letta));
    if argv.first().is_some_and(|arg| is_letta(arg)) {
        return Some(0);
    }
    let runtime = normalized_agent_lookup_name(path_basename(argv.first()?));
    if !matches!(runtime.as_str(), "node" | "bun") {
        return None;
    }
    let mut index = 1;
    while let Some(arg) = argv.get(index) {
        if arg == "--" {
            return argv
                .get(index + 1)
                .is_some_and(|arg| is_letta(arg))
                .then_some(index + 1);
        }
        if flag_matches(arg, &["-e", "--eval", "-p", "--print"]) {
            return None;
        }
        if arg.starts_with('-') {
            index += if option_takes_value(arg) { 2 } else { 1 };
            continue;
        }
        return is_letta(arg).then_some(index);
    }
    None
}

fn is_interactive_letta_process(process: &crate::platform::ForegroundProcess) -> bool {
    let parsed_cmdline;
    let argv = if let Some(argv) = process.argv.as_deref() {
        argv
    } else {
        parsed_cmdline = process
            .cmdline
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .map(|arg| arg.trim_matches(['\'', '"']).to_string())
            .collect::<Vec<_>>();
        if parsed_cmdline.is_empty() {
            return true;
        }
        &parsed_cmdline
    };
    let args = letta_entrypoint_index(argv)
        .map(|index| &argv[index + 1..])
        .unwrap_or(argv);
    if args.iter().any(|arg| {
        matches!(
            arg.split_once('=').map_or(arg.as_str(), |(name, _)| name),
            "-p" | "--print"
                | "--prompt"
                | "--json"
                | "--stream-json"
                | "--run"
                | "--disable-memory-guard"
                | "--output-format"
                | "--input-format"
                | "--include-partial-messages"
                | "--from-agent"
                | "--environment"
                | "--env"
                | "--pre-load-skills"
                | "--tags"
                | "--ephemeral"
                | "--stateless"
                | "--max-turns"
                | "--memfs-startup"
                | "-h"
                | "--help"
                | "-v"
                | "--version"
                | "--info"
                | "--update"
                | "--upgrade"
        )
    }) {
        return false;
    }
    let mut remaining = args.iter();
    while let Some(arg) = remaining.next() {
        if arg == "--backend" {
            let _ = remaining.next();
        } else if !arg.starts_with("--backend=") {
            return arg.starts_with('-');
        }
    }
    true
}

fn resolved_agent_name_from_path_token(token: &str) -> Option<String> {
    let path = std::path::Path::new(token);
    if path.components().count() < 2 {
        return None;
    }

    let resolved = std::fs::canonicalize(path).ok()?;
    let basename = resolved.file_name()?.to_str()?;
    agent_name_from_basename(basename)
}

fn agent_name_from_basename(basename: &str) -> Option<String> {
    let agent = parse_agent_label(basename)?;
    Some(agent_label(agent).to_string())
}

fn normalized_agent_lookup_name(name: &str) -> String {
    let mut name = name.trim().to_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1", ".js"] {
        if name.ends_with(suffix) {
            name.truncate(name.len() - suffix.len());
            break;
        }
    }
    name
}

fn path_basename(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .find(|component| !component.is_empty())
        .unwrap_or(path)
}

fn process_priority(process: &crate::platform::ForegroundProcess, normalized_name: &str) -> u8 {
    let lower_name = normalized_name.to_lowercase();
    if lower_name != process.name.to_lowercase() {
        return 3;
    }
    if !is_generic_runtime_or_shell(&lower_name) {
        return 2;
    }
    1
}

fn is_generic_runtime_or_shell(name: &str) -> bool {
    let name = normalized_agent_lookup_name(path_basename(name));
    is_python_runtime(&name)
        || matches!(
            name.as_str(),
            "sh" | "bash"
                | "zsh"
                | "fish"
                | "tmux"
                | "node"
                | "bun"
                | "cmd"
                | "powershell"
                | "pwsh"
        )
}

fn is_python_runtime(name: &str) -> bool {
    name == "python"
        || name.strip_prefix("python").is_some_and(|version| {
            !version.is_empty()
                && version
                    .split('.')
                    .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
        })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    mod a2_roster;

    #[test]
    fn m839a_interactive_executables_cover_the_fork_roster() {
        for agent in Agent::ALL {
            let expected = match agent {
                Agent::Pi => "pi",
                Agent::Claude => "claude",
                Agent::Codex => "codex",
                Agent::Gemini => "gemini",
                Agent::Cursor => "cursor-agent",
                Agent::Devin => "devin",
                Agent::Antigravity => "agy",
                Agent::Cline => "cline",
                Agent::Mastracode => "mastracode",
                Agent::OpenCode => "opencode",
                Agent::GithubCopilot => "copilot",
                Agent::Kimi => "kimi",
                Agent::Kiro => "kiro-cli",
                Agent::Droid => "droid",
                Agent::Amp => "amp",
                Agent::Grok => "grok",
                Agent::Hermes => "hermes",
                Agent::Kilo => "kilo",
                Agent::Qodercli => "qodercli",
                Agent::Qwen => "qwen",
                Agent::Maki => "maki",
                Agent::Muse => "muse",
                Agent::Letta => "letta",
            };
            assert_eq!(interactive_agent_executable(agent), expected, "{agent:?}");
        }
        assert_eq!(parse_agent_label("qwen"), Some(Agent::Qwen));
        assert_eq!(parse_agent_label("omp"), None);
    }

    use super::*;

    fn foreground_process(
        pid: u32,
        name: &str,
        argv: &[&str],
    ) -> crate::platform::ForegroundProcess {
        crate::platform::ForegroundProcess {
            pid,
            name: name.to_string(),
            argv0: None,
            argv: Some(argv.iter().map(|arg| (*arg).to_string()).collect()),
            cmdline: Some(argv.join(" ")),
        }
    }

    fn temp_detection_path(name: &str) -> std::path::PathBuf {
        let unique = format!(
            "zynk-detect-tests-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time should be after unix epoch")
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    #[test]
    fn moved_agent_detection_routes_through_production_dispatch() {
        let detection = detect_agent(Some(Agent::Pi), "Working...");

        assert_eq!(detection.state, AgentState::Working);
        assert!(detection.visible_working);
    }

    // ---- Agent identification ----

    #[test]
    fn identify_known_agents() {
        assert_eq!(identify_agent("pi"), Some(Agent::Pi));
        assert_eq!(identify_agent("claude"), Some(Agent::Claude));
        assert_eq!(identify_agent("claude-code"), Some(Agent::Claude));
        assert_eq!(identify_agent("codex"), Some(Agent::Codex));
        assert_eq!(identify_agent("gemini"), Some(Agent::Gemini));
        assert_eq!(identify_agent("cursor"), Some(Agent::Cursor));
        assert_eq!(identify_agent("cursor-agent"), Some(Agent::Cursor));
        assert_eq!(identify_agent("devin"), Some(Agent::Devin));
        assert_eq!(identify_agent("devin-cli"), Some(Agent::Devin));
        assert_eq!(identify_agent("agy"), Some(Agent::Antigravity));
        assert_eq!(identify_agent("antigravity-cli"), Some(Agent::Antigravity));
        assert_eq!(identify_agent("cline"), Some(Agent::Cline));
        assert_eq!(identify_agent("mastracode"), Some(Agent::Mastracode));
        assert_eq!(identify_agent("mastra-code"), Some(Agent::Mastracode));
        assert_eq!(identify_agent("opencode"), Some(Agent::OpenCode));
        assert_eq!(identify_agent("opencode.exe"), Some(Agent::OpenCode));
        assert_eq!(identify_agent("opencode2"), Some(Agent::OpenCode));
        assert_eq!(identify_agent("opencode2.exe"), Some(Agent::OpenCode));
        assert_eq!(identify_agent("kimi"), Some(Agent::Kimi));
        assert_eq!(identify_agent("Kimi Code"), Some(Agent::Kimi));
        assert_eq!(identify_agent("kiro"), Some(Agent::Kiro));
        assert_eq!(identify_agent("kiro-cli"), Some(Agent::Kiro));
        assert_eq!(identify_agent("copilot"), Some(Agent::GithubCopilot));
        assert_eq!(identify_agent("ghcs"), Some(Agent::GithubCopilot));
        assert_eq!(identify_agent("grok"), Some(Agent::Grok));
        assert_eq!(identify_agent("grok-build"), Some(Agent::Grok));
        assert_eq!(identify_agent("hermes"), Some(Agent::Hermes));
        assert_eq!(identify_agent("hermes-agent"), Some(Agent::Hermes));
        assert_eq!(identify_agent("kilo"), Some(Agent::Kilo));
        assert_eq!(identify_agent("kilo-code"), Some(Agent::Kilo));
        assert_eq!(identify_agent("qwen"), Some(Agent::Qwen));
        assert_eq!(identify_agent("Qwen Code"), Some(Agent::Qwen));
        assert_eq!(identify_agent("maki"), Some(Agent::Maki));
    }

    #[test]
    fn parse_known_agent_labels() {
        assert_eq!(parse_agent_label("pi"), Some(Agent::Pi));
        assert_eq!(parse_agent_label("claude"), Some(Agent::Claude));
        assert_eq!(parse_agent_label("cursor-agent"), Some(Agent::Cursor));
        assert_eq!(parse_agent_label("devin-cli"), Some(Agent::Devin));
        assert_eq!(parse_agent_label("agy"), Some(Agent::Antigravity));
        assert_eq!(parse_agent_label("antigravity"), Some(Agent::Antigravity));
        assert_eq!(parse_agent_label("mastracode"), Some(Agent::Mastracode));
        assert_eq!(parse_agent_label("mastra code"), Some(Agent::Mastracode));
        assert_eq!(parse_agent_label("opencode.exe"), Some(Agent::OpenCode));
        assert_eq!(parse_agent_label("copilot"), Some(Agent::GithubCopilot));
        assert_eq!(parse_agent_label("kimi-code"), Some(Agent::Kimi));
        assert_eq!(
            parse_agent_label("github-copilot"),
            Some(Agent::GithubCopilot)
        );
        assert_eq!(parse_agent_label("amp-local"), Some(Agent::Amp));
        assert_eq!(parse_agent_label("kiro-cli"), Some(Agent::Kiro));
        assert_eq!(parse_agent_label("grok-build"), Some(Agent::Grok));
        assert_eq!(parse_agent_label("hermes-agent"), Some(Agent::Hermes));
        assert_eq!(parse_agent_label("qwen-code"), Some(Agent::Qwen));
        assert_eq!(parse_agent_label("maki"), Some(Agent::Maki));
        assert_eq!(parse_agent_label("kilo-code"), Some(Agent::Kilo));
    }

    #[test]
    fn foreground_agent_argv_does_not_misfire_for_non_agent_process() {
        // The test runner is not an agent: no foreground job matches `claude`, so we get None and
        // never capture an unrelated process's argv. Unknown agent labels also yield None.
        assert!(foreground_agent_argv(std::process::id(), "claude").is_none());
        assert!(foreground_agent_argv(std::process::id(), "not-an-agent").is_none());
    }

    #[test]
    fn every_agent_label_round_trips_through_canonical_and_alias_parsers() {
        for agent in Agent::ALL {
            let label = agent_label(agent);
            assert_eq!(parse_canonical_agent_label(label), Some(agent));
            assert_eq!(parse_agent_label(label), Some(agent));
        }
    }

    #[test]
    fn canonical_agent_labels_are_strict() {
        assert_eq!(parse_canonical_agent_label("claude-code"), None);
        assert_eq!(parse_canonical_agent_label("Pi"), None);
        assert_eq!(parse_canonical_agent_label(" pi "), None);
        assert_eq!(parse_canonical_agent_label("opencode.exe"), None);
    }

    #[test]
    fn screen_manifest_agents_is_a_subset_of_all_agents() {
        for agent in Agent::SCREEN_MANIFEST_AGENTS {
            assert!(
                Agent::ALL.contains(&agent),
                "{} is a screen-manifest agent but missing from Agent::ALL",
                agent_label(agent)
            );
        }
        assert!(Agent::SCREEN_MANIFEST_AGENTS.len() <= Agent::ALL.len());
    }

    #[test]
    fn mastracode_is_hook_authority_without_screen_manifest() {
        assert!(full_lifecycle_hook_authority(
            "zynk:mastracode",
            "mastracode"
        ));
        assert!(!Agent::SCREEN_MANIFEST_AGENTS.contains(&Agent::Mastracode));
        assert!(Agent::ALL.contains(&Agent::Mastracode));
    }

    #[test]
    fn session_identity_integrations_leave_state_to_screen_detection() {
        for (source, label, agent) in [
            ("zynk:hermes", "hermes", Agent::Hermes),
            ("zynk:qwen", "qwen", Agent::Qwen),
            ("zynk:antigravity_cli", "agy", Agent::Antigravity),
        ] {
            assert!(!full_lifecycle_hook_authority(source, label));
            assert!(session_identity_only_integration(source, label));
            assert!(Agent::SCREEN_MANIFEST_AGENTS.contains(&agent));
        }
    }

    #[test]
    fn identify_unknown_processes() {
        assert_eq!(identify_agent("bash"), None);
        assert_eq!(identify_agent("zsh"), None);
        assert_eq!(identify_agent("vim"), None);
        assert_eq!(identify_agent("node"), None);
    }

    #[test]
    fn identify_case_insensitive() {
        assert_eq!(identify_agent("Pi"), Some(Agent::Pi));
        assert_eq!(identify_agent("CLAUDE"), Some(Agent::Claude));
        assert_eq!(identify_agent("Codex"), Some(Agent::Codex));
        assert_eq!(identify_agent("Devin"), Some(Agent::Devin));
    }

    #[test]
    fn identify_agent_in_job_prefers_wrapped_codex() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![
                foreground_process(1, "node", &["node", "/path/to/bin/codex"]),
                foreground_process(2, "bash", &["bash"]),
            ],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Codex, "codex".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_prefers_recognized_process_group_leader() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 42,
            processes: vec![
                foreground_process(42, "claude", &["claude"]),
                foreground_process(43, "node", &["node", "/tmp/mcp/bin/codex"]),
            ],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Claude, "claude".to_string()))
        );
    }

    fn assert_codex_capture_follows_selection(
        job: crate::platform::ForegroundJob,
        expected_index: usize,
        expected_pid: u32,
        expected_raw: &[&str],
        expected_yolo: bool,
    ) {
        let selection = select_agent_in_job(&job).expect("selected Codex process");
        assert_eq!(selection.agent, Agent::Codex);
        assert_eq!(selection.process_index, expected_index);
        assert_eq!(job.processes[selection.process_index].pid, expected_pid);

        let captured = foreground_agent_argv_from_job(&job, "codex");
        let expected_raw = expected_raw
            .iter()
            .map(|value| (*value).to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            captured.as_deref(),
            Some(expected_raw.as_slice()),
            "argv capture must use the process selected by leader/priority detection"
        );

        let session_ref = crate::agent_resume::AgentSessionRef::id("selected").unwrap();
        let mut observation = None;
        let persisted = crate::agent_resume::persisted_resume_argv_with_observation(
            "zynk:codex",
            "codex",
            &session_ref,
            captured.as_deref(),
            None,
            &mut observation,
        );
        if expected_yolo {
            let expected = vec![
                "codex".to_string(),
                "--no-daemon".to_string(),
                "resume".to_string(),
                "selected".to_string(),
                "--yolo".to_string(),
            ];
            assert_eq!(persisted, Some(expected.clone()));
            assert!(matches!(
                observation,
                Some(crate::agent_resume::ResumeArgvObservation::Flagged { argv, .. })
                    if argv == expected
            ));
        } else {
            assert_eq!(persisted, None);
            assert!(matches!(
                observation,
                Some(crate::agent_resume::ResumeArgvObservation::ObservedCanonical { .. })
            ));
        }
    }

    #[test]
    fn leader_capture_ignores_earlier_flagged_same_name_sibling() {
        assert_codex_capture_follows_selection(
            crate::platform::ForegroundJob {
                process_group_id: 42,
                processes: vec![
                    foreground_process(43, "codex", &["codex", "--yolo"]),
                    foreground_process(42, "codex", &["codex"]),
                ],
            },
            1,
            42,
            &["codex"],
            false,
        );
    }

    #[test]
    fn leader_capture_keeps_selected_flag_when_earlier_sibling_is_canonical() {
        assert_codex_capture_follows_selection(
            crate::platform::ForegroundJob {
                process_group_id: 42,
                processes: vec![
                    foreground_process(43, "codex", &["codex"]),
                    foreground_process(42, "codex", &["codex", "--yolo"]),
                ],
            },
            1,
            42,
            &["codex", "--yolo"],
            true,
        );
    }

    #[test]
    fn priority_capture_ignores_earlier_flagged_lower_priority_sibling() {
        assert_codex_capture_follows_selection(
            crate::platform::ForegroundJob {
                process_group_id: 42,
                processes: vec![
                    foreground_process(42, "bash", &["bash"]),
                    foreground_process(43, "codex", &["codex", "--yolo"]),
                    foreground_process(44, ".codex-wrapped", &["/opt/vendor/codex"]),
                ],
            },
            2,
            44,
            &["/opt/vendor/codex"],
            false,
        );
    }

    #[test]
    fn priority_capture_keeps_selected_flag_when_earlier_sibling_is_canonical() {
        assert_codex_capture_follows_selection(
            crate::platform::ForegroundJob {
                process_group_id: 42,
                processes: vec![
                    foreground_process(42, "bash", &["bash"]),
                    foreground_process(43, "codex", &["codex"]),
                    foreground_process(44, ".codex-wrapped", &["/opt/vendor/codex", "--yolo"]),
                ],
            },
            2,
            44,
            &["/opt/vendor/codex", "--yolo"],
            true,
        );
    }

    #[test]
    fn identify_agent_in_job_falls_back_when_process_group_leader_is_unrecognized() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 42,
            processes: vec![
                foreground_process(42, "bash", &["bash"]),
                foreground_process(43, "node", &["node", "/tmp/mcp/bin/codex"]),
            ],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Codex, "codex".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_python_version_wrapped_hermes() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                123,
                "python3.12",
                &[
                    "/nix/store/example/bin/python3.12",
                    "/nix/store/example/bin/hermes",
                    "--resume",
                    "session-id",
                ],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Hermes, "hermes".to_string()))
        );
    }

    #[test]
    fn a2_cline_native_launcher_keeps_the_selected_leaders_exact_argv() {
        for (name, executable) in [
            (".cline", "/opt/npm/lib/node_modules/cline/bin/.cline"),
            (
                "cline",
                "/opt/npm/lib/node_modules/@cline/cli-darwin-arm64/bin/cline",
            ),
        ] {
            let leader = foreground_process(42, name, &[executable, "--tui"]);
            let expected = leader.argv.clone();
            let job = crate::platform::ForegroundJob {
                process_group_id: 42,
                processes: vec![
                    foreground_process(43, name, &[executable, "--unrelated"]),
                    leader,
                ],
            };
            let selection = select_agent_in_job(&job).expect("captured Cline launcher");
            assert_eq!(selection.agent, Agent::Cline);
            assert_eq!(job.processes[selection.process_index].pid, 42);
            assert_eq!(foreground_agent_argv_from_job(&job, "cline"), expected);
        }
    }

    #[test]
    fn a2_cline_node_launcher_handles_runtime_comm_without_using_a_sibling() {
        for (name, script) in [
            ("MainThread", "/opt/fnm/bin/cline"),
            ("node", "/opt/npm/lib/node_modules/cline/bin/cline"),
        ] {
            let leader = foreground_process(42, name, &["node", script, "--tui"]);
            let expected = leader.argv.clone();
            let job = crate::platform::ForegroundJob {
                process_group_id: 42,
                processes: vec![
                    foreground_process(43, "node", &["node", script, "--other"]),
                    leader,
                ],
            };
            let selection = select_agent_in_job(&job).unwrap();
            assert_eq!(selection.agent, Agent::Cline);
            assert_eq!(job.processes[selection.process_index].pid, 42);
            assert_eq!(foreground_agent_argv_from_job(&job, "cline"), expected);
        }
    }

    #[test]
    fn a2_cline_incidental_mentions_and_unrelated_runtime_argv_stay_unknown() {
        for argv in [
            vec!["node"],
            vec!["node", "/opt/other.js", "cline"],
            vec!["node", "-e", "cline"],
            vec!["node", "/opt/cline-helper"],
            vec!["/opt/.cline-helper"],
            vec!["/opt/other", "/opt/cline"],
        ] {
            let job = crate::platform::ForegroundJob {
                process_group_id: 42,
                processes: vec![foreground_process(42, "MainThread", &argv)],
            };
            assert_eq!(identify_agent_in_job(&job), None, "{argv:?}");
        }
        assert_eq!(identify_agent("MainThread"), None);
    }

    fn a2_hermes_installer_job(expanded: bool) -> crate::platform::ForegroundJob {
        let document = if expanded {
            include_str!("../../tests/fixtures/hermes-installer-process-info-5068.jsonc")
        } else {
            include_str!("../../tests/fixtures/hermes-installer-process-info-4910.jsonc")
        };
        // Only the two fixed provenance comment lines precede the JSON capture.
        let capture: serde_json::Value =
            serde_json::from_str(document.splitn(3, '\n').nth(2).unwrap()).unwrap();
        let info = &capture["result"]["process_info"];
        crate::platform::ForegroundJob {
            process_group_id: info["foreground_process_group_id"].as_u64().unwrap() as u32,
            processes: info["foreground_processes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|process| crate::platform::ForegroundProcess {
                    pid: process["pid"].as_u64().unwrap() as u32,
                    name: process["name"].as_str().unwrap().into(),
                    argv0: Some(process["argv0"].as_str().unwrap().into()),
                    argv: Some(serde_json::from_value(process["argv"].clone()).unwrap()),
                    cmdline: Some(process["cmdline"].as_str().unwrap().into()),
                })
                .collect(),
        }
    }

    fn a2_assert_hermes_installer_selection(expanded: bool) {
        let mut job = a2_hermes_installer_job(expanded);
        let selected = job
            .processes
            .iter()
            .find(|process| process.pid == job.process_group_id)
            .unwrap()
            .clone();
        let expected_argv = selected.argv.clone().unwrap();
        let mut sibling = selected.clone();
        sibling.pid = job.process_group_id + 1;
        sibling
            .argv
            .as_mut()
            .unwrap()
            .extend(["--resume".into(), "other-session".into()]);
        job.processes.insert(0, sibling);
        let selection = select_agent_in_job(&job).expect("captured Hermes installer leader");
        assert_eq!(selection.agent, Agent::Hermes);
        assert_eq!(
            job.processes[selection.process_index].pid,
            job.process_group_id
        );
        assert_eq!(
            foreground_agent_argv_from_job(&job, "hermes"),
            Some(expected_argv)
        );
        job.processes
            .retain(|process| process.pid == job.process_group_id);
        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Hermes, "hermes".into()))
        );
        let argv = job.processes[0].argv.as_mut().unwrap();
        let original_root = if expanded {
            "/Users/username/.hermes/hermes-agent"
        } else {
            "/Users/REDACTED/.hermes/hermes-agent"
        };
        argv[3] = argv[3].replace(original_root, "/opt/another install/hermes-agent");
        if expanded {
            argv[3] = argv[3].replace(
                "import contextlib, hashlib, io, pathlib, shutil, subprocess\n",
                "import contextlib, hashlib, io, pathlib, shutil, subprocess, warnings\n",
            );
        }
        argv.extend(["--resume".into(), "own-session".into()]);
        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Hermes, "hermes".into()))
        );
    }

    #[test]
    fn a2_hermes_short_installer_selects_the_exact_leader_argv() {
        a2_assert_hermes_installer_selection(false);
    }

    #[test]
    fn a2_hermes_expanded_installer_selects_the_exact_leader_argv() {
        a2_assert_hermes_installer_selection(true);
    }

    #[test]
    fn a2_hermes_installer_rejects_non_entry_source_and_helper_modes() {
        for expanded in [false, true] {
            let mut original = a2_hermes_installer_job(expanded);
            original
                .processes
                .retain(|process| process.pid == original.process_group_id);
            let source = original.processes[0].argv.as_ref().unwrap()[3].clone();
            if !expanded {
                let mut mismatched = original.clone();
                mismatched.processes[0].argv.as_mut().unwrap()[3] =
                    source.replacen("/Users/REDACTED", "/different/root", 1);
                assert_eq!(identify_agent_in_job(&mismatched), None);
            }
            for code in [
                "print('hermes_cli.main')".into(),
                format!("'''{source}'''"),
                source.lines().map(|line| format!("# {line}\n")).collect(),
                source.replace(
                    "from hermes_cli.main import main",
                    "from unrelated.main import main",
                ),
                source.replace("sys.exit(main())", "sys.exit(0)"),
                source.replace("import hermes_bootstrap", "import unrelated_bootstrap"),
                source.replace("/Users/", "/has'quote/"),
                source.replace("/Users/", "/has\\escape/"),
            ] {
                let mut job = original.clone();
                job.processes[0].argv.as_mut().unwrap()[3] = code;
                assert_eq!(identify_agent_in_job(&job), None);
            }
            for mode in ["--run-module", "--print-runtime-command"] {
                let mut job = original.clone();
                let argv = job.processes[0].argv.as_mut().unwrap();
                argv.truncate(4);
                argv.extend([mode.into(), "tui_gateway.entry".into()]);
                assert_eq!(identify_agent_in_job(&job), None, "{mode}");
            }
            for prefix in [
                vec!["python3", "-m", "module"],
                vec!["python3", "--", "script.py"],
                vec!["python3", "script.py"],
                vec!["bash", "-I"],
            ] {
                let mut job = original.clone();
                let process = &mut job.processes[0];
                let argv = prefix
                    .iter()
                    .map(|value| (*value).to_string())
                    .chain(["-c".into(), source.clone()])
                    .collect::<Vec<_>>();
                process.argv = Some(argv.clone());
                process.name = prefix[0].into();
                process.argv0 = Some(prefix[0].into());
                process.cmdline = Some(argv.join(" "));
                assert_eq!(identify_agent_in_job(&job), None, "{prefix:?}");
            }
        }
    }

    #[test]
    fn identify_agent_in_job_detects_nix_wrapped_codex_from_cmdline_argv0() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                ".codex-wrapped",
                &["/etc/profiles/per-user/user/bin/codex", "--model", "gpt-5"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Codex, "codex".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_canonicalizes_nix_wrapped_aliases_from_cmdline_argv0() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                ".claude-code-wrapped",
                &["/nix/store/example/bin/claude-code"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Claude, "claude".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_shell_wrapped_pi() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                "sh",
                &["/bin/sh", "/tmp/test-bin/pi"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Pi, "pi".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_node_wrapped_pi_package_cli() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                123,
                "node.exe",
                &[
                    "node.exe",
                    "C:\\Users\\dev\\AppData\\Roaming\\npm\\node_modules\\@earendil-works\\pi-coding-agent\\dist\\cli.js",
                ],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Pi, "pi".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_node_wrapped_qwen() {
        // Qwen Code renames its main thread, so the process name is neither the
        // agent nor a runtime; only `argv[0]` still says `node`. Both the fnm
        // shim path and the npm package entry point have to resolve to `qwen`.
        for argv in [
            vec!["node", "/home/user/.fnm/bin/qwen"],
            vec![
                "node.exe",
                "C:\\Users\\user\\AppData\\Roaming\\npm\\node_modules\\@qwen-code\\qwen-code\\dist\\index.js",
            ],
        ] {
            let job = crate::platform::ForegroundJob {
                process_group_id: 123,
                processes: vec![foreground_process(123, "MainThread", &argv)],
            };

            assert_eq!(
                identify_agent_in_job(&job),
                Some((Agent::Qwen, "qwen".to_string()))
            );
        }
    }

    #[test]
    fn identify_agent_in_job_detects_node_wrapped_mastracode_package_cli() {
        // A globally npm-installed mastracode runs as `node .../dist/cli.js`, so
        // only the package path in argv identifies the agent.
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                123,
                "node",
                &["node", "/usr/lib/node_modules/mastracode/dist/cli.js"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Mastracode, "mastracode".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_ignores_non_cli_pi_package_script() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                123,
                "node.exe",
                &[
                    "node.exe",
                    "C:\\Users\\dev\\AppData\\Roaming\\npm\\node_modules\\@earendil-works\\pi-coding-agent\\scripts\\build.js",
                ],
            )],
        };

        assert_eq!(identify_agent_in_job(&job), None);
    }

    #[test]
    fn identify_agent_in_job_detects_windows_cmd_wrapped_codex() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                "cmd.exe",
                &[
                    "cmd.exe",
                    "/D",
                    "/S",
                    "/C",
                    "C:\\Users\\zynk\\AppData\\Roaming\\npm\\codex.cmd --model gpt-5",
                ],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Codex, "codex".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_powershell_file_wrapped_claude() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                "powershell.exe",
                &[
                    "powershell.exe",
                    "-NoProfile",
                    "-File",
                    "C:\\Users\\zynk\\Documents\\PowerShell\\Scripts\\claude.ps1",
                ],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Claude, "claude".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_opencode2_as_opencode() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                123,
                "opencode2",
                &["opencode2", "--standalone"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::OpenCode, "opencode2".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_opencode_exe_from_pnpm_package() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                123,
                "opencode.exe",
                &["/home/user/.local/share/pnpm/global/node_modules/opencode-ai/bin/opencode.exe"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::OpenCode, "opencode.exe".to_string()))
        );
    }

    #[test]
    fn identify_agent_in_job_detects_opencode_exe_from_argv0_path() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                123,
                "MainThread",
                &["/home/user/.local/share/pnpm/global/node_modules/opencode-ai/bin/opencode.exe"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::OpenCode, "opencode".to_string()))
        );
    }

    #[test]
    fn wrapped_agent_name_from_runtime_argv_ignores_plain_shell_flags() {
        assert_eq!(
            wrapped_agent_name_from_runtime_argv("bash", Some(&["bash".into(), "-lc".into()])),
            None
        );
    }

    #[test]
    fn identify_agent_in_job_ignores_python_c_argument_named_codex() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                "python3",
                &["python3", "-c", "import time; time.sleep(60)", "/tmp/codex"],
            )],
        };

        assert_eq!(identify_agent_in_job(&job), None);
    }

    #[test]
    fn identify_agent_in_job_ignores_node_eval_argument_named_codex() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                "node",
                &["node", "-e", "setTimeout(() => {}, 60000)", "/tmp/codex"],
            )],
        };

        assert_eq!(identify_agent_in_job(&job), None);
    }

    #[test]
    fn identify_agent_in_job_ignores_shell_c_argument_named_codex() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                "bash",
                &["bash", "-c", "sleep 60", "/tmp/codex"],
            )],
        };

        assert_eq!(identify_agent_in_job(&job), None);
    }

    #[test]
    fn identify_agent_in_job_detects_python_script_named_codex() {
        let job = crate::platform::ForegroundJob {
            process_group_id: 123,
            processes: vec![foreground_process(
                1,
                "python3",
                &["python3", "/tmp/codex", "--model", "gpt-5"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Codex, "codex".to_string()))
        );
    }

    #[test]
    fn cmdline_argv0_agent_name_canonicalizes_known_aliases() {
        assert_eq!(
            cmdline_argv0_agent_name("/nix/store/example/bin/ghcs"),
            Some("copilot".to_string())
        );
    }

    #[test]
    fn cmdline_argv0_agent_name_requires_exact_agent_basename() {
        assert_eq!(cmdline_argv0_agent_name("/tmp/my-codex-helper"), None);
    }

    #[test]
    fn identify_agent_in_job_resolves_cursor_agent_symlink_argv0() {
        let dir = temp_detection_path("cursor-agent-symlink");
        std::fs::create_dir_all(&dir).expect("test directory should be created");
        let target = dir.join("cursor-agent");
        let link = dir.join("agent");
        std::fs::write(&target, b"#!/bin/sh\n").expect("target should be written");
        std::os::unix::fs::symlink(&target, &link).expect("symlink should be created");

        let argv0 = link.to_string_lossy().into_owned();
        let job = crate::platform::ForegroundJob {
            process_group_id: 42,
            processes: vec![foreground_process(
                42,
                "MainThread",
                &[&argv0, "--use-system-ca", "/tmp/index.js"],
            )],
        };

        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Cursor, "cursor".to_string()))
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    // ---- Screen detection routing ----

    #[test]
    fn no_agent_returns_unknown() {
        assert_eq!(detect_state(None, "anything"), AgentState::Unknown);
    }

    // ---- Process identification (real PTY) ----

    fn open_test_pty() -> portable_pty::PtyPair {
        portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("failed to open pty")
    }

    #[test]
    fn foreground_job_detects_sleep() {
        use portable_pty::CommandBuilder;

        let pair = open_test_pty();

        // Spawn "sleep 999" — a known, deterministic process
        let mut cmd = CommandBuilder::new("sleep");
        cmd.arg("999");
        let mut child = pair.slave.spawn_command(cmd).expect("failed to spawn");
        let pid = child.process_id().expect("no pid");

        // Give the process a moment to become the foreground group
        std::thread::sleep(std::time::Duration::from_millis(50));

        let job = foreground_job(pid).expect("expected foreground job");
        assert!(
            job.processes.iter().any(|p| p.name == "sleep"),
            "expected sleep in {job:?}"
        );
        assert_eq!(
            identify_agent_in_job(&job),
            None,
            "sleep should not map to an agent"
        );

        // Clean up
        child.kill().ok();
        child.wait().ok();
    }

    #[test]
    fn foreground_job_detects_shell_running_command() {
        use portable_pty::CommandBuilder;
        use std::io::Write;

        let pair = open_test_pty();

        // Spawn a shell, then run a command inside it
        let cmd = CommandBuilder::new("/bin/sh");
        let mut child = pair.slave.spawn_command(cmd).expect("failed to spawn");
        drop(pair.slave);
        let pid = child.process_id().expect("no pid");

        // Write a command to the shell
        let mut writer = pair.master.take_writer().expect("no writer");
        // Keep the master writer alive: its destructor writes EOF to the PTY.
        writer.write_all(b"exec /bin/sleep 999\n").unwrap();
        writer.flush().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let job = loop {
            let job = foreground_job(pid);
            if std::time::Instant::now() >= deadline
                || job
                    .as_ref()
                    .is_some_and(|job| job.processes.iter().any(|p| p.name == "sleep"))
            {
                break job;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        drop(writer);
        drop(pair.master);
        child.kill().ok();
        child.wait().ok();
        let job = job.expect("expected foreground job");
        assert!(
            job.processes.iter().any(|p| p.name == "sleep"),
            "expected sleep in {job:?}"
        );
        assert_eq!(
            identify_agent_in_job(&job),
            None,
            "sleep should not map to an agent"
        );
    }

    #[test]
    fn a2_interactive_shell_returns_to_its_foreground_group_after_eof() {
        use std::io::Write;

        let pair = open_test_pty();
        let mut child = pair
            .slave
            .spawn_command(portable_pty::CommandBuilder::new("/bin/sh"))
            .unwrap();
        drop(pair.slave);
        let pid = child.process_id().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let wait_for = |busy: bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let job = foreground_job(pid);
                if job.as_ref().is_some_and(|job| {
                    if busy {
                        job.process_group_id != pid
                            && job.processes.iter().any(|process| process.name == "cat")
                    } else {
                        job.process_group_id == pid
                    }
                }) {
                    return Ok(job.unwrap());
                }
                if std::time::Instant::now() >= deadline {
                    return Err(format!("foreground busy={busy}, last observation: {job:?}"));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let observed = (|| {
            let initial = wait_for(false)?;
            writer
                .write_all(b"/bin/cat\n")
                .map_err(|error| error.to_string())?;
            writer.flush().map_err(|error| error.to_string())?;
            let busy = wait_for(true)?;
            // EOF ends the owned command without the fork/exec SIGINT race.
            writer.write_all(&[4]).map_err(|error| error.to_string())?;
            writer.flush().map_err(|error| error.to_string())?;
            let idle = wait_for(false)?;
            Ok::<_, String>([initial, busy, idle])
        })();
        drop(writer);
        drop(pair.master);
        child.kill().ok();
        child.wait().ok();
        for job in observed.expect("interactive shell/command transitions") {
            assert_eq!(identify_agent_in_job(&job), None, "{job:?}");
        }
    }

    #[test]
    fn foreground_job_detects_agent_behind_shell_wrapper() {
        use portable_pty::CommandBuilder;

        let pair = open_test_pty();

        let mut cmd = CommandBuilder::new("bash");
        cmd.arg("-c");
        cmd.arg("bash -c 'exec -a codex sleep 999' & wait");
        let mut child = pair.slave.spawn_command(cmd).expect("failed to spawn");
        let pid = child.process_id().expect("no pid");
        std::thread::sleep(std::time::Duration::from_millis(100));

        let job = foreground_job(pid);
        let process_group_id = job.as_ref().map(|job| job.process_group_id).unwrap_or(pid);
        unsafe {
            libc::kill(-(process_group_id as i32), libc::SIGKILL);
        }
        child.wait().ok();

        let job = job.expect("expected foreground job");
        assert!(
            job.processes.iter().any(|process| process.name == "bash")
                && job.processes.iter().any(|process| {
                    process.name == "sleep"
                        && process
                            .argv
                            .as_deref()
                            .and_then(|argv| argv.first())
                            .is_some_and(|argv0| argv0 == "codex")
                }),
            "expected wrapper and agent child in {job:?}"
        );
        assert_eq!(
            identify_agent_in_job(&job),
            Some((Agent::Codex, "codex".to_string()))
        );
    }
}
