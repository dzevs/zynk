fn main() {
    use std::io::Write;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(target_os = "macos")]
    if args.first().is_some_and(|arg| arg == "__internal")
        && args.get(1).is_some_and(|arg| arg == "authority-registrar")
    {
        let result = match args.as_slice() {
            [_, _, descriptor] => {
                zynk::authority::darwin::run_registrar(std::path::Path::new(descriptor))
            }
            _ => Err(std::io::Error::other("invalid registrar arguments")),
        };
        std::process::exit(if result.is_ok() { 0 } else { 1 });
    }
    if args.first().is_some_and(|arg| arg == "__internal")
        && args.get(1).is_some_and(|arg| arg == "codex-session-start")
    {
        if let [_, _, socket, instance] = args.as_slice() {
            if let Some(instance) = instance.to_str() {
                zynk::cli::execution::codex_session_start(std::path::Path::new(socket), instance);
            }
        }
        return;
    }
    let args = args
        .into_iter()
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|_| {
            eprintln!("arguments must be UTF-8; use zynk --help");
            std::process::exit(2);
        });
    // Opt-in timing and refusal diagnostics belong to the foreground daemon,
    // never the CLI response or the fail-open integration hook.
    if matches!(args.as_slice(), [server, run, ..] if server == "server" && run == "run") {
        if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::io::stderr)
                .try_init();
        }
    }
    let output = zynk::cli::execution::run(&args);
    let stdout = std::io::stdout().lock().write_all(output.stdout.as_bytes());
    let stderr = std::io::stderr().lock().write_all(output.stderr.as_bytes());
    std::process::exit(if stdout.is_ok() && stderr.is_ok() {
        output.code
    } else {
        1
    });
}
