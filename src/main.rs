fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!("zynk {}", env!("CARGO_PKG_VERSION"));
    } else {
        println!("zynk message service\n\nUsage: zynk <command> [options]");
    }
}
