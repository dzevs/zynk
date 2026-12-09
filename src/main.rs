fn main() {
    use std::io::Write;
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|_| {
            eprintln!("arguments must be UTF-8; use zynk --help");
            std::process::exit(2);
        });
    let output = zynk::cli::execution::run(&args);
    let stdout = std::io::stdout().lock().write_all(output.stdout.as_bytes());
    let stderr = std::io::stderr().lock().write_all(output.stderr.as_bytes());
    std::process::exit(if stdout.is_ok() && stderr.is_ok() {
        output.code
    } else {
        1
    });
}
