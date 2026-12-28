use clap::Parser;
use exeora_cli::cli::{Cli, run};
use std::io::Write;

fn main() {
    let cli = Cli::parse();
    let json_output = cli.json;
    // Before the runtime, and so before any other thread.
    #[cfg(unix)]
    if cli.serves_this_machine()
        && let Err(error) = unsafe { exeora_cli::guard::start() }
    {
        eprintln!(
            "warning: Could not start the guard that stops the commands if connect is killed: {error}. Continuing without it."
        );
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = runtime.block_on(run(cli)) {
        let message = if json_output {
            serde_json::json!({ "error": error.to_string() }).to_string()
        } else {
            format!("error: {error}")
        };
        // Not `eprintln!`, which fails when the terminal is gone.
        let _ = writeln!(std::io::stderr(), "{message}");
        exeora_cli::workspace::finish_closing();
        std::process::exit(1);
    }
}
