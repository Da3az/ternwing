use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--version" | "-V") => {
            println!("tern {VERSION}");
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            println!("tern {VERSION} - a lightweight terminal coding agent\n\nUSAGE:\n  tern --version\n  tern --help");
            ExitCode::SUCCESS
        }
        // Hidden: blocks until stdin closes, so scripts/budget.sh can sample baseline RSS.
        // Replace with the real idle TUI once M2 lands.
        Some("--idle-probe") => {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("tern: unknown argument '{other}' (try --help)");
            ExitCode::from(2)
        }
    }
}
