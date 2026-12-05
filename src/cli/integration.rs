// Modified by the zynk project: this file differs from the upstream version it was derived from.
// See NOTICE ("Modified files (Apache-2.0 provenance)") for the provenance and the license terms.
use crate::api::schema::IntegrationTarget;

pub(super) fn run_integration_command(args: &[String]) -> std::io::Result<i32> {
    let Some(subcommand) = args.first().map(|arg| arg.as_str()) else {
        print_integration_help();
        return Ok(2);
    };

    if crate::cli::leaf_help_requested(args) {
        print_integration_help();
        return Ok(0);
    }

    match subcommand {
        "install" => integration_install(&args[1..]),
        "uninstall" => integration_uninstall(&args[1..]),
        "status" => integration_status(&args[1..]),
        "help" | "--help" | "-h" => {
            print_integration_help();
            Ok(0)
        }
        _ => {
            print_integration_help();
            Ok(2)
        }
    }
}

fn integration_status(args: &[String]) -> std::io::Result<i32> {
    let outdated_only = match args {
        [] => false,
        [flag] if flag == "--outdated-only" => true,
        _ => {
            eprintln!("usage: zynk integration status [--outdated-only]");
            return Ok(2);
        }
    };

    if outdated_only {
        crate::integration::print_outdated_update_notice();
        return Ok(0);
    }

    for status in crate::integration::installed_integration_statuses() {
        let target = crate::integration::integration_target_label(status.target);
        let version = match status.installed_version {
            Some(version) => format!("v{version}"),
            None => "legacy".to_string(),
        };
        let state = match status.state {
            crate::integration::IntegrationStatusKind::NotInstalled => "not installed".to_string(),
            crate::integration::IntegrationStatusKind::Current => {
                format!("current ({version})")
            }
            // An install at (or above) the expected version that is still Outdated failed a
            // completeness check, not a version check — opencode's second artifact, or grok's
            // hook config. "outdated (v10 < v10)" would read as a bug, so name the real fix.
            crate::integration::IntegrationStatusKind::Outdated
                if status
                    .installed_version
                    .is_some_and(|installed| installed >= status.expected_version) =>
            {
                format!("needs repair ({version})")
            }
            crate::integration::IntegrationStatusKind::Outdated => {
                format!("outdated ({version} < v{})", status.expected_version)
            }
        };
        println!("{target}: {state} ({})", status.path.display());
    }

    Ok(0)
}

fn integration_install(args: &[String]) -> std::io::Result<i32> {
    let Some(target) = parse_integration_target(args, "install")? else {
        return Ok(2);
    };

    match crate::integration::install_target(target) {
        Ok(messages) => {
            print_integration_messages(messages);
            Ok(0)
        }
        Err(err) => {
            eprintln!("{err}");
            Ok(1)
        }
    }
}

fn integration_uninstall(args: &[String]) -> std::io::Result<i32> {
    let Some(target) = parse_integration_target(args, "uninstall")? else {
        return Ok(2);
    };

    match crate::integration::uninstall_target(target) {
        Ok(messages) => {
            print_integration_messages(messages);
            Ok(0)
        }
        Err(err) => {
            eprintln!("{err}");
            Ok(1)
        }
    }
}

fn print_integration_messages(messages: Vec<String>) {
    for message in messages {
        println!("{message}");
    }
}

fn parse_integration_target(
    args: &[String],
    action: &str,
) -> std::io::Result<Option<IntegrationTarget>> {
    let Some(target) = args.first().map(|arg| arg.as_str()) else {
        eprintln!(
            "usage: zynk integration {action} <pi|omp|claude|codex|copilot|devin|droid|kimi|opencode|kilo|hermes|qodercli|qwen|cursor|mastracode|antigravity-cli|grok|letta>"
        );
        return Ok(None);
    };
    if args.len() != 1 {
        eprintln!(
            "usage: zynk integration {action} <pi|omp|claude|codex|copilot|devin|droid|kimi|opencode|kilo|hermes|qodercli|qwen|cursor|mastracode|antigravity-cli|grok|letta>"
        );
        return Ok(None);
    }

    let parsed = match target {
        "pi" => IntegrationTarget::Pi,
        "omp" => IntegrationTarget::Omp,
        "claude" => IntegrationTarget::Claude,
        "codex" => IntegrationTarget::Codex,
        "copilot" => IntegrationTarget::Copilot,
        "devin" => IntegrationTarget::Devin,
        "droid" => IntegrationTarget::Droid,
        "kimi" => IntegrationTarget::Kimi,
        "opencode" => IntegrationTarget::Opencode,
        "kilo" => IntegrationTarget::Kilo,
        "hermes" => IntegrationTarget::Hermes,
        "qodercli" => IntegrationTarget::Qodercli,
        "qwen" => IntegrationTarget::Qwen,
        "cursor" => IntegrationTarget::Cursor,
        "mastracode" => IntegrationTarget::Mastracode,
        "antigravity-cli" | "antigravity_cli" => IntegrationTarget::AntigravityCli,
        "grok" => IntegrationTarget::Grok,
        "letta" => IntegrationTarget::Letta,
        _ => {
            eprintln!("unknown integration target: {target}");
            eprintln!(
                "currently supported: pi, omp, claude, codex, copilot, devin, droid, kimi, opencode, kilo, hermes, qodercli, qwen, cursor, mastracode, antigravity-cli, grok, letta"
            );
            return Ok(None);
        }
    };

    Ok(Some(parsed))
}

fn print_integration_help() {
    eprintln!("zynk integration commands:");
    eprintln!("  zynk integration install pi");
    eprintln!("  zynk integration install omp");
    eprintln!("  zynk integration install claude");
    eprintln!("  zynk integration install codex");
    eprintln!("  zynk integration install copilot");
    eprintln!("  zynk integration install devin");
    eprintln!("  zynk integration install droid");
    eprintln!("  zynk integration install kimi");
    eprintln!("  zynk integration install opencode");
    eprintln!("  zynk integration install kilo");
    eprintln!("  zynk integration install hermes");
    eprintln!("  zynk integration install qodercli");
    eprintln!("  zynk integration install qwen");
    eprintln!("  zynk integration install cursor");
    eprintln!("  zynk integration install mastracode");
    eprintln!("  zynk integration install antigravity-cli");
    eprintln!("  zynk integration install grok");
    eprintln!("  zynk integration install letta");
    eprintln!("  zynk integration uninstall pi");
    eprintln!("  zynk integration uninstall omp");
    eprintln!("  zynk integration uninstall claude");
    eprintln!("  zynk integration uninstall codex");
    eprintln!("  zynk integration uninstall copilot");
    eprintln!("  zynk integration uninstall devin");
    eprintln!("  zynk integration uninstall droid");
    eprintln!("  zynk integration uninstall kimi");
    eprintln!("  zynk integration uninstall opencode");
    eprintln!("  zynk integration uninstall kilo");
    eprintln!("  zynk integration uninstall hermes");
    eprintln!("  zynk integration uninstall qodercli");
    eprintln!("  zynk integration uninstall qwen");
    eprintln!("  zynk integration uninstall cursor");
    eprintln!("  zynk integration uninstall mastracode");
    eprintln!("  zynk integration uninstall antigravity-cli");
    eprintln!("  zynk integration uninstall grok");
    eprintln!("  zynk integration uninstall letta");
    eprintln!("  zynk integration status [--outdated-only]");
}
